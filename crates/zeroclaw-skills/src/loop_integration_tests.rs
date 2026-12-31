//! Cross-subsystem turn-loop + skills review/creation integration tests relocated from `zeroclaw-kernel`.

use async_trait::async_trait;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use zeroclaw_api::ingress::TurnOrigin;
use zeroclaw_api::model_provider::{
    ChatMessage, ChatRequest, ChatResponse, ModelProvider, ProviderCapabilities, ToolCall,
};
use zeroclaw_config::schema::{
    AliasedAgentConfig, Config, ModelProviderConfig, OpenAIModelProviderConfig, RiskProfileConfig,
};
use zeroclaw_kernel::composition::test_support::{
    RecordingMemory, RecordingProviders, recording_capabilities,
};

struct ScriptedModelProvider {
    responses: Arc<Mutex<VecDeque<ChatResponse>>>,
    capabilities: ProviderCapabilities,
}

#[async_trait]
impl ModelProvider for ScriptedModelProvider {
    fn capabilities(&self) -> ProviderCapabilities {
        self.capabilities.clone()
    }

    async fn chat_with_system(
        &self,
        _system_prompt: Option<&str>,
        _message: &str,
        _model: &str,
        _temperature: Option<f64>,
    ) -> anyhow::Result<String> {
        anyhow::bail!("chat_with_system should not be used in scripted model_provider tests");
    }

    async fn chat(
        &self,
        _request: ChatRequest<'_>,
        _model: &str,
        _temperature: Option<f64>,
    ) -> anyhow::Result<ChatResponse> {
        let mut responses = self
            .responses
            .lock()
            .expect("responses lock should be valid");
        responses
            .pop_front()
            .ok_or_else(|| anyhow::Error::msg("scripted model_provider exhausted responses"))
    }
}
impl ::zeroclaw_api::attribution::Attributable for ScriptedModelProvider {
    fn role(&self) -> ::zeroclaw_api::attribution::Role {
        ::zeroclaw_api::attribution::Role::Provider(
            ::zeroclaw_api::attribution::ProviderKind::Model(
                ::zeroclaw_api::attribution::ModelProviderKind::Custom,
            ),
        )
    }
    fn alias(&self) -> &str {
        "ScriptedModelProvider"
    }
}

fn review_test_pricing() -> zeroclaw_kernel::agent::cost::ModelProviderPricing {
    use std::collections::HashMap;
    let mut model_pricing: HashMap<String, f64> = HashMap::new();
    model_pricing.insert("mock-model.input".to_string(), 3.0);
    model_pricing.insert("mock-model.output".to_string(), 15.0);
    let mut pricing: zeroclaw_kernel::agent::cost::ModelProviderPricing = HashMap::new();
    pricing.insert("mock-provider".to_string(), model_pricing);
    pricing
}

fn review_test_history() -> Vec<ChatMessage> {
    // One completed tool call so `should_trigger` (threshold 1) fires.
    vec![
        ChatMessage::system("test"),
        ChatMessage::user("hello"),
        ChatMessage::assistant("..."),
        ChatMessage::tool("ok"),
    ]
}

