//! A provider profile that is deleted or renamed while a session is open.
//!
//! Each case runs the real `zeroclaw` binary with `[proxy]` pointed at one
//! recording server. Every model request then arrives there with the address it
//! was meant for and the key it carries, whichever provider it was built for,
//! and none leaves the machine. The agent runs on `lmstudio.main`; `vllm.work`
//! is the second profile, and the one that goes away.

use std::process::{Output, Stdio};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::process::{Child, Command};
use wiremock::{Mock, MockServer, Request, ResponseTemplate, matchers::method};
use zeroclaw_runtime::rpc::dispatch::RPC_PROTOCOL_VERSION;

const STUCK: Duration = Duration::from_secs(60);
/// Where each family goes when its profile sets no `uri`.
const LMSTUDIO_DEFAULT: &str = "localhost:1234";
const VLLM_DEFAULT: &str = "localhost:8000";

/// One model request: the address it was meant for, its key and its model.
type Seen = (String, String, String);

fn seen(address: &str, key: &str, model: &str) -> Seen {
    (address.to_string(), key.to_string(), model.to_string())
}

/// The scripted model. "switch to X" gets a `model_switch` call for profile X;
/// anything else, a tool result included, gets a short answer.
fn answer(request: &Request) -> ResponseTemplate {
    let body: Value = serde_json::from_slice(&request.body).expect("provider request JSON");
    let last = body["messages"].as_array().and_then(|all| all.last());
    let target = last
        .filter(|message| message["role"] == "user")
        .and_then(|message| message["content"].as_str())
        .and_then(|text| text.split_once("switch to "))
        .and_then(|(_, target)| target.split_whitespace().next());
    let (content, finish) = match target {
        Some(target) => {
            let arguments =
                json!({"action": "set", "model_provider": target, "model": "chosen-model"});
            let call = json!({"index": 0, "id": "call-1", "type": "function",
                "function": {"name": "model_switch", "arguments": arguments.to_string()}});
            (json!({"tool_calls": [call]}), "tool_calls")
        }
        None => (json!({"content": "Done."}), "stop"),
    };
    let mut choice = json!({"index": 0, "finish_reason": finish});
    if body["stream"] != true {
        choice["message"] = content;
        return ResponseTemplate::new(200).set_body_json(json!({"choices": [choice]}));
    }
    choice["delta"] = content;
    let chunk = json!({"choices": [choice]});
    ResponseTemplate::new(200)
        .insert_header("content-type", "text/event-stream")
        .set_body_string(format!("data: {chunk}\n\ndata: [DONE]\n\n"))
}

struct Fixture {
    dir: tempfile::TempDir,
    proxy: MockServer,
}

impl Fixture {
    /// `agent_uri` is the `uri` line of the agent's own profile, or nothing.
    async fn new(agent_uri: &str) -> Self {
        let proxy = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(answer)
            .mount(&proxy)
            .await;
        // A short root keeps the daemon's socket path inside the 104 bytes
        // macOS allows, whatever `TMPDIR` is.
        let dir = tempfile::Builder::new()
            .prefix("zc")
            .tempdir_in("/tmp")
            .unwrap();
        let config = format!(
            r#"schema_version = {version}
locale = "en"

[proxy]
enabled = true
http_proxy = "{proxy}"

[reliability]
provider_retries = 0

[risk_profiles.default]
level = "full"
allowed_tools = ["model_switch"]
auto_approve = ["model_switch"]

[agents.research]
model_provider = "lmstudio.main"
risk_profile = "default"

[providers.models.lmstudio.main]
{agent_uri}
api_key = "agent-key"
model = "main-model"
native_tools = true

[providers.models.vllm.work]
uri = "http://work.test/v1"
api_key = "work-key"
model = "work-model"
native_tools = true
"#,
            version = zeroclaw_config::migration::CURRENT_SCHEMA_VERSION,
            proxy = proxy.uri(),
        );
        std::fs::write(dir.path().join("config.toml"), config).unwrap();
        Self { dir, proxy }
    }

