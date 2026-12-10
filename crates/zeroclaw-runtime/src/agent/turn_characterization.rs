//! Characterization tests for the convergence of the turn assemblers onto
//! one runtime-owned ingress path.
//!
//! Each test drives several entry points over one config and one workspace
//! and pins what each one does today, divergences included. A pin is not an
//! endorsement: the convergence will flip specific assertions on purpose as the paths
//! converge on one runtime-owned assembler. When a test here fails, a
//! per-path behaviour changed; confirm that was the intent and update the pin
//! in the same change.
//!
//! Entry points, all built from supplied capabilities so no turn can reach a
//! network provider:
//! - A: `loop_::run_with_capabilities` (`run_inner`: CLI, cron, spawned
//!   subagents, SOP headless, heartbeat)
//! - B: `loop_::process_message_with_capabilities` (`process_message_inner`:
//!   JSON `/webhook`, A2A, peer messages, verified channel webhooks)
//! - D: the structured `Agent` (`Agent::from_config_with_capabilities`:
//!   dashboard ws, streaming webhook, zerocode RPC, ACP)

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use parking_lot::Mutex;
use zeroclaw_api::attribution::{Attributable, MemoryKind, ModelProviderKind, ProviderKind, Role};
use zeroclaw_api::ingress::{IngressContext, TurnOrigin};
use zeroclaw_api::model_provider::{ChatRequest, ChatResponse, ModelProvider};
use zeroclaw_api::tool::ToolResult;
use zeroclaw_config::schema::{
    AliasedAgentConfig, Config, ModelProviderConfig, OpenAIModelProviderConfig, RiskProfileConfig,
    RuntimeProfileConfig,
};
use zeroclaw_memory::{Memory, MemoryCategory, MemoryEntry};

use crate::agent::agent::Agent;
use crate::agent::loop_::{
    AgentRunOverrides, process_message_with_capabilities, run_with_capabilities,
};
use crate::composition::test_support::capabilities_with_providers;
use crate::composition::{
    MemoryRequest, MemorySource, ProviderRequest, ProviderSource, RuntimeCapabilities, ToolRequest,
    ToolSource,
};
use crate::tools::Tool;

const AGENT: &str = "char-agent";
const PROBE: &str = "char_probe";
const PROBE_DESCRIPTION: &str = "char probe registry description";
const REPLY: &str = "char reply";
const SUMMARY: &str = "char final summary";
/// Fills an oversized `AGENTS.md`. Counting it in a system prompt measures how
/// much of that one file an entry point injected.
const FILL: char = '\u{29EB}';

// ── Scripted provider ───────────────────────────────────────────────────────

/// How the provider answers each request.
#[derive(Clone, Copy)]
enum Script {
    Reply,
    /// Two identical probe calls in the first response, then a reply.
    DoubleProbe,
    /// A fresh probe call on every request; the max-iteration summary prompt
    /// gets [`SUMMARY`].
    ProbeForever,
    /// A reply after this many seconds.
    Slow(u64),
}

/// Every request the provider received, as (role, content) pairs.
type Sent = Arc<Mutex<Vec<Vec<(String, String)>>>>;

struct ScriptedProvider {
    script: Script,
    sent: Sent,
}

impl Attributable for ScriptedProvider {
    fn role(&self) -> Role {
        Role::Provider(ProviderKind::Model(ModelProviderKind::Custom))
    }
    fn alias(&self) -> &str {
        "char"
    }
}

#[async_trait]
impl ModelProvider for ScriptedProvider {
    async fn chat_with_system(
        &self,
        _system_prompt: Option<&str>,
        _message: &str,
        _model: &str,
        _temperature: Option<f64>,
    ) -> anyhow::Result<String> {
        Ok(REPLY.into())
    }