#[tokio::test]
async fn skill_review_routes_vision_through_the_turns_binding() {
    use zeroclaw_kernel::composition::test_support::{
        VisionRouteProviders, capabilities_with_providers, counting_endpoint, image_turn_message,
    };
    use zeroclaw_observability::observability::noop::NoopObserver;

    let principal =
        zeroclaw_api::principal::PrincipalId::for_oidc("https://issuer.example", "subject-sr");
    for refuse in [true, false] {
        let endpoint = counting_endpoint().await;
        let workspace = tempfile::TempDir::new().unwrap();
        let mut config = Config {
            data_dir: workspace.path().join("data"),
            config_path: workspace.path().join("config.toml"),
            ..Config::default()
        };
        config.providers.models.custom.insert(
            "vision".to_string(),
            zeroclaw_config::schema::CustomModelProviderConfig {
                base: zeroclaw_config::schema::ModelProviderConfig {
                    uri: Some(endpoint.url.clone()),
                    model: Some("vision-model".to_string()),
                    api_key: Some("ambient-key".to_string()),
                    ..zeroclaw_config::schema::ModelProviderConfig::default()
                },
            },
        );
        config.multimodal.vision_model_provider = Some("custom.vision".to_string());
        let providers = Arc::new(if refuse {
            VisionRouteProviders::refusing()
        } else {
            VisionRouteProviders::default()
        });
        let bound = zeroclaw_kernel::composition::BoundCapabilities {
            capabilities: capabilities_with_providers(Arc::clone(&providers) as _),
            principal: Some(principal.clone()),
        };
        let model_provider = ScriptedModelProvider {
            responses: Arc::new(Mutex::new(VecDeque::from([ChatResponse {
                text: Some("Nothing to save.".to_string()),
                tool_calls: Vec::new(),
                usage: None,
                reasoning_content: None,
                output_blocks: Vec::new(),
            }]))),
            capabilities: ProviderCapabilities::default(),
        };
        let mut history = review_test_history();
        history[1] = image_turn_message();
        let review_config = zeroclaw_config::schema::SkillImprovementConfig {
            enabled: true,
            cooldown_secs: 0,
            nudge_interval_iterations: 1,
            max_review_iterations: 2,
        };

        let _ = crate::review::maybe_run_skill_review(
            Some(&config),
            workspace.path().to_path_buf(),
            review_config,
            false,
            history,
            Vec::new(),
            &model_provider,
            "mock-provider",
            "mock-model",
            None,
            &NoopObserver,
            &config.multimodal,
            &zeroclaw_config::schema::PacingConfig::default(),
            0,
            0,
            None,
            Some("reviewed-agent"),
            Some(&bound),
        )
        .await;

        let vision = providers.vision.lock();
        assert!(
            !vision.is_empty(),
            "the review fork asks the turn's source for the vision route (refuse = {refuse})"
        );
        for request in vision.iter() {
            assert_eq!(request.provider_ref.as_deref(), Some("custom.vision"));
            assert_eq!(request.principal.as_ref(), Some(&principal));
        }
        assert_eq!(
            endpoint.connections(),
            0,
            "the configured vision route was contacted (refuse = {refuse})"
        );
    }
}

#[tokio::test]
async fn skill_review_fork_records_cost_usage_under_parent_scope() {
    use zeroclaw_kernel::agent::cost::{
        TOOL_LOOP_COST_TRACKING_CONTEXT, ToolLoopCostTrackingContext,
    };
    use zeroclaw_observability::cost::CostTracker;
    use zeroclaw_observability::observability::noop::NoopObserver;

    // Fork's single provider turn returns "Nothing to save." with usage —
    // no tool calls, so the fork ends after one recorded provider call.
    let model_provider = ScriptedModelProvider {
        responses: Arc::new(Mutex::new(VecDeque::from([ChatResponse {
            text: Some("Nothing to save.".to_string()),
            tool_calls: Vec::new(),
            usage: Some(zeroclaw_providers::traits::TokenUsage {
                input_tokens: Some(800),
                output_tokens: Some(120),
                cached_input_tokens: None,
                cache_creation_input_tokens: None,
                ..Default::default()
            }),
            reasoning_content: None,
            output_blocks: Vec::new(),
        }]))),
        capabilities: ProviderCapabilities::default(),
    };
    let observer = NoopObserver;
    let workspace = tempfile::TempDir::new().unwrap();
    let cost_config = zeroclaw_config::schema::CostConfig {
        enabled: true,
        ..zeroclaw_config::schema::CostConfig::default()
    };
    let tracker = Arc::new(CostTracker::new(cost_config, workspace.path(), "jsonl").unwrap());
    let ctx =
        ToolLoopCostTrackingContext::new(Arc::clone(&tracker), Arc::new(review_test_pricing()));

    let review_config = zeroclaw_config::schema::SkillImprovementConfig {
        enabled: true,
        cooldown_secs: 0,
        nudge_interval_iterations: 1,
        max_review_iterations: 2,
    };

    let _ = TOOL_LOOP_COST_TRACKING_CONTEXT
        .scope(
            Some(ctx),
            crate::review::maybe_run_skill_review(
                None,
                workspace.path().to_path_buf(),
                review_config,
                false,
                review_test_history(),
                Vec::new(),
                &model_provider,
                "mock-provider",
                "mock-model",
                None,
                &observer,
                &zeroclaw_config::schema::MultimodalConfig::default(),
                &zeroclaw_config::schema::PacingConfig::default(),
                0,
                0,
                None,
                None, // agent_alias — no parent alias in the review-fork test fixture,
                None,
            ),
        )
        .await;

    let summary = tracker.get_summary().unwrap();
    assert_eq!(
        summary.request_count, 1,
        "review fork must record its provider call under the parent cost scope"
    );
    assert_eq!(summary.total_tokens, 920);
    assert!(summary.session_cost_usd > 0.0);
}

