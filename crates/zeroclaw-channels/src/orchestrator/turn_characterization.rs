//! Characterization tests for the channel orchestrator's turn path, ahead of
//! the convergence of the turn assemblers onto one runtime-owned ingress path.
//!
//! Each test drives `process_channel_message` (path C: every turn a channel
//! peer starts) over one config and pins what the channel turn does today,
//! divergences included. A pin is not an endorsement: the convergence will
//! flip specific assertions on purpose as this path moves onto the
//! runtime-owned assembler. When a test here fails, the channel turn's
//! behaviour changed; confirm that was the intent and update the pin in the
//! same change.
//!
//! The runtime crate's `agent::turn_characterization` tests pin the other
//! entry points over the same kind of config: A (`loop_::run_inner`), B
//! (`loop_::process_message_inner`) and D (the structured `Agent`). Each doc
//! comment below names how C compares with them.
//!
//! The channel context comes from the orchestrator's own test builder. The
//! fields `start_channels` derives from config (agent config, memory,
//! iteration cap, pacing) are set from the harness config the way
//! `start_channels` sets them, and every turn reaches only the scripted
//! provider supplied here. The system prompt `start_channels` renders once at
//! startup (workspace file cap, tool descriptions) is not reachable without
//! starting channels, so it is not pinned here.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use parking_lot::Mutex;
use tokio_util::sync::CancellationToken;
use zeroclaw_api::attribution::{
    Attributable, ChannelKind, MemoryKind, ModelProviderKind, ProviderKind, Role,
};
use zeroclaw_api::channel::{Channel, ChannelMessage, SendMessage};
use zeroclaw_api::ingress::{IngressContext, SourceClass, Transport, TrustClass, TurnOrigin};
use zeroclaw_api::tool::{Tool, ToolResult};
use zeroclaw_config::schema::{
    AliasedAgentConfig, Config, ModelProviderConfig, OpenAIModelProviderConfig, RiskProfileConfig,
    RuntimeProfileConfig,
};
use zeroclaw_memory::{Memory, MemoryCategory, MemoryEntry};
use zeroclaw_providers::{ChatRequest, ChatResponse, ModelProvider};
use zeroclaw_runtime::observability::NoopObserver;

use super::{ChannelRuntimeContext, channel_ingress_context, process_channel_message};

/// The agent alias the orchestrator's shared test context builder stamps.
const AGENT: &str = "test-agent";
const CHANNEL: &str = "char-channel";
const PROVIDER_REF: &str = "openai.char";
const PROBE: &str = "char_probe";
const REPLY: &str = "char reply";
const SUMMARY: &str = "char final summary";

// ── Scripted provider ───────────────────────────────────────────────────────

/// How the provider answers each tool-loop request.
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

/// Every tool-loop request the provider received, as (role, content) pairs.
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
    /// Only the channel's reply-intent precheck calls this; it always votes to
    /// reply, so every turn reaches the tool loop.
    async fn chat_with_system(
        &self,
        _system_prompt: Option<&str>,
        _message: &str,
        _model: &str,
        _temperature: Option<f64>,
    ) -> anyhow::Result<String> {
        Ok("REPLY".into())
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
            output_blocks: Vec::new(),
        })
    }
}

// ── Supplied tool ───────────────────────────────────────────────────────────

/// Counts its executions.
struct ProbeTool(Arc<AtomicUsize>);

zeroclaw_api::mock_tool_attribution!(ProbeTool);

#[async_trait]
impl Tool for ProbeTool {
    fn name(&self) -> &str {
        PROBE
    }
    fn description(&self) -> &str {
        "char probe registry description"
    }
    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({"type": "object", "properties": {"n": {"type": "integer"}}})
    }
    async fn execute(&self, _args: serde_json::Value) -> anyhow::Result<ToolResult> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(ToolResult::ok("probe ran"))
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

// ── Recording channel ───────────────────────────────────────────────────────

/// What the channel turn delivered, in order.
#[derive(Debug, Clone, PartialEq)]
enum Delivered {
    /// A final reply (`send_final`).
    Final(String),
    /// Anything else: tool notices and error notices (`send`).
    Notice(String),
}