    /// The real binary on this config, blind to the invoking shell's settings.
    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_zeroclaw"));
        for (key, _) in std::env::vars_os() {
            if key.to_string_lossy().starts_with("ZEROCLAW_") {
                command.env_remove(key);
            }
        }
        command
            .arg("--config-dir")
            .arg(self.dir.path())
            .env("HOME", self.dir.path())
            .stdin(Stdio::null())
            .kill_on_drop(true);
        command
    }

    async fn cli(&self, model_provider: &str) -> Output {
        let mut command = self.command();
        command.args(["agent", "--agent", "research", "--message", "hello"]);
        command.args(["--model-provider", model_provider]);
        command.args(["--model", "chosen-model"]);
        tokio::time::timeout(STUCK, command.output())
            .await
            .expect("the CLI finishes")
            .unwrap()
    }

    /// Every model request so far, in order.
    async fn seen(&self) -> Vec<Seen> {
        let requests = self.proxy.received_requests().await.unwrap();
        let model_requests = requests.iter().filter(|request| request.method == "POST");
        model_requests
            .map(|request| {
                let body: Value = serde_json::from_slice(&request.body).unwrap();
                let host = request.url.host_str().unwrap_or_default();
                let port = request.url.port().map(|port| format!(":{port}"));
                let key = request.headers.get("authorization");
                seen(
                    &format!("{host}{}", port.unwrap_or_default()),
                    key.map_or("", |key| key.to_str().unwrap()),
                    body["model"].as_str().unwrap_or_default(),
                )
            })
            .collect()
    }

    /// What the last tool call told the model.
    async fn tool_result(&self) -> String {
        let requests = self.proxy.received_requests().await.unwrap();
        let bodies = requests
            .iter()
            .filter_map(|request| serde_json::from_slice::<Value>(&request.body).ok());
        bodies
            .filter_map(|body| {
                let last = body["messages"].as_array()?.last()?.clone();
                (last["role"] == "tool").then(|| last["content"].to_string())
            })
            .next_back()
            .expect("a tool result reached the model")
    }
}

/// `zeroclaw daemon` on a fixture, and one connection to its local socket.
struct Daemon {
    _child: Child,
    reader: BufReader<tokio::net::unix::OwnedReadHalf>,
    writer: tokio::net::unix::OwnedWriteHalf,
    next_id: u64,
}

