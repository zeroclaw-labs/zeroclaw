use anyhow::Result;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::sync::Arc;
use zeroclaw_api::tool::{Tool, ToolExecutionContext, ToolOutput, ToolResult};
use zeroclaw_config::schema::PipelineConfig;

use crate::session_memory::SessionMemoryRoute;
use crate::tool_search::ToolAccessPolicy;

/// Errors specific to pipeline execution.
#[derive(Debug, Clone, Serialize, thiserror::Error)]
pub enum PipelineError {
    #[error("Unknown tool '{0}' is not on the allowed list")]
    UnknownTool(String),
    #[error("Pipeline exceeds maximum of {0} steps")]
    TooManySteps(usize),
    #[error("Invalid template reference: {0}")]
    InvalidTemplate(String),
    #[error("Step {index} ({tool}) failed: {message}")]
    StepFailed {
        index: usize,
        tool: String,
        message: String,
    },
}

/// A single step in a pipeline.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PipelineStep {
    pub tool: String,
    pub args: serde_json::Value,
}

/// The pipeline request payload.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PipelineRequest {
    pub steps: Vec<PipelineStep>,
    #[serde(default)]
    pub parallel: bool,
    /// What to include in the tool output. Defaults to every step's result.
    #[serde(default)]
    pub result: PipelineResultMode,
}

/// Controls what `execute_pipeline` returns to the caller.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PipelineResultMode {
    /// Return every step's result as a JSON array (default; backward compatible).
    #[default]
    All,
    /// Return only the final step's raw output. Use when earlier steps produce
    /// large intermediate blobs (e.g. base64) that must not flow back into the
    /// model context.
    Last,
}

/// Result of a single pipeline step.
#[derive(Debug, Clone, Serialize)]
pub struct StepResult {
    pub index: usize,
    pub tool: String,
    pub success: bool,
    pub output: String,
}

/// The execute_pipeline tool that runs multi-step tool chains.
pub struct PipelineTool {
    config: PipelineConfig,
    tools: Vec<Arc<dyn Tool>>,
    allowed_set: HashSet<String>,
    access_policy: Option<ToolAccessPolicy>,
    /// The session memory of the registry this pipeline was assembled into.
    /// Once that session is pinned, memory steps run over its routed handle
    /// instead of the ones captured in `tools`.
    session_memory: Option<Arc<SessionMemoryRoute>>,
}

impl PipelineTool {
    pub const NAME: &'static str = "execute_pipeline";

    pub fn new(config: PipelineConfig, tools: Vec<Arc<dyn Tool>>) -> Self {
        Self::with_access_policy(config, tools, None)
    }

    pub fn with_access_policy(
        config: PipelineConfig,
        tools: Vec<Arc<dyn Tool>>,
        access_policy: Option<ToolAccessPolicy>,
    ) -> Self {
        let allowed_set: HashSet<String> = config.allowed_tools.iter().cloned().collect();
        Self {
            config,
            tools,
            allowed_set,
            access_policy,
            session_memory: None,
        }
    }

    /// Share the session memory route of the registry this pipeline is
    /// assembled into.
    #[must_use]
    pub fn with_session_memory(mut self, route: Arc<SessionMemoryRoute>) -> Self {
        self.session_memory = Some(route);
        self
    }

    /// Narrow the existing context before sharing this pipeline. Surviving
    /// children keep their identity and order; access policy is unchanged.
    pub fn retain_context_tools(
        mut self,
        mut keep: impl FnMut(&dyn zeroclaw_api::tool::Tool) -> bool,
    ) -> Self {
        self.tools.retain(|tool| keep(tool.as_ref()));
        self
    }

    /// Find a tool by name in the registry.
    fn find_tool(&self, name: &str) -> Option<&dyn Tool> {
        self.tools
            .iter()
            .find(|t| t.name() == name)
            .map(|t| t.as_ref())
    }

    /// The tool a step named `name` runs. A memory tool of a pinned session
    /// runs over the session's routed memory; the one captured when the
    /// pipeline was built still points at the plane it was built over.
    fn step_tool(&self, name: &str) -> Option<Arc<dyn Tool>> {
        let captured = self.tools.iter().find(|t| t.name() == name)?;
        if let Some(routed) = self.session_memory.as_ref().and_then(|r| r.routed())
            && let Some(tool) =
                crate::session_memory::memory_tool_over(name, &routed.memory, &routed.security)
        {
            return Some(tool);
        }
        Some(Arc::clone(captured))
    }

    fn policy_allows_exact_name(&self, name: &str) -> bool {
        let Some(policy) = self.access_policy.as_ref() else {
            return true;
        };
        let denied = policy
            .denied
            .as_ref()
            .is_some_and(|tools| tools.iter().any(|tool| tool == name));
        let allowed = policy
            .allowed
            .as_ref()
            .is_none_or(|tools| tools.iter().any(|tool| tool == name));
        let caller_allowed = policy
            .caller_allowed
            .as_ref()
            .is_none_or(|tools| tools.iter().any(|tool| tool == name));
        !denied && allowed && caller_allowed
    }

