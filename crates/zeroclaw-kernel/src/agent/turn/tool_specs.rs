//! Per-iteration tool-spec assembly for the turn engine.

use crate::tools::{ActivatedToolSet, Tool, ToolSpec};
use anyhow::Result;
use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use zeroclaw_providers::ModelProvider;

/// Tool specs assembled for one loop iteration.
pub(crate) struct IterationToolSpecs {
    // Complete admitted schemas serve parsing and argument recovery, even
    // when a built-in schema is hidden from the provider request.
    pub(crate) tool_specs: Vec<ToolSpec>,
    pub(crate) exposed_tool_specs: Option<Vec<ToolSpec>>,
    pub(crate) known_tool_names: HashSet<String>,
    pub(crate) use_native_tools: bool,
}

impl IterationToolSpecs {
    /// Count before known-tool filtering or execution preparation can hide a batch.
    pub(crate) fn exceeds_single_tool_round(
        &self,
        response: &zeroclaw_providers::ChatResponse,
        text_tool_calls_disabled: bool,
        extract_text_reasoning: bool,
    ) -> bool {
        let text_tool_calls = zeroclaw_providers::response::count_text_tool_calls(
            response.text_or_empty(),
            zeroclaw_api::TextExtraction {
                reasoning: Some(extract_text_reasoning),
                tool_calls: !text_tool_calls_disabled,
            },
        );
        exceeds_single_tool_round(
            response.tool_calls.len(),
            !self.tool_specs.is_empty(),
            text_tool_calls_disabled,
            text_tool_calls,
        )
    }

    pub(crate) fn request_tool_specs(&self) -> &[ToolSpec] {
        self.exposed_tool_specs
            .as_deref()
            .unwrap_or(&self.tool_specs)
    }

    pub(crate) fn refresh_native_tool_mode(
        &mut self,
        model_provider: &dyn ModelProvider,
        model: &str,
    ) {
        self.use_native_tools = model_provider
            .capabilities_for_model(model)
            .native_tool_calling
            && !self.request_tool_specs().is_empty();
    }

    pub(crate) fn validate_tool_protocol(
        &self,
        model_provider: &dyn ModelProvider,
        model: &str,
    ) -> Result<()> {
        // Reliable selects its candidate after the runtime builds one prompt
        // and one tool request. Until that boundary can rebuild both for each
        // candidate, mixed transports cannot safely serve a tool-bearing turn.
        if !self.request_tool_specs().is_empty()
            && model_provider.has_mixed_native_tool_support_for_model(model)
        {
            return Err(anyhow::Error::msg(crate::i18n::get_required_cli_string(
                "turn-mixed-tool-protocols-unsupported",
            )));
        }
        Ok(())
    }
}

pub(super) fn exceeds_single_tool_round(
    native_calls: usize,
    has_tools: bool,
    text_tool_calls_disabled: bool,
    text_tool_calls: usize,
) -> bool {
    if native_calls > 0 {
        return native_calls > 1;
    }
    if !has_tools || text_tool_calls_disabled {
        return false;
    }
    text_tool_calls > 1
}