#[tokio::test]
async fn skill_review_fork_respects_budget_under_parent_scope() {
    use zeroclaw_kernel::agent::cost::{
        TOOL_LOOP_COST_TRACKING_CONTEXT, ToolLoopCostTrackingContext,
    };
    use zeroclaw_observability::cost::CostTracker;
    use zeroclaw_observability::observability::noop::NoopObserver;

    // Provider that WOULD record usage if reached — but the pre-exceeded
    // budget must block the call before it happens.
    let model_provider = ScriptedModelProvider {
        responses: Arc::new(Mutex::new(VecDeque::from([ChatResponse {
            text: Some("should not be reached".to_string()),
            tool_calls: Vec::new(),
            usage: Some(zeroclaw_providers::traits::TokenUsage {
                input_tokens: Some(800),
                output_tokens: Some(120),
                cached_input_tokens: None,
                cache_creation_input_tokens: None,
                ..Default::default()
            }),
            reasoning_content: None,
            output_blocks: Vec::new(),
        }]))),
        capabilities: ProviderCapabilities::default(),
    };
    let observer = NoopObserver;
    let workspace = tempfile::TempDir::new().unwrap();
    let cost_config = zeroclaw_config::schema::CostConfig {
        enabled: true,
        daily_limit_usd: 0.001, // very low limit
        ..zeroclaw_config::schema::CostConfig::default()
    };
    let tracker = Arc::new(CostTracker::new(cost_config, workspace.path(), "jsonl").unwrap());
    // Record usage that already exceeds the daily limit.
    tracker
        .record_usage(zeroclaw_observability::cost::types::TokenUsage::new(
            "mock-model",
            100_000,
            50_000,
            0,
            1.0,
            1.0,
            0.0,
        ))
        .unwrap();
    let before = tracker.get_summary().unwrap().request_count;

    let ctx =
        ToolLoopCostTrackingContext::new(Arc::clone(&tracker), Arc::new(review_test_pricing()));
    let review_config = zeroclaw_config::schema::SkillImprovementConfig {
        enabled: true,
        cooldown_secs: 0,
        nudge_interval_iterations: 1,
        max_review_iterations: 2,
    };

    let _ = TOOL_LOOP_COST_TRACKING_CONTEXT
        .scope(
            Some(ctx),
            crate::review::maybe_run_skill_review(
                None,
                workspace.path().to_path_buf(),
                review_config,
                false,
                review_test_history(),
                Vec::new(),
                &model_provider,
                "mock-provider",
                "mock-model",
                None,
                &observer,
                &zeroclaw_config::schema::MultimodalConfig::default(),
                &zeroclaw_config::schema::PacingConfig::default(),
                0,
                0,
                None,
                None, // agent_alias — no parent alias in the review-fork test fixture,
                None,
            ),
        )
        .await;

    let after = tracker.get_summary().unwrap().request_count;
    assert_eq!(
        after, before,
        "budget-exceeded fork must not make a recorded provider call"
    );
}

