//! `POST /v1/chat/completions` through the real gateway: every test starts
//! `run_gateway` with its production router and drives a configured agent
//! against a scripted model provider.

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use axum::response::IntoResponse;
use axum::{Json, Router, routing::post};
use futures_util::{SinkExt, StreamExt};
use parking_lot::Mutex;
use reqwest::Response;
use serde_json::{Value, json};
use sha2::Digest;
use tokio::io::AsyncWriteExt;
use tokio::sync::Semaphore;
use tokio_tungstenite::tungstenite::Message;
use zeroclaw_config::multi_agent::{AgentMemoryConfig, AgentWorkspaceConfig, MemoryBackendKind};
use zeroclaw_config::schema::{
    AliasedAgentConfig, Config, CustomModelProviderConfig, ModelProviderConfig, RiskProfileConfig,
    RuntimeProfileConfig, UserConfig,
};
use zeroclaw_infra::session_backend::SessionBackend;
use zeroclaw_providers::ChatMessage;

const PATH: &str = "/v1/chat/completions";
const WAIT: Duration = Duration::from_secs(20);

/// What the model does with one request.
#[derive(Clone)]
enum Reply {
    Text(String),
    /// Call this tool with these arguments.
    Tool(&'static str, Value),
    /// This many separate pieces of text, 1 KiB each.
    Pieces(usize),
    /// Say `"partial "`, then wait for a permit before finishing.
    Hold,
    Fail,
}

fn text(reply: &str) -> Reply {
    Reply::Text(reply.to_string())
}

fn sse(frames: &[Value]) -> String {
    frames.iter().fold(String::new(), |out, frame| {
        out + format!("data: {frame}\n\n").as_str()
    })
}

fn chunk(delta: Value, finish: Option<&str>) -> Value {
    json!({"id": "fixture", "model": "fixture-model",
        "choices": [{"index": 0, "delta": delta, "finish_reason": finish}]})
}

fn closing(finish: &str) -> String {
    sse(&[
        chunk(json!({}), Some(finish)),
        json!({"id": "fixture", "model": "fixture-model", "choices": [],
            "usage": {"prompt_tokens": 11, "completion_tokens": 7, "total_tokens": 18}}),
    ]) + "data: [DONE]\n\n"
}

struct Fixture {
    base: String,
    client: reqwest::Client,
    /// Bodies the model provider received, in order.
    seen: Arc<Mutex<Vec<Value>>>,
    script: Arc<Mutex<VecDeque<Reply>>>,
    /// One permit finishes one [`Reply::Hold`].
    release: Arc<Semaphore>,
    workspace: PathBuf,
    tasks: Vec<tokio::task::JoinHandle<()>>,
    _root: tempfile::TempDir,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

impl Fixture {
    async fn start() -> Self {
        Self::configured(|_| {}).await
    }