pub(crate) fn build_iteration_tool_specs(
    model_provider: &dyn ModelProvider,
    model: &str,
    tools_registry: &[Box<dyn Tool>],
    excluded_tools: &[String],
    activated_tools: Option<&Arc<Mutex<ActivatedToolSet>>>,
) -> Result<IterationToolSpecs> {
    // Rebuild tool_specs each iteration so newly activated deferred tools appear.
    // Advertisement shares execution and elicitation's normalized exclusions.
    // Native session-prompt tools are meaningful only in a daemon-owned
    // primary chat turn. Generic/one-shot construction keeps the concrete
    // implementations available to supported callers but must not advertise
    // an unusable capability to the model.
    let session_prompt_tools_allowed = zeroclaw_api::TOOL_LOOP_SESSION_PROMPTS_ALLOWED
        .try_with(|allowed| *allowed)
        .unwrap_or(false);
    let mut tool_specs: Vec<crate::tools::ToolSpec> = tools_registry
        .iter()
        .filter(|tool| {
            !crate::agent::tool_execution::is_excluded_tool(tool.name(), excluded_tools)
                && (session_prompt_tools_allowed
                    || !crate::tools::SESSION_PROMPT_TOOL_NAMES.contains(&tool.name()))
        })
        .map(|tool| tool.spec())
        .collect();
    let mut hidden_builtin_names = HashSet::new();
    if let Some(at) = activated_tools {
        let mut activated_tools = match at.lock() {
            Ok(guard) => guard,
            Err(poisoned) => {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_category(::zeroclaw_log::EventCategory::Tool)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
                    "activated-tool lock poisoned while assembling iteration tool specs; recovering guard for read"
                );
                poisoned.into_inner()
            }
        };
        // A spec can follow live config, so the deferred copies that
        // tool_search serves are refreshed from the live tools each iteration.
        activated_tools.sync_deferred_builtin_specs(&tool_specs);
        // Turn exclusions can remove search without mutating the scoped registry.
        if tool_specs.iter().any(|spec| spec.name == "tool_search") {
            hidden_builtin_names = activated_tools.hidden_builtin_names();
        }
        for spec in activated_tools.tool_specs() {
            if !crate::agent::tool_execution::is_excluded_tool(&spec.name, excluded_tools) {
                tool_specs.push(spec);
            }
        }
    }
    // >>> herdr-prompt-cache: deterministic tool ordering
    // Tool specs are assembled from unordered maps (the MCP registry keeps
    // tools in a HashMap), so their order varies between processes. The tools
    // block is the first section of every provider request, so any reshuffle
    // changes the token prefix and invalidates prompt caching for the whole
    // request (tools + system + messages) - cache reads become full cache
    // writes. Sorting by name makes the prefix byte-stable across processes.
    tool_specs.sort_by(|a, b| a.name.cmp(&b.name));
    let known_tool_names: HashSet<String> = tool_specs
        .iter()
        .map(|tool| tool.name.to_ascii_lowercase())
        .collect();
    let exposed_tool_specs = (!hidden_builtin_names.is_empty()).then(|| {
        tool_specs
            .iter()
            .filter(|spec| !hidden_builtin_names.contains(&spec.name))
            .cloned()
            .collect::<Vec<_>>()
    });
    let mut specs = IterationToolSpecs {
        tool_specs,
        exposed_tool_specs,
        known_tool_names,
        use_native_tools: false,
    };
    // Hooks may select another route. Schema assembly must remain possible
    // even when the provisional default cannot serve the final tool request.
    specs.refresh_native_tool_mode(model_provider, model);
    Ok(specs)
}

#[cfg(test)]
mod tests {
    use super::build_iteration_tool_specs;
    use crate::tools::ActivatedToolSet;
    use async_trait::async_trait;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use zeroclaw_api::attribution::Role;
    use zeroclaw_api::model_provider::{ModelProvider, ProviderCapabilities};
    use zeroclaw_api::tool::Tool;

    struct NativeToolsProvider;

    #[async_trait]
    impl ModelProvider for NativeToolsProvider {
        fn capabilities(&self) -> ProviderCapabilities {
            ProviderCapabilities {
                native_tool_calling: true,
                ..ProviderCapabilities::default()
            }
        }

        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<String> {
            unreachable!("test provider should not execute chat")
        }
    }

    impl zeroclaw_api::attribution::Attributable for NativeToolsProvider {
        fn role(&self) -> Role {
            Role::System
        }

        fn alias(&self) -> &str {
            "test-native-tools-provider"
        }
    }

    struct PromptToolsProvider;

    #[async_trait]
    impl ModelProvider for PromptToolsProvider {
        fn capabilities(&self) -> ProviderCapabilities {
            ProviderCapabilities {
                native_tool_calling: false,
                ..ProviderCapabilities::default()
            }
        }

        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<String> {
            unreachable!("test provider should not execute chat")
        }
    }

    impl zeroclaw_api::attribution::Attributable for PromptToolsProvider {
        fn role(&self) -> Role {
            Role::System
        }

        fn alias(&self) -> &str {
            "test-prompt-tools-provider"
        }
    }

    struct CountingTool {
        name: String,
        invocations: Arc<AtomicUsize>,
    }

    impl CountingTool {
        fn new(name: &str, invocations: Arc<AtomicUsize>) -> Self {
            Self {
                name: name.to_string(),
                invocations,
            }
        }
    }

    #[async_trait]
    impl Tool for CountingTool {
        fn name(&self) -> &str {
            &self.name
        }

        fn description(&self) -> &str {
            "Counts executions for poisoned-lock tests"
        }

        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({
                "type": "object",
                "properties": {
                    "value": { "type": "string" }
                }
            })
        }