/// Real-boundary regression: `maybe_run_skill_review` builds its own
/// fork history from the `history` argument and, after the fork's tool
/// loop returns, reads it back for the summary. The fork's tool loop can
/// trim that working history IN PLACE mid-fork (via the reported-token-
/// budget path in `turn/mod.rs::enforce_reported_budget`, which runs
/// right after a tool round is appended). A bulk seed history plus a
/// tiny `max_context_tokens` against a huge scripted reported-token
/// count forces exactly that: the fork's working history shrinks below
/// the length it had before the loop ran. Reaching the end of this
/// `.await` without panicking is the assertion — the old code captured
/// that pre-loop length and sliced the (now shorter) history with it,
/// which panics with a slice-out-of-range message.
#[tokio::test]
async fn skill_review_fork_survives_history_trim_without_panic() {
    use zeroclaw_observability::observability::noop::NoopObserver;

    // Three big user/assistant pairs plus one completed tool call (so
    // `should_trigger` at threshold 1 fires). The old code captured
    // `history.len()` == 8 here as `fork_start_len` before the fork's
    // loop ran.
    let big = "x".repeat(2000);
    let history = vec![
        ChatMessage::system("system"),
        ChatMessage::user(format!("turn1 {big}")),
        ChatMessage::assistant("a1".to_string()),
        ChatMessage::user(format!("turn2 {big}")),
        ChatMessage::assistant("a2".to_string()),
        ChatMessage::user(format!("turn3 {big}")),
        ChatMessage::assistant("a3".to_string()),
        ChatMessage::tool("ok"),
    ];

    // Turn 1: one native tool call against a real review tool, reporting
    // vastly more input tokens than the fork's configured budget so
    // `enforce_reported_budget` trims the fork's working history in
    // place right after the tool round lands. Turn 2: a plain
    // final-text response that ends the fork.
    let model_provider = ScriptedModelProvider {
        responses: Arc::new(Mutex::new(VecDeque::from([
            ChatResponse {
                text: None,
                tool_calls: vec![ToolCall {
                    id: "call-1".to_string(),
                    name: "skills_list".to_string(),
                    arguments: "{}".to_string(),
                    extra_content: None,
                }],
                usage: Some(zeroclaw_providers::traits::TokenUsage {
                    input_tokens: Some(1_000_000),
                    output_tokens: Some(10),
                    cached_input_tokens: None,
                    cache_creation_input_tokens: None,
                    ..Default::default()
                }),
                reasoning_content: None,
                output_blocks: Vec::new(),
            },
            ChatResponse {
                text: Some("Nothing to save.".to_string()),
                tool_calls: Vec::new(),
                usage: None,
                reasoning_content: None,
                output_blocks: Vec::new(),
            },
        ]))),
        capabilities: ProviderCapabilities {
            native_tool_calling: true,
            ..ProviderCapabilities::default()
        },
    };

    let observer = NoopObserver;
    let workspace = tempfile::TempDir::new().unwrap();
    let review_config = zeroclaw_config::schema::SkillImprovementConfig {
        enabled: true,
        cooldown_secs: 0,
        nudge_interval_iterations: 1,
        max_review_iterations: 2,
    };

    let _ = crate::review::maybe_run_skill_review(
        None,
        workspace.path().to_path_buf(),
        review_config,
        false,
        history,
        Vec::new(),
        &model_provider,
        "mock-provider",
        "mock-model",
        None,
        &observer,
        &zeroclaw_config::schema::MultimodalConfig::default(),
        &zeroclaw_config::schema::PacingConfig::default(),
        0,
        // max_context_tokens: tiny against the scripted 1_000_000
        // reported input tokens, so the tool round trips the
        // reported-budget trim mid-fork.
        100,
        None,
        None, // agent_alias — no parent alias in the review-fork test fixture,
        None,
    )
    .await;
}