impl Daemon {
    async fn start(fixture: &Fixture) -> Self {
        let log = std::fs::File::create(fixture.dir.path().join("daemon.log")).unwrap();
        let mut child = fixture
            .command()
            .args(["daemon", "--host", "127.0.0.1", "--port", "0"])
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .spawn()
            .unwrap();
        let socket = fixture.dir.path().join("data").join("daemon.sock");
        let stream = tokio::time::timeout(STUCK, async {
            loop {
                if let Ok(stream) = UnixStream::connect(&socket).await {
                    return stream;
                }
                let exited = child.try_wait().unwrap();
                assert!(
                    exited.is_none(),
                    "the daemon exited at startup: {exited:?}\n{}",
                    std::fs::read_to_string(fixture.dir.path().join("daemon.log")).unwrap()
                );
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("the daemon serves its socket");
        let (reader, writer) = stream.into_split();
        let mut daemon = Self {
            _child: child,
            reader: BufReader::new(reader),
            writer,
            next_id: 0,
        };
        daemon
            .ok(
                "initialize",
                json!({"protocol_version": RPC_PROTOCOL_VERSION}),
            )
            .await;
        daemon
    }

    /// The `result` of one request, or its `error`. Notifications are skipped.
    async fn call(&mut self, method: &str, params: Value) -> Result<Value, Value> {
        self.next_id += 1;
        let request =
            json!({"jsonrpc": "2.0", "id": self.next_id, "method": method, "params": params});
        self.writer
            .write_all(format!("{request}\n").as_bytes())
            .await
            .unwrap();
        tokio::time::timeout(STUCK, async {
            loop {
                let mut line = String::new();
                let read = self.reader.read_line(&mut line).await.unwrap();
                assert!(read > 0, "the daemon hung up instead of answering {method}");
                let mut reply: Value = serde_json::from_str(&line).unwrap();
                if reply["id"] == self.next_id && reply.get("method").is_none() {
                    return match reply["error"].take() {
                        Value::Null => Ok(reply["result"].take()),
                        error => Err(error),
                    };
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("the daemon answers {method}"))
    }

    async fn ok(&mut self, method: &str, params: Value) -> Value {
        self.call(method, params)
            .await
            .unwrap_or_else(|error| panic!("{method} failed: {error}"))
    }

    async fn open_session(&mut self) -> Value {
        self.ok("session/new", json!({"agent_alias": "research"}))
            .await["session_id"]
            .take()
    }

    async fn prompt(&mut self, session: &Value, prompt: &str) {
        let params = json!({"session_id": session, "prompt": prompt});
        self.ok("session/prompt", params).await;
    }

    async fn choose(&mut self, session: &Value, model_provider: &str) -> Result<Value, Value> {
        let overrides = json!({"model_provider": model_provider, "model": "chosen-model"});
        let params = json!({"session_id": session, "overrides": overrides});
        self.call("session/configure", params).await
    }

    async fn delete_work(&mut self) -> Result<Value, Value> {
        let params = json!({"path": "providers.models.vllm", "key": "work"});
        self.call("config/map-key-delete", params).await
    }

    async fn rename_work(&mut self) {
        let params = json!({"path": "providers.models.vllm", "from": "work", "to": "renamed"});
        self.ok("config/map-key-rename", params).await;
    }
}

/// The agent's own profile with and without a `uri`, and the address it uses.
const AGENT_PROFILES: [(&str, &str); 2] = [
    ("", LMSTUDIO_DEFAULT),
    (r#"uri = "http://agent.test/v1""#, "agent.test"),
];

#[tokio::test]
async fn open_session_keeps_its_key_when_the_requested_profile_was_deleted() {
    for (agent_uri, address) in AGENT_PROFILES {
        let fixture = Fixture::new(agent_uri).await;
        let mut daemon = Daemon::start(&fixture).await;
        let session = daemon.open_session().await;
        daemon.prompt(&session, "hello").await;
        daemon.delete_work().await.unwrap();
        daemon.prompt(&session, "switch to vllm.work").await;
        daemon.prompt(&session, "hello again").await;

        // The greeting, the switch, its refusal and the later turn.
        let own = seen(address, "Bearer agent-key", "main-model");
        assert_eq!(fixture.seen().await, vec![own; 4]);
        let told = fixture.tool_result().await;
        assert!(told.contains("not a configured provider profile"), "{told}");
    }
}

#[tokio::test]
async fn open_session_follows_a_renamed_profile_only_under_its_new_name() {
    for (agent_uri, address) in AGENT_PROFILES {
        let fixture = Fixture::new(agent_uri).await;
        let mut daemon = Daemon::start(&fixture).await;
        let session = daemon.open_session().await;
        daemon.prompt(&session, "hello").await;
        daemon.rename_work().await;
        daemon.prompt(&session, "switch to vllm.work").await;
        let own = seen(address, "Bearer agent-key", "main-model");
        assert_eq!(fixture.seen().await, vec![own.clone(); 3]);
        let told = fixture.tool_result().await;
        assert!(told.contains("vllm.renamed"), "{told}");

        daemon.prompt(&session, "switch to vllm.renamed").await;
        let renamed = seen("work.test", "Bearer work-key", "chosen-model");
        assert_eq!(fixture.seen().await[3..], [own, renamed]);
    }
}

#[tokio::test]
async fn session_choice_needs_a_profile_that_exists() {
    let fixture = Fixture::new("").await;
    let mut daemon = Daemon::start(&fixture).await;
    let session = daemon.open_session().await;
    let refused = daemon.choose(&session, "vllm.gone").await.unwrap_err();
    assert!(refused.to_string().contains("vllm.gone"), "{refused}");

    // Its profile cannot be deleted from under a session that chose it.
    daemon.choose(&session, "vllm.work").await.unwrap();
    let refused = daemon.delete_work().await.unwrap_err();
    assert!(refused.to_string().contains("vllm.work"), "{refused}");
    daemon.prompt(&session, "hello").await;
    let chosen = seen("work.test", "Bearer work-key", "chosen-model");
    assert_eq!(fixture.seen().await, [chosen]);
}

#[tokio::test]
async fn cli_override_needs_a_profile_that_exists() {
    for (agent_uri, _) in AGENT_PROFILES {
        let fixture = Fixture::new(agent_uri).await;
        let output = fixture.cli("vllm.gone").await;
        assert_eq!(fixture.seen().await, []);
        assert!(!output.status.success());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("`vllm.gone` does not exist"), "{stderr}");
    }
}

#[tokio::test]
async fn control_existing_profile_is_reached_with_its_own_key() {
    let fixture = Fixture::new("").await;
    let mut daemon = Daemon::start(&fixture).await;
    let session = daemon.open_session().await;
    daemon.prompt(&session, "switch to vllm.work").await;
    daemon.prompt(&session, "hello").await;
    let own = seen(LMSTUDIO_DEFAULT, "Bearer agent-key", "main-model");
    let work = seen("work.test", "Bearer work-key", "chosen-model");
    assert_eq!(fixture.seen().await, [own, work.clone(), work]);
}

#[tokio::test]
async fn control_new_session_after_the_deletion_stays_on_its_own_profile() {
    let fixture = Fixture::new("").await;
    let mut daemon = Daemon::start(&fixture).await;
    daemon.delete_work().await.unwrap();
    let session = daemon.open_session().await;
    daemon.prompt(&session, "switch to vllm.work").await;
    let own = seen(LMSTUDIO_DEFAULT, "Bearer agent-key", "main-model");
    assert_eq!(fixture.seen().await, vec![own; 2]);
}

/// A bare family name has no profile to look up: it still reaches the family's
/// default address.
#[tokio::test]
async fn control_cli_override_takes_an_existing_profile_or_a_bare_family() {
    let fixture = Fixture::new("").await;
    for name in ["vllm.work", "vllm"] {
        let output = fixture.cli(name).await;
        assert!(output.status.success(), "{output:?}");
    }
    let requests = fixture.seen().await;
    let work = seen("work.test", "Bearer work-key", "chosen-model");
    assert_eq!(requests[..1], [work]);
    let (address, _, model) = &requests[1];
    assert_eq!(
        (address.as_str(), model.as_str()),
        (VLLM_DEFAULT, "chosen-model")
    );
}
