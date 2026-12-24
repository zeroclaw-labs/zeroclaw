use super::cron_common::has_configured_delivery;
use crate::cron::{self, JobType};
use crate::live_config_authority::AgentExecutionCapability;
use crate::security::SecurityPolicy;
use async_trait::async_trait;
use serde_json::json;
use std::sync::Arc;
use zeroclaw_api::runtime_traits::RuntimeAdapter;
use zeroclaw_api::tool::{Tool, ToolOutput, ToolResult};
use zeroclaw_config::schema::Config;

pub struct CronRunTool {
    config: Arc<Config>,
    security: Arc<SecurityPolicy>,
    /// Owning agent — another agent's job cannot be triggered from here.
    agent_alias: String,
    runtime: Arc<dyn RuntimeAdapter>,
    /// The owning entry point binds its construction sources here. A bound
    /// manual child uses them rather than constructing a config-backed set.
    capabilities: crate::composition::CapabilitySlot,
    execution_capability: Option<AgentExecutionCapability>,
}

struct ManualCronClaim {
    config: Arc<Config>,
    job_id: String,
    agent_alias: String,
    lock_token: String,
    released: bool,
}

impl ManualCronClaim {
    fn new(config: Arc<Config>, job_id: String, agent_alias: String, lock_token: String) -> Self {
        Self {
            config,
            job_id,
            agent_alias,
            lock_token,
            released: false,
        }
    }

    fn release(&mut self) {
        if self.released {
            return;
        }

        match cron::release_job_for_token(&self.config, &self.job_id, &self.lock_token) {
            Ok(_) => self.released = true,
            Err(e) => ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                    .with_attrs(::serde_json::json!({
                        "job_id": self.job_id,
                        "agent_alias": self.agent_alias,
                        "error": format!("{e}")
                    })),
                "agent cron_run: failed to release in-flight lock"
            ),
        }
        // Once the manual run has finished (or cancellation has dropped this
        // guard), recovery must be allowed to clear the token even if both
        // release attempts fail.
        cron::finish_agent_claim(&self.config, &self.job_id, &self.lock_token);
    }
}

impl Drop for ManualCronClaim {
    fn drop(&mut self) {
        // Tool cancellation drops the execute future, so cleanup must live in
        // this guard instead of only after the awaited manual run completes.
        self.release();
    }
}

impl CronRunTool {
    pub fn new_with_runtime(
        config: Arc<Config>,
        security: Arc<SecurityPolicy>,
        agent_alias: impl Into<String>,
        runtime: Arc<dyn RuntimeAdapter>,
    ) -> Self {
        Self::new_with_runtime_and_capability(config, security, agent_alias, runtime, None)
    }

    pub fn new_with_runtime_and_capability(
        config: Arc<Config>,
        security: Arc<SecurityPolicy>,
        agent_alias: impl Into<String>,
        runtime: Arc<dyn RuntimeAdapter>,
        execution_capability: Option<AgentExecutionCapability>,
    ) -> Self {
        Self {
            config,
            security,
            agent_alias: agent_alias.into(),
            runtime,
            capabilities: Arc::new(std::sync::OnceLock::new()),
            execution_capability,
        }
    }

    pub(crate) fn capabilities_slot(&self) -> crate::composition::CapabilitySlot {
        Arc::clone(&self.capabilities)
    }

    #[cfg(test)]
    pub fn new(
        config: Arc<Config>,
        security: Arc<SecurityPolicy>,
        agent_alias: impl Into<String>,
    ) -> Self {
        let runtime = Arc::from(
            crate::platform::create_runtime(&config.runtime)
                .expect("test config must construct its runtime"),
        );
        Self::new_with_runtime(config, security, agent_alias, runtime)
    }
}

#[async_trait]
impl Tool for CronRunTool {
    fn requires_unrestricted_principal(&self) -> bool {
        // This path uses agent authority without carrying the session owner.
        true
    }

    fn name(&self) -> &str {
        "cron_run"
    }

    fn description(&self) -> &str {
        crate::i18n::get_tool_description("cron_run").unwrap_or_default()
    }