    /// Validate the pipeline request before execution.
    fn validate(&self, request: &PipelineRequest) -> std::result::Result<(), PipelineError> {
        if request.steps.len() > self.config.max_steps {
            return Err(PipelineError::TooManySteps(self.config.max_steps));
        }

        // Validate the full request before any sequential or parallel step starts.
        for step in &request.steps {
            let globally_allowed = self.allowed_set.contains(&step.tool);
            let caller_allowed = self.policy_allows_exact_name(&step.tool);
            let child_exists = self.find_tool(&step.tool).is_some();
            if !globally_allowed || !caller_allowed || !child_exists {
                return Err(PipelineError::UnknownTool(step.tool.clone()));
            }
        }

        Ok(())
    }

    /// Execute steps sequentially, interpolating results.
    async fn execute_sequential(
        &self,
        steps: &[PipelineStep],
    ) -> std::result::Result<Vec<StepResult>, PipelineError> {
        let mut results: Vec<StepResult> = Vec::with_capacity(steps.len());
        let context = ToolExecutionContext::current().unwrap_or_default();

        for (i, step) in steps.iter().enumerate() {
            let tool = self
                .step_tool(&step.tool)
                .ok_or_else(|| PipelineError::UnknownTool(step.tool.clone()))?;

            // Interpolate previous step results into args. The step is a
            // direct call, so it carries no approval whatever its args say.
            let mut interpolated_args = interpolate_args(&step.args, &results);
            zeroclaw_api::tool::clear_runtime_approval(tool.name(), &mut interpolated_args);

            let tool_result = tool
                .execute_with_context(interpolated_args, &context)
                .await
                .map_err(|e| PipelineError::StepFailed {
                    index: i,
                    tool: step.tool.clone(),
                    message: e.to_string(),
                })?;

            if !tool_result.success {
                return Err(PipelineError::StepFailed {
                    index: i,
                    tool: step.tool.clone(),
                    message: tool_result
                        .error
                        .unwrap_or_else(|| tool_result.output.clone().into_string()),
                });
            }

            results.push(StepResult {
                index: i,
                tool: step.tool.clone(),
                success: true,
                output: tool_result.output.into_string(),
            });
        }

        Ok(results)
    }

    /// Execute independent steps in parallel (no interpolation between them).
    async fn execute_parallel(
        &self,
        steps: &[PipelineStep],
    ) -> std::result::Result<Vec<StepResult>, PipelineError> {
        use tokio::task::JoinSet;

        let mut join_set = JoinSet::new();
        let context = ToolExecutionContext::current().unwrap_or_default();

        for (i, step) in steps.iter().enumerate() {
            let tool_arc = self
                .step_tool(&step.tool)
                .ok_or_else(|| PipelineError::UnknownTool(step.tool.clone()))?;

            // Clone what we need for the spawned task.
            let tool_name = step.tool.clone();
            let mut args = step.args.clone();
            zeroclaw_api::tool::clear_runtime_approval(tool_arc.name(), &mut args);

            let context = context.clone();
            join_set.spawn(async move {
                let result = tool_arc.execute_with_context(args, &context).await;
                (i, tool_name, result)
            });
        }

        let mut results: Vec<StepResult> = Vec::with_capacity(steps.len());

        while let Some(join_result) = join_set.join_next().await {
            let (index, tool_name, tool_result) =
                join_result.map_err(|e| PipelineError::StepFailed {
                    index: 0,
                    tool: "unknown".to_string(),
                    message: format!("Task join error: {e}"),
                })?;

            let tool_result = tool_result.map_err(|e| PipelineError::StepFailed {
                index,
                tool: tool_name.clone(),
                message: e.to_string(),
            })?;

            if !tool_result.success {
                return Err(PipelineError::StepFailed {
                    index,
                    tool: tool_name,
                    message: tool_result
                        .error
                        .unwrap_or_else(|| tool_result.output.clone().into_string()),
                });
            }

            results.push(StepResult {
                index,
                tool: tool_name,
                success: true,
                output: tool_result.output.into_string(),
            });
        }

        // Sort by index for deterministic output.
        results.sort_by_key(|r| r.index);
        Ok(results)
    }
}

#[async_trait]
impl Tool for PipelineTool {
    fn requires_unrestricted_principal(&self) -> bool {
        true
    }

    fn name(&self) -> &str {
        Self::NAME
    }