    async fn chat(
        &self,
        request: ChatRequest<'_>,
        _model: &str,
        _temperature: Option<f64>,
    ) -> anyhow::Result<ChatResponse> {
        let messages: Vec<(String, String)> = request
            .messages
            .iter()
            .map(|message| (message.role.clone(), message.content.clone()))
            .collect();
        let summary_prompt = messages
            .last()
            .is_some_and(|(_, content)| content.contains("Summarize what you accomplished"));
        let index = {
            let mut sent = self.sent.lock();
            sent.push(messages);
            sent.len()
        };
        let probe = |n: usize| {
            format!("<tool_call>{{\"name\":\"{PROBE}\",\"arguments\":{{\"n\":{n}}}}}</tool_call>")
        };
        let text = match self.script {
            Script::DoubleProbe if index == 1 => format!("{}\n{}", probe(1), probe(1)),
            Script::ProbeForever if summary_prompt => SUMMARY.into(),
            Script::ProbeForever => probe(index),
            Script::Slow(secs) => {
                tokio::time::sleep(Duration::from_secs(secs)).await;
                REPLY.into()
            }
            _ => REPLY.into(),
        };
        Ok(ChatResponse {
            text: Some(text),
            tool_calls: Vec::new(),
            usage: None,
            reasoning_content: None,
        })
    }
}

struct Providers {
    script: Script,
    sent: Sent,
}

impl ProviderSource for Providers {
    fn model_provider(
        &self,
        _request: &ProviderRequest<'_>,
    ) -> anyhow::Result<Arc<dyn ModelProvider>> {
        Ok(Arc::new(ScriptedProvider {
            script: self.script,
            sent: Arc::clone(&self.sent),
        }))
    }
}

// ── Supplied tools ──────────────────────────────────────────────────────────

/// Counts its executions. No hand-written description table names it.
struct ProbeTool(Arc<AtomicUsize>);

zeroclaw_api::mock_tool_attribution!(ProbeTool, FileReadTool);

#[async_trait]
impl Tool for ProbeTool {
    fn name(&self) -> &str {
        PROBE
    }
    fn description(&self) -> &str {
        PROBE_DESCRIPTION
    }
    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({"type": "object", "properties": {"n": {"type": "integer"}}})
    }
    async fn execute(&self, _args: serde_json::Value) -> anyhow::Result<ToolResult> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(ToolResult::ok("probe ran"))
    }
}

/// A registered `file_read`, which both hand-written tables in `loop_.rs` name.
struct FileReadTool;

#[async_trait]
impl Tool for FileReadTool {
    fn name(&self) -> &str {
        "file_read"
    }
    fn description(&self) -> &str {
        "char registry file_read description"
    }
    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({"type": "object"})
    }
    async fn execute(&self, _args: serde_json::Value) -> anyhow::Result<ToolResult> {
        Ok(ToolResult::ok(""))
    }
}

struct Tools(Arc<AtomicUsize>);

impl ToolSource for Tools {
    fn tools(&self, _request: &ToolRequest<'_>) -> anyhow::Result<Vec<Box<dyn Tool>>> {
        Ok(vec![
            Box::new(ProbeTool(Arc::clone(&self.0))),
            Box::new(FileReadTool),
        ])
    }
}

// ── Recall-recording memory ─────────────────────────────────────────────────

/// Records the `limit` of every recall and returns nothing.
struct RecallLog(Arc<Mutex<Vec<usize>>>);

impl Attributable for RecallLog {
    fn role(&self) -> Role {
        Role::Memory(MemoryKind::InMemory)
    }
    fn alias(&self) -> &str {
        "char-recall"
    }
}

#[async_trait]
impl Memory for RecallLog {
    fn name(&self) -> &str {
        "char-recall"
    }
    async fn store(
        &self,
        _key: &str,
        _content: &str,
        _category: MemoryCategory,
        _session_id: Option<&str>,
    ) -> anyhow::Result<()> {
        Ok(())
    }
    async fn recall(
        &self,
        _query: &str,
        limit: usize,
        _session_id: Option<&str>,
        _since: Option<&str>,
        _until: Option<&str>,
    ) -> anyhow::Result<Vec<MemoryEntry>> {
        self.0.lock().push(limit);
        Ok(Vec::new())
    }
    async fn get(&self, _key: &str) -> anyhow::Result<Option<MemoryEntry>> {
        Ok(None)
    }
    async fn list(
        &self,
        _category: Option<&MemoryCategory>,
        _session_id: Option<&str>,
    ) -> anyhow::Result<Vec<MemoryEntry>> {
        Ok(Vec::new())
    }
    async fn forget(&self, _key: &str) -> anyhow::Result<bool> {
        Ok(false)
    }
    async fn forget_for_agent(&self, _key: &str, _agent_id: &str) -> anyhow::Result<bool> {
        Ok(false)
    }
    async fn count(&self) -> anyhow::Result<usize> {
        Ok(0)
    }
    async fn health_check(&self) -> bool {
        true
    }
    async fn store_with_agent(
        &self,
        _key: &str,
        _content: &str,
        _category: MemoryCategory,
        _session_id: Option<&str>,
        _namespace: Option<&str>,
        _importance: Option<f64>,
        _agent_id: Option<&str>,
    ) -> anyhow::Result<()> {
        Ok(())
    }
    async fn recall_for_agents(
        &self,
        _allowed_agent_ids: &[&str],
        _query: &str,
        limit: usize,
        _session_id: Option<&str>,
        _since: Option<&str>,
        _until: Option<&str>,
    ) -> anyhow::Result<Vec<MemoryEntry>> {
        self.0.lock().push(limit);
        Ok(Vec::new())
    }
}