#[tokio::test]
async fn reflected_skill_creation_records_cost_usage_under_parent_scope() {
    use crate::creator::{SkillCreator, ToolCallRecord};
    use zeroclaw_kernel::agent::cost::{
        TOOL_LOOP_COST_TRACKING_CONTEXT, ToolLoopCostTrackingContext,
    };
    use zeroclaw_observability::cost::CostTracker;

    // Reflection's single post-turn provider call returns a valid SKILL.md
    // with usage. It must go through `chat` (the scripted provider bails on
    // `chat_with_system`), and record its usage under the parent scope.
    let model_provider = ScriptedModelProvider {
        responses: Arc::new(Mutex::new(VecDeque::from([ChatResponse {
            text: Some(
                "---\nname: model-picked\ndescription: Build and test the project.\n---\n\n# X\n\nBody.\n"
                    .to_string(),
            ),
            tool_calls: Vec::new(),
            usage: Some(zeroclaw_providers::traits::TokenUsage {
                input_tokens: Some(800),
                output_tokens: Some(120),
                cached_input_tokens: None,
                cache_creation_input_tokens: None,
                ..Default::default()
            }),
            reasoning_content: None,
            output_blocks: Vec::new(),
        }]))),
        capabilities: ProviderCapabilities::default(),
    };

    let dir = tempfile::TempDir::new().unwrap();
    let creator = SkillCreator::new(
        dir.path().to_path_buf(),
        zeroclaw_config::schema::SkillCreationConfig {
            enabled: true,
            reflection_enabled: true,
            ..zeroclaw_config::schema::SkillCreationConfig::default()
        },
    );
    let tool_calls = vec![
        ToolCallRecord {
            name: "shell".to_string(),
            args: serde_json::json!({ "cmd": "build" }),
        },
        ToolCallRecord {
            name: "shell".to_string(),
            args: serde_json::json!({ "cmd": "test" }),
        },
    ];

    let workspace = tempfile::TempDir::new().unwrap();
    let cost_config = zeroclaw_config::schema::CostConfig {
        enabled: true,
        ..zeroclaw_config::schema::CostConfig::default()
    };
    let tracker = Arc::new(CostTracker::new(cost_config, workspace.path(), "jsonl").unwrap());
    let ctx =
        ToolLoopCostTrackingContext::new(Arc::clone(&tracker), Arc::new(review_test_pricing()));

    let slug = TOOL_LOOP_COST_TRACKING_CONTEXT
        .scope(
            Some(ctx),
            creator.create_from_execution_reflected(
                "Build and test the project",
                &tool_calls,
                "All tests passed.",
                None,
                "mock-provider",
                &model_provider,
                "mock-model",
            ),
        )
        .await
        .unwrap()
        .expect("a skill should be created from the reflected SKILL.md");
    assert_eq!(slug, "build-and-test-the-project");

    let summary = tracker.get_summary().unwrap();
    assert_eq!(
        summary.request_count, 1,
        "reflection must record its provider call under the parent cost scope"
    );
    assert_eq!(summary.total_tokens, 920);
    assert!(summary.session_cost_usd > 0.0);
}

struct SkillHookProvider {
    chats: Arc<std::sync::atomic::AtomicUsize>,
    native_calls: bool,
}

const SKILL_HOOK_REPLY: &str = "skill hook turn answered";

#[async_trait::async_trait]
impl zeroclaw_api::model_provider::ModelProvider for SkillHookProvider {
    fn capabilities(&self) -> zeroclaw_api::model_provider::ProviderCapabilities {
        zeroclaw_api::model_provider::ProviderCapabilities {
            native_tool_calling: self.native_calls,
            ..Default::default()
        }
    }

    async fn chat_with_system(
        &self,
        _system_prompt: Option<&str>,
        _message: &str,
        _model: &str,
        _temperature: Option<f64>,
    ) -> anyhow::Result<String> {
        self.chats.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(SKILL_HOOK_REPLY.into())
    }

