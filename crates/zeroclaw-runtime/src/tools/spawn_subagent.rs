//! Agent-loop tool that spawns an ephemeral SubAgent inheriting the
//! parent's identity, security policy, and memory allowlist, runs a
//! focused prompt, and returns the response. Cron's `JobType::Agent`
//! dispatch is the other SubAgent spawn site; both funnel through

use crate::agent::loop_::AgentRunOverrides;
use crate::live_config_authority::AgentExecutionCapability;
use crate::security::SecurityPolicy;
use crate::security::policy::ToolOperation;
use crate::subagent::{SubAgentOverrides, SubAgentSpawn};
use anyhow::Result;
use async_trait::async_trait;
use serde_json::json;
use std::sync::Arc;
use zeroclaw_api::tool::{Tool, ToolOutput, ToolResult};
use zeroclaw_config::schema::Config;
use zeroclaw_log::scope;

/// Spawn an ephemeral SubAgent that inherits the parent agent's
/// identity and runs a focused prompt under the same alias.
pub struct SpawnSubagentTool {
    config: Arc<Config>,
    parent_alias: String,
    security: Arc<SecurityPolicy>,
    /// `true` when this tool is registered inside a run that is itself
    /// a SubAgent. Triggers a depth-1 cap refusal in `execute` before
    /// any spawn work happens. Set by the agent loop from
    /// `AgentRunOverrides.is_subagent` at registry construction time.
    is_subagent_caller: bool,
    /// Tool names the child run may be offered, published by whoever built
    /// this instance for a delegated target.
    ///
    /// `None` is a top-level caller: there is no ceiling to carry, and the
    /// child is assembled from its own configuration as before. `Some` is a
    /// bounded target, and the cell is filled once the caller's registry has
    /// actually been sealed - which happens after this tool is constructed,
    /// hence the late handle rather than a value. A `Some` that is still
    /// empty when the tool runs is a wiring failure, and refusing is the only
    /// safe reading: an unpublished ceiling is not an absent one.
    caller_ceiling: Option<Arc<std::sync::OnceLock<Vec<String>>>>,
    /// The capabilities and principal the parent turn was built from. When
    /// bound, the child runs through them, so it uses the parent's provider,
    /// memory and supplied tools and resolves for the same principal. Empty
    /// only for a registry no capability entry point bound, which keeps the
    /// config-backed child run.
    capabilities: crate::composition::CapabilitySlot,
    execution_capability: Option<AgentExecutionCapability>,
    /// The session memory of the registry this tool was assembled into. Once
    /// that session is pinned to its owner's private plane, the child runs
    /// over the same routed memory instead of building the agent's shared
    /// memory for itself.
    session_memory: Option<Arc<zeroclaw_tools::session_memory::SessionMemoryRoute>>,
}

impl SpawnSubagentTool {
    /// Canonical tool name. Referenced by `REENTRANT_AGENT_TOOLS` so a
    /// rename cannot desync the two.
    pub const NAME: &'static str = "spawn_subagent";

    pub fn new(
        config: Arc<Config>,
        parent_alias: impl Into<String>,
        security: Arc<SecurityPolicy>,
    ) -> Self {
        Self {
            config,
            parent_alias: parent_alias.into(),
            security,
            is_subagent_caller: false,
            caller_ceiling: None,
            capabilities: Arc::new(std::sync::OnceLock::new()),
            execution_capability: None,
            session_memory: None,
        }
    }

    /// Bind the ceiling a delegated child must stay within.
    #[must_use]
    pub fn with_caller_ceiling(
        mut self,
        ceiling: Option<Arc<std::sync::OnceLock<Vec<String>>>>,
    ) -> Self {
        self.caller_ceiling = ceiling;
        self
    }

    /// The ceiling this instance was built with, for tests that pin which
    /// registry handed it over.
    #[cfg(test)]
    pub(crate) fn caller_ceiling_for_test(&self) -> Option<&Arc<std::sync::OnceLock<Vec<String>>>> {
        self.caller_ceiling.as_ref()
    }

    /// Share the session memory route of the registry this tool is assembled
    /// into.
    #[must_use]
    pub fn with_session_memory(
        mut self,
        route: Arc<zeroclaw_tools::session_memory::SessionMemoryRoute>,
    ) -> Self {
        self.session_memory = Some(route);
        self
    }

    /// The memory a child of this tool's session runs over: the session's
    /// routed memory once it is pinned, or `None` for an unowned session, in
    /// which case the child builds the agent's memory as before.
    fn child_memory(&self) -> Option<Arc<dyn zeroclaw_memory::Memory>> {
        self.session_memory
            .as_ref()
            .and_then(|route| route.routed())
            .map(|routed| Arc::clone(&routed.memory))
    }

    /// Run children through `capabilities` for `principal`. The first
    /// binding wins.
    #[must_use]
    pub fn with_capabilities(
        self,
        capabilities: crate::composition::RuntimeCapabilities,
        principal: Option<zeroclaw_api::principal::PrincipalId>,
    ) -> Self {
        let _ = self
            .capabilities
            .set(crate::composition::BoundCapabilities {
                capabilities,
                principal,
            });
        self
    }