#[derive(Default)]
struct CharChannel {
    delivered: Mutex<Vec<Delivered>>,
}

impl Attributable for CharChannel {
    fn role(&self) -> Role {
        Role::Channel(ChannelKind::Webhook)
    }
    fn alias(&self) -> &str {
        "char"
    }
}

#[async_trait]
impl Channel for CharChannel {
    fn name(&self) -> &str {
        CHANNEL
    }
    async fn send(&self, message: &SendMessage) -> anyhow::Result<()> {
        self.delivered
            .lock()
            .push(Delivered::Notice(message.content.clone()));
        Ok(())
    }
    async fn send_final(&self, message: &SendMessage) -> anyhow::Result<()> {
        self.delivered
            .lock()
            .push(Delivered::Final(message.content.clone()));
        Ok(())
    }
    async fn listen(&self, _tx: tokio::sync::mpsc::Sender<ChannelMessage>) -> anyhow::Result<()> {
        Ok(())
    }
}

// ── Harness ─────────────────────────────────────────────────────────────────

/// One config, workspace and set of recording sources for a channel turn.
struct Harness {
    _root: tempfile::TempDir,
    config: Config,
    script: Script,
    sent: Sent,
    recalls: Arc<Mutex<Vec<usize>>>,
    probe_calls: Arc<AtomicUsize>,
    channel: Arc<CharChannel>,
}

impl Harness {
    fn new(script: Script, profile: RuntimeProfileConfig) -> Self {
        let root = tempfile::TempDir::new().expect("temp root");
        let mut config = Config {
            data_dir: root.path().join("data"),
            // Absent: the turn's runtime config reload finds nothing to load.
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
                model_provider: PROVIDER_REF.into(),
                risk_profile: "char".into(),
                runtime_profile: "char".into(),
                ..Default::default()
            },
        );
        Self {
            _root: root,
            config,
            script,
            sent: Arc::default(),
            recalls: Arc::default(),
            probe_calls: Arc::default(),
            channel: Arc::default(),
        }
    }

    /// The channel runtime context for [`AGENT`]. Turns that share one
    /// context share its conversation history.
    fn context(&self) -> Arc<ChannelRuntimeContext> {
        let agent_cfg = self
            .config
            .resolved_agent_config(AGENT)
            .expect("the agent resolves");
        let base = super::tests::test_runtime_ctx_with_observer_and_tools(
            Arc::clone(&self.channel) as Arc<dyn Channel>,
            Arc::new(ScriptedProvider {
                script: self.script,
                sent: Arc::clone(&self.sent),
            }),
            self.config.clone(),
            agent_cfg,
            PROVIDER_REF,
            None,
            Arc::new(NoopObserver),
            vec![Box::new(ProbeTool(Arc::clone(&self.probe_calls)))],
        );
        assert_eq!(base.agent_alias.as_str(), AGENT, "shared builder alias");
        // The shared builder fixes these; `start_channels` derives them from
        // config exactly like this.
        Arc::new(ChannelRuntimeContext {
            memory: Arc::new(RecallLog(Arc::clone(&self.recalls))),
            max_tool_iterations: self.config.effective_max_tool_iterations(AGENT),
            pacing: self.config.pacing.clone(),
            ..(*base).clone()
        })
    }

    /// One channel turn from the harness sender.
    async fn turn(&self, ctx: &Arc<ChannelRuntimeContext>, id: &str, content: &str) {
        let message = ChannelMessage {
            id: id.into(),
            sender: "char-sender".into(),
            reply_target: "char-room".into(),
            content: content.into(),
            channel: CHANNEL.into(),
            timestamp: 1,
            ..Default::default()
        };
        Box::pin(process_channel_message(
            Arc::clone(ctx),
            message,
            CancellationToken::new(),
        ))
        .await;
    }

    /// What the channel delivered last.
    fn last_delivered(&self) -> Option<Delivered> {
        self.channel.delivered.lock().last().cloned()
    }

    /// Roles of request `index`, and whether it carries each of `markers`.
    fn request_shape(&self, index: usize, markers: &[&str]) -> (Vec<String>, Vec<bool>) {
        let sent = self.sent.lock();
        let messages = &sent[index];
        (
            messages.iter().map(|(role, _)| role.clone()).collect(),
            markers
                .iter()
                .map(|marker| messages.iter().any(|(_, content)| content.contains(marker)))
                .collect(),
        )
    }
}