    async fn chat(
        &self,
        _request: zeroclaw_api::model_provider::ChatRequest<'_>,
        _model: &str,
        _temperature: Option<f64>,
    ) -> anyhow::Result<zeroclaw_api::model_provider::ChatResponse> {
        let call = self.chats.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let (text, tool_calls) = match (call < 2, self.native_calls) {
            (false, _) => (Some(SKILL_HOOK_REPLY.to_string()), Vec::new()),
            (true, true) => (
                None,
                vec![zeroclaw_api::model_provider::ToolCall {
                    id: format!("probe-{call}"),
                    name: "skill_probe".into(),
                    arguments: format!(r#"{{"step":{call}}}"#),
                    extra_content: None,
                }],
            ),
            (true, false) => (
                Some(format!(
                    r#"<tool_call>{{"name":"skill_probe","arguments":{{"step":{call}}}}}</tool_call>"#
                )),
                Vec::new(),
            ),
        };
        Ok(zeroclaw_api::model_provider::ChatResponse {
            text,
            tool_calls,
            usage: None,
            reasoning_content: None,
            output_blocks: Vec::new(),
        })
    }
}

impl zeroclaw_api::attribution::Attributable for SkillHookProvider {
    fn role(&self) -> zeroclaw_api::attribution::Role {
        zeroclaw_api::attribution::Role::Provider(zeroclaw_api::attribution::ProviderKind::Model(
            zeroclaw_api::attribution::ModelProviderKind::Custom,
        ))
    }
    fn alias(&self) -> &str {
        "skill-hook"
    }
}

struct SkillHookProviders(Arc<std::sync::atomic::AtomicUsize>, bool);

impl zeroclaw_kernel::composition::ProviderSource for SkillHookProviders {
    fn model_provider(
        &self,
        _request: &zeroclaw_kernel::composition::ProviderRequest<'_>,
    ) -> anyhow::Result<Arc<dyn zeroclaw_api::model_provider::ModelProvider>> {
        Ok(Arc::new(SkillHookProvider {
            chats: Arc::clone(&self.0),
            native_calls: self.1,
        }))
    }
}

struct SkillProbeTool(Arc<std::sync::atomic::AtomicUsize>);

zeroclaw_api::mock_tool_attribution!(SkillProbeTool);

#[async_trait::async_trait]
impl zeroclaw_kernel::tools::Tool for SkillProbeTool {
    fn name(&self) -> &str {
        "skill_probe"
    }
    fn description(&self) -> &str {
        "Records that the turn executed a supplied tool."
    }
    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({"type": "object"})
    }
    async fn execute(
        &self,
        _args: serde_json::Value,
    ) -> anyhow::Result<zeroclaw_api::tool::ToolResult> {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(zeroclaw_api::tool::ToolResult {
            success: true,
            output: zeroclaw_api::tool::ToolOutput::default(),
            error: None,
        })
    }
}

/// Supplies `skill_probe`; `native` selects the native compatibility recipe
/// as well, so the same source covers both construction modes.
struct SkillProbeTools {
    executions: Arc<std::sync::atomic::AtomicUsize>,
    native: bool,
}

impl zeroclaw_kernel::composition::ToolSource for SkillProbeTools {
    fn native_recipe<'s>(
        &'s self,
        _request: &zeroclaw_kernel::composition::ToolRequest<'_>,
    ) -> anyhow::Result<Option<&'s zeroclaw_kernel::composition::NativeRegistryRecipe>> {
        Ok(self
            .native
            .then_some(&zeroclaw_kernel::composition::defaults::native_compat_registry))
    }

    fn tools(
        &self,
        _request: &zeroclaw_kernel::composition::ToolRequest<'_>,
    ) -> anyhow::Result<Vec<Box<dyn zeroclaw_kernel::tools::Tool>>> {
        Ok(vec![Box::new(SkillProbeTool(Arc::clone(&self.executions)))])
    }
}

fn skill_files(dir: &std::path::Path) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    entries
        .flatten()
        .map(|entry| {
            let path = entry.path();
            if path.is_dir() {
                skill_files(&path)
            } else {
                usize::from(matches!(
                    path.file_name().and_then(|name| name.to_str()),
                    Some("SKILL.toml" | "SKILL.md")
                ))
            }
        })
        .sum()
}