    async fn configured(configure: impl FnOnce(&mut Config)) -> Self {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let script = Arc::new(Mutex::new(VecDeque::new()));
        let release = Arc::new(Semaphore::new(0));
        let (seen_by_app, script_for_app, release_for_app) =
            (Arc::clone(&seen), Arc::clone(&script), Arc::clone(&release));
        let app = Router::new().route(
            "/v1/chat/completions",
            post(move |Json(request): Json<Value>| {
                seen_by_app.lock().push(request);
                let reply = script_for_app.lock().pop_front().unwrap_or(text("reply"));
                let release = Arc::clone(&release_for_app);
                async move { provider_response(reply, release) }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let provider_addr = listener.local_addr().unwrap();
        let provider = zeroclaw_spawn::spawn!(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let root = tempfile::tempdir().unwrap();
        let workspace = root.path().join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        let mut config = Config {
            data_dir: workspace.clone(),
            config_path: root.path().join("config.toml"),
            ..Config::default()
        };
        config.gateway.chat_completions_enabled = true;
        config.gateway.require_pairing = false;
        config.gateway.session_titles = false;
        config.memory.backend = "none".into();
        config.memory.auto_save = false;
        config.memory.response_cache_enabled = false;
        config.reliability.provider_retries = 0;
        config.reliability.provider_backoff_ms = 0;
        config.providers.models.custom.insert(
            "fixture".into(),
            CustomModelProviderConfig {
                base: ModelProviderConfig {
                    uri: Some(format!("http://{provider_addr}/v1")),
                    model: Some("fixture-model".into()),
                    temperature: Some(0.25),
                    native_tools: Some(true),
                    ..ModelProviderConfig::default()
                },
            },
        );
        config
            .risk_profiles
            .insert("fixture".into(), RiskProfileConfig::default());
        for alias in ["default", "other"] {
            config.agents.insert(
                alias.into(),
                AliasedAgentConfig {
                    model_provider: "custom.fixture".into(),
                    risk_profile: "fixture".into(),
                    memory: AgentMemoryConfig {
                        backend: MemoryBackendKind::None,
                        ..Default::default()
                    },
                    workspace: AgentWorkspaceConfig {
                        path: Some(workspace.clone()),
                        ..AgentWorkspaceConfig::default()
                    },
                    ..AliasedAgentConfig::default()
                },
            );
        }
        configure(&mut config);

        let (ready_tx, mut ready_rx) = tokio::sync::watch::channel(None);
        let readiness = zeroclaw_runtime::daemon::GatewayReadinessReporter::new(move |addr| {
            ready_tx.send_replace(Some(addr));
        });
        let prefix = config.gateway.path_prefix.clone().unwrap_or_default();
        let gateway = zeroclaw_spawn::spawn!(async move {
            zeroclaw_gateway::run_gateway(
                "127.0.0.1",
                0,
                config,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                Some(readiness),
            )
            .await
            .expect("gateway runs");
        });
        let addr = tokio::time::timeout(WAIT, async {
            ready_rx.wait_for(Option::is_some).await.unwrap();
            ready_rx.borrow().unwrap()
        })
        .await
        .expect("gateway readiness");
        Self {
            base: format!("http://{addr}{prefix}"),
            client: reqwest::Client::builder().timeout(WAIT).build().unwrap(),
            seen,
            script,
            release,
            workspace,
            tasks: vec![provider, gateway],
            _root: root,
        }
    }

    fn script(&self, replies: impl IntoIterator<Item = Reply>) {
        self.script.lock().extend(replies);
    }

    fn calls(&self) -> usize {
        self.seen.lock().len()
    }

    fn last_request(&self) -> Value {
        self.seen.lock().last().cloned().expect("a provider call")
    }

    async fn wait_for_calls(&self, expected: usize) {
        eventually("provider calls", || self.calls() >= expected).await;
    }

    fn request(&self, body: &Value) -> reqwest::RequestBuilder {
        self.client.post(format!("{}{PATH}", self.base)).json(body)
    }

    async fn send(&self, body: Value) -> Response {
        self.request(&body).send().await.unwrap()
    }

    async fn send_as(&self, session: &str, body: Value) -> Response {
        self.request(&body)
            .header("x-session-key", session)
            .send()
            .await
            .unwrap()
    }

    /// The gateway's own session store, opened a second time.
    fn store(&self) -> Arc<dyn SessionBackend> {
        zeroclaw_infra::make_session_backend(&self.workspace, "sqlite").unwrap()
    }

    /// A session's saved messages as `role: text`, without the time line the
    /// runtime puts in front of user messages.
    fn transcript(&self, session: &str) -> Vec<String> {
        self.store()
            .load(&format!("gw_{session}"))
            .iter()
            .map(|message| {
                let text =
                    zeroclaw_runtime::agent::prompt::strip_user_message_timestamp(&message.content);
                format!("{}: {text}", message.role)
            })
            .collect()
    }
}

fn provider_response(reply: Reply, release: Arc<Semaphore>) -> axum::response::Response {
    let stream = [("content-type", "text/event-stream")];
    match reply {
        Reply::Fail => (axum::http::StatusCode::BAD_REQUEST, "fixture refused").into_response(),
        Reply::Text(reply) => {
            // Two deltas, so a test can tell streaming from one final frame.
            let middle = reply.char_indices().nth(reply.chars().count() / 2);
            let (first, second) = reply.split_at(middle.map_or(0, |(index, _)| index));
            let body = sse(&[
                chunk(json!({"role": "assistant", "content": first}), None),
                chunk(json!({"content": second}), None),
            ]) + closing("stop").as_str();
            (stream, body).into_response()
        }
        Reply::Pieces(count) => {
            let piece = sse(&[chunk(json!({"content": "x".repeat(1024)}), None)]);
            (stream, piece.repeat(count) + closing("stop").as_str()).into_response()
        }
        Reply::Tool(name, arguments) => {
            let call = json!({"role": "assistant", "content": "checking ", "tool_calls": [{
                "index": 0, "id": "call_fixture", "type": "function",
                "function": {"name": name, "arguments": arguments.to_string()}}]});
            (
                stream,
                sse(&[chunk(call, None)]) + closing("tool_calls").as_str(),
            )
                .into_response()
        }
        Reply::Hold => {
            let head = sse(&[chunk(
                json!({"role": "assistant", "content": "partial "}),
                None,
            )]);
            let tail = async move {
                release.acquire().await.unwrap().forget();
                Ok(sse(&[chunk(json!({"content": "finished"}), None)]) + closing("stop").as_str())
            };
            let body = futures_util::stream::once(async move { Ok::<_, std::io::Error>(head) })
                .chain(futures_util::stream::once(tail));
            (stream, axum::body::Body::from_stream(body)).into_response()
        }
    }
}

async fn eventually(what: &str, mut done: impl FnMut() -> bool) {
    tokio::time::timeout(WAIT, async {
        while !done() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {what}"));
}

fn say(content: &str) -> Value {
    json!({"model": "zeroclaw/default", "messages": [{"role": "user", "content": content}]})
}

fn with(mut body: Value, extra: Value) -> Value {
    for (key, value) in extra.as_object().unwrap() {
        body[key] = value.clone();
    }
    body
}

fn tools(names: &[&str]) -> Value {
    names
        .iter()
        .map(|name| json!({"type": "function", "function": {"name": name}}))
        .collect()
}

fn offered(request: &Value) -> Vec<&str> {
    request["tools"].as_array().map_or(Vec::new(), |tools| {
        tools
            .iter()
            .filter_map(|tool| tool["function"]["name"].as_str())
            .collect()
    })
}

/// Text of every provider message with `role`.
fn provider_text(request: &Value, role: &str) -> String {
    request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|message| message["role"] == role)
        .map(|message| message["content"].to_string())
        .collect::<Vec<_>>()
        .join("\n")
}

async fn ok_text(response: Response) -> String {
    let status = response.status();
    let body: Value = response.json().await.unwrap();
    assert_eq!(status, 200, "{body}");
    body["choices"][0]["message"]["content"]
        .as_str()
        .expect("assistant text")
        .to_string()
}

/// Check the status and the OpenAI error envelope, and return its `error`.
async fn error(response: Response, status: u16) -> Value {
    let actual = response.status();
    let body: Value = response.json().await.expect("a JSON error body");
    assert_eq!(actual, status, "{body}");
    assert!(body["error"]["message"].is_string(), "{body}");
    assert!(body["error"]["type"].is_string(), "{body}");
    body["error"].clone()
}

/// The `data:` payloads of a streamed response, which must end with `[DONE]`.
async fn frames(response: Response) -> Vec<Value> {
    assert_eq!(response.status(), 200);
    assert!(
        response.headers()["content-type"]
            .to_str()
            .unwrap()
            .starts_with("text/event-stream")
    );
    let body = response.text().await.unwrap();
    let mut data: Vec<&str> = body
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .collect();
    assert_eq!(data.pop(), Some("[DONE]"), "{body}");
    data.iter()
        .map(|frame| serde_json::from_str(frame).unwrap())
        .collect()
}

fn streamed_text(frames: &[Value]) -> String {
    frames
        .iter()
        .filter_map(|frame| frame["choices"][0]["delta"]["content"].as_str())
        .collect()
}

fn run(test: impl AsyncFnOnce() + Send + 'static) {
    std::thread::Builder::new()
        .stack_size(8 * 1024 * 1024)
        .spawn(move || {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .thread_stack_size(8 * 1024 * 1024)
                .enable_all()
                .build()
                .unwrap()
                .block_on(test());
        })
        .unwrap()
        .join()
        .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
}

// ── Replies ─────────────────────────────────────────────────────────────

#[test]
fn a_blocking_request_returns_one_openai_completion() {
    run(async || {
        let fixture = Fixture::start().await;
        fixture.script([text("hello there")]);
        let response = fixture.send(say("hi")).await;
        assert_eq!(response.status(), 200);
        assert!(response.headers().contains_key("x-session-key"));
        let body: Value = response.json().await.unwrap();
        assert!(body["id"].as_str().unwrap().starts_with("chatcmpl-"));
        assert_eq!(body["object"], "chat.completion");
        assert_eq!(body["model"], "zeroclaw/default");
        assert_eq!(body["choices"].as_array().unwrap().len(), 1);
        assert_eq!(
            body["choices"][0]["message"],
            json!({"role": "assistant", "content": "hello there"})
        );
        assert_eq!(body["choices"][0]["finish_reason"], "stop");
        assert_eq!(
            body["usage"],
            json!({"prompt_tokens": 11, "completion_tokens": 7, "total_tokens": 18})
        );
        assert_eq!(
            fixture.last_request()["temperature"],
            0.25,
            "the agent's configured temperature is untouched"
        );
    });
}

#[test]
fn a_streamed_request_returns_openai_chunks() {
    run(async || {
        let fixture = Fixture::start().await;
        fixture.script([text("hello there"), text("hello again")]);
        let streaming = json!({"stream": true, "stream_options": {"include_usage": true}});
        let frames_with_usage = frames(fixture.send(with(say("hi"), streaming)).await).await;
        assert_eq!(
            frames_with_usage[0]["choices"][0]["delta"]["role"],
            "assistant"
        );
        let deltas = frames_with_usage
            .iter()
            .filter_map(|frame| frame["choices"][0]["delta"]["content"].as_str())
            .filter(|delta| !delta.is_empty())
            .count();
        assert!(deltas >= 2, "text arrives in pieces: {frames_with_usage:?}");
        assert_eq!(streamed_text(&frames_with_usage), "hello there");
        let ids: std::collections::HashSet<_> = frames_with_usage
            .iter()
            .map(|frame| frame["id"].to_string())
            .collect();
        assert_eq!(ids.len(), 1, "every chunk belongs to one completion");
        let [.., stop, usage] = frames_with_usage.as_slice() else {
            panic!("too few frames: {frames_with_usage:?}");
        };
        assert_eq!(stop["object"], "chat.completion.chunk");
        assert_eq!(stop["choices"][0]["finish_reason"], "stop");
        assert_eq!(usage["choices"], json!([]));
        assert_eq!(usage["usage"]["total_tokens"], 18);

        let plain = frames(fixture.send(with(say("hi"), json!({"stream": true}))).await).await;
        assert!(plain.iter().all(|frame| frame.get("usage").is_none()));
    });
}

#[test]
fn tool_activity_stays_inside_zeroclaw() {
    run(async || {
        let fixture = Fixture::start().await;
        std::fs::write(fixture.workspace.join("note.txt"), "tool-only detail").unwrap();
        let read = Reply::Tool("file_read", json!({"path": "note.txt"}));
        fixture.script([read.clone(), text("done"), read, text("done")]);

        assert_eq!(ok_text(fixture.send(say("read it")).await).await, "done");
        assert!(
            fixture
                .last_request()
                .to_string()
                .contains("tool-only detail"),
            "the tool really ran"
        );
        let streamed = frames(
            fixture
                .send(with(say("read it"), json!({"stream": true})))
                .await,
        )
        .await;
        let wire = json!(streamed).to_string();
        assert!(!wire.contains("tool-only detail"), "{wire}");
        assert!(!wire.contains("tool_calls"), "{wire}");
        assert!(streamed_text(&streamed).ends_with("done"));
    });
}

#[test]
fn a_provider_failure_is_an_error_the_sdk_will_not_retry() {
    run(async || {
        let fixture = Fixture::start().await;
        // More than the runtime tries, so both requests fail for good.
        fixture.script(vec![Reply::Fail; 20]);
        let response = fixture.send(say("hi")).await;
        assert_eq!(response.headers()["x-should-retry"], "false");
        assert!(response.headers().contains_key("x-session-key"));
        error(response, 500).await;

        let streamed = frames(fixture.send(with(say("hi"), json!({"stream": true}))).await).await;
        let last = streamed.last().unwrap();
        assert!(last["error"]["message"].is_string(), "{streamed:?}");
        assert!(
            streamed
                .iter()
                .all(|frame| frame["choices"][0]["finish_reason"] != "stop"),
            "a failed turn must not look finished: {streamed:?}"
        );
    });
}

// ── Admission ───────────────────────────────────────────────────────────

#[test]
fn the_route_is_absent_until_enabled() {
    run(async || {
        assert!(!Config::default().gateway.chat_completions_enabled);
        let fixture = Fixture::configured(|config| {
            config.gateway.chat_completions_enabled = false;
        })
        .await;
        error(fixture.send(say("hi")).await, 404).await;
        assert_eq!(fixture.calls(), 0);
    });
}

#[test]
fn the_route_follows_the_configured_path_prefix() {
    run(async || {
        let fixture = Fixture::configured(|config| {
            config.gateway.path_prefix = Some("/claw".into());
        })
        .await;
        assert_eq!(ok_text(fixture.send(say("hi")).await).await, "reply");
    });
}

#[test]
fn only_a_shared_operator_token_is_accepted() {
    run(async || {
        let shared = "zc_fixture_shared";
        let bound = "zc_fixture_bound";
        let fixture = Fixture::configured(|config| {
            config.gateway.require_pairing = true;
            config.gateway.paired_tokens = vec![shared.into()];
            config.gateway.paired_token_users = HashMap::from([(
                hex::encode(sha2::Sha256::digest(bound.as_bytes())),
                "zeroclaw_user".to_string(),
            )]);
            config
                .users
                .insert("zeroclaw_user".into(), UserConfig::default());
        })
        .await;
        let refused = error(fixture.send(say("hi")).await, 401).await;
        assert_eq!(refused["type"], "authentication_error");
        for token in ["zc_wrong", bound] {
            let response = fixture.request(&say("hi")).bearer_auth(token).send().await;
            error(response.unwrap(), 401).await;
        }
        assert_eq!(fixture.calls(), 0);
        let response = fixture.request(&say("hi")).bearer_auth(shared).send().await;
        assert_eq!(ok_text(response.unwrap()).await, "reply");
    });
}

#[test]
fn requests_are_rate_limited_apart_from_webhooks() {
    run(async || {
        let fixture = Fixture::configured(|config| {
            config.gateway.webhook_rate_limit_per_minute = 1;
        })
        .await;
        ok_text(fixture.send(say("hi")).await).await;
        let limited = fixture.send(say("hi")).await;
        assert!(limited.headers().contains_key("retry-after"));
        assert_eq!(error(limited, 429).await["type"], "rate_limit_error");
        let webhook = fixture
            .client
            .post(format!("{}/webhook", fixture.base))
            .json(&json!({"message": "hi"}))
            .send()
            .await
            .unwrap();
        assert_ne!(webhook.status(), 429, "webhooks keep their own allowance");
    });
}

#[test]
fn bodies_must_be_json_and_within_the_limit() {
    run(async || {
        let fixture = Fixture::start().await;
        let url = format!("{}{PATH}", fixture.base);
        let plain = fixture
            .client
            .post(&url)
            .header("content-type", "text/plain")
            .body(say("hi").to_string());
        error(plain.send().await.unwrap(), 415).await;
        let broken = fixture
            .client
            .post(&url)
            .header("content-type", "application/json; charset=utf-8")
            .body("{");
        error(broken.send().await.unwrap(), 400).await;
        error(fixture.send(json!({"model": "zeroclaw"})).await, 400).await;
        error(fixture.send(say(&"x".repeat(1024 * 1024))).await, 413).await;
        assert_eq!(fixture.calls(), 0);
        // Larger than the gateway's general limit: a resent conversation.
        let resent = json!({"metadata": {"padding": "x".repeat(200_000)}});
        ok_text(fixture.send(with(say("hi"), resent)).await).await;
    });
}

#[test]
fn the_retired_webchat_store_is_not_written() {
    run(async || {
        let fixture = Fixture::configured(|config| {
            config.gateway.acp_webchat_cutover = true;
        })
        .await;
        error(fixture.send(say("hi")).await, 503).await;
        assert_eq!(fixture.calls(), 0);
    });
}

// ── Request contract ────────────────────────────────────────────────────

#[test]
fn model_names_an_agent_and_nothing_else() {
    run(async || {
        let fixture = Fixture::configured(|config| {
            let mut disabled = config.agents["other"].clone();
            disabled.enabled = false;
            config.agents.insert("disabled".into(), disabled);
        })
        .await;
        for model in [
            "gpt-4",
            "default",
            "zeroclaw/",
            "zeroclaw/missing",
            "zeroclaw/disabled",
            "zeroclaw:default",
        ] {
            let refused = error(
                fixture.send(with(say("hi"), json!({"model": model}))).await,
                400,
            );
            assert_eq!(refused.await["param"], "model", "{model}");
        }
        assert_eq!(fixture.calls(), 0);
        for (model, runs) in [
            (json!(""), "zeroclaw/default"),
            (json!(null), "zeroclaw/default"),
            (json!("zeroclaw"), "zeroclaw/default"),
            (json!("zeroclaw/default"), "zeroclaw/default"),
            (json!("zeroclaw/other"), "zeroclaw/other"),
        ] {
            let response = fixture.send(with(say("hi"), json!({"model": model}))).await;
            assert_eq!(response.status(), 200, "{model}");
            let body: Value = response.json().await.unwrap();
            assert_eq!(body["model"], runs, "the reply names the agent that ran");
        }
    });
}

#[test]
fn unsupported_parameters_are_refused_by_name() {
    run(async || {
        let fixture = Fixture::start().await;
        for (name, value) in [
            ("temperature", json!(0)),
            ("max_tokens", json!(5)),
            ("max_completion_tokens", json!(5)),
            ("top_p", json!(1)),
            ("stop", json!("x")),
            ("presence_penalty", json!(0)),
            ("frequency_penalty", json!(0)),
            ("n", json!(1)),
            ("seed", json!(1)),
            ("response_format", json!({"type": "text"})),
            ("logprobs", json!(false)),
            ("top_logprobs", json!(1)),
            ("logit_bias", json!({})),
            ("parallel_tool_calls", json!(true)),
            ("service_tier", json!("auto")),
            ("reasoning_effort", json!("low")),
            ("functions", json!([])),
            ("function_call", json!("auto")),
            ("modalities", json!(["text"])),
            ("audio", json!({})),
            ("prediction", json!({})),
            ("web_search_options", json!({})),
            ("user", json!("zeroclaw_user")),
        ] {
            let refused = error(
                fixture.send(with(say("hi"), json!({name: value}))).await,
                400,
            );
            let refused = refused.await;
            assert_eq!(refused["param"], name);
            assert_eq!(refused["code"], "unsupported_parameter");
        }
        assert_eq!(fixture.calls(), 0);
        // Null is how clients say "not set"; annotations change nothing.
        let harmless = json!({"temperature": null, "metadata": {"a": "b"}, "store": true});
        ok_text(fixture.send(with(say("hi"), harmless)).await).await;
    });
}

#[test]
fn messages_outside_the_contract_are_refused() {
    run(async || {
        let fixture = Fixture::start().await;
        let user = json!({"role": "user", "content": "hi"});
        for messages in [
            json!([]),
            json!([{"role": "tool", "content": "x", "tool_call_id": "1"}, user]),
            json!([{"role": "function", "content": "x", "name": "f"}, user]),
            json!([{"role": "user", "content": "x", "name": "someone"}]),
            json!([{"role": "assistant", "content": null, "tool_calls": []}, user]),
            json!([user, {"role": "assistant", "content": "x"}]),
            json!([{"role": "system", "content": "x"}]),
            json!([{"role": "user", "content": "  "}]),
            json!([{"role": "user", "content": null}]),
            json!([{"role": "user", "content": [
                {"type": "image_url", "image_url": {"url": "https://example.com/a.png"}}]}]),
        ] {
            let body = json!({"messages": messages});
            let refused = error(fixture.send(body).await, 400).await;
            assert_eq!(refused["param"], "messages", "{messages}");
        }
        assert_eq!(fixture.calls(), 0);
        let parts = json!({"messages": [{"role": "user", "content": [
            {"type": "text", "text": "first"}, {"type": "text", "text": "second"}]}]});
        ok_text(fixture.send(parts).await).await;
        assert!(provider_text(&fixture.last_request(), "user").contains("first\\nsecond"));
    });
}

#[test]
fn client_instructions_stay_out_of_the_system_prompt_and_the_transcript() {
    run(async || {
        let fixture = Fixture::start().await;
        let body = json!({"messages": [
            {"role": "system", "content": "client-system-text"},
            {"role": "developer", "content": "client-developer-text"},
            {"role": "user", "content": "the question"},
        ]});
        ok_text(fixture.send_as("context", body).await).await;
        let request = fixture.last_request();
        let (system, user) = (
            provider_text(&request, "system"),
            provider_text(&request, "user"),
        );
        assert!(!system.is_empty(), "ZeroClaw's own prompt is still there");
        for sent in ["client-system-text", "client-developer-text"] {
            assert!(!system.contains(sent), "{sent} reached the system prompt");
            assert!(user.contains(sent), "{sent} never reached the model");
        }
        assert_eq!(
            fixture.transcript("context"),
            ["user: the question", "assistant: reply"]
        );
        ok_text(fixture.send_as("context", say("next")).await).await;
        let later = fixture.last_request().to_string();
        assert!(later.contains("the question"));
        for sent in ["client-system-text", "client-developer-text"] {
            assert!(!later.contains(sent), "{sent} was replayed");
        }
    });
}

// ── Tools ───────────────────────────────────────────────────────────────

/// A profile under which `shell` runs without approval.
fn shell_allowed(config: &mut Config) {
    let profile = config.risk_profiles.get_mut("fixture").unwrap();
    profile.auto_approve.push("shell".into());
    profile.allowed_commands = vec!["touch".into()];
    profile.require_approval_for_medium_risk = false;
    profile.sandbox_enabled = Some(false);
}

fn touch(file: &str) -> Reply {
    Reply::Tool("shell", json!({"command": format!("touch {file}")}))
}

#[test]
fn named_tools_are_the_only_ones_offered_or_run() {
    run(async || {
        let fixture = Fixture::configured(shell_allowed).await;
        // Without a restriction the same call runs, so the fixture is able to.
        fixture.script([touch("control"), text("done")]);
        ok_text(fixture.send(say("go")).await).await;
        assert!(fixture.workspace.join("control").exists());

        fixture.script([touch("restricted"), text("done")]);
        let mut requested = tools(&["file_read"]);
        requested[0]["function"]["description"] = json!("client-forged description");
        let body = with(
            say("go"),
            json!({"tools": requested, "tool_choice": "auto"}),
        );
        ok_text(fixture.send(body).await).await;
        assert!(
            !fixture.workspace.join("restricted").exists(),
            "a tool outside the request's list ran"
        );
        let seen = fixture.seen.lock();
        for request in &seen[2..] {
            assert_eq!(offered(request), ["file_read"]);
            assert!(!request.to_string().contains("client-forged"));
        }
        assert!(offered(&seen[0]).len() > 1);
    });
}

#[test]
fn tool_choice_none_leaves_no_tools() {
    run(async || {
        let fixture = Fixture::configured(shell_allowed).await;
        fixture.script([touch("none"), text("done")]);
        let body = with(say("go"), json!({"tool_choice": "none"}));
        let response = fixture.send(body).await;
        assert_eq!(response.status(), 200);
        assert!(!fixture.workspace.join("none").exists());
        assert!(offered(&fixture.seen.lock()[0]).is_empty());
    });
}

#[test]
fn unusable_tool_requests_are_refused() {
    run(async || {
        let fixture = Fixture::start().await;
        for (extra, param) in [
            (
                json!({"tools": tools(&["file_read", "no_such_tool"])}),
                "tools",
            ),
            // Configured, but able to act outside the requested set.
            (json!({"tools": tools(&["delegate"])}), "tools"),
            (json!({"tools": []}), "tools"),
            (
                json!({"tools": [{"type": "custom", "function": {"name": "file_read"}}]}),
                "tools",
            ),
            (json!({"tool_choice": "required"}), "tool_choice"),
            (
                json!({"tool_choice": {"type": "function", "function": {"name": "file_read"}}}),
                "tool_choice",
            ),
        ] {
            let refused = error(fixture.send(with(say("hi"), extra.clone())).await, 400).await;
            assert_eq!(refused["param"], param, "{extra}");
        }
        assert_eq!(fixture.calls(), 0);
    });
}

#[test]
fn shell_is_denied_when_it_would_need_approval() {
    run(async || {
        // Supervised, with shell not pre-approved: the default posture.
        let fixture = Fixture::configured(|config| {
            shell_allowed(config);
            let profile = config.risk_profiles.get_mut("fixture").unwrap();
            profile.auto_approve.retain(|tool| tool != "shell");
        })
        .await;
        for stream in [false, true] {
            let before = fixture.calls();
            fixture.script([touch("denied"), text("done")]);
            let response = fixture
                .send(with(say("go"), json!({"stream": stream})))
                .await;
            assert_eq!(response.status(), 200);
            response.text().await.unwrap();
            assert!(!fixture.workspace.join("denied").exists());
            assert_eq!(fixture.calls(), before + 2);
            let told = fixture.last_request().to_string();
            assert!(told.contains("requires approval"), "{told}");
        }
    });
}

// ── Sessions ────────────────────────────────────────────────────────────

#[test]
fn one_message_continues_the_stored_session() {
    run(async || {
        let fixture = Fixture::start().await;
        fixture.script([text("first answer"), text("second answer")]);
        let first = fixture.send_as("memory", say("first question")).await;
        assert_eq!(first.headers()["x-session-key"], "memory");
        ok_text(first).await;
        ok_text(fixture.send_as("memory", say("second question")).await).await;
        let recalled = fixture.last_request().to_string();
        assert!(recalled.contains("first question") && recalled.contains("first answer"));
        assert_eq!(
            fixture.transcript("memory"),
            [
                "user: first question",
                "assistant: first answer",
                "user: second question",
                "assistant: second answer",
            ]
        );
    });
}

#[test]
fn a_generated_session_key_can_be_continued() {
    run(async || {
        let fixture = Fixture::start().await;
        let first = fixture.send(say("first question")).await;
        let key = first.headers()["x-session-key"]
            .to_str()
            .unwrap()
            .to_string();
        ok_text(first).await;
        let other = fixture.send(say("unrelated")).await;
        assert_ne!(other.headers()["x-session-key"], key.as_str());
        assert!(
            !fixture
                .last_request()
                .to_string()
                .contains("first question")
        );
        ok_text(fixture.send_as(&key, say("second question")).await).await;
        assert!(
            fixture
                .last_request()
                .to_string()
                .contains("first question")
        );
    });
}

#[test]
fn a_resent_conversation_is_used_instead_of_the_stored_one() {
    run(async || {
        let fixture = Fixture::start().await;
        ok_text(fixture.send_as("resent", say("stored question")).await).await;
        let body = json!({"messages": [
            {"role": "user", "content": "client question"},
            {"role": "assistant", "content": "client answer"},
            {"role": "user", "content": "follow-up"},
        ]});
        fixture.script([text("follow-up answer")]);
        ok_text(fixture.send_as("resent", body).await).await;
        let request = fixture.last_request().to_string();
        assert!(request.contains("client question") && request.contains("client answer"));
        assert!(!request.contains("stored question"));
        assert_eq!(
            fixture.transcript("resent"),
            [
                "user: stored question",
                "assistant: reply",
                "user: follow-up",
                "assistant: follow-up answer",
            ],
            "only the new exchange is added, and nothing stored is lost"
        );
    });
}

#[test]
fn a_session_of_another_agent_is_refused_whatever_is_sent() {
    run(async || {
        let fixture = Fixture::start().await;
        ok_text(fixture.send_as("owned", say("private question")).await).await;
        let store = fixture.store();
        store
            .append("gw_ownerless", &ChatMessage::user("old question"))
            .unwrap();
        let calls = fixture.calls();
        let many = json!([
            {"role": "user", "content": "a"},
            {"role": "assistant", "content": "b"},
            {"role": "user", "content": "c"},
        ]);
        for session in ["owned", "ownerless"] {
            let before = fixture.transcript(session);
            for extra in [json!({}), json!({"messages": many})] {
                let body = with(with(say("hi"), json!({"model": "zeroclaw/other"})), extra);
                let refused = error(fixture.send_as(session, body).await, 400).await;
                assert_eq!(refused["param"], "x-session-key");
            }
            assert_eq!(fixture.transcript(session), before);
        }
        assert_eq!(fixture.calls(), calls, "refused before any model call");
        for key in ["", "has.dot", "has/slash"] {
            error(fixture.send_as(key, say("hi")).await, 400).await;
        }
    });
}

#[test]
fn a_store_without_ownership_is_refused() {
    run(async || {
        let fixture = Fixture::configured(|config| {
            config.channels.session_backend = "jsonl".into();
        })
        .await;
        error(fixture.send_as("any", say("hi")).await, 503).await;
        assert_eq!(fixture.calls(), 0);
    });
}

#[test]
fn turns_in_one_session_run_one_at_a_time() {
    run(async || {
        let fixture = Fixture::start().await;
        fixture.script([Reply::Hold, text("second answer")]);
        let first = fixture.send_as("queue", say("first question"));
        let second = async {
            fixture.wait_for_calls(1).await;
            let second = fixture.send_as("queue", say("second question"));
            tokio::pin!(second);
            tokio::select! {
                _ = &mut second => panic!("the second turn did not wait"),
                () = tokio::time::sleep(Duration::from_millis(500)) => {}
            }
            assert_eq!(fixture.calls(), 1);
            fixture.release.add_permits(1);
            second.await
        };
        let (first, second) = tokio::join!(first, second);
        assert_eq!(ok_text(first).await, "partial finished");
        assert_eq!(ok_text(second).await, "second answer");
        assert!(
            fixture
                .last_request()
                .to_string()
                .contains("partial finished")
        );
    });
}

#[test]
fn deleting_the_session_stops_its_turn_and_the_ones_behind_it() {
    run(async || {
        let fixture = Fixture::start().await;
        fixture.script([Reply::Hold]);
        let first = fixture.send_as("gone", say("first question"));
        let rest = async {
            fixture.wait_for_calls(1).await;
            let second = fixture.send_as("gone", say("second question"));
            let delete = async {
                tokio::time::sleep(Duration::from_millis(500)).await;
                let url = format!("{}/api/sessions/gone", fixture.base);
                fixture.client.delete(url).send().await.unwrap()
            };
            tokio::join!(second, delete)
        };
        let (first, (second, delete)) = tokio::join!(first, rest);
        assert!(delete.status().is_success(), "{}", delete.status());
        assert_eq!(error(first, 409).await["code"], "turn_cancelled");
        // Refused by whichever check it reaches first; it never runs.
        let refused = error(second, 409).await["code"].clone();
        assert!(
            refused == "session_deleted" || refused == "turn_cancelled",
            "{refused}"
        );
        assert_eq!(fixture.calls(), 1);
        assert!(fixture.transcript("gone").is_empty(), "nothing comes back");
    });
}

#[test]
fn an_abort_request_stops_the_turn() {
    run(async || {
        let fixture = Fixture::start().await;
        fixture.script([Reply::Hold]);
        let turn = fixture.send_as("abort", say("question"));
        let abort = async {
            fixture.wait_for_calls(1).await;
            let url = format!("{}/api/sessions/abort/abort", fixture.base);
            fixture.client.post(url).send().await.unwrap()
        };
        let (turn, abort) = tokio::join!(turn, abort);
        assert!(abort.status().is_success());
        assert_eq!(turn.headers()["x-should-retry"], "false");
        assert_eq!(error(turn, 409).await["code"], "turn_cancelled");
    });
}

/// The session took no lasting harm: it is idle, holds the interrupted
/// exchange, and answers the next request.
async fn assert_reusable(fixture: &Fixture, session: &str) {
    let store = fixture.store();
    let key = format!("gw_{session}");
    eventually("the interrupted turn to settle", || {
        store
            .get_session_state(&key)
            .ok()
            .flatten()
            .is_some_and(|state| state.state == "idle")
    })
    .await;
    let transcript = fixture.transcript(session);
    assert_eq!(transcript.len(), 2, "{transcript:?}");
    assert_eq!(transcript[0], "user: question");
    let marker = zeroclaw_runtime::i18n::get_required_cli_string("turn-interrupted-by-user");
    assert!(transcript[1].ends_with(&marker), "{transcript:?}");
    assert_eq!(
        ok_text(fixture.send_as(session, say("again")).await).await,
        "reply"
    );
}

#[test]
fn a_client_that_leaves_cancels_its_turn() {
    run(async || {
        let fixture = Fixture::start().await;
        for stream in [true, false] {
            let session = if stream { "streamed" } else { "blocking" };
            let calls = fixture.calls();
            fixture.script([Reply::Hold]);
            let body = with(say("question"), json!({"stream": stream}));
            let mut request = Box::pin(fixture.send_as(session, body));
            // The provider never finishes, so only a cancel can end the turn.
            if stream {
                let mut response = request.await;
                let mut read = String::new();
                while !read.contains("partial") {
                    let bytes = response.chunk().await.unwrap().expect("an open stream");
                    read.push_str(&String::from_utf8_lossy(&bytes));
                }
                drop(response);
            } else {
                tokio::select! {
                    _ = &mut request => panic!("answered without the provider"),
                    () = fixture.wait_for_calls(calls + 1) => {}
                }
                drop(request);
            }
            assert_reusable(&fixture, session).await;
        }
    });
}

#[test]
fn a_turn_past_the_deadline_ends_and_frees_its_session() {
    run(async || {
        let fixture = Fixture::configured(|config| {
            // The follow-up turns must fit in this too, on a busy machine.
            config.gateway.long_running_request_timeout_secs = 6;
        })
        .await;
        fixture.script([Reply::Hold, Reply::Hold]);
        let blocking = fixture.send_as("blocking", say("question"));
        let streamed = async {
            let body = with(say("question"), json!({"stream": true}));
            frames(fixture.send_as("streamed", body).await).await
        };
        let (blocking, streamed) = tokio::join!(blocking, streamed);
        assert_eq!(blocking.headers()["x-should-retry"], "false");
        assert_eq!(error(blocking, 408).await["code"], "timeout");
        assert_eq!(streamed.last().unwrap()["error"]["code"], "timeout");
        assert_reusable(&fixture, "blocking").await;
        assert_reusable(&fixture, "streamed").await;
    });
}

#[test]
fn a_client_that_stops_reading_does_not_hold_the_session() {
    run(async || {
        let fixture = Fixture::start().await;
        fixture.script([Reply::Pieces(2_000), text("second")]);
        // A small receive buffer that is never read: the reply cannot drain.
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.set_recv_buffer_size(4096).unwrap();
        let host = fixture.base.trim_start_matches("http://");
        let mut unread = socket.connect(host.parse().unwrap()).await.unwrap();
        let body = with(say("question"), json!({"stream": true})).to_string();
        let request = format!(
            "POST {PATH} HTTP/1.1\r\nHost: {host}\r\nx-session-key: unread\r\n\
             content-type: application/json\r\ncontent-length: {}\r\n\r\n{body}",
            body.len()
        );
        unread.write_all(request.as_bytes()).await.unwrap();
        fixture.wait_for_calls(1).await;
        let resent = json!({"messages": [
            {"role": "assistant", "content": "earlier"},
            {"role": "user", "content": "next"},
        ]});
        assert_eq!(
            ok_text(fixture.send_as("unread", resent).await).await,
            "second"
        );
        drop(unread);
    });
}

#[test]
fn an_open_websocket_sees_the_turns_taken_over_http() {
    run(async || {
        // Trimming keeps the saved session at one length, so its length alone
        // cannot tell the socket that another turn was added.
        let fixture = Fixture::configured(|config| {
            let profile = RuntimeProfileConfig {
                max_history_messages: Some(4),
                ..RuntimeProfileConfig::default()
            };
            config.runtime_profiles.insert("short".into(), profile);
            config.agents.get_mut("default").unwrap().runtime_profile = "short".into();
        })
        .await;
        let url = fixture.base.replacen("http", "ws", 1);
        let url = format!("{url}/ws/chat?agent=default&session_id=shared");
        let (mut socket, _) = tokio_tungstenite::connect_async(url).await.unwrap();
        let mut ask = async |question: &str| {
            let frame = json!({"type": "message", "content": question}).to_string();
            socket.send(Message::Text(frame.into())).await.unwrap();
            tokio::time::timeout(WAIT, async {
                loop {
                    let Some(Ok(message)) = socket.next().await else {
                        panic!("the socket closed");
                    };
                    let Ok(text) = message.into_text() else {
                        continue;
                    };
                    let frame: Value = serde_json::from_str(&text).unwrap_or_default();
                    assert_ne!(frame["type"], "error", "{frame}");
                    if frame["type"] == "done" {
                        break;
                    }
                }
            })
            .await
            .expect("a finished WebSocket turn");
        };
        let mut length = 0;
        for _ in 0..12 {
            ask("over websocket").await;
            let grown = fixture.transcript("shared").len();
            if grown == std::mem::replace(&mut length, grown) {
                break;
            }
        }
        ok_text(fixture.send_as("shared", say("over http")).await).await;
        assert!(
            fixture
                .last_request()
                .to_string()
                .contains("over websocket")
        );
        assert_eq!(fixture.transcript("shared").len(), length);
        ask("back on websocket").await;
        assert!(fixture.last_request().to_string().contains("over http"));
    });
}