        async fn execute(
            &self,
            _args: serde_json::Value,
        ) -> anyhow::Result<crate::tools::ToolResult> {
            self.invocations.fetch_add(1, Ordering::SeqCst);
            Ok(crate::tools::ToolResult {
                success: true,
                output: "counted".into(),
                error: None,
            })
        }
    }

    impl zeroclaw_api::attribution::Attributable for CountingTool {
        fn role(&self) -> Role {
            Role::Tool(zeroclaw_api::attribution::ToolKind::Plugin)
        }

        fn alias(&self) -> &str {
            self.name()
        }
    }

    #[test]
    fn deferred_builtin_request_projection_preserves_callable_names_and_exclusions() {
        let invocations = Arc::new(AtomicUsize::new(0));
        let calendar = Box::new(CountingTool::new("calendar", Arc::clone(&invocations)));
        let blocked = Box::new(CountingTool::new("blocked", Arc::clone(&invocations)));
        let search = Box::new(CountingTool::new("tool_search", invocations));
        let mut activated = ActivatedToolSet::new();
        activated.set_deferred_builtin_specs(vec![calendar.spec(), blocked.spec()]);
        let activated = Arc::new(Mutex::new(activated));
        let registry: Vec<Box<dyn Tool>> = vec![calendar, blocked, search];
        let specs = build_iteration_tool_specs(
            &NativeToolsProvider,
            "test-model",
            &registry,
            &["blocked".into()],
            Some(&activated),
        )
        .unwrap();

        assert_eq!(
            specs
                .request_tool_specs()
                .iter()
                .map(|spec| spec.name.as_str())
                .collect::<Vec<_>>(),
            vec!["tool_search"]
        );
        assert_eq!(
            specs
                .tool_specs
                .iter()
                .map(|spec| spec.name.as_str())
                .collect::<Vec<_>>(),
            vec!["calendar", "tool_search"]
        );
        assert!(specs.known_tool_names.contains("calendar"));
        assert!(!specs.known_tool_names.contains("blocked"));

        let eager = build_iteration_tool_specs(
            &NativeToolsProvider,
            "test-model",
            &registry,
            &["blocked".into(), "tool_search".into()],
            Some(&activated),
        )
        .unwrap();
        assert_eq!(
            eager
                .request_tool_specs()
                .iter()
                .map(|spec| spec.name.as_str())
                .collect::<Vec<_>>(),
            vec!["calendar"]
        );
        assert!(eager.known_tool_names.contains("calendar"));
        assert!(!eager.known_tool_names.contains("blocked"));
        assert!(!eager.known_tool_names.contains("tool_search"));
        assert!(
            activated
                .lock()
                .unwrap()
                .hidden_builtin_names()
                .contains("calendar")
        );
    }

    struct LiveSchemaTool {
        limit: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl Tool for LiveSchemaTool {
        fn name(&self) -> &str {
            "live_schema"
        }

        fn description(&self) -> &str {
            "Advertises a limit read from live state"
        }

        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({
                "type": "object",
                "properties": {
                    "items": {
                        "type": "array",
                        "maxItems": self.limit.load(Ordering::SeqCst)
                    }
                }
            })
        }

        async fn execute(
            &self,
            _args: serde_json::Value,
        ) -> anyhow::Result<crate::tools::ToolResult> {
            unreachable!("schema test should not execute the tool")
        }
    }

    impl zeroclaw_api::attribution::Attributable for LiveSchemaTool {
        fn role(&self) -> Role {
            Role::Tool(zeroclaw_api::attribution::ToolKind::Plugin)
        }

        fn alias(&self) -> &str {
            self.name()
        }
    }

    #[tokio::test]
    async fn deferred_builtin_schema_served_by_tool_search_follows_the_live_tool() {
        let limit = Arc::new(AtomicUsize::new(3));
        let live = Box::new(LiveSchemaTool {
            limit: Arc::clone(&limit),
        });
        let search = Box::new(CountingTool::new(
            "tool_search",
            Arc::new(AtomicUsize::new(0)),
        ));
        let mut activated = ActivatedToolSet::new();
        activated.set_deferred_builtin_specs(vec![live.spec()]);
        let activated = Arc::new(Mutex::new(activated));
        let registry: Vec<Box<dyn Tool>> = vec![live, search];

        limit.store(7, Ordering::SeqCst);
        build_iteration_tool_specs(
            &NativeToolsProvider,
            "test-model",
            &registry,
            &[],
            Some(&activated),
        )
        .unwrap();

        let result = crate::tools::ToolSearchTool::for_builtin_schemas(Arc::clone(&activated))
            .execute(serde_json::json!({"query": "select:live_schema"}))
            .await
            .unwrap();
        let schema: serde_json::Value = result
            .output
            .lines()
            .find_map(|line| line.strip_prefix("<function>")?.strip_suffix("</function>"))
            .map(|schema| serde_json::from_str(schema).unwrap())
            .expect("tool_search should return the selected schema");
        assert_eq!(
            schema["parameters"]["properties"]["items"]["maxItems"],
            serde_json::json!(7),
            "tool_search must serve the live schema, not the one captured at assembly"
        );
        assert!(
            activated
                .lock()
                .unwrap()
                .is_builtin_schema_exposed("live_schema")
        );
    }

    #[tokio::test]
    async fn activation_adds_request_specs_without_changing_discovery_prompt() {
        use zeroclaw_tools::mcp_deferred::DeferredMcpToolStub;
        use zeroclaw_tools::mcp_protocol::McpToolDef;

        let invocations = Arc::new(AtomicUsize::new(0));
        let calendar = Box::new(CountingTool::new("calendar", Arc::clone(&invocations)));
        let mut activated = ActivatedToolSet::new();
        activated.set_deferred_builtin_specs(vec![calendar.spec()]);
        let activated = Arc::new(Mutex::new(activated));
        let deferred = crate::tools::DeferredMcpToolSet {
            stubs: vec![DeferredMcpToolStub::new(
                "remote__notes".to_string(),
                McpToolDef {
                    name: "notes".to_string(),
                    description: Some("Remote notes".to_string()),
                    input_schema: serde_json::json!({"type": "object", "properties": {}}),
                },
            )],
            registry: Arc::new(crate::tools::McpRegistry::connect_all(&[]).await.unwrap()),
            security: Arc::new(zeroclaw_config::policy::SecurityPolicy::default()),
        };
        let search = crate::tools::ToolSearchTool::new(deferred, Arc::clone(&activated));
        let registry: Vec<Box<dyn Tool>> = vec![
            calendar,
            Box::new(CountingTool::new("tool_search", invocations)),
        ];
        let request_names = || {
            build_iteration_tool_specs(
                &NativeToolsProvider,
                "test-model",
                &registry,
                &[],
                Some(&activated),
            )
            .unwrap()
            .request_tool_specs()
            .iter()
            .map(|spec| spec.name.clone())
            .collect::<Vec<_>>()
        };

        let prompt = search.deferred_prompt_section();
        assert_eq!(request_names(), vec!["tool_search"]);

        search
            .execute(serde_json::json!({"query": "select:calendar,remote__notes"}))
            .await
            .unwrap();

        assert_eq!(search.deferred_prompt_section(), prompt);
        assert_eq!(
            request_names(),
            vec!["calendar", "remote__notes", "tool_search"]
        );
    }

    #[test]
    fn build_iteration_tool_specs_recovers_poisoned_activated_tool_lock() {
        let activated = Arc::new(Mutex::new(ActivatedToolSet::new()));
        let invocations = Arc::new(AtomicUsize::new(0));
        let activated_tool: Arc<dyn Tool> = Arc::new(CountingTool::new(
            "docker-mcp__extract_text",
            Arc::clone(&invocations),
        ));
        activated
            .lock()
            .unwrap()
            .activate("docker-mcp__extract_text".into(), activated_tool);
        let poisoned = Arc::clone(&activated);
        let _ = std::thread::spawn(move || {
            let _guard = poisoned.lock().expect("test mutex should lock");
            panic!("poison activated-tools lock");
        })
        .join();

        let specs = build_iteration_tool_specs(
            &NativeToolsProvider,
            "test-model",
            &[],
            &[],
            Some(&activated),
        )
        .expect("poisoned activated-tools lock should recover for read");
        assert!(
            specs
                .tool_specs
                .iter()
                .any(|spec| spec.name == "docker-mcp__extract_text"),
            "recovered poisoned lock should still expose activated tool specs"
        );
    }

    #[tokio::test]
    async fn session_prompt_advertisement_preserves_both_gates() {
        let name = crate::tools::SESSION_PROMPT_TOOL_NAMES[0];
        let registry: Vec<Box<dyn Tool>> = vec![Box::new(CountingTool::new(
            name,
            Arc::new(AtomicUsize::new(0)),
        ))];
        let specs = |excluded: &[String]| {
            build_iteration_tool_specs(
                &NativeToolsProvider,
                "test-model",
                &registry,
                excluded,
                None,
            )
            .unwrap()
            .tool_specs
        };
        assert!(specs(&[]).is_empty());
        zeroclaw_api::TOOL_LOOP_SESSION_PROMPTS_ALLOWED
            .scope(true, async {
                assert_eq!(specs(&[]).len(), 1);
                assert!(specs(&[format!(" {} ", name.to_uppercase())]).is_empty());
            })
            .await;
    }

    #[test]
    fn advertisement_uses_execution_exclusion_normalization() {
        // Advertisement, execution, and elicitation share one exclusion
        // predicate: a case- or whitespace-variant exclusion must suppress
        // the provider-facing spec for static and activated tools alike.
        let invocations = Arc::new(AtomicUsize::new(0));
        let static_tool = Box::new(CountingTool::new("send_via", Arc::clone(&invocations)));
        let activated = Arc::new(Mutex::new(ActivatedToolSet::new()));
        let activated_tool: Arc<dyn Tool> = Arc::new(CountingTool::new(
            "docker-mcp__extract_text",
            Arc::clone(&invocations),
        ));
        activated
            .lock()
            .unwrap()
            .activate("docker-mcp__extract_text".into(), activated_tool);

        let excluded = vec![
            " SEND_VIA ".to_string(),
            "DOCKER-MCP__EXTRACT_TEXT".to_string(),
        ];
        let specs = build_iteration_tool_specs(
            &NativeToolsProvider,
            "test-model",
            &[static_tool],
            &excluded,
            Some(&activated),
        )
        .expect("specs should build");
        assert!(
            !specs
                .tool_specs
                .iter()
                .any(|spec| spec.name == "send_via" || spec.name == "docker-mcp__extract_text"),
            "normalized exclusions must suppress advertisement: {:?}",
            specs
                .tool_specs
                .iter()
                .map(|s| s.name.as_str())
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn iteration_tool_specs_recomputes_native_mode_for_active_provider() {
        let invocations = Arc::new(AtomicUsize::new(0));
        let tool = Box::new(CountingTool::new("read_file", invocations));
        let mut specs =
            build_iteration_tool_specs(&NativeToolsProvider, "test-model", &[tool], &[], None)
                .expect("native provider with tools should build specs");
        assert!(specs.use_native_tools);

        specs.refresh_native_tool_mode(&PromptToolsProvider, "test-model");

        assert!(
            !specs.use_native_tools,
            "active provider must decide whether this turn uses native tool transport"
        );
    }

    #[test]
    fn mixed_fallback_rejects_tools_before_dispatch_but_allows_scalar_calls() {
        let mixed = zeroclaw_providers::reliable::ReliableModelProvider::new(
            "mixed",
            vec![
                (
                    "native".into(),
                    Box::new(NativeToolsProvider) as Box<dyn ModelProvider>,
                ),
                (
                    "text".into(),
                    Box::new(PromptToolsProvider) as Box<dyn ModelProvider>,
                ),
            ],
            0,
            0,
        );
        let tool = Box::new(CountingTool::new(
            "read_file",
            Arc::new(AtomicUsize::new(0)),
        ));
        let mut specs = build_iteration_tool_specs(&mixed, "test-model", &[tool], &[], None)
            .expect("provisional schema assembly must allow a later hook route selection");
        let error = specs
            .validate_tool_protocol(&mixed, "test-model")
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            crate::i18n::get_required_cli_string("turn-mixed-tool-protocols-unsupported")
        );
        let scalar = build_iteration_tool_specs(&mixed, "test-model", &[], &[], None).unwrap();
        assert!(scalar.validate_tool_protocol(&mixed, "test-model").is_ok());

        specs.refresh_native_tool_mode(&NativeToolsProvider, "test-model");
        assert!(
            specs
                .validate_tool_protocol(&NativeToolsProvider, "test-model")
                .is_ok()
        );

        // Recheck after hooks or vision routing change the selected provider.
        let tool = Box::new(CountingTool::new(
            "read_file",
            Arc::new(AtomicUsize::new(0)),
        ));
        let specs =
            build_iteration_tool_specs(&NativeToolsProvider, "test-model", &[tool], &[], None)
                .unwrap();
        assert!(specs.validate_tool_protocol(&mixed, "test-model").is_err());
    }
}