fn roles(roles: &[&str]) -> Vec<String> {
    roles.iter().map(|role| (*role).to_string()).collect()
}

// ── Characterization ────────────────────────────────────────────────────────

/// Pins current behaviour; the turn-path convergence will change this deliberately.
///
/// Memory recall limit: the channel turn recalls the runtime profile's
/// `memory_recall_limit` (`Config::effective_memory_recall_limit`), as A, B
/// and D do. A message outside a group recalls once per session scope: the
/// conversation history key and the sender. A, B and D recall once per turn.
#[tokio::test]
async fn characterize_channel_memory_recall_limit() {
    let h = Harness::new(
        Script::Reply,
        RuntimeProfileConfig {
            memory_recall_limit: Some(9),
            ..Default::default()
        },
    );
    let ctx = h.context();

    h.turn(&ctx, "char-1", "hello").await;

    assert_eq!(
        (
            h.config.effective_memory_recall_limit(AGENT),
            h.recalls.lock().clone(),
        ),
        (9, vec![9, 9]),
        "configured memory_recall_limit, and the limit C requested per session scope"
    );
}

/// Pins current behaviour; the turn-path convergence will change this deliberately.
///
/// Session history: the channel carries the sender's prior exchange into the
/// next turn, like D and unlike B, which builds every turn from
/// `[system, user]`.
#[tokio::test]
async fn characterize_channel_session_history() {
    let h = Harness::new(Script::Reply, RuntimeProfileConfig::default());
    let ctx = h.context();

    h.turn(&ctx, "char-1", "first char turn").await;
    h.turn(&ctx, "char-2", "second char turn").await;

    assert_eq!(h.sent.lock().len(), 2, "one request per turn");
    assert_eq!(
        h.request_shape(1, &["first char turn", REPLY]),
        (
            roles(&["system", "user", "assistant", "user"]),
            vec![true, true]
        ),
        "second-turn request roles, and whether it carries the first message and reply (C)"
    );
}

/// Pins current behaviour; the turn-path convergence will change this deliberately.
///
/// History cap: the channel keeps at most the runtime profile's
/// `max_history_messages` cached messages per sender (50 when unset), counted
/// in messages, not exchanges, and drops the oldest first.
#[tokio::test]
async fn characterize_channel_history_cap() {
    let mut third_turns = Vec::new();
    for cap in [None, Some(3)] {
        let h = Harness::new(
            Script::Reply,
            RuntimeProfileConfig {
                max_history_messages: cap,
                ..Default::default()
            },
        );
        let ctx = h.context();
        for (id, message) in [
            ("char-1", "first char turn"),
            ("char-2", "second char turn"),
            ("char-3", "third char turn"),
        ] {
            h.turn(&ctx, id, message).await;
        }
        assert_eq!(h.sent.lock().len(), 3, "one request per turn");
        third_turns.push((
            cap,
            h.request_shape(2, &["first char turn", "second char turn"]),
        ));
    }

    assert_eq!(
        third_turns,
        [
            (
                None,
                (
                    roles(&["system", "user", "assistant", "user", "assistant", "user"]),
                    vec![true, true],
                ),
            ),
            (
                Some(3),
                (
                    roles(&["system", "user", "assistant", "user"]),
                    vec![false, true],
                ),
            ),
        ],
        "third-turn request roles, and whether it carries the first and second messages, per max_history_messages"
    );
}