struct RecallSource(Arc<Mutex<Vec<usize>>>);

#[async_trait]
impl MemorySource for RecallSource {
    async fn memory(&self, _request: &MemoryRequest<'_>) -> anyhow::Result<Arc<dyn Memory>> {
        Ok(Arc::new(RecallLog(Arc::clone(&self.0))))
    }
}

// ── Harness ─────────────────────────────────────────────────────────────────

/// One config, workspace and set of recording sources shared by every entry
/// point a test drives.
struct Harness {
    _root: tempfile::TempDir,
    config: Config,
    script: Script,
    sent: Sent,
    recalls: Arc<Mutex<Vec<usize>>>,
    probe_calls: Arc<AtomicUsize>,
}

impl Harness {
    fn new(script: Script, profile: RuntimeProfileConfig) -> Self {
        let root = tempfile::TempDir::new().expect("temp root");
        let mut config = Config {
            data_dir: root.path().join("data"),
            config_path: root.path().join("config.toml"),
            ..Default::default()
        };
        config.memory.backend = "none".into();
        config.memory.auto_save = false;
        config.plugins.enabled = false;
        config.plugins.auto_discover = false;
        config.risk_profiles.insert(
            "char".into(),
            RiskProfileConfig {
                auto_approve: vec![PROBE.into()],
                ..Default::default()
            },
        );
        config.runtime_profiles.insert("char".into(), profile);
        config.providers.models.openai.insert(
            "char".into(),
            OpenAIModelProviderConfig {
                base: ModelProviderConfig {
                    model: Some("char-model".into()),
                    // Unroutable: only the supplied provider can answer.
                    uri: Some("http://127.0.0.1:9".into()),
                    api_key: Some("char-key".into()),
                    ..Default::default()
                },
            },
        );
        config.agents.insert(
            AGENT.into(),
            AliasedAgentConfig {
                model_provider: "openai.char".into(),
                risk_profile: "char".into(),
                runtime_profile: "char".into(),
                ..Default::default()
            },
        );
        std::fs::create_dir_all(config.agent_workspace_dir(AGENT)).expect("agent workspace");
        Self {
            _root: root,
            config,
            script,
            sent: Arc::default(),
            recalls: Arc::default(),
            probe_calls: Arc::default(),
        }
    }

    fn workspace(&self) -> PathBuf {
        self.config.agent_workspace_dir(AGENT)
    }

    fn capabilities(&self) -> RuntimeCapabilities {
        RuntimeCapabilities {
            memory: Arc::new(RecallSource(Arc::clone(&self.recalls))),
            tools: Arc::new(Tools(Arc::clone(&self.probe_calls))),
            ..capabilities_with_providers(Arc::new(Providers {
                script: self.script,
                sent: Arc::clone(&self.sent),
            }))
        }
    }

    /// A: a one-shot `run_inner` turn, as the CLI calls it.
    async fn run(&self, message: &str) -> anyhow::Result<String> {
        Box::pin(run_with_capabilities(
            self.config.clone(),
            self.capabilities(),
            None,
            AGENT,
            Some(message.into()),
            None,
            None,
            None,
            Vec::new(),
            false,
            None,
            None,
            TurnOrigin::Interactive,
            AgentRunOverrides::default(),
        ))
        .await
    }

    /// B: a `process_message_inner` turn, as the JSON webhook calls it.
    async fn process_message(
        &self,
        message: &str,
        session: Option<&str>,
    ) -> anyhow::Result<String> {
        Box::pin(process_message_with_capabilities(
            Arc::new(self.config.clone()),
            self.capabilities(),
            None,
            AGENT,
            message,
            session,
            TurnOrigin::Interactive,
            None,
        ))
        .await
    }