    /// The slot this tool reads its capabilities from, for the registry that
    /// builds it to hand to the owning entry point.
    pub(crate) fn capabilities_slot(&self) -> crate::composition::CapabilitySlot {
        Arc::clone(&self.capabilities)
    }

    /// Mark this tool instance as belonging to a SubAgent's tool
    /// registry. Triggers the depth-1 refusal on `execute`. The agent
    /// loop sets this from `AgentRunOverrides.is_subagent`.
    #[must_use]
    pub fn with_subagent_caller(mut self, is_subagent_caller: bool) -> Self {
        self.is_subagent_caller = is_subagent_caller;
        self
    }

    pub fn with_execution_capability(
        mut self,
        capability: Option<AgentExecutionCapability>,
    ) -> Self {
        self.execution_capability = capability;
        self
    }
}

/// Overrides for the child run this tool starts.
///
/// The child inherits the parent's security policy and, when the parent turn is
/// a headless SOP step, that step's tool scope. Spawning a child is not a way
/// out of the step's capability boundary: without this the child would rebuild
/// the agent's full surface, including tools the step denies and the SOP control
/// tools every step turn drops. The scope is carried, not resolved here — the
/// child re-resolves it against its own registry, so a differently assembled
/// child registry is narrowed by the same contract.
fn child_run_overrides(
    policy: Arc<SecurityPolicy>,
    memory: Option<Arc<dyn zeroclaw_memory::Memory>>,
) -> AgentRunOverrides {
    AgentRunOverrides {
        security: Some(policy),
        // A pinned session's child stays on its owner's plane. `None` only for
        // an unowned session, whose child builds the agent's shared memory.
        memory,
        is_subagent: true,
        // Sub-turn origin already skips memory injection; explicit for
        // the same future-proofing reason as `is_subagent` above.
        suppress_memory_inject: true,
        // Subagents keep a live memory backend and the memory tools; only
        // the injected context preamble is suppressed above.
        memory_free: false,
        suppress_memory_auto_save: false,
        // Subagent runs are short-lived; no cross-turn reuse contract,
        // so the per-call `connect_all` path inside `agent::run` is
        // the correct choice. The daemon heartbeat worker is the
        // only `mcp_registry` supplier.
        mcp_registry: None,
        execution_capability: None,
        execution_admission: None,
        sop_step_scope: crate::sop::active_scope::active_headless_step_scope(),
        // Not yet propagated: a sub-turn spawned by an internally
        // initiated parent (e.g. a cron turn delegating) loses the
        // parent's initiating principal here. Inheritance semantics for
        // nested dispatch belong to the reply-provenance slice of the
        // internal-turn contract; until then absence is explicit.
        internal_principal: None,
    }
}

/// Resolve the wall-clock timeout for an ephemeral subagent run using the exact
/// same hierarchy as `delegate`'s agentic loop:
/// 1. the parent agent's `runtime_profile.agentic_timeout_secs` if explicitly set,
/// 2. otherwise `config.delegate.agentic_timeout_secs` (default 300s).
fn resolve_subagent_timeout_secs(config: &Config, parent_alias: &str) -> u64 {
    config
        .runtime_profile_for_agent(parent_alias)
        .and_then(|profile| profile.agentic_timeout_secs)
        .unwrap_or(config.delegate.agentic_timeout_secs)
        .max(1)
}

async fn run_with_subagent_timeout<F>(
    run_future: F,
    parent_alias: &str,
    timeout_secs: u64,
) -> Result<String>
where
    F: std::future::Future<Output = Result<String>>,
{
    match tokio::time::timeout(std::time::Duration::from_secs(timeout_secs), run_future).await {
        Ok(res) => res,
        Err(_) => {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Timeout)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({
                        "parent_alias": parent_alias,
                        "timeout_secs": timeout_secs,
                    })),
                "spawn_subagent: subagent execution timed out"
            );
            Err(anyhow::Error::msg(format!(
                "subagent timed out after {timeout_secs}s"
            )))
        }
    }
}

#[cfg(test)]
tokio::task_local! {
    /// Test-only: records the memory each child run is started with, so a
    /// regression can observe what an assembled registry hands the child
    /// without running a model.
    pub(crate) static CHILD_MEMORY_SINK:
        Arc<std::sync::Mutex<Option<Option<Arc<dyn zeroclaw_memory::Memory>>>>>;
}

#[async_trait]
impl Tool for SpawnSubagentTool {
    #[cfg(test)]
    fn as_any(&self) -> Option<&dyn std::any::Any> {
        Some(self)
    }

    fn requires_unrestricted_principal(&self) -> bool {
        true
    }

    fn name(&self) -> &str {
        Self::NAME
    }

    fn description(&self) -> &str {
        "Spawn an ephemeral SubAgent that inherits this agent's identity, \
         security policy, and memory allowlist. The SubAgent runs the supplied \
         prompt to completion under the parent's permissions envelope and \
         returns its response. Use for focused subtasks (research lookup, \
         multi-step reasoning, etc.) that should not pollute this agent's main \
         conversation history. Cost-aware: each SubAgent run is a full agent \
         loop and consumes provider tokens."
    }