/// Pins current behaviour; the turn-path convergence will change this deliberately.
///
/// Iteration cap: the channel turn runs the runtime profile's
/// `max_tool_iterations` tool rounds, then asks the model for a tools-free
/// summary and delivers it as the final reply
/// (`MaxIterationBehavior::GracefulSummary` from `LoopKnobs::default()`), like
/// A, B and D's streamed turn; D's non-streamed `Agent::turn` fails instead.
#[tokio::test]
async fn characterize_channel_max_iteration_behaviour() {
    let h = Harness::new(
        Script::ProbeForever,
        RuntimeProfileConfig {
            max_tool_iterations: 2,
            ..Default::default()
        },
    );
    let ctx = h.context();

    h.turn(&ctx, "char-1", "loop").await;

    let outcome = match h.last_delivered() {
        Some(Delivered::Final(reply)) if reply.contains(SUMMARY) => "summary".to_string(),
        Some(Delivered::Notice(notice)) if notice.contains("maximum tool iterations") => {
            "cap error".to_string()
        }
        other => format!("{other:?}"),
    };
    assert_eq!(
        (
            ctx.max_tool_iterations,
            h.probe_calls.load(Ordering::SeqCst),
            h.sent.lock().len(),
            outcome.as_str(),
        ),
        (2, 2, 3, "summary"),
        "iteration cap, probe executions, model requests, and the outcome delivered at the cap (C)"
    );
}

/// Pins current behaviour; the turn-path convergence will change this deliberately.
///
/// Duplicate tool calls: when one model response repeats an identical call,
/// the channel turn runs it once (`LoopKnobs::dedup_enabled`), like A and B;
/// both D turns run it twice.
#[tokio::test]
async fn characterize_channel_duplicate_tool_call_handling() {
    let h = Harness::new(Script::DoubleProbe, RuntimeProfileConfig::default());
    let ctx = h.context();

    h.turn(&ctx, "char-1", "probe twice").await;

    assert_eq!(
        (h.probe_calls.load(Ordering::SeqCst), h.last_delivered()),
        (1, Some(Delivered::Final(REPLY.to_string()))),
        "probe executions for one response carrying the same call twice, and the reply (C)"
    );
}

/// Pins current behaviour; the turn-path convergence will change this deliberately.
///
/// Pacing source: the channel turn applies the context's `pacing`, which
/// `start_channels` copies from `config.pacing` at startup (the harness copies
/// it the same way), so a 1 s `step_timeout_secs` stops the slow model, like
/// A; B runs on `PacingConfig::default()` and waits it out. The stop reaches
/// the sender as an error notice.
#[tokio::test]
async fn characterize_channel_pacing_source() {
    let mut h = Harness::new(Script::Slow(3), RuntimeProfileConfig::default());
    h.config.pacing.step_timeout_secs = Some(1);
    let ctx = h.context();

    h.turn(&ctx, "char-1", "slow").await;

    let outcome = match h.last_delivered() {
        Some(Delivered::Final(reply)) if reply.contains(REPLY) => "reply".to_string(),
        Some(Delivered::Notice(notice)) if notice.contains("step_timeout_secs") => {
            "step timeout".to_string()
        }
        other => format!("{other:?}"),
    };
    assert_eq!(
        outcome, "step timeout",
        "outcome under a 1 s configured step timeout (C)"
    );
}

/// Pins current behaviour; the turn-path convergence will change this deliberately.
///
/// Turn origin: the channel turn hands the loop `channel_ingress_context` of
/// the inbound message: a `Channel` origin with the message id, the
/// platform's stable sender id over the display sender, the channel kind and
/// alias, and an untrusted external source. A and B forward the origin their
/// caller passes in a trusted internal envelope; D stamps `agent_direct()`.
/// The runtime's ingress probe is private to the runtime crate's own tests,
/// so this pins the envelope the channel call site builds rather than what
/// the loop observes.
#[test]
fn characterize_channel_ingress_context() {
    let message = ChannelMessage {
        id: "char-msg".into(),
        sender: "char display sender".into(),
        platform_sender_id: Some("char-platform-id".into()),
        reply_target: "char-room".into(),
        content: "hello".into(),
        channel: CHANNEL.into(),
        channel_alias: Some("ops".into()),
        ..Default::default()
    };

    assert_eq!(
        channel_ingress_context(&message),
        IngressContext {
            message_id: Some("char-msg".into()),
            source_class: SourceClass::External,
            sender: Some("char-platform-id".into()),
            transport: Transport::Channel {
                kind: CHANNEL.into(),
                alias: "ops".into(),
            },
            trust: TrustClass::Untrusted,
            origin: TurnOrigin::Channel,
            internal_principal: None,
        },
        "ingress the channel turn hands the loop for an aliased message with a platform sender id (C)"
    );
}