    /// D: the structured `Agent`.
    async fn agent(&self) -> Agent {
        Agent::from_config_with_capabilities(&self.config, AGENT, &self.capabilities(), None)
            .await
            .expect("the structured agent builds")
    }

    /// D's streamed turn, reduced to its reply.
    async fn agent_streamed(&self, message: &str) -> anyhow::Result<String> {
        let (events, _drain) = tokio::sync::mpsc::channel(256);
        let mut agent = self.agent().await;
        let (reply, _) = agent.turn_streamed(message, events, None).await?;
        Ok(reply)
    }

    /// The system prompt of each request received so far, in order.
    fn system_prompts(&self) -> Vec<String> {
        self.sent
            .lock()
            .iter()
            .map(|messages| {
                messages
                    .iter()
                    .filter(|(role, _)| role == "system")
                    .map(|(_, content)| content.as_str())
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .collect()
    }

    fn take_recalls(&self) -> Vec<usize> {
        std::mem::take(&mut *self.recalls.lock())
    }
}

/// The description a system prompt's tool list gives `tool`, if it lists it.
fn listed_description(prompt: &str, tool: &str) -> Option<String> {
    let prefix = format!("- **{tool}**: ");
    prompt
        .lines()
        .find_map(|line| line.strip_prefix(prefix.as_str()))
        .map(str::to_string)
}

// ── Characterization ────────────────────────────────────────────────────────

/// Pins current behaviour; the turn-path convergence will change this deliberately.
///
/// Per-file workspace cap: A and B cap each injected file at
/// `COMPACT_BOOTSTRAP_MAX_CHARS` (6,000) while the runtime profile's
/// `compact_context` is on (its default) and at `BOOTSTRAP_MAX_CHARS`
/// (20,000) when it is off. D always caps at `personality::MAX_FILE_CHARS`
/// (20,000) and never reads `compact_context`.
#[tokio::test]
async fn characterize_workspace_file_cap_per_entry_point() {
    let mut injected = Vec::new();
    for compact in [true, false] {
        let h = Harness::new(
            Script::Reply,
            RuntimeProfileConfig {
                compact_context: Some(compact),
                ..Default::default()
            },
        );
        std::fs::write(
            h.workspace().join("AGENTS.md"),
            FILL.to_string().repeat(25_000),
        )
        .expect("write AGENTS.md");

        h.run("hello").await.expect("A turn");
        h.process_message("hello", None).await.expect("B turn");
        h.agent().await.turn("hello").await.expect("D turn");

        let per_entry: Vec<usize> = h
            .system_prompts()
            .iter()
            .map(|prompt| prompt.chars().filter(|c| *c == FILL).count())
            .collect();
        injected.push((compact, per_entry));
    }

    assert_eq!(
        injected,
        [
            (true, vec![6_000, 6_000, 20_000]),
            (false, vec![20_000, 20_000, 20_000]),
        ],
        "AGENTS.md characters injected by A, B, D, per compact_context setting"
    );
}

/// Converged: A, B and D all recall the runtime profile's
/// `memory_recall_limit` through `Config::effective_memory_recall_limit`:
/// the built-in default (5) when unset and the configured value when set.
/// `0` (no profile limit) requests the injector's candidate ceiling,
/// `rerank::MAX_CANDIDATE_POOL`, never an unbounded limit.
#[tokio::test]
async fn characterize_memory_recall_limit_per_entry_point() {
    const CEILING: usize = zeroclaw_memory::rerank::MAX_CANDIDATE_POOL;
    let mut requested = Vec::new();
    for setting in [None, Some(9), Some(0)] {
        let h = Harness::new(
            Script::Reply,
            RuntimeProfileConfig {
                memory_recall_limit: setting,
                ..Default::default()
            },
        );

        h.run("hello").await.expect("A turn");
        let a = h.take_recalls();
        h.process_message("hello", None).await.expect("B turn");
        let b = h.take_recalls();
        h.agent().await.turn("hello").await.expect("D turn");
        let d = h.take_recalls();
        requested.push((setting, [a, b, d]));
    }

    assert_eq!(
        requested,
        [
            (None, [vec![5], vec![5], vec![5]]),
            (Some(9), [vec![9], vec![9], vec![9]]),
            (Some(0), [vec![CEILING], vec![CEILING], vec![CEILING]]),
        ],
        "recall limits requested by A, B, D per memory_recall_limit setting"
    );
}

/// Pins current behaviour; the turn-path convergence will change this deliberately.
///
/// Session history: B builds every turn from `[system, user]`, even when the
/// caller passes the same session id twice. D carries the prior exchange into
/// its next turn.
#[tokio::test]
async fn characterize_session_history_per_entry_point() {
    let h = Harness::new(Script::Reply, RuntimeProfileConfig::default());

    for message in ["first char turn", "second char turn"] {
        h.process_message(message, Some("char-session"))
            .await
            .expect("B turn");
    }
    let mut agent = h.agent().await;
    for message in ["first char turn", "second char turn"] {
        agent.turn(message).await.expect("D turn");
    }

    let sent = h.sent.lock();
    assert_eq!(sent.len(), 4, "one request per turn");
    let second_turn = |index: usize| {
        let messages: &Vec<(String, String)> = &sent[index];
        (
            messages
                .iter()
                .map(|(role, _)| role.as_str())
                .collect::<Vec<_>>(),
            messages
                .iter()
                .any(|(_, content)| content.contains("first char turn")),
        )
    };
    assert_eq!(
        [second_turn(1), second_turn(3)],
        [
            (vec!["system", "user"], false),
            (vec!["system", "user", "assistant", "user"], true),
        ],
        "second-turn request roles and whether it carries the first turn (B, D)"
    );
}

/// Pins current behaviour; the turn-path convergence will change this deliberately.
///
/// Tool-description source: A and B list tools from two different
/// hand-written tables in `loop_.rs` and leave out registered tools those
/// tables do not name. D lists every registered tool with its registry
/// description.
#[tokio::test]
async fn characterize_tool_description_source_per_entry_point() {
    // The tool list carries descriptions only outside compact context.
    let h = Harness::new(
        Script::Reply,
        RuntimeProfileConfig {
            compact_context: Some(false),
            ..Default::default()
        },
    );

    h.run("hello").await.expect("A turn");
    h.process_message("hello", None).await.expect("B turn");
    h.agent().await.turn("hello").await.expect("D turn");

    let prompts = h.system_prompts();
    let [a, b, d] = prompts.as_slice() else {
        panic!(
            "expected one request per entry point, got {}",
            prompts.len()
        );
    };
    assert_eq!(
        [
            listed_description(a, "file_read"),
            listed_description(b, "file_read"),
            listed_description(a, PROBE),
            listed_description(b, PROBE),
            listed_description(d, PROBE),
        ],
        [
            Some(
                "Read file contents. Use when: inspecting project files, configs, logs. \
                 Don't use when: a targeted search is enough."
                    .to_string()
            ),
            Some("Read file contents.".to_string()),
            None,
            None,
            Some(PROBE_DESCRIPTION.to_string()),
        ],
        "listed descriptions: A file_read, B file_read, A probe, B probe, D probe"
    );
}

/// Pins current behaviour; the turn-path convergence will change this deliberately.
///
/// Iteration cap: A, B and D's streamed turn ask the model for a tools-free
/// summary when the cap is reached (`MaxIterationBehavior::GracefulSummary`);
/// D's non-streamed `Agent::turn` fails instead (`ErrorAtCap`).
#[tokio::test]
async fn characterize_max_iteration_behaviour_per_entry_point() {
    let h = Harness::new(
        Script::ProbeForever,
        RuntimeProfileConfig {
            max_tool_iterations: 2,
            ..Default::default()
        },
    );
    let outcome = |result: anyhow::Result<String>| match result {
        Ok(reply) if reply.contains(SUMMARY) => "summary".to_string(),
        Err(error) if format!("{error:#}").contains("maximum tool iterations") => {
            "cap error".to_string()
        }
        other => format!("{other:?}"),
    };

    let outcomes = [
        outcome(h.run("loop").await),
        outcome(h.process_message("loop", None).await),
        outcome(h.agent().await.turn("loop").await),
        outcome(h.agent_streamed("loop").await),
    ];

    assert_eq!(
        outcomes,
        ["summary", "summary", "cap error", "summary"],
        "outcome at the iteration cap: A, B, D turn, D streamed"
    );
}

/// Pins current behaviour; the turn-path convergence will change this deliberately.
///
/// Duplicate tool calls: when one model response repeats an identical call,
/// A and B run it once (`LoopKnobs::dedup_enabled`); both D turns run it
/// twice. Dedup is scoped to one response, so no path skips a call repeated
/// in a later iteration.
#[tokio::test]
async fn characterize_duplicate_tool_call_handling_per_entry_point() {
    let mut executions = Vec::new();
    for entry in ["A", "B", "D turn", "D streamed"] {
        let h = Harness::new(Script::DoubleProbe, RuntimeProfileConfig::default());
        let reply = match entry {
            "A" => h.run("probe twice").await,
            "B" => h.process_message("probe twice", None).await,
            "D turn" => h.agent().await.turn("probe twice").await,
            _ => h.agent_streamed("probe twice").await,
        };
        reply.unwrap_or_else(|error| panic!("{entry} turn failed: {error:#}"));
        executions.push(h.probe_calls.load(Ordering::SeqCst));
    }

    assert_eq!(
        executions,
        [1, 1, 2, 2],
        "probe executions for one response carrying the same call twice: A, B, D turn, D streamed"
    );
}

/// Pins current behaviour; the turn-path convergence will change this deliberately.
///
/// Pacing source: A applies `config.pacing` (here a 1 s `step_timeout_secs`);
/// B runs on `PacingConfig::default()` and waits out the slow model.
#[tokio::test]
async fn characterize_pacing_source_per_entry_point() {
    let mut h = Harness::new(Script::Slow(3), RuntimeProfileConfig::default());
    h.config.pacing.step_timeout_secs = Some(1);
    let outcome = |result: anyhow::Result<String>| match result {
        Ok(reply) if reply.contains(REPLY) => "reply".to_string(),
        Err(error) if format!("{error:#}").contains("step_timeout_secs") => {
            "step timeout".to_string()
        }
        other => format!("{other:?}"),
    };

    let outcomes = [
        outcome(h.run("slow").await),
        outcome(h.process_message("slow", None).await),
    ];

    assert_eq!(
        outcomes,
        ["step timeout", "reply"],
        "outcome under a 1 s configured step timeout: A, B"
    );
}

/// Pins current behaviour; the turn-path convergence will change this deliberately.
///
/// Turn origin seen at the loop's ingress boundary: A and B forward the origin
/// their caller passes, with no internal principal; D's non-streamed turn
/// stamps `IngressContext::agent_direct()` whatever surface drove it (its
/// streamed turn is pinned in `agent.rs`); a spawned subagent child is a
/// `SubTurn`. The cron stamp is pinned in `cron::scheduler`.
#[tokio::test]
async fn characterize_turn_origin_per_entry_point() {
    use crate::security::ingress::with_test_policy_probe;

    let h = Harness::new(Script::Reply, RuntimeProfileConfig::default());
    let seen = Arc::new(Mutex::new(Vec::new()));

    with_test_policy_probe(Arc::clone(&seen), None, h.run("hello"))
        .await
        .expect("A turn");
    with_test_policy_probe(Arc::clone(&seen), None, h.process_message("hello", None))
        .await
        .expect("B turn");
    let mut agent = h.agent().await;
    with_test_policy_probe(Arc::clone(&seen), None, agent.turn("hello"))
        .await
        .expect("D turn");
    let security = Arc::new(
        crate::security::SecurityPolicy::for_agent(&h.config, AGENT).expect("agent policy"),
    );
    let spawn = crate::tools::spawn_subagent::SpawnSubagentTool::new(
        Arc::new(h.config.clone()),
        AGENT,
        security,
    )
    .with_capabilities(h.capabilities(), None);
    let spawned = with_test_policy_probe(
        Arc::clone(&seen),
        None,
        spawn.execute(serde_json::json!({"prompt": "hello"})),
    )
    .await
    .expect("spawn returns a result");
    assert!(spawned.success, "spawned child failed: {:?}", spawned.error);

    let origins: Vec<Option<IngressContext>> = seen
        .lock()
        .iter()
        .map(|observation| observation.ingress.clone())
        .collect();
    assert_eq!(
        origins,
        [
            Some(IngressContext::from_origin(TurnOrigin::Interactive)),
            Some(IngressContext::from_origin(TurnOrigin::Interactive)),
            Some(IngressContext::agent_direct()),
            Some(IngressContext::sub_turn()),
        ],
        "ingress seen by the loop: A, B, D turn, spawned child"
    );
}