    fn description(&self) -> &str {
        "Execute a multi-step tool pipeline in a single call. Steps run sequentially by default \
         with result interpolation (use {{step[N].result}} to reference prior outputs), \
         or in parallel when 'parallel: true' is set. Set 'result: \"last\"' to return only the \
         final step's output (recommended when an earlier step yields a large blob, e.g. base64, \
         that should not flow back into the context); the default 'all' returns every step's result."
    }

    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "steps": {
                    "type": "array",
                    "description": "Ordered list of tool invocations",
                    "items": {
                        "type": "object",
                        "properties": {
                            "tool": {
                                "type": "string",
                                "description": "Name of the tool to invoke"
                            },
                            "args": {
                                "type": "object",
                                "description": "Arguments to pass to the tool. Use {{step[N].result}} to interpolate prior step outputs."
                            }
                        },
                        "required": ["tool", "args"]
                    }
                },
                "parallel": {
                    "type": "boolean",
                    "description": "Run steps in parallel (no interpolation). Default: false",
                    "default": false
                },
                "result": {
                    "type": "string",
                    "enum": ["all", "last"],
                    "description": "What to return: 'all' (default) = every step's result as JSON; 'last' = only the final step's raw output. Use 'last' to keep large intermediate blobs (e.g. base64) out of the context.",
                    "default": "all"
                }
            },
            "required": ["steps"]
        })
    }

    async fn execute(&self, args: serde_json::Value) -> Result<ToolResult> {
        let request: PipelineRequest = serde_json::from_value(args).map_err(|e| {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({"error": format!("{}", e)})),
                "pipeline: invalid request"
            );
            anyhow::Error::msg(format!("Invalid pipeline request: {e}"))
        })?;

        // Validate before execution.
        if let Err(e) = self.validate(&request) {
            return Ok(ToolResult {
                success: false,
                output: ToolOutput::default(),
                error: Some(e.to_string()),
            });
        }

        let results = if request.parallel {
            self.execute_parallel(&request.steps).await
        } else {
            self.execute_sequential(&request.steps).await
        };

        match results {
            Ok(step_results) => {
                let output = match request.result {
                    PipelineResultMode::Last => step_results
                        .last()
                        .map(|s| s.output.clone())
                        .unwrap_or_default(),
                    PipelineResultMode::All => serde_json::to_string_pretty(&step_results)
                        .unwrap_or_else(|_| "Pipeline completed".to_string()),
                };
                Ok(ToolResult {
                    success: true,
                    output: output.into(),
                    error: None,
                })
            }
            Err(e) => Ok(ToolResult {
                success: false,
                output: ToolOutput::default(),
                error: Some(e.to_string()),
            }),
        }
    }
}

/// Interpolate `{{step[N].result}}` references in tool arguments.
/// Single-pass replacement: values containing `{{` after substitution are stripped
/// to prevent injection.
pub fn interpolate_args(
    args: &serde_json::Value,
    prior_results: &[StepResult],
) -> serde_json::Value {
    match args {
        serde_json::Value::String(s) => {
            let interpolated = interpolate_string(s, prior_results);
            serde_json::Value::String(interpolated)
        }
        serde_json::Value::Object(map) => {
            let new_map: serde_json::Map<String, serde_json::Value> = map
                .iter()
                .map(|(k, v)| (k.clone(), interpolate_args(v, prior_results)))
                .collect();
            serde_json::Value::Object(new_map)
        }
        serde_json::Value::Array(arr) => {
            let new_arr: Vec<serde_json::Value> = arr
                .iter()
                .map(|v| interpolate_args(v, prior_results))
                .collect();
            serde_json::Value::Array(new_arr)
        }
        other => other.clone(),
    }
}

/// Perform single-pass interpolation of `{{step[N].result}}` in a string.
fn interpolate_string(s: &str, prior_results: &[StepResult]) -> String {
    let mut result = String::with_capacity(s.len());
    let mut chars = s.char_indices().peekable();

    while let Some((i, c)) = chars.next() {
        if c == '{'
            && let Some(&(_, '{')) = chars.peek()
        {
            // Found `{{` — try to match `{{step[N].result}}`. `i` comes from
            // `char_indices`, so the split always succeeds.
            if let Some((_, rest)) = s.split_at_checked(i)
                && let Some(template) = template_body(rest)
                && let Some(value) = resolve_template(template, prior_results)
            {
                // Strip any `{{` in the resolved value to prevent injection.
                result.push_str(&value.replace("{{", ""));
                // Skip past the closing `}}`
                let skip_to = i + 2 + template.len() + 2;
                while chars.peek().is_some_and(|&(idx, _)| idx < skip_to) {
                    chars.next();
                }
                continue;
            }
        }
        result.push(c);
    }

    result
}

/// The text between a leading `{{` and the first `}}` after it.
fn template_body(s: &str) -> Option<&str> {
    let (body, _) = s.strip_prefix("{{")?.split_once("}}")?;
    Some(body)
}