    fn parameters_schema(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "prompt": {
                    "type": "string",
                    "description": "The task or question for the SubAgent. Be specific and self-contained — the SubAgent does not see this conversation's history."
                }
            },
            "required": ["prompt"]
        })
    }

    async fn execute(&self, args: serde_json::Value) -> Result<ToolResult> {
        // Depth-1 cap: a SubAgent may not spawn its own subagents.
        // The caller-side flag is set at registry construction time
        // from `AgentRunOverrides.is_subagent`, so the refusal fires
        // before any spawn work and before the risk_profile gate.
        if self.is_subagent_caller {
            return Ok(ToolResult {
                success: false,
                output: ToolOutput::default(),
                error: Some(
                    "spawn_subagent: a subagent may not spawn its own subagents (depth-1 cap)"
                        .into(),
                ),
            });
        }

        let execution_admission = match self
            .execution_capability
            .as_ref()
            .map(|capability| capability.admit(&self.parent_alias))
            .transpose()
        {
            Ok(admission) => admission,
            Err(error) => {
                return Ok(ToolResult {
                    success: false,
                    output: ToolOutput::default(),
                    error: Some(format!("subagent admission failed: {error}")),
                });
            }
        };
        let config = execution_admission
            .as_ref()
            .map(|admission| admission.config())
            .unwrap_or_else(|| Arc::clone(&self.config));
        let risk_profile = config.risk_profile_for_agent(&self.parent_alias);
        if let Some(rp) = risk_profile {
            let excluded = rp.excluded_tools.iter().any(|t| t == "spawn_subagent");
            let allowed_when_listed = rp
                .effective_allowed_tools()
                .is_none_or(|tools| tools.iter().any(|t| t == "spawn_subagent"));
            if excluded || !allowed_when_listed {
                return Ok(ToolResult {
                    success: false,
                    output: ToolOutput::default(),
                    error: Some(format!(
                        "spawn_subagent: refused — agent '{}' risk_profile does not list spawn_subagent in allowed_tools",
                        self.parent_alias
                    )),
                });
            }
        }

        // Argument validation surfaces as a structured `ToolResult`
        // failure (matching the unknown-parent and run-failure shapes
        // below) so the agent loop receives a uniform "tool reported
        // failure" signal regardless of which step rejected the call.
        let prompt = match args
            .get("prompt")
            .and_then(|value| value.as_str())
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            Some(p) => p.to_string(),
            None => {
                return Ok(ToolResult {
                    success: false,
                    output: ToolOutput::default(),
                    error: Some("Missing or empty 'prompt' parameter".into()),
                });
            }
        };

        if let Err(error) = self
            .security
            .enforce_tool_operation(ToolOperation::Act, Self::NAME)
        {
            return Ok(ToolResult {
                success: false,
                output: ToolOutput::default(),
                error: Some(error),
            });
        }

        let subagent_ctx = match SubAgentSpawn::for_agent_with_policy(
            &config,
            &self.parent_alias,
            Arc::clone(&self.security),
        )
        .and_then(|spawn| spawn.build(SubAgentOverrides::default()))
        {
            Ok(ctx) => ctx,
            Err(e) => {
                return Ok(ToolResult {
                    success: false,
                    output: ToolOutput::default(),
                    error: Some(format!("subagent spawn failed: {e:#}")),
                });
            }
        };

        let run_id = uuid::Uuid::new_v4().to_string();

        let temperature: Option<f64> = config
            .model_provider_for_agent(&self.parent_alias)
            .and_then(|e| e.temperature);
        let session_path = std::path::PathBuf::from(format!("subagent-{run_id}"));

        let mut run_overrides =
            child_run_overrides(subagent_ctx.policy.clone(), self.child_memory());
        run_overrides.execution_admission = execution_admission.clone();
        #[cfg(test)]
        let _ = CHILD_MEMORY_SINK.try_with(|sink| {
            *sink.lock().unwrap() = Some(run_overrides.memory.clone());
        });
        let parent_alias = subagent_ctx.parent_alias.clone();

        // Carry the ceiling into the child's own assembly. `agent::run`
        // threads this into `ScopedAssembly::caller_allowed`, which only ever
        // narrows and reaches the built-in filter, the MCP access policy and
        // the post-assembly registrations alike. Without it the child is
        // rebuilt from the target's own profile and recovers whatever the
        // delegation was supposed to have taken away. Resolved before the
        // supervision row exists: a refusal after it would leave that row
        // `Running` until the process restarts.
        let allowed_tools = match self.caller_ceiling.as_ref() {
            None => None,
            Some(cell) => match cell.get() {
                Some(names) => Some(names.clone()),
                None => {
                    return Ok(ToolResult {
                        success: false,
                        output: ToolOutput::default(),
                        error: Some(crate::i18n::get_required_cli_string(
                            "bounded-ceiling-spawn-unpublished",
                        )),
                    });
                }
            },
        };

        let cp_task_id = run_id.clone();
        if let Some(cp) = crate::control_plane::control_plane() {
            let _ = cp
                .store
                .create(crate::control_plane::TaskRecord {
                    id: cp_task_id.clone(),
                    kind: crate::control_plane::TaskKind::Subagent,
                    agent: self.parent_alias.clone(),
                    status: crate::control_plane::TaskStatus::Running,
                    owner_pid: std::process::id(),
                    owner_boot_id: cp.boot_id.clone(),
                    heartbeat_at: None,
                    depth: u32::from(self.is_subagent_caller),
                    parent_id: None,
                    originator_route: None,
                    originator_chain: Vec::new(),
                    delivered: false,
                    idem_key: None,
                    principal_id: None,
                    started_at: chrono::Utc::now().to_rfc3339(),
                    finished_at: None,
                })
                .await;
        }

        // A bound parent passes its capabilities and principal to the child,
        // so the child cannot reach a provider or memory store the parent's
        // sources would not have returned. Bound execution with the same
        // configurable agentic timeout hierarchy used by `delegate`:
        // agent runtime profile `agentic_timeout_secs` -> `[delegate].agentic_timeout_secs`.
        let bound = self.capabilities.get().cloned();
        let config = (*config).clone();
        let timeout_secs = resolve_subagent_timeout_secs(&config, &self.parent_alias);
        let run_future = Box::pin(scope!(
            agent_alias: parent_alias,
            session_key: run_id,
            =>
            async {
                match bound {
                    Some(bound) => {
                        crate::agent::run_with_capabilities(
                            config,
                            bound.capabilities,
                            bound.principal,
                            &self.parent_alias,
                            Some(prompt),
                            None,
                            None,
                            temperature,
                            vec![],
                            false,
                            Some(session_path),
                            allowed_tools,
                            zeroclaw_api::ingress::TurnOrigin::SubTurn,
                            run_overrides,
                        )
                        .await
                    }
                    None => {
                        crate::agent::run(
                            config,
                            &self.parent_alias,
                            Some(prompt),
                            None,
                            None,
                            temperature,
                            vec![],
                            false,
                            Some(session_path),
                            allowed_tools,
                            zeroclaw_api::ingress::TurnOrigin::SubTurn,
                            run_overrides,
                        )
                        .await
                    }
                }
            }
        ));
        let run_result =
            run_with_subagent_timeout(run_future, &self.parent_alias, timeout_secs).await;

        // EPIC-A supervision: mirror the subagent's terminal state into the control-plane.
        if let Some(cp) = crate::control_plane::control_plane() {
            let (status, output, error) = match &run_result {
                Ok(resp) => (
                    crate::control_plane::TaskStatus::Completed,
                    Some(resp.clone()),
                    None,
                ),
                Err(e) => (
                    crate::control_plane::TaskStatus::Failed,
                    None,
                    Some(format!("subagent run failed: {e}")),
                ),
            };
            let _ = cp
                .store
                .update_status(&cp_task_id, status, output, error)
                .await;
        }

        match run_result {
            Ok(response) => Ok(ToolResult {
                success: true,
                output: if response.trim().is_empty() {
                    "subagent completed without output".to_string().into()
                } else {
                    response.into()
                },
                error: None,
            }),
            Err(e) => Ok(ToolResult {
                success: false,
                output: ToolOutput::default(),
                error: Some(format!("subagent run failed: {e}")),
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zeroclaw_config::schema::{AliasedAgentConfig, Config, RiskProfileConfig};

    fn config_with_agent(alias: &str) -> Config {
        let mut config = Config::default();
        config
            .risk_profiles
            .insert("default".to_string(), RiskProfileConfig::default());
        config.agents.insert(
            alias.to_string(),
            AliasedAgentConfig {
                risk_profile: "default".into(),
                ..AliasedAgentConfig::default()
            },
        );
        config
    }

    /// A bound spawn tool runs its child through the bound provider and
    /// memory sources for the bound principal. The configured endpoint is
    /// unroutable, so a child built from config could not answer.
    #[tokio::test]
    async fn a_bound_spawn_runs_the_child_on_the_bound_capabilities() {
        use crate::composition::test_support::{
            NoTools, RecordingMemory, RecordingProviders, STUB_REPLY, recording_capabilities,
        };
        use zeroclaw_config::schema::{ModelProviderConfig, OpenAIModelProviderConfig};

        let tmp = tempfile::TempDir::new().unwrap();
        let mut config = config_with_agent("alpha");
        config.data_dir = tmp.path().join("data");
        config.config_path = tmp.path().join("config.toml");
        config.memory.backend = "none".to_string();
        config.providers.models.openai.insert(
            "alpha".to_string(),
            OpenAIModelProviderConfig {
                base: ModelProviderConfig {
                    model: Some("gpt-4o-mini".to_string()),
                    uri: Some("http://127.0.0.1:9".to_string()),
                    ..ModelProviderConfig::default()
                },
            },
        );
        if let Some(agent) = config.agents.get_mut("alpha") {
            agent.model_provider = "openai.alpha".into();
        }
        let security =
            Arc::new(SecurityPolicy::for_agent(&config, "alpha").expect("alpha has a policy"));
        let providers = Arc::new(RecordingProviders::default());
        let memory = Arc::new(RecordingMemory::default());
        let principal =
            zeroclaw_api::principal::PrincipalId::for_oidc("https://issuer.example", "subject-p");
        let tool = SpawnSubagentTool::new(Arc::new(config), "alpha", security).with_capabilities(
            recording_capabilities(
                Arc::clone(&providers),
                Arc::clone(&memory),
                Arc::new(NoTools),
            ),
            Some(principal.clone()),
        );

        let result = tool
            .execute(json!({ "prompt": "Summarize this private task" }))
            .await
            .expect("execute returns a result");

        assert!(result.success, "child failed: {:?}", result.error);
        assert!(result.output.contains(STUB_REPLY));
        let seen = providers.seen.lock();
        assert_eq!(seen.len(), 1, "{seen:?}");
        assert_eq!(seen[0].agent_alias, "alpha");
        assert_eq!(seen[0].principal, Some(principal));
        assert!(memory.agents.lock().iter().any(|alias| alias == "alpha"));
    }

    #[tokio::test]
    async fn closed_authority_rejects_subagent_before_construction() {
        let config = config_with_agent("alpha");
        let authority = crate::LiveConfigAuthority::new(config.clone());
        let tool = SpawnSubagentTool::new(
            Arc::new(config),
            "alpha",
            Arc::new(SecurityPolicy::default()),
        )
        .with_execution_capability(Some(authority.execution_capability()));
        authority.close_agent_lifecycle();

        let result = tool.execute(json!({"prompt": "hello"})).await.unwrap();
        assert!(!result.success);
        assert!(
            result
                .error
                .unwrap()
                .contains("lifecycle generation is closing")
        );
        assert_eq!(authority.agent_lifecycle().active_turn_count("alpha"), 0);
    }

    #[tokio::test]
    async fn empty_or_missing_prompt_is_rejected() {
        let tool = SpawnSubagentTool::new(
            Arc::new(config_with_agent("alpha")),
            "alpha",
            Arc::new(SecurityPolicy::default()),
        );
        for args in [json!({}), json!({ "prompt": "   " })] {
            let result = tool
                .execute(args)
                .await
                .expect("execute returns Ok with structured failure");
            assert!(!result.success);
            assert!(
                result
                    .error
                    .as_deref()
                    .unwrap_or_default()
                    .contains("prompt"),
                "expected prompt-validation error, got: {:?}",
                result.error
            );
        }
    }

    #[tokio::test]
    async fn unknown_parent_alias_surfaces_spawn_failure() {
        // Parent alias that is not configured: SubAgentSpawn::for_agent_with_policy
        // returns Err, the tool reports a structured spawn failure
        // (no panic, no recursion attempt).
        let tool = SpawnSubagentTool::new(
            Arc::new(Config::default()),
            "missing-alpha",
            Arc::new(SecurityPolicy::default()),
        );
        let result = tool
            .execute(json!({ "prompt": "hello" }))
            .await
            .expect("execute returns Ok with structured failure");
        assert!(!result.success);
        assert!(
            result
                .error
                .as_deref()
                .unwrap_or_default()
                .contains("subagent spawn failed"),
            "expected spawn-failure error, got: {:?}",
            result.error
        );
    }

    // ── Depth-1 cap: subagent may not spawn its own subagent ──

    #[tokio::test]
    async fn refuses_recursive_spawn_when_caller_is_subagent() {
        let tool = SpawnSubagentTool::new(
            Arc::new(config_with_agent("alpha")),
            "alpha",
            Arc::new(SecurityPolicy::default()),
        )
        .with_subagent_caller(true);
        let result = tool
            .execute(json!({ "prompt": "hello" }))
            .await
            .expect("execute returns Ok with structured failure");
        assert!(!result.success);
        let err = result.error.as_deref().unwrap_or_default();
        assert!(
            err.contains("subagent") && err.contains("depth"),
            "expected depth-cap refusal mentioning subagent + depth, got: {err:?}"
        );
    }

    #[tokio::test]
    async fn allows_top_level_spawn_when_caller_is_not_subagent() {
        // The top-level path may still fail later for unrelated reasons
        // (e.g. no model provider configured in this minimal harness),
        // but it MUST NOT trip the depth-cap refusal. Pin that the
        // depth-cap error is absent.
        let tool = SpawnSubagentTool::new(
            Arc::new(config_with_agent("alpha")),
            "alpha",
            Arc::new(SecurityPolicy::default()),
        )
        .with_subagent_caller(false);
        let result = tool
            .execute(json!({ "prompt": "hello" }))
            .await
            .expect("execute returns Ok");
        let err = result.error.as_deref().unwrap_or_default();
        assert!(
            !(err.contains("subagent") && err.contains("depth")),
            "top-level caller must not see the depth-cap refusal, got: {err:?}"
        );
    }

    // ── risk-profile tool gates spawn_subagent ──

    fn config_with_allowed_tools(alias: &str, allowed_tools: Vec<String>) -> Config {
        let mut config = Config::default();
        config.risk_profiles.insert(
            "default".to_string(),
            RiskProfileConfig {
                allowed_tools,
                ..RiskProfileConfig::default()
            },
        );
        config.agents.insert(
            alias.to_string(),
            AliasedAgentConfig {
                risk_profile: "default".into(),
                ..AliasedAgentConfig::default()
            },
        );
        config
    }

    fn config_with_deny_all_tools(alias: &str) -> Config {
        let mut config = Config::default();
        config.risk_profiles.insert(
            "default".to_string(),
            RiskProfileConfig {
                deny_all_tools: true,
                ..RiskProfileConfig::default()
            },
        );
        config.agents.insert(
            alias.to_string(),
            AliasedAgentConfig {
                risk_profile: "default".into(),
                ..AliasedAgentConfig::default()
            },
        );
        config
    }

    #[tokio::test]
    async fn refuses_when_risk_profile_excludes_spawn_subagent() {
        // Parent's non-empty risk_profile.allowed_tools omits
        // "spawn_subagent" — the tool itself refuses pre-spawn so the
        // dispatch-site filter doesn't have to be the only line of defense.
        let config = config_with_allowed_tools("alpha", vec!["shell".into()]);
        let tool = SpawnSubagentTool::new(
            Arc::new(config),
            "alpha",
            Arc::new(SecurityPolicy::default()),
        );
        let result = tool
            .execute(json!({ "prompt": "hello" }))
            .await
            .expect("execute returns Ok with structured failure");
        assert!(!result.success);
        let err = result.error.as_deref().unwrap_or_default();
        assert!(
            err.contains("risk_profile") && err.contains("spawn_subagent"),
            "expected risk_profile-gate refusal naming spawn_subagent, got: {err:?}"
        );
    }

    #[tokio::test]
    async fn admits_when_risk_profile_lists_spawn_subagent() {
        // When the parent's risk_profile.allowed_tools explicitly lists
        // spawn_subagent, the tool does NOT short-circuit on the gate.
        // It may still fail later for unrelated reasons; pin only that
        // the gate refusal is absent.
        let config =
            config_with_allowed_tools("alpha", vec!["spawn_subagent".into(), "shell".into()]);
        let tool = SpawnSubagentTool::new(
            Arc::new(config),
            "alpha",
            Arc::new(SecurityPolicy::default()),
        );
        let result = tool
            .execute(json!({ "prompt": "hello" }))
            .await
            .expect("execute returns Ok");
        let err = result.error.as_deref().unwrap_or_default();
        assert!(
            !(err.contains("risk_profile") && err.contains("spawn_subagent")),
            "spawn_subagent in allowed_tools must not trigger the gate refusal, got: {err:?}"
        );
    }

    #[tokio::test]
    async fn admits_when_risk_profile_allowed_tools_is_legacy_empty() {
        // `allowed_tools = []` is legacy-unrestricted, so the gate must not
        // refuse. The spawn may still fail later for unrelated reasons; pin
        // only that the gate refusal is absent.
        let config = config_with_allowed_tools("alpha", vec![]);
        let tool = SpawnSubagentTool::new(
            Arc::new(config),
            "alpha",
            Arc::new(SecurityPolicy::default()),
        );
        let result = tool
            .execute(json!({ "prompt": "hello" }))
            .await
            .expect("execute returns Ok");
        let err = result.error.as_deref().unwrap_or_default();
        assert!(
            !(err.contains("risk_profile") && err.contains("spawn_subagent")),
            "legacy empty allowed_tools is unrestricted and must not trigger the gate refusal, got: {err:?}"
        );
    }

    #[tokio::test]
    async fn refuses_when_risk_profile_deny_all_tools() {
        let config = config_with_deny_all_tools("alpha");
        let tool = SpawnSubagentTool::new(
            Arc::new(config),
            "alpha",
            Arc::new(SecurityPolicy::default()),
        );
        let result = tool
            .execute(json!({ "prompt": "hello" }))
            .await
            .expect("execute returns Ok with structured failure");
        assert!(!result.success);
        let err = result.error.as_deref().unwrap_or_default();
        assert!(
            err.contains("risk_profile") && err.contains("spawn_subagent"),
            "deny_all_tools must deny spawn_subagent, got: {err:?}"
        );
    }

    #[tokio::test]
    async fn refuses_when_risk_profile_uses_legacy_deny_all_sentinel() {
        let config = config_with_allowed_tools(
            "alpha",
            vec![
                RiskProfileConfig::LEGACY_DENY_ALL_TOOLS_SENTINEL.into(),
                RiskProfileConfig::LEGACY_DENY_ALL_TOOLS_SENTINEL.into(),
            ],
        );
        let tool = SpawnSubagentTool::new(
            Arc::new(config),
            "alpha",
            Arc::new(SecurityPolicy::default()),
        );
        let result = tool
            .execute(json!({ "prompt": "hello" }))
            .await
            .expect("execute returns Ok with structured failure");
        assert!(!result.success);
        let err = result.error.as_deref().unwrap_or_default();
        assert!(
            err.contains("risk_profile") && err.contains("spawn_subagent"),
            "legacy __none__ must deny spawn_subagent, got: {err:?}"
        );
    }

    // ── Launch-side fan-out bound: shared action budget ──

    #[tokio::test]
    async fn repeated_spawns_blocked_once_action_budget_is_exhausted() {
        let security = Arc::new(SecurityPolicy {
            max_actions_per_hour: 2,
            ..SecurityPolicy::default()
        });
        let tool = SpawnSubagentTool::new(
            Arc::new(config_with_agent("alpha")),
            "alpha",
            Arc::clone(&security),
        );

        for attempt in 1..=2 {
            let result = tool
                .execute(json!({ "prompt": "same fan-out prompt" }))
                .await
                .expect("execute returns Ok");
            let err = result.error.as_deref().unwrap_or_default();
            assert!(
                !err.contains("Rate limit exceeded"),
                "attempt {attempt} within budget must not be rate-limited, got: {err:?}"
            );
        }

        let result = tool
            .execute(json!({ "prompt": "same fan-out prompt" }))
            .await
            .expect("execute returns Ok with structured failure");
        assert!(!result.success);
        assert!(
            result
                .error
                .as_deref()
                .unwrap_or_default()
                .contains("Rate limit exceeded"),
            "3rd launch attempt past a budget of 2 must be refused, got: {:?}",
            result.error
        );
    }

    #[tokio::test]
    async fn validation_failures_do_not_consume_launch_budget() {
        // The budget gate sits after prompt validation: malformed calls
        // must not burn launch slots (matching RateLimitedTool's
        // only-work-consumes-budget semantics).
        let security = Arc::new(SecurityPolicy {
            max_actions_per_hour: 1,
            ..SecurityPolicy::default()
        });
        let tool = SpawnSubagentTool::new(
            Arc::new(config_with_agent("alpha")),
            "alpha",
            Arc::clone(&security),
        );

        for _ in 0..3 {
            let result = tool
                .execute(json!({ "prompt": "   " }))
                .await
                .expect("execute returns Ok with structured failure");
            assert!(
                result
                    .error
                    .as_deref()
                    .unwrap_or_default()
                    .contains("prompt"),
                "invalid-prompt refusal expected, got: {:?}",
                result.error
            );
        }

        let result = tool
            .execute(json!({ "prompt": "valid" }))
            .await
            .expect("execute returns Ok");
        let err = result.error.as_deref().unwrap_or_default();
        assert!(
            !err.contains("Rate limit exceeded"),
            "validation failures must not have consumed the budget, got: {err:?}"
        );
    }

    #[test]
    fn agent_run_overrides_default_is_top_level() {
        use crate::agent::loop_::AgentRunOverrides;
        let overrides = AgentRunOverrides::default();
        assert!(
            !overrides.is_subagent,
            "AgentRunOverrides::default().is_subagent must be false so cron paths inherit a top-level shape"
        );
    }

    // ── A child run may not escape its parent step's scope ──

    fn scoped_step() -> crate::sop::active_scope::HeadlessStepScope {
        use crate::sop::{SopStep, StepToolScope};
        crate::sop::active_scope::HeadlessStepScope {
            run_id: "run-1".into(),
            step: SopStep {
                number: 2,
                scope: Some(StepToolScope {
                    allow: Some(vec!["read_file".into()]),
                    deny: Vec::new(),
                }),
                ..SopStep::default()
            },
            config: zeroclaw_config::schema::SopConfig {
                step_scope_enforce: true,
                ..Default::default()
            },
        }
    }

    /// A scoped headless step may still call `spawn_subagent`, but the child it
    /// starts must not regain what the step gave up. Before this, the child ran
    /// with `sop_step_scope: None` and rebuilt the agent's whole surface,
    /// including the SOP control tools the step turn always drops — so spawning
    /// a child was a way out of the step's capability boundary.
    #[tokio::test]
    async fn child_run_inherits_the_parent_step_scope() {
        let registry = vec![
            "read_file".to_string(),
            "shell".to_string(),
            "sop_advance".to_string(),
        ];

        let inherited =
            crate::sop::active_scope::with_active_headless_step_scope(scoped_step(), async {
                child_run_overrides(Arc::new(SecurityPolicy::default()), None).sop_step_scope
            })
            .await
            .expect("a child started inside a headless step must carry that step's scope");

        assert_eq!(inherited.run_id, "run-1");
        assert_eq!(inherited.step.number, 2);
        let excluded = inherited.excluded(&registry);
        assert!(
            excluded.iter().any(|t| t == "shell"),
            "the step's denied tools must stay denied in the child, got {excluded:?}"
        );
        assert!(
            excluded.iter().any(|t| t == "sop_advance"),
            "the SOP control surface must stay excluded in the child, got {excluded:?}"
        );
        assert!(
            !excluded.iter().any(|t| t == "read_file"),
            "the step's allowed tool must survive into the child, got {excluded:?}"
        );
    }

    /// Once the parent session is pinned, the child is
    /// started over the session's routed memory; before the pin, and for an
    /// unowned session, it is started with none and builds the agent's memory.
    #[test]
    fn a_pinned_sessions_child_is_started_over_the_routed_memory() {
        let route = Arc::new(zeroclaw_tools::session_memory::SessionMemoryRoute::default());
        let tool = SpawnSubagentTool::new(
            Arc::new(config_with_agent("alpha")),
            "alpha",
            Arc::new(SecurityPolicy::default()),
        )
        .with_session_memory(Arc::clone(&route));
        assert!(
            tool.child_memory().is_none(),
            "unpinned: the child builds its own"
        );

        let routed: Arc<dyn zeroclaw_memory::Memory> =
            Arc::new(zeroclaw_memory::NoneMemory::new("routed"));
        route
            .pin(Arc::clone(&routed), Arc::new(SecurityPolicy::default()))
            .unwrap();
        let overrides =
            child_run_overrides(Arc::new(SecurityPolicy::default()), tool.child_memory());
        let handed = overrides
            .memory
            .expect("a pinned session hands its child memory");
        assert!(Arc::ptr_eq(&handed, &routed));
    }

    /// The inheritance is bounded by the step: an ordinary agent turn spawns a
    /// child with no step scope at all.
    #[tokio::test]
    async fn child_run_outside_a_headless_step_carries_no_scope() {
        let overrides = child_run_overrides(Arc::new(SecurityPolicy::default()), None);
        assert!(overrides.sop_step_scope.is_none());
        assert!(
            overrides.is_subagent,
            "a spawned child is always a subagent"
        );
    }

    #[test]
    fn spawn_subagent_dyn_tool_implements_attributable() {
        use zeroclaw_api::attribution::{Attributable, Role, ToolKind};

        let tool: Box<dyn Tool> = Box::new(SpawnSubagentTool::new(
            Arc::new(config_with_agent("alpha")),
            "alpha",
            Arc::new(SecurityPolicy::default()),
        ));
        assert_eq!(
            Attributable::role(tool.as_ref()),
            Role::Tool(ToolKind::SpawnSubagent),
            "SpawnSubagentTool must surface its kind through the Tool trait object"
        );
        assert!(
            !Attributable::alias(tool.as_ref()).is_empty(),
            "Attributable::alias on a Tool must be non-empty so composite keys never produce `.<bare>`"
        );
    }

    #[test]
    fn resolve_subagent_timeout_matches_delegate_agentic_timeout_hierarchy() {
        let mut cfg = config_with_agent("alpha");
        cfg.delegate.agentic_timeout_secs = 420;
        assert_eq!(resolve_subagent_timeout_secs(&cfg, "alpha"), 420);

        cfg.agents.get_mut("alpha").unwrap().runtime_profile = "fast".into();
        cfg.runtime_profiles
            .entry("fast".to_string())
            .or_default()
            .agentic_timeout_secs = Some(90);
        assert_eq!(resolve_subagent_timeout_secs(&cfg, "alpha"), 90);
    }

    #[tokio::test]
    async fn run_with_subagent_timeout_fires_and_returns_error() {
        let err = run_with_subagent_timeout(
            async {
                tokio::time::sleep(std::time::Duration::from_secs(10)).await;
                Ok("late".to_string())
            },
            "alpha",
            1,
        )
        .await
        .expect_err("stalled subagent must time out");
        assert!(
            err.to_string().contains("subagent timed out after 1s"),
            "unexpected error: {err}"
        );
    }

    /// A ceiling the registry never sealed makes the spawn fail closed with the
    /// catalog text. A sealed one is the control: the same call is not refused
    /// for that reason (it may still fail later, with no provider configured).
    #[tokio::test]
    async fn an_unsealed_ceiling_refuses_the_spawn_and_a_sealed_one_does_not() {
        let build = |ceiling: Arc<std::sync::OnceLock<Vec<String>>>| {
            SpawnSubagentTool::new(
                Arc::new(config_with_agent("alpha")),
                "alpha",
                Arc::new(SecurityPolicy::default()),
            )
            .with_caller_ceiling(Some(ceiling))
        };
        let refusal = crate::i18n::get_required_cli_string("bounded-ceiling-spawn-unpublished");

        let unsealed = build(Arc::new(std::sync::OnceLock::new()))
            .execute(json!({ "prompt": "hello" }))
            .await
            .expect("execute returns Ok with a structured failure");
        assert!(!unsealed.success);
        assert_eq!(unsealed.error.as_deref(), Some(refusal.as_str()));

        let sealed_cell = Arc::new(std::sync::OnceLock::new());
        sealed_cell
            .set(vec!["calculator".to_string()])
            .expect("a fresh cell takes a value");
        let sealed = build(sealed_cell)
            .execute(json!({ "prompt": "hello" }))
            .await
            .expect("execute returns Ok");
        assert_ne!(
            sealed.error.as_deref(),
            Some(refusal.as_str()),
            "a sealed ceiling must not be refused as unpublished"
        );
    }

    /// The refusal above must come before the supervision row exists: a return
    /// placed after `control_plane().store.create(..)` and before the status
    /// mirror leaves that row `Running`. The control plane is a process-global
    /// that unit tests must not install, so the order is pinned on the source.
    #[test]
    fn the_ceiling_is_resolved_before_the_control_plane_row_is_created() {
        let source = include_str!("spawn_subagent.rs");
        let production = source
            .split("#[cfg(test)]\nmod tests {")
            .next()
            .expect("the file has a test module");
        let refusal = production
            .find("bounded-ceiling-spawn-unpublished")
            .expect("the refusal is in the production code");
        let row = production
            .find("crate::control_plane::control_plane()")
            .expect("the row is created in the production code");
        assert!(
            refusal < row,
            "the unpublished-ceiling refusal must precede the control-plane row"
        );
    }
}