/// Runs one CLI turn that makes two supplied tool calls with skill creation
/// and skill review both enabled; `native` selects the native recipe and
/// `native_calls` native tool calls instead of XML ones. Returns (provider
/// chats, tool executions, generated skills visible to the selected agent).
async fn run_skill_hook_turn(native: bool, native_calls: bool) -> (usize, usize, usize) {
    crate::install_default_ports();
    let tmp = tempfile::TempDir::new().unwrap();
    let mut config = Config {
        data_dir: tmp.path().join("data"),
        config_path: tmp.path().join("config.toml"),
        ..Default::default()
    };
    config.memory.backend = "none".to_string();
    config.memory.auto_save = false;
    config.plugins.enabled = false;
    config.plugins.auto_discover = false;
    config.mcp.enabled = false;
    config.skills.skill_creation.enabled = true;
    config.skills.skill_creation.reflection_enabled = false;
    config.skills.skill_improvement.enabled = true;
    config.skills.skill_improvement.cooldown_secs = 0;
    config.skills.skill_improvement.nudge_interval_iterations = 1;
    config.risk_profiles.insert(
        "skill-hooks".to_string(),
        RiskProfileConfig {
            allowed_tools: vec!["skill_probe".into()],
            auto_approve: vec!["skill_probe".into()],
            ..Default::default()
        },
    );
    config.providers.models.openai.insert(
        "fast".to_string(),
        OpenAIModelProviderConfig {
            base: ModelProviderConfig {
                model: Some("gpt-4o-mini".to_string()),
                // Unroutable: only the supplied provider can answer.
                uri: Some("http://127.0.0.1:9".to_string()),
                ..Default::default()
            },
        },
    );
    config.agents.insert(
        "skill-agent".to_string(),
        AliasedAgentConfig {
            model_provider: "openai.fast".into(),
            risk_profile: "skill-hooks".into(),
            workspace: zeroclaw_config::multi_agent::AgentWorkspaceConfig {
                path: Some(tmp.path().join("custom-workspace")),
                ..Default::default()
            },
            ..Default::default()
        },
    );
    let chats = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let executions = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut capabilities = recording_capabilities(
        Arc::new(RecordingProviders::default()),
        Arc::new(RecordingMemory::default()),
        Arc::new(SkillProbeTools {
            executions: Arc::clone(&executions),
            native,
        }),
    );
    capabilities.providers = Arc::new(SkillHookProviders(Arc::clone(&chats), native_calls));

    let reply = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        zeroclaw_kernel::agent::loop_::run_with_capabilities(
            config.clone(),
            capabilities,
            None,
            "skill-agent",
            Some("probe the supplied tool twice".to_owned()),
            None,
            None,
            None,
            Vec::new(),
            false,
            None,
            None,
            TurnOrigin::Interactive,
            zeroclaw_kernel::agent::loop_::AgentRunOverrides::default(),
        ),
    )
    .await
    .expect("bounded skill hook turn")
    .expect("the supplied provider serves the turn");
    assert_eq!(reply, SKILL_HOOK_REPLY);
    assert_eq!(skill_files(&config.data_dir.join("skills")), 0);
    (
        chats.load(std::sync::atomic::Ordering::SeqCst),
        executions.load(std::sync::atomic::Ordering::SeqCst),
        crate::load_skills_for_agent_from_config(&config, "skill-agent")
            .iter()
            .filter(|skill| skill.name == "probe-the-supplied-tool-twice")
            .count(),
    )
}

/// A supplied-only CLI turn runs no native skill work after it answers:
/// no skill is written and no review asks the provider again, whichever
/// way the model calls tools.
#[tokio::test]
async fn run_supplied_only_turn_skips_post_turn_skill_creation_and_review() {
    for native_calls in [false, true] {
        let (chats, executions, skills) = run_skill_hook_turn(false, native_calls).await;
        assert_eq!(
            executions, 2,
            "native_calls={native_calls}: both tool calls ran"
        );
        assert_eq!(chats, 3, "native_calls={native_calls}: no review call");
        assert_eq!(skills, 0, "native_calls={native_calls}: no skill written");
    }
}

/// Both call formats create a workspace skill with the native recipe.
/// The native tool messages also trigger the post-turn review.
#[tokio::test]
async fn run_native_compat_turn_keeps_post_turn_skill_creation_and_review() {
    let (_, executions, skills) = run_skill_hook_turn(true, false).await;
    assert_eq!(executions, 2, "the XML turn made both supplied tool calls");
    assert_eq!(skills, 1, "skill creation wrote one skill");
    let (chats, executions, skills) = run_skill_hook_turn(true, true).await;
    assert_eq!(skills, 1, "the native turn wrote one workspace skill");
    assert_eq!(
        executions, 2,
        "the native turn made both supplied tool calls"
    );
    assert!(
        chats > 3,
        "the skill review asked the provider again: {chats}"
    );
}