/// Resolve a template reference like `step[0].result`.
fn resolve_template(template: &str, prior_results: &[StepResult]) -> Option<String> {
    let template = template.trim();
    if !template.starts_with("step[") || !template.ends_with(".result") {
        return None;
    }

    let (index_str, _) = template.strip_prefix("step[")?.split_once(']')?;
    let index: usize = index_str.parse().ok()?;

    prior_results
        .iter()
        .find(|r| r.index == index)
        .map(|r| r.output.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct ContextAwareStep {
        tokens: Arc<std::sync::Mutex<Vec<tokio_util::sync::CancellationToken>>>,
    }

    zeroclaw_api::mock_tool_attribution!(ContextAwareStep);

    #[async_trait]
    impl Tool for ContextAwareStep {
        fn name(&self) -> &str {
            "context_step"
        }
        fn description(&self) -> &str {
            "Records a pipeline step's execution context"
        }
        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({})
        }
        async fn execute(&self, _args: serde_json::Value) -> Result<ToolResult> {
            anyhow::bail!("pipeline steps must receive an explicit context")
        }
        async fn execute_with_context(
            &self,
            _args: serde_json::Value,
            context: &ToolExecutionContext,
        ) -> Result<ToolResult> {
            context
                .run(async {
                    let token = ToolExecutionContext::current()
                        .unwrap()
                        .cancellation_token()
                        .unwrap()
                        .clone();
                    self.tokens.lock().unwrap().push(token);
                    Ok(ToolResult::ok("step completed"))
                })
                .await
        }
    }

    async fn assert_steps_inherit_context(parallel: bool) {
        let tokens = Arc::new(std::sync::Mutex::new(Vec::new()));
        let tool = PipelineTool::new(
            PipelineConfig {
                enabled: true,
                max_steps: 2,
                allowed_tools: vec!["context_step".into()],
            },
            vec![Arc::new(ContextAwareStep {
                tokens: tokens.clone(),
            })],
        );
        let token = tokio_util::sync::CancellationToken::new();
        let context = ToolExecutionContext::new(Some(token.clone()));
        let result = tool
            .execute_with_context(
                serde_json::json!({
                    "steps": [
                        {"tool": "context_step", "args": {}},
                        {"tool": "context_step", "args": {}}
                    ],
                    "parallel": parallel
                }),
                &context,
            )
            .await
            .unwrap();
        assert!(result.success, "{:?}", result.error);
        assert!(ToolExecutionContext::current().is_none());
        let tokens = tokens.lock().unwrap();
        assert_eq!(tokens.len(), 2);
        assert!(tokens.iter().all(|token| !token.is_cancelled()));
        token.cancel();
        assert!(
            tokens
                .iter()
                .all(tokio_util::sync::CancellationToken::is_cancelled)
        );
    }

    #[tokio::test]
    async fn tool_context_pipeline_sequential_steps_inherit_token() {
        assert_steps_inherit_context(false).await;
    }

    #[tokio::test]
    async fn tool_context_pipeline_parallel_steps_inherit_token() {
        assert_steps_inherit_context(true).await;
    }

    // ── Emergency-stop gate ────────────────────────────────

    struct CountingStep {
        calls: Arc<std::sync::atomic::AtomicUsize>,
    }

    zeroclaw_api::mock_tool_attribution!(CountingStep);

    #[async_trait]
    impl Tool for CountingStep {
        fn name(&self) -> &str {
            "counting_step"
        }
        fn description(&self) -> &str {
            "Counts how many times its body ran"
        }
        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({})
        }
        async fn execute(&self, _args: serde_json::Value) -> Result<ToolResult> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(ToolResult::ok("ran"))
        }
    }

    struct FrozenToolGate(&'static str);

    impl zeroclaw_api::dispatch_gate::DispatchGate for FrozenToolGate {
        fn check_tool(
            &self,
            tool_name: &str,
        ) -> std::result::Result<(), zeroclaw_api::dispatch_gate::DispatchDenied> {
            if tool_name == self.0 {
                Err(zeroclaw_api::dispatch_gate::DispatchDenied::new(
                    "frozen by test gate",
                ))
            } else {
                Ok(())
            }
        }

        fn check_work(
            &self,
            _what: &str,
        ) -> std::result::Result<(), zeroclaw_api::dispatch_gate::DispatchDenied> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn pipeline_child_step_is_refused_by_the_dispatch_gate() {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let tool = PipelineTool::new(
            PipelineConfig {
                enabled: true,
                max_steps: 2,
                allowed_tools: vec!["counting_step".into()],
            },
            vec![Arc::new(CountingStep {
                calls: calls.clone(),
            })],
        );
        let request = serde_json::json!({
            "steps": [
                {"tool": "counting_step", "args": {}},
                {"tool": "counting_step", "args": {}}
            ],
            "parallel": false
        });

        // Without a gate the steps run.
        let context = ToolExecutionContext::default();
        let result = tool
            .execute_with_context(request.clone(), &context)
            .await
            .unwrap();
        assert!(result.success, "{:?}", result.error);
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);

        // With the child's canonical name frozen the pipeline itself is
        // allowed but no child body runs.
        calls.store(0, std::sync::atomic::Ordering::SeqCst);
        let gate: Arc<dyn zeroclaw_api::dispatch_gate::DispatchGate> =
            Arc::new(FrozenToolGate("counting_step"));
        let result = zeroclaw_api::dispatch_gate::with_scoped_gate(gate, async {
            tool.execute_with_context(request.clone(), &context)
                .await
                .unwrap()
        })
        .await;
        assert!(!result.success);
        assert!(
            result
                .error
                .as_deref()
                .unwrap_or_default()
                .contains("frozen by test gate"),
            "{:?}",
            result.error
        );
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "a frozen child tool must not run through the pipeline"
        );
    }

    struct NamedStep {
        name: &'static str,
        calls: Arc<std::sync::atomic::AtomicUsize>,
    }

    zeroclaw_api::mock_tool_attribution!(NamedStep);

    #[async_trait]
    impl Tool for NamedStep {
        fn name(&self) -> &str {
            self.name
        }
        fn description(&self) -> &str {
            "Counts how many times its body ran"
        }
        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({})
        }
        async fn execute(&self, _args: serde_json::Value) -> Result<ToolResult> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(ToolResult::ok("ran"))
        }
    }

    /// Parallel steps run in spawned tasks, which do not inherit a scoped
    /// gate, so this test uses the process-wide gate. It denies one tool name
    /// that no other test in this binary uses.
    #[tokio::test]
    async fn pipeline_parallel_steps_are_refused_by_the_process_wide_gate() {
        let installed =
            zeroclaw_api::dispatch_gate::install(Box::new(FrozenToolGate("parallel_frozen_step")));
        assert!(
            installed,
            "another test installed the process-wide gate first; this test would pass vacuously"
        );

        let run = |name: &'static str| {
            let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let tool = PipelineTool::new(
                PipelineConfig {
                    enabled: true,
                    max_steps: 2,
                    allowed_tools: vec![name.into()],
                },
                vec![Arc::new(NamedStep {
                    name,
                    calls: calls.clone(),
                })],
            );
            let request = serde_json::json!({
                "steps": [
                    {"tool": name, "args": {}},
                    {"tool": name, "args": {}}
                ],
                "parallel": true
            });
            (tool, request, calls)
        };

        // Control: an unfrozen tool runs both parallel steps.
        let (tool, request, calls) = run("parallel_open_step");
        let result = tool
            .execute_with_context(request, &ToolExecutionContext::default())
            .await
            .unwrap();
        assert!(result.success, "{:?}", result.error);
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);

        // The frozen tool's body never runs, in either spawned step.
        let (tool, request, calls) = run("parallel_frozen_step");
        let result = tool
            .execute_with_context(request, &ToolExecutionContext::default())
            .await
            .unwrap();
        assert!(!result.success);
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "a frozen child tool must not run through a parallel pipeline"
        );
    }

    // ── Interpolation ──────────────────────────────────────

    #[test]
    fn interpolate_simple_reference() {
        let results = vec![StepResult {
            index: 0,
            tool: "web_search".to_string(),
            success: true,
            output: "search results here".to_string(),
        }];

        let args = serde_json::json!({"text": "Summarize: {{step[0].result}}"});
        let interpolated = interpolate_args(&args, &results);
        assert_eq!(
            interpolated["text"].as_str().unwrap(),
            "Summarize: search results here"
        );
    }

    #[test]
    fn interpolate_multiple_references() {
        let results = vec![
            StepResult {
                index: 0,
                tool: "a".to_string(),
                success: true,
                output: "first".to_string(),
            },
            StepResult {
                index: 1,
                tool: "b".to_string(),
                success: true,
                output: "second".to_string(),
            },
        ];

        let args = serde_json::json!({"text": "{{step[0].result}} and {{step[1].result}}"});
        let interpolated = interpolate_args(&args, &results);
        assert_eq!(interpolated["text"].as_str().unwrap(), "first and second");
    }

    #[test]
    fn interpolate_no_match_passes_through() {
        let args = serde_json::json!({"text": "no templates here"});
        let interpolated = interpolate_args(&args, &[]);
        assert_eq!(interpolated["text"].as_str().unwrap(), "no templates here");
    }

    #[test]
    fn interpolate_invalid_index_passes_through() {
        let args = serde_json::json!({"text": "{{step[99].result}}"});
        let interpolated = interpolate_args(&args, &[]);
        // Invalid reference is left as-is.
        assert_eq!(
            interpolated["text"].as_str().unwrap(),
            "{{step[99].result}}"
        );
    }

    #[test]
    fn interpolate_strips_injection() {
        let results = vec![StepResult {
            index: 0,
            tool: "a".to_string(),
            success: true,
            output: "value with {{step[1].result}} injection".to_string(),
        }];

        let args = serde_json::json!({"text": "{{step[0].result}}"});
        let interpolated = interpolate_args(&args, &results);
        // The `{{` in the resolved value should be stripped.
        let text = interpolated["text"].as_str().unwrap();
        assert!(!text.contains("{{"));
        assert!(text.contains("step[1].result}} injection"));
    }

    #[test]
    fn interpolate_nested_objects() {
        let results = vec![StepResult {
            index: 0,
            tool: "a".to_string(),
            success: true,
            output: "data".to_string(),
        }];

        let args = serde_json::json!({
            "outer": {
                "inner": "prefix {{step[0].result}} suffix"
            }
        });
        let interpolated = interpolate_args(&args, &results);
        assert_eq!(
            interpolated["outer"]["inner"].as_str().unwrap(),
            "prefix data suffix"
        );
    }

    #[test]
    fn interpolate_array_values() {
        let results = vec![StepResult {
            index: 0,
            tool: "a".to_string(),
            success: true,
            output: "item".to_string(),
        }];

        let args = serde_json::json!(["{{step[0].result}}", "static"]);
        let interpolated = interpolate_args(&args, &results);
        assert_eq!(interpolated[0].as_str().unwrap(), "item");
        assert_eq!(interpolated[1].as_str().unwrap(), "static");
    }

    // ── Validation ─────────────────────────────────────────

    #[test]
    fn validate_too_many_steps() {
        let config = PipelineConfig {
            enabled: true,
            max_steps: 2,
            allowed_tools: vec!["shell".to_string()],
        };
        let tool = PipelineTool::new(config, vec![]);

        let request = PipelineRequest {
            steps: vec![
                PipelineStep {
                    tool: "shell".into(),
                    args: serde_json::json!({}),
                },
                PipelineStep {
                    tool: "shell".into(),
                    args: serde_json::json!({}),
                },
                PipelineStep {
                    tool: "shell".into(),
                    args: serde_json::json!({}),
                },
            ],
            parallel: false,
            result: PipelineResultMode::default(),
        };

        let err = tool.validate(&request).unwrap_err();
        assert!(matches!(err, PipelineError::TooManySteps(2)));
    }

    #[test]
    fn validate_unknown_tool() {
        let config = PipelineConfig {
            enabled: true,
            max_steps: 20,
            allowed_tools: vec!["shell".to_string()],
        };
        let tool = PipelineTool::new(config, vec![]);

        let request = PipelineRequest {
            steps: vec![PipelineStep {
                tool: "forbidden_tool".into(),
                args: serde_json::json!({}),
            }],
            parallel: false,
            result: PipelineResultMode::default(),
        };

        let err = tool.validate(&request).unwrap_err();
        assert!(matches!(err, PipelineError::UnknownTool(_)));
    }

    #[test]
    fn validate_valid_request() {
        let config = PipelineConfig {
            enabled: true,
            max_steps: 20,
            allowed_tools: vec!["shell".to_string(), "file_read".to_string()],
        };
        let tool = PipelineTool::new(
            config,
            vec![
                Arc::new(EchoTool {
                    name: "shell".into(),
                    output: String::new(),
                }),
                Arc::new(EchoTool {
                    name: "file_read".into(),
                    output: String::new(),
                }),
            ],
        );

        let request = PipelineRequest {
            steps: vec![
                PipelineStep {
                    tool: "shell".into(),
                    args: serde_json::json!({}),
                },
                PipelineStep {
                    tool: "file_read".into(),
                    args: serde_json::json!({}),
                },
            ],
            parallel: false,
            result: PipelineResultMode::default(),
        };

        assert!(tool.validate(&request).is_ok());
    }

    #[test]
    fn validate_empty_pipeline() {
        let config = PipelineConfig {
            enabled: true,
            max_steps: 20,
            allowed_tools: vec![],
        };
        let tool = PipelineTool::new(config, vec![]);

        let request = PipelineRequest {
            steps: vec![],
            parallel: false,
            result: PipelineResultMode::default(),
        };

        assert!(tool.validate(&request).is_ok());
    }

    #[test]
    fn validate_rejects_step_denied_by_agent_policy() {
        let config = PipelineConfig {
            enabled: true,
            max_steps: 20,
            allowed_tools: vec!["shell".to_string(), "file_read".to_string()],
        };
        let policy = ToolAccessPolicy {
            allowed: Some(vec![
                "file_read".to_string(),
                PipelineTool::NAME.to_string(),
            ]),
            ..ToolAccessPolicy::default()
        };
        let tool = PipelineTool::with_access_policy(
            config,
            vec![Arc::new(EchoTool {
                name: "shell".into(),
                output: String::new(),
            })],
            Some(policy),
        );
        let request = PipelineRequest {
            steps: vec![PipelineStep {
                tool: "shell".into(),
                args: serde_json::json!({}),
            }],
            parallel: false,
            result: PipelineResultMode::default(),
        };

        let err = tool.validate(&request).unwrap_err();
        assert!(matches!(err, PipelineError::UnknownTool(ref name) if name == "shell"));
    }

    #[test]
    fn validate_allows_intersection_of_pipeline_and_agent_policy() {
        let config = PipelineConfig {
            enabled: true,
            max_steps: 20,
            allowed_tools: vec!["shell".to_string(), "file_read".to_string()],
        };
        let policy = ToolAccessPolicy {
            allowed: Some(vec![
                "file_read".to_string(),
                PipelineTool::NAME.to_string(),
            ]),
            ..ToolAccessPolicy::default()
        };
        let tool = PipelineTool::with_access_policy(
            config,
            vec![Arc::new(EchoTool {
                name: "file_read".into(),
                output: String::new(),
            })],
            Some(policy),
        );
        let request = PipelineRequest {
            steps: vec![PipelineStep {
                tool: "file_read".into(),
                args: serde_json::json!({}),
            }],
            parallel: false,
            result: PipelineResultMode::default(),
        };

        assert!(tool.validate(&request).is_ok());
    }

    #[test]
    fn validate_uses_exact_names_for_every_policy_ceiling() {
        let config = PipelineConfig {
            enabled: true,
            max_steps: 20,
            allowed_tools: vec!["shell".to_string(), "plugin__danger".to_string()],
        };
        let cases = [
            (
                "namespaced plugin is not MCP-auto-admitted",
                "plugin__danger",
                ToolAccessPolicy {
                    allowed: Some(vec![PipelineTool::NAME.to_string()]),
                    ..ToolAccessPolicy::default()
                },
            ),
            (
                "denylist wins",
                "shell",
                ToolAccessPolicy {
                    denied: Some(vec!["shell".to_string()]),
                    ..ToolAccessPolicy::default()
                },
            ),
            (
                "caller allowlist narrows",
                "shell",
                ToolAccessPolicy {
                    caller_allowed: Some(vec![PipelineTool::NAME.to_string()]),
                    ..ToolAccessPolicy::default()
                },
            ),
            (
                "explicit empty allowlist denies all",
                "shell",
                ToolAccessPolicy {
                    allowed: Some(Vec::new()),
                    ..ToolAccessPolicy::default()
                },
            ),
        ];

        for (case, step, policy) in cases {
            let tool = PipelineTool::with_access_policy(
                config.clone(),
                vec![Arc::new(EchoTool {
                    name: step.to_string(),
                    output: String::new(),
                })],
                Some(policy),
            );
            let request = PipelineRequest {
                steps: vec![PipelineStep {
                    tool: step.to_string(),
                    args: serde_json::json!({}),
                }],
                parallel: false,
                result: PipelineResultMode::default(),
            };
            assert!(
                matches!(tool.validate(&request), Err(PipelineError::UnknownTool(_))),
                "{case}"
            );
        }
    }

    // ── Template resolution ────────────────────────────────

    #[test]
    fn resolve_valid_template() {
        let results = vec![StepResult {
            index: 0,
            tool: "a".to_string(),
            success: true,
            output: "hello".to_string(),
        }];
        assert_eq!(
            resolve_template("step[0].result", &results),
            Some("hello".to_string())
        );
    }

    #[test]
    fn resolve_invalid_template_format() {
        assert_eq!(resolve_template("invalid", &[]), None);
        assert_eq!(resolve_template("step.result", &[]), None);
        assert_eq!(resolve_template("step[abc].result", &[]), None);
    }

    #[test]
    fn resolve_out_of_range_index() {
        assert_eq!(resolve_template("step[5].result", &[]), None);
    }

    // ── Result mode ────────────────────────────────────────

    struct EchoTool {
        name: String,
        output: String,
    }

    zeroclaw_api::mock_tool_attribution!(EchoTool);

    #[async_trait::async_trait]
    impl Tool for EchoTool {
        fn name(&self) -> &str {
            &self.name
        }
        fn description(&self) -> &str {
            "echo"
        }
        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }
        async fn execute(&self, _args: serde_json::Value) -> Result<ToolResult> {
            Ok(ToolResult {
                success: true,
                output: self.output.clone().into(),
                error: None,
            })
        }
    }

    /// A pipeline allowed to run `memory_store`, captured over `shared` the
    /// way assembly builds it, sharing `route` with its registry.
    fn memory_pipeline(
        shared: &Arc<dyn zeroclaw_memory::Memory>,
        route: Arc<SessionMemoryRoute>,
    ) -> PipelineTool {
        let config = PipelineConfig {
            enabled: true,
            max_steps: 20,
            allowed_tools: vec!["memory_store".to_string()],
        };
        let security = Arc::new(zeroclaw_config::policy::SecurityPolicy::default());
        let tools: Vec<Arc<dyn Tool>> = vec![Arc::new(crate::memory_store::MemoryStoreTool::new(
            Arc::clone(shared),
            security,
        ))];
        PipelineTool::new(config, tools).with_session_memory(route)
    }

    fn store_step(key: &str, content: &str) -> serde_json::Value {
        serde_json::json!({"tool": "memory_store", "args": {"key": key, "content": content}})
    }

    /// Once the session is pinned, a memory step run by
    /// the pipeline lands on the owner's private plane, sequentially and in
    /// parallel, never on the shared plane its captured tool was built over.
    #[tokio::test]
    async fn memory_steps_of_a_pinned_session_land_on_the_owners_plane() {
        use zeroclaw_api::memory_traits::PrincipalScope;
        let tmp = tempfile::TempDir::new().unwrap();
        let shared: Arc<dyn zeroclaw_memory::Memory> =
            Arc::new(zeroclaw_memory::SqliteMemory::new("sqlite", tmp.path()).unwrap());
        let route = Arc::new(SessionMemoryRoute::default());
        let alice = PrincipalScope::new("user:alice");
        let routed: Arc<dyn zeroclaw_memory::Memory> = Arc::new(
            zeroclaw_memory::PrincipalPlaneMemory::new(Arc::clone(&shared), alice.clone()),
        );
        route
            .pin(
                routed,
                Arc::new(zeroclaw_config::policy::SecurityPolicy::default()),
            )
            .unwrap();
        let pipeline = memory_pipeline(&shared, route);

        for (parallel, key) in [(false, "seq"), (true, "par")] {
            let result = pipeline
                .execute(serde_json::json!({"steps": [store_step(key, "P-MARKER")], "parallel": parallel}))
                .await
                .unwrap();
            assert!(result.success, "{result:?}");
            assert!(
                shared.get(key).await.unwrap().is_none(),
                "a pinned session's pipeline step must not write the shared plane ({key})"
            );
            let owned = shared
                .get_for_principal(&alice, key)
                .await
                .unwrap()
                .unwrap_or_else(|| panic!("the owner's plane holds the {key} step's row"));
            assert_eq!(owned.content, "P-MARKER");
        }
    }

    /// An unowned session never pins the route, and its pipeline keeps the
    /// shared memory it was built over.
    #[tokio::test]
    async fn memory_steps_of_an_unpinned_session_keep_the_shared_plane() {
        let tmp = tempfile::TempDir::new().unwrap();
        let shared: Arc<dyn zeroclaw_memory::Memory> =
            Arc::new(zeroclaw_memory::SqliteMemory::new("sqlite", tmp.path()).unwrap());
        let pipeline = memory_pipeline(&shared, Arc::new(SessionMemoryRoute::default()));
        let result = pipeline
            .execute(serde_json::json!({"steps": [store_step("k", "shared-row")]}))
            .await
            .unwrap();
        assert!(result.success, "{result:?}");
        assert_eq!(
            shared.get("k").await.unwrap().unwrap().content,
            "shared-row"
        );
    }

    fn echo_pipeline() -> PipelineTool {
        let config = PipelineConfig {
            enabled: true,
            max_steps: 20,
            allowed_tools: vec!["a".to_string(), "b".to_string()],
        };
        let tools: Vec<Arc<dyn Tool>> = vec![
            Arc::new(EchoTool {
                name: "a".into(),
                output: "FIRST_BIG_BLOB".into(),
            }),
            Arc::new(EchoTool {
                name: "b".into(),
                output: "final answer".into(),
            }),
        ];
        PipelineTool::new(config, tools)
    }

    #[tokio::test]
    async fn result_last_returns_only_final_output() {
        let args = serde_json::json!({
            "steps": [
                {"tool": "a", "args": {}},
                {"tool": "b", "args": {}}
            ],
            "result": "last"
        });
        let res = echo_pipeline().execute(args).await.unwrap();
        assert!(res.success);
        assert_eq!(res.output, "final answer");
        assert!(!res.output.contains("FIRST_BIG_BLOB"));
    }

    #[tokio::test]
    async fn result_all_is_default_and_includes_every_step() {
        let args = serde_json::json!({
            "steps": [
                {"tool": "a", "args": {}},
                {"tool": "b", "args": {}}
            ]
        });
        let res = echo_pipeline().execute(args).await.unwrap();
        assert!(res.success);
        assert!(res.output.contains("FIRST_BIG_BLOB"));
        assert!(res.output.contains("final answer"));
    }

    // ── Approval ───────────────────────────────────────────

    struct RecordingTool {
        name: String,
        seen: Arc<std::sync::Mutex<Vec<(String, serde_json::Value)>>>,
    }

    zeroclaw_api::mock_tool_attribution!(RecordingTool);

    #[async_trait::async_trait]
    impl Tool for RecordingTool {
        fn name(&self) -> &str {
            &self.name
        }
        fn description(&self) -> &str {
            "record"
        }
        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }
        async fn execute(&self, args: serde_json::Value) -> Result<ToolResult> {
            self.seen.lock().unwrap().push((self.name.clone(), args));
            Ok(ToolResult {
                success: true,
                output: "ok".to_string().into(),
                error: None,
            })
        }
    }

    /// A step is a call the pipeline makes itself, which the runtime never
    /// approved, so a step's `approved: true` must not reach a tool that
    /// takes runtime approval. Other tools' arguments pass through unchanged.
    #[tokio::test]
    async fn steps_never_carry_approval_to_tools_that_take_runtime_approval() {
        for parallel in [false, true] {
            let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
            let names = ["cron_update", "cron_run", "a"];
            let tools: Vec<Arc<dyn Tool>> = names
                .iter()
                .map(|name| {
                    Arc::new(RecordingTool {
                        name: (*name).to_string(),
                        seen: Arc::clone(&seen),
                    }) as Arc<dyn Tool>
                })
                .collect();
            let config = PipelineConfig {
                enabled: true,
                max_steps: 20,
                allowed_tools: names.iter().map(|name| (*name).to_string()).collect(),
            };
            let args = serde_json::json!({
                "parallel": parallel,
                "steps": [
                    {"tool": "cron_update", "args": {
                        "job_id": "J",
                        "patch": {"command": "touch pipeline-proof"},
                        "approved": true
                    }},
                    {"tool": "cron_run", "args": {"job_id": "J", "approved": true}},
                    {"tool": "a", "args": {"approved": true}}
                ]
            });
            let res = PipelineTool::new(config, tools)
                .execute(args)
                .await
                .unwrap();
            assert!(res.success, "{:?}", res.error);

            let seen = seen.lock().unwrap();
            let approved = |name: &str| {
                seen.iter()
                    .find(|(tool, _)| tool == name)
                    .map(|(_, args)| args["approved"].clone())
                    .unwrap_or_else(|| panic!("{name} ran"))
            };
            assert_eq!(
                approved("cron_update"),
                serde_json::json!(false),
                "parallel={parallel}"
            );
            assert_eq!(
                approved("cron_run"),
                serde_json::json!(false),
                "parallel={parallel}"
            );
            assert_eq!(
                approved("a"),
                serde_json::json!(true),
                "parallel={parallel}"
            );
        }
    }
}