    fn parameters_schema(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "job_id": { "type": "string" }
            },
            "required": ["job_id"]
        })
    }

    async fn execute(&self, args: serde_json::Value) -> anyhow::Result<ToolResult> {
        if !self.config.scheduler.enabled {
            return Ok(ToolResult {
                success: false,
                output: ToolOutput::default(),
                error: Some("cron is disabled by config (scheduler.enabled=false)".to_string()),
            });
        }

        let job_id = match args.get("job_id").and_then(serde_json::Value::as_str) {
            Some(v) if !v.trim().is_empty() => v,
            _ => {
                return Ok(ToolResult {
                    success: false,
                    output: ToolOutput::default(),
                    error: Some("Missing 'job_id' parameter".to_string()),
                });
            }
        };
        let approved = args
            .get("approved")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);

        if !self.security.can_act() {
            return Ok(ToolResult {
                success: false,
                output: ToolOutput::default(),
                error: Some("Security policy: read-only mode, cannot perform 'cron_run'".into()),
            });
        }

        if self.security.is_rate_limited() {
            return Ok(ToolResult {
                success: false,
                output: ToolOutput::default(),
                error: Some("Rate limit exceeded: too many actions in the last hour".into()),
            });
        }

        let selection = self
            .execution_capability
            .as_ref()
            .map(AgentExecutionCapability::capture_selection);
        let selection_config = selection
            .as_ref()
            .map(|selection| selection.config_handle().read().clone());
        let config = selection_config.as_ref().unwrap_or(&self.config);
        let job = match cron::get_job_for_agent(config, job_id, &self.agent_alias) {
            Ok(job) => job,
            Err(e) => {
                return Ok(ToolResult {
                    success: false,
                    output: ToolOutput::default(),
                    error: Some(e.to_string()),
                });
            }
        };

        if matches!(job.job_type, JobType::Shell)
            && let Err(reason) = cron::validate_shell_command_with_security(
                self.runtime.as_ref(),
                &self.security,
                &job.command,
                approved,
                &config.agent_workspace_dir(&self.agent_alias),
            )
        {
            return Ok(ToolResult {
                success: false,
                output: ToolOutput::default(),
                error: Some(reason.to_string()),
            });
        }

        if !self.security.record_action() {
            return Ok(ToolResult {
                success: false,
                output: ToolOutput::default(),
                error: Some("Rate limit exceeded: action budget exhausted".into()),
            });
        }

        let lock_token = match cron::claim_job_for_agent_with_token(
            config,
            &job.id,
            &self.agent_alias,
            chrono::Utc::now(),
        ) {
            Ok(lock_token) => lock_token,
            Err(e) => {
                return Ok(ToolResult {
                    success: false,
                    output: ToolOutput::default(),
                    error: Some(e.to_string()),
                });
            }
        };
        let Some(lock_token) = lock_token else {
            return Ok(ToolResult {
                success: false,
                output: ToolOutput::default(),
                error: Some(format!(
                    "Cron job '{job_id}' not found or is already in flight"
                )),
            });
        };

        let mut claim = ManualCronClaim::new(
            Arc::new(config.clone()),
            job.id.clone(),
            self.agent_alias.clone(),
            lock_token,
        );
        let runtime = cron::scheduler::HeldRuntime {
            adapter: self.runtime.as_ref(),
            // The adapter's own kind, not the kind of the configuration this
            // tool's registry was built from: a registry can be built from a
            // newer configuration with an adapter its builder kept.
            built_for: crate::tools::shell::adapter_runtime_kind(self.runtime.as_ref()),
        };
        let result = match self.capabilities.get() {
            Some(bound) => {
                cron::scheduler::run_manual_job_with_capabilities(
                    config,
                    &job,
                    cron::scheduler::CronDeliveryContext::ToolManual,
                    &None,
                    runtime,
                    approved,
                    &bound.capabilities,
                    selection,
                )
                .await
            }
            None => {
                cron::scheduler::run_manual_job_with_runtime_and_selection(
                    config,
                    &job,
                    cron::scheduler::CronDeliveryContext::ToolManual,
                    &None,
                    runtime,
                    approved,
                    selection,
                )
                .await
            }
        };

        claim.release();

        Ok(ToolResult {
            success: result.success,
            output: serde_json::to_string_pretty(&json!({
                "job_id": result.job_id,
                "status": result.status,
                "duration_ms": result.duration_ms,
                "output": result.output,
                "delivery": result.delivery.map(cron::scheduler::DeliveryDisposition::as_str),
                "output_delivered": result.delivery == Some(cron::scheduler::DeliveryDisposition::Delivered),
                "delivery_configured": has_configured_delivery(&job.delivery)
            }))?
            .into(),
            error: if result.success {
                None
            } else {
                Some("cron job execution failed".to_string())
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::security::AutonomyLevel;
    use std::time::Duration;
    use tempfile::TempDir;
    use zeroclaw_api::runtime_traits::{RuntimeAdapter, ShellDialect};
    use zeroclaw_config::schema::{Config, RuntimeKind};

    const TEST_AGENT: &str = "test-agent";

    async fn test_config(tmp: &TempDir) -> Arc<Config> {
        let mut config = Config {
            data_dir: tmp.path().join("data"),
            config_path: tmp.path().join("config.toml"),
            ..Config::default()
        };
        seed_test_agent(&mut config);
        tokio::fs::create_dir_all(&config.data_dir).await.unwrap();
        Arc::new(config)
    }

    fn seed_test_agent(config: &mut Config) {
        // These tests are about claims, history and delivery, not OS
        // enforcement, so the agent's sandbox is off: the default would pick
        // a host backend (Seatbelt on macOS) that cannot start when the test
        // process is itself sandboxed.
        config
            .risk_profiles
            .entry(TEST_AGENT.to_string())
            .or_default()
            .sandbox_enabled = Some(false);
        config
            .runtime_profiles
            .entry(TEST_AGENT.to_string())
            .or_default();
        config
            .providers
            .models
            .ensure("openrouter", TEST_AGENT)
            .expect("known family");
        config.agents.entry(TEST_AGENT.to_string()).or_insert(
            zeroclaw_config::schema::AliasedAgentConfig {
                model_provider: format!("openrouter.{TEST_AGENT}").into(),
                risk_profile: TEST_AGENT.into(),
                runtime_profile: TEST_AGENT.into(),
                ..Default::default()
            },
        );
    }

    fn test_security(cfg: &Config) -> Arc<SecurityPolicy> {
        Arc::new(
            SecurityPolicy::for_agent(cfg, TEST_AGENT).expect("test-agent has resolvable profiles"),
        )
    }

    struct BlockingRuntime {
        started: Arc<tokio::sync::Notify>,
    }

    impl RuntimeAdapter for BlockingRuntime {
        fn name(&self) -> &str {
            "blocking-test-runtime"
        }

        fn has_filesystem_access(&self) -> bool {
            true
        }

        fn storage_path(&self) -> std::path::PathBuf {
            std::env::temp_dir()
        }

        fn supports_long_running(&self) -> bool {
            true
        }

        fn shell_dialect(&self) -> ShellDialect {
            #[cfg(target_os = "windows")]
            {
                ShellDialect::WindowsCmd
            }
            #[cfg(not(target_os = "windows"))]
            {
                ShellDialect::Posix
            }
        }

        fn build_shell_command(
            &self,
            _command: &str,
            workspace_dir: &std::path::Path,
        ) -> anyhow::Result<tokio::process::Command> {
            self.started.notify_one();

            #[cfg(target_os = "windows")]
            let mut command = {
                let mut command = tokio::process::Command::new("cmd");
                command.args(["/C", "ping", "-n", "60", "127.0.0.1", ">NUL"]);
                command
            };

            #[cfg(not(target_os = "windows"))]
            let mut command = {
                let mut command = tokio::process::Command::new("sleep");
                command.arg("60");
                command
            };

            command.current_dir(workspace_dir);
            Ok(command)
        }
    }

    #[test]
    fn schema_does_not_advertise_self_approval() {
        // `approved` is runtime plumbing injected by the approval gate,
        // never a model-facing parameter.
        let tmp = TempDir::new().unwrap();
        let mut config = Config {
            data_dir: tmp.path().join("data"),
            config_path: tmp.path().join("config.toml"),
            ..Config::default()
        };
        seed_test_agent(&mut config);
        let cfg = Arc::new(config);
        let tool = CronRunTool::new(cfg.clone(), test_security(&cfg), TEST_AGENT);
        assert!(
            tool.parameters_schema()["properties"]
                .get("approved")
                .is_none()
        );
        assert!(
            tool.description().contains("not proof of delivery"),
            "cron_run must not let execution output imply delivery"
        );
    }

    #[tokio::test]
    async fn force_runs_job_and_records_history() {
        let tmp = TempDir::new().unwrap();
        // Build the config so we can wire the imperative job's UUID
        // into test-agent's cron_jobs list before wrapping in Arc —
        // otherwise the single-enabled-claimant fallback that resolves an
        // owner for a row without a usable stored alias finds nobody.
        let mut config = Config {
            data_dir: tmp.path().join("data"),
            config_path: tmp.path().join("config.toml"),
            ..Config::default()
        };
        seed_test_agent(&mut config);
        tokio::fs::create_dir_all(&config.data_dir).await.unwrap();
        let job = cron::add_job(&config, TEST_AGENT, "*/5 * * * *", "echo run-now").unwrap();
        config
            .agents
            .get_mut(TEST_AGENT)
            .unwrap()
            .cron_jobs
            .push(job.id.clone());
        let cfg = Arc::new(config);
        let tool = CronRunTool::new(cfg.clone(), test_security(&cfg), TEST_AGENT);

        let result = tool.execute(json!({ "job_id": job.id })).await.unwrap();
        assert!(result.success, "{:?}", result.error);
        let output: serde_json::Value = serde_json::from_str(&result.output).unwrap();
        assert!(
            output["output"]
                .as_str()
                .unwrap_or_default()
                .contains("run-now"),
            "execution output should be present: {output}"
        );
        assert_eq!(output["delivery"], "not_required");
        assert_eq!(output["output_delivered"], false);
        assert_eq!(output["delivery_configured"], false);

        let runs = cron::list_runs(&cfg, &job.id, 10).unwrap();
        assert_eq!(runs.len(), 1);
        assert!(cron::claim_job_for_agent(&cfg, &job.id, TEST_AGENT, chrono::Utc::now()).unwrap());
        cron::release_job(&cfg, &job.id).unwrap();
    }

    fn registered_cron_tools(
        config: &Arc<Config>,
        execution_capability: AgentExecutionCapability,
        capabilities: Option<&crate::composition::RuntimeCapabilities>,
    ) -> crate::tools::AllToolsResult {
        use crate::composition::ToolRequest;
        use zeroclaw_api::memory_traits::Memory;

        crate::install_default_ports();

        let security = test_security(config);
        let runtime: Arc<dyn RuntimeAdapter> =
            Arc::from(crate::platform::create_runtime(&config.runtime).unwrap());
        let memory: Arc<dyn Memory> = Arc::new(zeroclaw_memory::NoneMemory::new("none"));
        let workspace = config.agent_workspace_dir(TEST_AGENT);
        let mut factory_config = (**config).clone();
        factory_config.tools.optional = vec!["cron_run".into()];
        let factory_config = Arc::new(factory_config);
        let mut built = crate::tools::all_tools_with_runtime_context(
            factory_config,
            &security,
            &config.risk_profiles[TEST_AGENT],
            TEST_AGENT,
            runtime.clone(),
            memory.clone(),
            None,
            None,
            &config.browser,
            &config.http_request,
            &config.web_fetch,
            &workspace,
            &config.agents,
            None,
            config,
            None,
            false,
            None,
            None,
            None,
            None,
            Some(execution_capability),
            None,
        )
        .unwrap();
        if let Some(capabilities) = capabilities {
            built = capabilities
                .prepare_registry(
                    built,
                    crate::composition::RegistryConstruction::NativeCompat,
                    &ToolRequest {
                        config,
                        agent_alias: TEST_AGENT,
                        security: &security,
                        runtime: &runtime,
                        memory: &memory,
                    },
                    None,
                )
                .unwrap()
                .built;
        }
        built
    }

    fn agent_job_config(tmp: &TempDir, provider_url: &str) -> (Arc<Config>, cron::CronJob) {
        use zeroclaw_config::schema::{ModelProviderConfig, OpenAIModelProviderConfig, WireApi};

        let mut config = Config {
            data_dir: tmp.path().join("data"),
            config_path: tmp.path().join("config.toml"),
            ..Config::default()
        };
        seed_test_agent(&mut config);
        config.scheduler.enabled = true;
        config.reliability.scheduler_retries = 0;
        config.reliability.provider_retries = 0;
        config.providers.models.openai.insert(
            TEST_AGENT.into(),
            OpenAIModelProviderConfig {
                base: ModelProviderConfig {
                    model: Some("test-model".into()),
                    uri: Some(provider_url.into()),
                    api_key: Some("fixture-key".into()),
                    wire_api: Some(WireApi::ChatCompletions),
                    ..Default::default()
                },
            },
        );
        config.agents.get_mut(TEST_AGENT).unwrap().model_provider =
            format!("openai.{TEST_AGENT}").into();
        let job = cron::add_agent_job(
            &config,
            TEST_AGENT,
            Some("child".into()),
            cron::Schedule::Cron {
                expr: "*/5 * * * *".into(),
                tz: None,
            },
            "say hello",
            cron::SessionTarget::Isolated,
            None,
            None,
            false,
            Some(vec![]),
            true,
        )
        .unwrap();
        (Arc::new(config), job)
    }

    /// Match the scheduler's same-binary isolation for process-global state.
    /// A successful child must report this exact test, not an empty filter.
    async fn run_cron_test_in_isolated_process(test_name: &str) -> bool {
        const CHILD_ENV: &str = "ZEROCLAW_CRON_CAPABILITY_TEST_CHILD";
        if std::env::var(CHILD_ENV).as_deref() == Ok(test_name) {
            return false;
        }
        let output = tokio::process::Command::new(std::env::current_exe().unwrap())
            .arg(test_name)
            .arg("--exact")
            .arg("--test-threads=1")
            .env(CHILD_ENV, test_name)
            .output()
            .await
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success(),
            "isolated cron test failed: {test_name}\n{stdout}\n{stderr}"
        );
        assert!(
            stdout.contains("running 1 test") && stdout.contains(test_name),
            "the child must execute exactly the selected test: {test_name}\n{stdout}\n{stderr}"
        );
        true
    }

    /// Drive the factory's actual registered tool, not a separately built
    /// CronRunTool. Serving and refusing sources must both keep the child off
    /// the configured endpoint, and refusal must not escape via the adapter.
    #[tokio::test]
    async fn registered_cron_run_keeps_supplied_sources_and_lifecycle() {
        use crate::composition::test_support::{
            NoTools, RecordingMemory, STUB_REPLY, StubProvider, capabilities_with_providers,
            counting_endpoint,
        };
        use crate::composition::{ProviderRequest, ProviderSource};
        use zeroclaw_api::model_provider::ModelProvider;

        struct CronProviders {
            refuse: bool,
            lifecycle: crate::live_config_authority::AgentLifecycleCoordinator,
            seen: parking_lot::Mutex<Vec<(String, usize)>>,
        }

        impl ProviderSource for CronProviders {
            fn model_provider(
                &self,
                request: &ProviderRequest<'_>,
            ) -> anyhow::Result<Arc<dyn ModelProvider>> {
                assert_eq!(
                    request.principal, None,
                    "cron retains its internal provenance"
                );
                self.seen.lock().push((
                    request.agent_alias.into(),
                    self.lifecycle.active_turn_count(request.agent_alias),
                ));
                if self.refuse {
                    anyhow::bail!("the supplied cron source refuses");
                }
                Ok(Arc::new(StubProvider))
            }
        }

        if run_cron_test_in_isolated_process(
            "cron::tools::cron_run::tests::registered_cron_run_keeps_supplied_sources_and_lifecycle",
        )
        .await
        {
            return;
        }
        for refuse in [false, true] {
            let endpoint = counting_endpoint().await;
            let tmp = TempDir::new().unwrap();
            let (cfg, job) = agent_job_config(&tmp, &endpoint.url);
            let authority = crate::LiveConfigAuthority::new((*cfg).clone());
            let providers = Arc::new(CronProviders {
                refuse,
                lifecycle: authority.agent_lifecycle(),
                seen: parking_lot::Mutex::new(Vec::new()),
            });
            let memory = Arc::new(RecordingMemory::default());
            let capabilities = crate::composition::RuntimeCapabilities {
                memory: memory.clone(),
                tools: Arc::new(NoTools),
                ..capabilities_with_providers(providers.clone())
            };
            let built =
                registered_cron_tools(&cfg, authority.execution_capability(), Some(&capabilities));
            let tool = built
                .tools
                .iter()
                .find(|tool| tool.name() == "cron_run")
                .expect("the production factory registers cron_run");
            let result = tool.execute(json!({ "job_id": job.id })).await.unwrap();
            assert_eq!(result.success, !refuse, "{result:?}");
            if !refuse {
                assert!(result.output.contains(STUB_REPLY), "{result:?}");
            }
            let seen = providers.seen.lock().clone();
            assert!(
                !seen.is_empty()
                    && seen
                        .iter()
                        .all(|(alias, active)| alias == TEST_AGENT && *active >= 1),
                "the child asks the supplied provider under its owner's lease: {seen:?}"
            );
            let memory_seen = memory.agents.lock().clone();
            assert!(
                !memory_seen.is_empty() && memory_seen.iter().all(|alias| alias == TEST_AGENT),
                "the child and isolated-failure cleanup use supplied memory: {memory_seen:?}"
            );
            assert_eq!(endpoint.connections(), 0, "no configured-provider fallback");
            assert_eq!(authority.agent_lifecycle().active_turn_count(TEST_AGENT), 0);
            let runs = cron::list_runs(&cfg, &job.id, 10).unwrap();
            assert_eq!(runs.len(), 1);
            assert_eq!(runs[0].status, if refuse { "error" } else { "ok" });
            assert!(
                cron::claim_job_for_agent(&cfg, &job.id, TEST_AGENT, chrono::Utc::now()).unwrap()
            );
            cron::release_job(&cfg, &job.id).unwrap();

            authority.close_agent_lifecycle();
            let result = tool.execute(json!({ "job_id": job.id })).await.unwrap();
            assert!(!result.success, "a closed generation refuses: {result:?}");
            assert!(result.output.contains("lifecycle generation is closing"));
            assert_eq!(providers.seen.lock().len(), seen.len());
            assert_eq!(memory.agents.lock().len(), memory_seen.len());
            assert_eq!(endpoint.connections(), 0);
            assert_eq!(cron::list_runs(&cfg, &job.id, 10).unwrap().len(), 1);
            assert!(
                cron::claim_job_for_agent(&cfg, &job.id, TEST_AGENT, chrono::Utc::now()).unwrap()
            );
            cron::release_job(&cfg, &job.id).unwrap();
        }
    }

    #[tokio::test]
    async fn unbound_registered_cron_run_keeps_config_backed_agent_adapter() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        if run_cron_test_in_isolated_process(
            "cron::tools::cron_run::tests::unbound_registered_cron_run_keeps_config_backed_agent_adapter",
        )
        .await
        {
            return;
        }
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "choices": [{
                    "message": { "role": "assistant", "content": "config adapter reply" },
                    "finish_reason": "stop"
                }]
            })))
            .expect(1)
            .mount(&server)
            .await;
        let tmp = TempDir::new().unwrap();
        let (cfg, job) = agent_job_config(&tmp, &format!("{}/v1", server.uri()));
        let authority = crate::LiveConfigAuthority::new((*cfg).clone());
        let built = registered_cron_tools(&cfg, authority.execution_capability(), None);
        let tool = built
            .tools
            .iter()
            .find(|tool| tool.name() == "cron_run")
            .unwrap();
        let result = tool.execute(json!({ "job_id": job.id })).await.unwrap();
        assert!(result.success, "{result:?}");
        assert!(result.output.contains("config adapter reply"), "{result:?}");
        assert_eq!(authority.agent_lifecycle().active_turn_count(TEST_AGENT), 0);
        let runs = cron::list_runs(&cfg, &job.id, 10).unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].status, "ok");
        assert!(cron::claim_job_for_agent(&cfg, &job.id, TEST_AGENT, chrono::Utc::now()).unwrap());
        cron::release_job(&cfg, &job.id).unwrap();
        server.verify().await;
    }

    #[tokio::test]
    async fn cancelled_run_releases_its_claim() {
        let tmp = TempDir::new().unwrap();
        let mut config = Config {
            data_dir: tmp.path().join("data"),
            config_path: tmp.path().join("config.toml"),
            ..Config::default()
        };
        seed_test_agent(&mut config);
        tokio::fs::create_dir_all(&config.data_dir).await.unwrap();
        let job = cron::add_job(&config, TEST_AGENT, "*/5 * * * *", "echo blocking").unwrap();
        config
            .agents
            .get_mut(TEST_AGENT)
            .unwrap()
            .cron_jobs
            .push(job.id.clone());
        let cfg = Arc::new(config);
        let started = Arc::new(tokio::sync::Notify::new());
        let runtime = Arc::new(BlockingRuntime {
            started: started.clone(),
        });
        let tool =
            CronRunTool::new_with_runtime(cfg.clone(), test_security(&cfg), TEST_AGENT, runtime);

        let job_id = job.id.clone();
        let run =
            zeroclaw_spawn::spawn!(async move { tool.execute(json!({ "job_id": job_id })).await });
        tokio::time::timeout(Duration::from_secs(5), started.notified())
            .await
            .expect("manual run should start after claiming the job");
        assert!(!run.is_finished(), "manual run should still be pending");

        run.abort();
        assert!(run.await.unwrap_err().is_cancelled());

        assert!(
            cron::claim_job_for_agent(&cfg, &job.id, TEST_AGENT, chrono::Utc::now()).unwrap(),
            "a cancelled manual run must not leave its job locked"
        );
        cron::release_job(&cfg, &job.id).unwrap();
    }

    /// A runtime that counts the commands it is asked to build and launches
    /// none: every build fails, so a run that reaches it stops there.
    #[derive(Default)]
    struct RecordingRuntime {
        builds: std::sync::atomic::AtomicUsize,
    }

    const RECORDING_RUNTIME_REFUSAL: &str = "recording runtime launches nothing";

    impl RecordingRuntime {
        fn builds(&self) -> usize {
            self.builds.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    impl RuntimeAdapter for RecordingRuntime {
        fn name(&self) -> &str {
            "recording-test-runtime"
        }

        fn has_filesystem_access(&self) -> bool {
            true
        }

        fn storage_path(&self) -> std::path::PathBuf {
            std::env::temp_dir()
        }

        fn supports_long_running(&self) -> bool {
            true
        }

        fn shell_dialect(&self) -> ShellDialect {
            ShellDialect::Posix
        }

        fn build_shell_command(
            &self,
            _command: &str,
            _workspace_dir: &std::path::Path,
        ) -> anyhow::Result<tokio::process::Command> {
            self.builds
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            anyhow::bail!(RECORDING_RUNTIME_REFUSAL)
        }
    }

    /// The model's `cron_run` hands a shell job to the adapter its tool
    /// registry was built with, while the job's sandbox is chosen for the
    /// runtime kind of the configuration admitted for the run. Publishing a
    /// new `runtime.kind` does not rebuild the registry, so the two can
    /// disagree: a sandbox chosen for the Docker runtime credits a container
    /// with isolation the retained native adapter does not supply. Such a run
    /// is refused before the adapter builds anything; once the kinds agree
    /// again, the same adapter runs the job.
    #[tokio::test]
    async fn manual_run_refuses_an_adapter_built_for_another_runtime_kind() {
        let tmp = TempDir::new().unwrap();
        let mut config = Config {
            data_dir: tmp.path().join("data"),
            config_path: tmp.path().join("config.toml"),
            ..Config::default()
        };
        seed_test_agent(&mut config);
        config.reliability.scheduler_retries = 0;
        tokio::fs::create_dir_all(&config.data_dir).await.unwrap();
        let job = cron::add_job(&config, TEST_AGENT, "*/5 * * * *", "echo stale-adapter").unwrap();
        config
            .agents
            .get_mut(TEST_AGENT)
            .unwrap()
            .cron_jobs
            .push(job.id.clone());
        assert_eq!(config.runtime.kind, RuntimeKind::Native, "test premise");
        let authority = crate::LiveConfigAuthority::for_tests(config.clone());
        let cfg = Arc::new(config.clone());
        let runtime = Arc::new(RecordingRuntime::default());
        let tool = CronRunTool::new_with_runtime_and_capability(
            cfg.clone(),
            test_security(&cfg),
            TEST_AGENT,
            runtime.clone(),
            Some(authority.execution_capability()),
        );

        // Published but not applied: the registry still holds its adapter.
        let mut published = config.clone();
        published.runtime.kind = RuntimeKind::Docker;
        authority.publish_for_test(published);
        let result = tool.execute(json!({ "job_id": job.id })).await.unwrap();
        assert!(!result.success, "{result:?}");
        assert_eq!(
            runtime.builds(),
            0,
            "an adapter built for another runtime kind must not build the job: {result:?}"
        );
        assert!(
            result.output.contains("\\\"native\\\"") && result.output.contains("\\\"docker\\\""),
            "the refusal names both runtime kinds: {result:?}"
        );

        authority.publish_for_test(config);
        let result = tool.execute(json!({ "job_id": job.id })).await.unwrap();
        assert_eq!(
            runtime.builds(),
            1,
            "matching kinds use the adapter: {result:?}"
        );
        assert!(
            result.output.contains(RECORDING_RUNTIME_REFUSAL),
            "{result:?}"
        );
    }

    /// A registry can itself be built after the change is published, from the
    /// new configuration and the adapter its builder kept: a delegation
    /// target's registry is. The tool then holds a native adapter next to a
    /// configuration that says Docker, and the admitted configuration agrees
    /// with the one it was built from. The kind it compares is the adapter's
    /// own, so that run is refused too.
    #[tokio::test]
    async fn manual_run_refuses_a_kept_adapter_in_a_registry_built_from_the_new_kind() {
        let tmp = TempDir::new().unwrap();
        let mut config = Config {
            data_dir: tmp.path().join("data"),
            config_path: tmp.path().join("config.toml"),
            ..Config::default()
        };
        seed_test_agent(&mut config);
        config.reliability.scheduler_retries = 0;
        tokio::fs::create_dir_all(&config.data_dir).await.unwrap();
        let job = cron::add_job(&config, TEST_AGENT, "*/5 * * * *", "echo kept-adapter").unwrap();
        config
            .agents
            .get_mut(TEST_AGENT)
            .unwrap()
            .cron_jobs
            .push(job.id.clone());
        config.runtime.kind = RuntimeKind::Docker;
        let authority = crate::LiveConfigAuthority::for_tests(config.clone());
        let cfg = Arc::new(config.clone());
        // Not the Docker runtime: it does not say it isolates its commands.
        let runtime = Arc::new(RecordingRuntime::default());
        let tool = CronRunTool::new_with_runtime_and_capability(
            cfg.clone(),
            test_security(&cfg),
            TEST_AGENT,
            runtime.clone(),
            Some(authority.execution_capability()),
        );

        let result = tool.execute(json!({ "job_id": job.id })).await.unwrap();
        assert!(!result.success, "{result:?}");
        assert_eq!(
            runtime.builds(),
            0,
            "a kept native adapter must not build a job sandboxed for Docker: {result:?}"
        );
        assert!(
            result.output.contains("\\\"native\\\"") && result.output.contains("\\\"docker\\\""),
            "the refusal names both runtime kinds: {result:?}"
        );
    }

    #[test]
    fn failed_manual_claim_release_is_recovered_in_the_same_process() {
        let tmp = TempDir::new().unwrap();
        let mut config = Config {
            data_dir: tmp.path().join("data"),
            config_path: tmp.path().join("config.toml"),
            ..Config::default()
        };
        seed_test_agent(&mut config);
        std::fs::create_dir_all(&config.data_dir).unwrap();
        let job =
            cron::add_job(&config, TEST_AGENT, "*/5 * * * *", "echo release-failure").unwrap();
        let config = Arc::new(config);
        let lock_token =
            cron::claim_job_for_agent_with_token(&config, &job.id, TEST_AGENT, chrono::Utc::now())
                .unwrap()
                .expect("manual claim should succeed");

        cron::force_release_failure_for_tests(&config, true);
        let mut claim = ManualCronClaim::new(
            config.clone(),
            job.id.clone(),
            TEST_AGENT.to_string(),
            lock_token,
        );
        claim.release();
        drop(claim);
        cron::force_release_failure_for_tests(&config, false);

        assert_eq!(
            cron::clear_stale_locks(&config).unwrap(),
            1,
            "same-process recovery must clear a terminated manual claim after release failure"
        );
        assert!(
            cron::claim_job_for_agent(&config, &job.id, TEST_AGENT, chrono::Utc::now()).unwrap(),
            "the recovered job must be claimable again"
        );
        cron::release_job(&config, &job.id).unwrap();
    }

    #[tokio::test]
    async fn refuses_to_run_a_job_after_ownership_moves() {
        let tmp = TempDir::new().unwrap();
        let mut config = Config {
            data_dir: tmp.path().join("data"),
            config_path: tmp.path().join("config.toml"),
            ..Config::default()
        };
        seed_test_agent(&mut config);
        tokio::fs::create_dir_all(&config.data_dir).await.unwrap();
        let job = cron::add_job(&config, TEST_AGENT, "*/5 * * * *", "echo run-now").unwrap();
        cron::rename_jobs_by_agent(&config, TEST_AGENT, "new-owner").unwrap();
        let cfg = Arc::new(config);
        let tool = CronRunTool::new(cfg.clone(), test_security(&cfg), TEST_AGENT);

        let result = tool.execute(json!({ "job_id": job.id })).await.unwrap();
        assert!(!result.success);
        assert!(result.error.unwrap_or_default().contains("not found"));
        assert!(cron::list_runs(&cfg, &job.id, 10).unwrap().is_empty());
    }

    #[tokio::test]
    async fn best_effort_delivery_failure_records_degraded_history() {
        cron::scheduler::register_delivery_fn(Box::new(
            |_config, channel, _target, _thread_id, _unfurl, _output, _addressing| {
                Box::pin(async move {
                    if channel == "fail-delivery" {
                        anyhow::bail!("synthetic delivery failure");
                    }
                    Ok(())
                })
            },
        ));

        let tmp = TempDir::new().unwrap();
        let mut config = Config {
            data_dir: tmp.path().join("data"),
            config_path: tmp.path().join("config.toml"),
            ..Config::default()
        };
        seed_test_agent(&mut config);
        tokio::fs::create_dir_all(&config.data_dir).await.unwrap();
        let job = cron::add_shell_job_with_approval(
            &config,
            TEST_AGENT,
            None,
            cron::Schedule::Cron {
                expr: "*/5 * * * *".into(),
                tz: None,
            },
            "echo run-now",
            Some(cron::DeliveryConfig {
                mode: "announce".into(),
                channel: Some("fail-delivery".into()),
                to: Some("123456".into()),
                thread_id: None,
                best_effort: true,
                unfurl_links: None,
                unfurl_media: None,
            }),
            true,
        )
        .unwrap();
        config
            .agents
            .get_mut(TEST_AGENT)
            .unwrap()
            .cron_jobs
            .push(job.id.clone());
        let cfg = Arc::new(config);
        let tool = CronRunTool::new(cfg.clone(), test_security(&cfg), TEST_AGENT);

        let result = tool.execute(json!({ "job_id": job.id })).await.unwrap();
        assert!(result.success, "{:?}", result.error);
        let response: serde_json::Value = serde_json::from_str(&result.output).unwrap();
        assert_eq!(response["status"], "degraded");
        assert_eq!(response["delivery"], "failed");
        assert_eq!(response["output_delivered"], false);
        assert_eq!(response["delivery_configured"], true);
        assert!(
            response["output"]
                .as_str()
                .unwrap_or_default()
                .contains("delivery failed:")
        );

        let updated = cron::get_job(&cfg, &job.id).unwrap();
        assert_eq!(updated.last_status.as_deref(), Some("degraded"));
        assert!(
            updated
                .last_output
                .as_deref()
                .unwrap_or_default()
                .contains("delivery failed:")
        );

        let runs = cron::list_runs(&cfg, &job.id, 10).unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].status, "degraded");
        assert!(
            runs[0]
                .output
                .as_deref()
                .unwrap_or_default()
                .contains("delivery failed:")
        );
    }

    #[tokio::test]
    async fn errors_for_missing_job() {
        let tmp = TempDir::new().unwrap();
        let cfg = test_config(&tmp).await;
        let tool = CronRunTool::new(cfg.clone(), test_security(&cfg), TEST_AGENT);

        let result = tool
            .execute(json!({ "job_id": "missing-job-id" }))
            .await
            .unwrap();
        assert!(!result.success);
        assert!(result.error.unwrap_or_default().contains("not found"));
    }

    #[tokio::test]
    async fn blocks_run_in_read_only_mode() {
        let tmp = TempDir::new().unwrap();
        let mut config = Config {
            data_dir: tmp.path().join("data"),
            config_path: tmp.path().join("config.toml"),
            ..Config::default()
        };
        std::fs::create_dir_all(&config.data_dir).unwrap();
        seed_test_agent(&mut config);
        let job = cron::add_job(&config, TEST_AGENT, "*/5 * * * *", "echo run-now").unwrap();
        config
            .risk_profiles
            .entry(TEST_AGENT.into())
            .or_default()
            .level = AutonomyLevel::ReadOnly;
        let cfg = Arc::new(config);
        let tool = CronRunTool::new(cfg.clone(), test_security(&cfg), TEST_AGENT);

        let result = tool.execute(json!({ "job_id": job.id })).await.unwrap();
        assert!(!result.success);
        assert!(result.error.unwrap_or_default().contains("read-only"));
    }

    #[tokio::test]
    async fn shell_run_requires_approval_for_medium_risk() {
        let tmp = TempDir::new().unwrap();
        let mut config = Config {
            data_dir: tmp.path().join("data"),
            config_path: tmp.path().join("config.toml"),
            ..Config::default()
        };
        seed_test_agent(&mut config);
        config
            .risk_profiles
            .entry(TEST_AGENT.into())
            .or_default()
            .level = AutonomyLevel::Supervised;
        config
            .risk_profiles
            .entry(TEST_AGENT.into())
            .or_default()
            .allowed_commands = vec!["touch".into()];
        std::fs::create_dir_all(&config.data_dir).unwrap();
        seed_test_agent(&mut config);
        let cfg = Arc::new(config);
        // Create with explicit approval so the job persists for the run test.
        let job = cron::add_shell_job_with_approval(
            &cfg,
            TEST_AGENT,
            None,
            cron::Schedule::Cron {
                expr: "*/5 * * * *".into(),
                tz: None,
            },
            "touch cron-run-approval",
            None,
            true,
        )
        .unwrap();
        let tool = CronRunTool::new(cfg.clone(), test_security(&cfg), TEST_AGENT);

        // Without approval, the tool-level policy check blocks medium-risk commands.
        let denied = tool.execute(json!({ "job_id": job.id })).await.unwrap();
        assert!(!denied.success);
        assert!(
            denied
                .error
                .unwrap_or_default()
                .contains("explicit approval")
        );
    }

    #[tokio::test]
    async fn blocks_run_when_rate_limited() {
        let tmp = TempDir::new().unwrap();
        let mut config = Config {
            data_dir: tmp.path().join("data"),
            config_path: tmp.path().join("config.toml"),
            ..Config::default()
        };
        seed_test_agent(&mut config);
        config
            .risk_profiles
            .entry(TEST_AGENT.into())
            .or_default()
            .level = AutonomyLevel::Full;
        config
            .runtime_profiles
            .entry(TEST_AGENT.into())
            .or_default()
            .max_actions_per_hour = 0;
        std::fs::create_dir_all(&config.data_dir).unwrap();
        seed_test_agent(&mut config);
        let cfg = Arc::new(config);
        let job = cron::add_job(&cfg, TEST_AGENT, "*/5 * * * *", "echo run-now").unwrap();
        let tool = CronRunTool::new(cfg.clone(), test_security(&cfg), TEST_AGENT);

        let result = tool.execute(json!({ "job_id": job.id })).await.unwrap();
        assert!(!result.success);
        assert!(
            result
                .error
                .unwrap_or_default()
                .contains("Rate limit exceeded")
        );
        assert!(cron::list_runs(&cfg, &job.id, 10).unwrap().is_empty());
    }

    /// A job owned by someone else. An agent job needs no risk profile for its
    /// owner, which keeps the fixture to the ownership boundary.
    fn other_agents_job(cfg: &Config) -> crate::cron::CronJob {
        cron::add_agent_job(
            cfg,
            "other-agent",
            Some("secret_job".into()),
            crate::cron::Schedule::Cron {
                expr: "0 8 * * *".into(),
                tz: None,
            },
            "read the other agent's inbox",
            crate::cron::SessionTarget::Isolated,
            None,
            None,
            false,
            None,
            true,
        )
        .unwrap()
    }

    #[tokio::test]
    async fn cannot_trigger_another_agents_job() {
        let tmp = TempDir::new().unwrap();
        let cfg = test_config(&tmp).await;
        let theirs = other_agents_job(&cfg);

        let tool = CronRunTool::new(cfg.clone(), test_security(&cfg), TEST_AGENT);
        let result = tool.execute(json!({"job_id": theirs.id})).await.unwrap();

        assert!(!result.success);
        assert!(
            cron::list_runs(&cfg, &theirs.id, 10).unwrap().is_empty(),
            "another agent's job must not have been executed"
        );
    }
}
