//! Cross-subsystem Agent + SOP integration tests relocated from `zeroclaw-kernel`.

use crate::agent::Agent;
use crate::agent::dispatcher::NativeToolDispatcher;
use crate::composition::{
    RuntimeCapabilities, ToolRequest, ToolSource, test_support::RecordingProviders,
};
use crate::observability::Observer;
use crate::tools::{Tool, ToolResult};
use anyhow::Result;
use async_trait::async_trait;
use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::Arc;
use zeroclaw_api::model_provider::{ChatRequest, ModelProvider};
use zeroclaw_config::schema::{
    AliasedAgentConfig, Config, ModelProviderConfig, OpenAIModelProviderConfig, RiskProfileConfig,
};
use zeroclaw_memory::{Memory, MemoryCategory};

struct MockModelProvider {
    responses: Mutex<Vec<zeroclaw_providers::ChatResponse>>,
}

#[async_trait]
impl ModelProvider for MockModelProvider {
    fn has_stable_request_identity(&self, _model: &str) -> bool {
        true
    }

    async fn chat_with_system(
        &self,
        _system_prompt: Option<&str>,
        _message: &str,
        _model: &str,
        _temperature: Option<f64>,
    ) -> Result<String> {
        Ok("ok".into())
    }

    async fn chat(
        &self,
        _request: ChatRequest<'_>,
        _model: &str,
        _temperature: Option<f64>,
    ) -> Result<zeroclaw_providers::ChatResponse> {
        let mut guard = self.responses.lock();
        if guard.is_empty() {
            return Ok(zeroclaw_providers::ChatResponse {
                text: Some("done".into()),
                tool_calls: vec![],
                usage: None,
                reasoning_content: None,
                output_blocks: Vec::new(),
            });
        }
        Ok(guard.remove(0))
    }
}
impl ::zeroclaw_api::attribution::Attributable for MockModelProvider {
    fn role(&self) -> ::zeroclaw_api::attribution::Role {
        ::zeroclaw_api::attribution::Role::Provider(
            ::zeroclaw_api::attribution::ProviderKind::Model(
                ::zeroclaw_api::attribution::ModelProviderKind::Custom,
            ),
        )
    }
    fn alias(&self) -> &str {
        "MockModelProvider"
    }
}

fn factory_test_config() -> Config {
    use zeroclaw_config::schema::{AliasedAgentConfig, RiskProfileConfig};
    let mut config = Config::default();
    config
        .risk_profiles
        .insert("default".to_string(), RiskProfileConfig::default());
    config.agents.insert(
        "alpha".to_string(),
        AliasedAgentConfig {
            risk_profile: "default".into(),
            ..AliasedAgentConfig::default()
        },
    );
    config.pipeline.enabled = true;
    config.pipeline.max_steps = 5;
    config.pipeline.allowed_tools = vec!["memory_store".to_string()];
    config
}

struct StatefulRecipe {
    recipe: Box<crate::composition::NativeRegistryRecipe>,
    refuse_selection: bool,
}

impl ToolSource for StatefulRecipe {
    fn native_recipe<'s>(
        &'s self,
        _: &ToolRequest<'_>,
    ) -> anyhow::Result<Option<&'s crate::composition::NativeRegistryRecipe>> {
        if self.refuse_selection {
            anyhow::bail!("source selection refused");
        }
        Ok(Some(self.recipe.as_ref()))
    }
    fn tools(&self, _: &ToolRequest<'_>) -> anyhow::Result<Vec<Box<dyn Tool>>> {
        Ok(Vec::new())
    }
}

struct StableMemory {
    actual: Arc<dyn Memory>,
    calls: std::sync::atomic::AtomicUsize,
}

#[async_trait]
impl crate::composition::MemorySource for StableMemory {
    async fn memory(
        &self,
        request: &crate::composition::MemoryRequest<'_>,
    ) -> anyhow::Result<Arc<dyn Memory>> {
        assert_eq!(request.agent_alias, "test-agent");
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(Arc::clone(&self.actual))
    }
}

fn two_provider_config(tmp: &tempfile::TempDir) -> Config {
    let mut config = Config {
        data_dir: tmp.path().join("data"),
        config_path: tmp.path().join("config.toml"),
        ..Default::default()
    };
    config.memory.backend = "none".to_string();
    config.memory.auto_save = false;
    config.tools.optional = vec!["spawn_subagent".into(), "delegate".into()];
    config.risk_profiles.insert(
        "test-profile".to_string(),
        RiskProfileConfig {
            excluded_tools: vec!["source_blocked".to_string()],
            ..RiskProfileConfig::default()
        },
    );
    for (alias, model) in [("fast", "gpt-4o-mini"), ("smart", "gpt-4o")] {
        config.providers.models.openai.insert(
            alias.to_string(),
            OpenAIModelProviderConfig {
                base: ModelProviderConfig {
                    model: Some(model.to_string()),
                    api_key: Some("test-key".to_string()),
                    ..Default::default()
                },
            },
        );
    }
    config.agents.insert(
        "test-agent".to_string(),
        AliasedAgentConfig {
            model_provider: "openai.fast".into(),
            risk_profile: "test-profile".into(),
            ..Default::default()
        },
    );
    config
}

fn audit_test_sop(mode: crate::sop::types::SopExecutionMode) -> crate::sop::types::Sop {
    use crate::sop::types::*;
    Sop {
        name: "audit-sop".into(),
        description: "one step".into(),
        version: "1.0.0".into(),
        priority: SopPriority::Normal,
        execution_mode: mode,
        triggers: vec![SopTrigger::Manual],
        steps: vec![
            SopStep {
                number: 1,
                title: "Step one".into(),
                body: "Do step one".into(),
                ..SopStep::default()
            },
            SopStep {
                number: 2,
                title: "Step two".into(),
                body: "Do step two".into(),
                ..SopStep::default()
            },
        ],
        cooldown_secs: 0,
        max_concurrent: 1,
        location: None,
        deterministic: false,
        admission_policy: SopAdmissionPolicy::Parallel,
        max_pending_approvals: 0,
        agent: None,
        decision: None,
    }
}

/// An owned session built by the real factory with the SOP engine and the
/// shared audit logger the daemon hands every session, pinned to alice.
/// Returns the session, the engine, and the shared backend.
async fn owned_session_with_sop_audit(
    tmp: &tempfile::TempDir,
    pipeline_allows: &[&str],
    mode: crate::sop::types::SopExecutionMode,
) -> (
    Agent,
    Arc<std::sync::Mutex<crate::sop::SopEngine>>,
    Arc<dyn Memory>,
) {
    sop_session_fixture(
        tmp,
        pipeline_allows,
        mode,
        Some(zeroclaw_api::memory_traits::PrincipalScope::new(
            "user:alice",
        )),
        None,
        true,
    )
    .await
}

type SharedSopFixture = (
    Arc<std::sync::Mutex<crate::sop::SopEngine>>,
    Arc<dyn Memory>,
);

async fn sop_session_fixture(
    tmp: &tempfile::TempDir,
    pipeline_allows: &[&str],
    mode: crate::sop::types::SopExecutionMode,
    owner: Option<zeroclaw_api::memory_traits::PrincipalScope>,
    existing: Option<SharedSopFixture>,
    with_audit: bool,
) -> (
    Agent,
    Arc<std::sync::Mutex<crate::sop::SopEngine>>,
    Arc<dyn Memory>,
) {
    let mut config = factory_test_config();
    config.pipeline.allowed_tools = pipeline_allows.iter().map(|t| t.to_string()).collect();
    let shared: Arc<dyn Memory> =
        Arc::new(zeroclaw_memory::SqliteMemory::new("sqlite", tmp.path()).expect("sqlite memory"));
    crate::install_default_ports();
    let mut engine = crate::sop::SopEngine::new(zeroclaw_config::schema::SopConfig::default());
    engine.set_sops_for_test(vec![audit_test_sop(mode)]);
    let engine = Arc::new(std::sync::Mutex::new(engine));
    let (engine, shared) = existing.unwrap_or((engine, shared));
    let shared_audit =
        with_audit.then(|| Arc::new(crate::sop::SopAuditLogger::new(Arc::clone(&shared))));
    let security = Arc::new(crate::security::SecurityPolicy::default());
    let built = crate::tools::all_tools_with_runtime(
        Arc::new(config.clone()),
        &security,
        &zeroclaw_config::schema::RiskProfileConfig::default(),
        "alpha",
        Arc::new(crate::platform::NativeRuntime::new()),
        Arc::clone(&shared),
        None,
        None,
        &zeroclaw_config::schema::BrowserConfig::default(),
        &zeroclaw_config::schema::HttpRequestConfig::default(),
        &zeroclaw_config::schema::WebFetchConfig::default(),
        tmp.path(),
        &HashMap::new(),
        None,
        &config,
        None,
        false,
        None,
        Some(Arc::clone(&engine).into()),
        shared_audit.map(Into::into),
        None,
    )
    .expect("the tool factory builds");
    let registry =
        crate::tools::scoped::ScopedToolRegistry::assemble(crate::tools::scoped::ScopedAssembly {
            interactive: false,
            config: &config,
            agent_alias: "alpha",
            security: &security,
            built,
            skills: &[],
            runtime: Arc::new(crate::platform::NativeRuntime::new()),
            caller_allowed: None,
            connect_mcp: false,
            connect_peripherals: false,
            exclude_memory: false,
            acp_delivery: false,
            list_deferred_mcp_specs: false,
            emit_assembly_logs: false,
            mcp_registry: None,
        })
        .await
        .registry;
    let observer: Arc<dyn Observer> = Arc::from(crate::observability::NoopObserver {});
    let mut agent = Agent::builder()
        .model_provider(Box::new(MockModelProvider {
            responses: Mutex::new(Vec::new()),
        }))
        .tools(registry)
        .memory(Arc::clone(&shared))
        .memory_security(Arc::clone(&security))
        .observer(observer)
        .tool_dispatcher(Box::new(NativeToolDispatcher))
        .workspace_dir(tmp.path().to_path_buf())
        .build()
        .expect("agent builds");
    if let Some(owner) = owner {
        agent
            .route_memory_to_principal(owner)
            .expect("an assembled registry carries its owner");
    }
    (agent, engine, shared)
}

/// The SOP audit rows in `memory` visible through `list`, as text.
async fn sop_audit_rows(
    memory: &Arc<dyn Memory>,
    owner: Option<&zeroclaw_api::memory_traits::PrincipalScope>,
) -> String {
    let category = MemoryCategory::Custom("sop".into());
    let rows = match owner {
        Some(scope) => memory
            .list_for_principal(scope, Some(&category), None)
            .await
            .unwrap(),
        None => memory.list(Some(&category), None).await.unwrap(),
    };
    rows.iter()
        .map(|row| format!("{} {}", row.key, row.content))
        .collect::<Vec<_>>()
        .join("\n")
}

/// The SOP audit of an owned session stays on its owner's plane: the run
/// payload `sop_execute` records and the step output `sop_advance`
/// records reach alice's plane and never the shared one, although the
/// session's SOP tools were built with the daemon's shared audit logger.
#[tokio::test]
async fn an_owned_sessions_sop_audit_stays_on_its_owners_plane() {
    use zeroclaw_api::memory_traits::PrincipalScope;
    let tmp = tempfile::TempDir::new().unwrap();
    let (agent, engine, shared) =
        owned_session_with_sop_audit(&tmp, &[], crate::sop::types::SopExecutionMode::Auto).await;

    let queue = crate::sop::executor::new_live_action_queue();
    let started = crate::sop::executor::scope_live_action_queue(
        Arc::clone(&queue),
        agent.execute_tool_for_test(
            "sop_execute",
            serde_json::json!({"name": "audit-sop", "payload": "P-SOP-PAYLOAD-MARKER"}),
        ),
    )
    .await
    .expect("sop_execute is registered")
    .unwrap();
    assert!(started.success, "{started:?}");
    // The run the session queued carries the logger the driver records
    // its step results through; that too is the owner's.
    let queued = crate::sop::executor::drain_live_actions(&queue);
    let queued_audit = queued
        .first()
        .and_then(|action| action.audit.clone())
        .expect("the queued run carries an audit logger");
    let run_id = engine
        .lock()
        .unwrap()
        .active_runs()
        .keys()
        .next()
        .cloned()
        .expect("the run is active");
    assert_eq!(
        engine
            .lock()
            .unwrap()
            .get_run(&run_id)
            .and_then(|run| run.memory_owner.clone()),
        Some(PrincipalScope::new("user:alice")),
        "the run records the session's owner"
    );
    let advance_queue = crate::sop::executor::new_live_action_queue();
    let advanced = crate::sop::executor::scope_live_action_queue(
        Arc::clone(&advance_queue),
        agent.execute_tool_for_test(
            "sop_advance",
            serde_json::json!({
                "run_id": run_id,
                "status": "completed",
                "output": "P-SOP-STEP-OUTPUT-MARKER",
            }),
        ),
    )
    .await
    .expect("sop_advance is registered")
    .unwrap();
    assert!(advanced.success, "{advanced:?}");
    // The next step `sop_advance` queues carries the owner's logger too.
    let advance_audit = crate::sop::executor::drain_live_actions(&advance_queue)
        .first()
        .and_then(|action| action.audit.clone())
        .expect("the advanced run queues its next step with an audit logger");
    advance_audit
        .log_step_result(
            &run_id,
            &crate::sop::types::SopStepResult {
                step_number: 9,
                status: crate::sop::types::SopStepStatus::Completed,
                output: "P-ADVANCE-QUEUED-MARKER".into(),
                started_at: "2026-09-30T00:00:00Z".into(),
                completed_at: None,
                effective_agent: None,
                tool_calls: Vec::new(),
            },
        )
        .await
        .unwrap();

    queued_audit
        .log_step_result(
            &run_id,
            &crate::sop::types::SopStepResult {
                step_number: 8,
                status: crate::sop::types::SopStepStatus::Completed,
                output: "P-QUEUED-STEP-MARKER".into(),
                started_at: "2026-09-30T00:00:00Z".into(),
                completed_at: None,
                effective_agent: None,
                tool_calls: Vec::new(),
            },
        )
        .await
        .unwrap();

    let on_shared = sop_audit_rows(&shared, None).await;
    assert!(
        !on_shared.contains("P-SOP-PAYLOAD-MARKER")
            && !on_shared.contains("P-SOP-STEP-OUTPUT-MARKER")
            && !on_shared.contains("P-QUEUED-STEP-MARKER")
            && !on_shared.contains("P-ADVANCE-QUEUED-MARKER"),
        "an owned session's SOP audit must not reach the shared plane:\n{on_shared}"
    );
    let on_alice = sop_audit_rows(&shared, Some(&PrincipalScope::new("user:alice"))).await;
    assert!(
        on_alice.contains("P-SOP-PAYLOAD-MARKER"),
        "the run start is audited on the owner's plane:\n{on_alice}"
    );
    assert!(
        on_alice.contains("P-SOP-STEP-OUTPUT-MARKER"),
        "the step result is audited on the owner's plane:\n{on_alice}"
    );
    assert!(
        on_alice.contains("P-QUEUED-STEP-MARKER"),
        "the queued run's step results are audited on the owner's plane:\n{on_alice}"
    );
    assert!(
        on_alice.contains("P-ADVANCE-QUEUED-MARKER"),
        "the step `sop_advance` queued is audited on the owner's plane:\n{on_alice}"
    );
}

/// An approval that resumes an owned session's run hands the resumed step
/// to the driver with the owner's audit logger.
#[tokio::test]
async fn an_owned_sessions_approved_run_is_audited_on_its_owners_plane() {
    use zeroclaw_api::memory_traits::PrincipalScope;
    let tmp = tempfile::TempDir::new().unwrap();
    let (agent, engine, shared) =
        owned_session_with_sop_audit(&tmp, &[], crate::sop::types::SopExecutionMode::Supervised)
            .await;
    let started = agent
        .execute_tool_for_test("sop_execute", serde_json::json!({"name": "audit-sop"}))
        .await
        .expect("sop_execute is registered")
        .unwrap();
    assert!(started.success, "{started:?}");
    let run_id = engine
        .lock()
        .unwrap()
        .active_runs()
        .keys()
        .next()
        .cloned()
        .expect("the run waits for approval");

    let queue = crate::sop::executor::new_live_action_queue();
    let approved = crate::sop::executor::scope_live_action_queue(
        Arc::clone(&queue),
        agent.execute_tool_for_test("sop_approve", serde_json::json!({"run_id": run_id})),
    )
    .await
    .expect("sop_approve is registered")
    .unwrap();
    assert!(approved.success, "{approved:?}");
    let queued_audit = crate::sop::executor::drain_live_actions(&queue)
        .first()
        .and_then(|action| action.audit.clone())
        .expect("the resumed run carries an audit logger");
    queued_audit
        .log_step_result(
            &run_id,
            &crate::sop::types::SopStepResult {
                step_number: 1,
                status: crate::sop::types::SopStepStatus::Completed,
                output: "P-APPROVED-STEP-MARKER".into(),
                started_at: "2026-09-30T00:00:00Z".into(),
                completed_at: None,
                effective_agent: None,
                tool_calls: Vec::new(),
            },
        )
        .await
        .unwrap();
    assert!(
        !sop_audit_rows(&shared, None)
            .await
            .contains("P-APPROVED-STEP-MARKER")
    );
    assert!(
        sop_audit_rows(&shared, Some(&PrincipalScope::new("user:alice")))
            .await
            .contains("P-APPROVED-STEP-MARKER")
    );
}

/// The same through a pipeline allowed to run `sop_execute`: the captured
/// SOP tool audits on the owner's plane.
#[tokio::test]
async fn an_owned_sessions_pipeline_sop_audit_stays_on_its_owners_plane() {
    use zeroclaw_api::memory_traits::PrincipalScope;
    let tmp = tempfile::TempDir::new().unwrap();
    let (agent, _engine, shared) = owned_session_with_sop_audit(
        &tmp,
        &["sop_execute"],
        crate::sop::types::SopExecutionMode::Auto,
    )
    .await;

    let result = agent
        .execute_tool_for_test(
            "execute_pipeline",
            serde_json::json!({"steps": [{
                "tool": "sop_execute",
                "args": {"name": "audit-sop", "payload": "P-PIPELINE-SOP-MARKER"},
            }]}),
        )
        .await
        .expect("the pipeline is registered")
        .unwrap();
    assert!(result.success, "{result:?}");
    let on_shared = sop_audit_rows(&shared, None).await;
    assert!(
        !on_shared.contains("P-PIPELINE-SOP-MARKER"),
        "a pipeline's SOP audit must not reach the shared plane:\n{on_shared}"
    );
    let on_alice = sop_audit_rows(&shared, Some(&PrincipalScope::new("user:alice"))).await;
    assert!(
        on_alice.contains("P-PIPELINE-SOP-MARKER"),
        "the pipeline's run start is audited on the owner's plane:\n{on_alice}"
    );
}

/// Exercise the real registry and the pipeline's captured tools, including
/// registries without audit logging. Both consume the pinned session route.
#[tokio::test]
async fn sop_private_runs_are_hidden_from_foreign_factory_sessions() {
    use crate::sop::types::SopExecutionMode;
    use zeroclaw_api::memory_traits::PrincipalScope;
    for with_audit in [false, true] {
        let tmp = tempfile::TempDir::new().unwrap();
        let (alice, engine, shared) = sop_session_fixture(
            &tmp,
            &[],
            SopExecutionMode::Auto,
            Some(PrincipalScope::new("user:alice")),
            None,
            with_audit,
        )
        .await;
        let started = alice
            .execute_tool_for_test(
                "sop_execute",
                serde_json::json!({"name":"audit-sop", "payload":"PRIVATE-PAYLOAD"}),
            )
            .await
            .unwrap()
            .unwrap();
        assert!(started.success, "{started:?}");
        let run_id = engine
            .lock()
            .unwrap()
            .active_runs()
            .keys()
            .next()
            .unwrap()
            .clone();
        let advanced = alice
            .execute_tool_for_test(
                "sop_advance",
                serde_json::json!({
                    "run_id":run_id,"status":"completed","output":"PRIVATE-STEP-RESULT"
                }),
            )
            .await
            .unwrap()
            .unwrap();
        assert!(advanced.success, "{advanced:?}");
        for owner in [
            PrincipalScope::new("user:bob"),
            PrincipalScope::new("user:alice").with_namespace(Some("foreign".into())),
            PrincipalScope::new("user:alice").with_tenant(Some("foreign".into())),
            PrincipalScope::new("user:alice").with_agent(Some("foreign".into())),
        ] {
            let (foreign, _, _) = sop_session_fixture(
                &tmp,
                &["sop_status"],
                SopExecutionMode::Auto,
                Some(owner),
                Some((engine.clone(), shared.clone())),
                with_audit,
            )
            .await;
            for args in [
                serde_json::json!({}),
                serde_json::json!({"sop_name":"audit-sop","include_metrics":true}),
                serde_json::json!({"run_id":run_id}),
            ] {
                let result = foreign
                    .execute_tool_for_test("sop_status", args.clone())
                    .await
                    .unwrap()
                    .unwrap();
                assert!(!result.output.contains("PRIVATE-STEP-RESULT"), "{result:?}");
                assert!(
                    !result.output.contains(&format!("Run: {run_id}")),
                    "{result:?}"
                );
                assert!(!result.output.contains("Active runs (1)"), "{result:?}");
                assert!(
                    !result.output.contains("runs_completed:"),
                    "global metrics leak: {result:?}"
                );
                let pipeline = foreign
                    .execute_tool_for_test(
                        "execute_pipeline",
                        serde_json::json!({
                            "steps":[{"tool":"sop_status","args":args}]
                        }),
                    )
                    .await
                    .unwrap()
                    .unwrap();
                assert!(
                    !pipeline.output.contains("PRIVATE-STEP-RESULT"),
                    "{pipeline:?}"
                );
            }
            let absent = foreign
                .execute_tool_for_test("sop_status", serde_json::json!({"run_id":"missing"}))
                .await
                .unwrap()
                .unwrap();
            let hidden = foreign
                .execute_tool_for_test("sop_status", serde_json::json!({"run_id":run_id}))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                hidden.output.to_string().replace(&run_id, "missing"),
                absent.output.to_string()
            );
        }
        let own = alice
            .execute_tool_for_test("sop_status", serde_json::json!({"run_id":run_id}))
            .await
            .unwrap()
            .unwrap();
        assert!(own.output.contains("PRIVATE-STEP-RESULT"), "{own:?}");
        let finished = alice
            .execute_tool_for_test(
                "sop_advance",
                serde_json::json!({
                    "run_id":run_id,"status":"completed","output":"PRIVATE-FINAL-RESULT"
                }),
            )
            .await
            .unwrap()
            .unwrap();
        assert!(finished.success, "{finished:?}");
        let (bob, _, _) = sop_session_fixture(
            &tmp,
            &[],
            SopExecutionMode::Auto,
            Some(PrincipalScope::new("user:bob")),
            Some((engine.clone(), shared.clone())),
            with_audit,
        )
        .await;
        let history = bob
            .execute_tool_for_test("sop_status", serde_json::json!({"sop_name":"audit-sop"}))
            .await
            .unwrap()
            .unwrap();
        assert!(
            !history.output.contains(&run_id),
            "finished run leaked: {history:?}"
        );
    }
}

#[tokio::test]
async fn sop_foreign_resume_is_refused_before_gate_or_queue_mutation() {
    use crate::sop::types::SopExecutionMode;
    use zeroclaw_api::memory_traits::PrincipalScope;
    let tmp = tempfile::TempDir::new().unwrap();
    let (alice, engine, shared) =
        owned_session_with_sop_audit(&tmp, &[], SopExecutionMode::Supervised).await;
    let started = alice
        .execute_tool_for_test(
            "sop_execute",
            serde_json::json!({"name":"audit-sop", "payload":"PRIVATE-GATE"}),
        )
        .await
        .unwrap()
        .unwrap();
    assert!(started.success, "{started:?}");
    let run_id = engine
        .lock()
        .unwrap()
        .active_runs()
        .keys()
        .next()
        .unwrap()
        .clone();
    let before = serde_json::to_value(engine.lock().unwrap().get_run(&run_id).unwrap()).unwrap();
    let (bob, _, _) = sop_session_fixture(
        &tmp,
        &["sop_approve", "sop_advance"],
        SopExecutionMode::Supervised,
        Some(PrincipalScope::new("user:bob")),
        Some((engine.clone(), shared.clone())),
        true,
    )
    .await;
    for (name, args) in [
        ("sop_approve", serde_json::json!({"run_id":run_id})),
        (
            "sop_advance",
            serde_json::json!({"run_id":run_id,"status":"completed","output":"BOB-OUTPUT"}),
        ),
    ] {
        let queue = crate::sop::executor::new_live_action_queue();
        let refused = crate::sop::executor::scope_live_action_queue(
            queue.clone(),
            bob.execute_tool_for_test(name, args.clone()),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(!refused.success, "{refused:?}");
        assert!(refused.output.is_empty(), "{refused:?}");
        assert!(crate::sop::executor::drain_live_actions(&queue).is_empty());
        let absent = bob
            .execute_tool_for_test(name, {
                let mut absent = args.clone();
                absent["run_id"] = serde_json::json!("missing");
                absent
            })
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            refused.error, absent.error,
            "foreign existence must be opaque"
        );
        let pipeline = bob
            .execute_tool_for_test(
                "execute_pipeline",
                serde_json::json!({"steps":[{"tool":name,"args":args}]}),
            )
            .await
            .unwrap()
            .unwrap();
        assert!(!pipeline.success, "{pipeline:?}");
        assert_eq!(
            serde_json::to_value(engine.lock().unwrap().get_run(&run_id).unwrap()).unwrap(),
            before
        );
    }
    assert!(
        sop_audit_rows(&shared, Some(&PrincipalScope::new("user:bob")))
            .await
            .is_empty()
    );
    let queue = crate::sop::executor::new_live_action_queue();
    let own = crate::sop::executor::scope_live_action_queue(
        queue.clone(),
        alice.execute_tool_for_test("sop_approve", serde_json::json!({"run_id":run_id})),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(own.success, "{own:?}");
    assert_eq!(crate::sop::executor::drain_live_actions(&queue).len(), 1);
}

#[tokio::test]
async fn sop_operator_completion_audits_the_original_owner_only() {
    use crate::sop::types::SopExecutionMode;
    use zeroclaw_api::memory_traits::PrincipalScope;
    let tmp = tempfile::TempDir::new().unwrap();
    let (alice, engine, shared) =
        owned_session_with_sop_audit(&tmp, &[], SopExecutionMode::Auto).await;
    let started = alice
        .execute_tool_for_test(
            "sop_execute",
            serde_json::json!({"name":"audit-sop","payload":"PRIVATE-OPERATOR-PAYLOAD"}),
        )
        .await
        .unwrap()
        .unwrap();
    assert!(started.success, "{started:?}");
    let run_id = engine
        .lock()
        .unwrap()
        .active_runs()
        .keys()
        .next()
        .unwrap()
        .clone();
    let advance = alice.execute_tool_for_test("sop_advance", serde_json::json!({"run_id":run_id,"status":"completed","output":"PRIVATE-EARLIER-OUTPUT"})).await.unwrap().unwrap();
    assert!(advance.success, "{advance:?}");
    let (operator, _, _) = sop_session_fixture(
        &tmp,
        &[],
        SopExecutionMode::Auto,
        None,
        Some((engine.clone(), shared.clone())),
        true,
    )
    .await;
    let completed = operator.execute_tool_for_test("sop_advance", serde_json::json!({"run_id":run_id,"status":"completed","output":"OPERATOR-FINAL-OUTPUT"})).await.unwrap().unwrap();
    assert!(completed.success, "{completed:?}");
    let shared_rows = sop_audit_rows(&shared, None).await;
    let private_rows = sop_audit_rows(&shared, Some(&PrincipalScope::new("user:alice"))).await;
    for marker in [
        "PRIVATE-OPERATOR-PAYLOAD",
        "PRIVATE-EARLIER-OUTPUT",
        "OPERATOR-FINAL-OUTPUT",
    ] {
        assert!(
            !shared_rows.contains(marker),
            "shared audit leaked {marker}: {shared_rows}"
        );
        assert!(
            private_rows.contains(marker),
            "missing owner audit {marker}: {private_rows}"
        );
    }
    assert!(private_rows.contains("completed"));
}

use crate::sop::SopAuditLogger;
struct AuditProbe(Arc<SopAuditLogger>);
zeroclaw_api::mock_tool_attribution!(AuditProbe);

#[async_trait]
impl Tool for AuditProbe {
    fn name(&self) -> &str {
        "source_probe"
    }
    fn description(&self) -> &str {
        "write through the caller's actual SOP audit handle"
    }
    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({"type":"object"})
    }
    async fn execute(&self, _: serde_json::Value) -> anyhow::Result<ToolResult> {
        self.0
            .log_step_result(
                "source-identity",
                &crate::sop::SopStepResult {
                    step_number: 1,
                    status: crate::sop::SopStepStatus::Completed,
                    output: "actual-memory-identity".into(),
                    started_at: "2026-10-15T00:00:00Z".into(),
                    completed_at: None,
                    effective_agent: Some("test-agent".into()),
                    tool_calls: Vec::new(),
                },
            )
            .await?;
        Ok(ToolResult {
            success: true,
            output: "audit written".into(),
            error: None,
        })
    }
}

#[tokio::test]
async fn native_sop_self_build_reuses_initial_memory_and_caller_handles_are_exact() {
    let tmp = tempfile::TempDir::new().unwrap();
    crate::install_default_ports();
    let mut config = two_provider_config(&tmp);
    config.sop.sops_dir = Some(tmp.path().join("sops").display().to_string());
    let actual: Arc<dyn Memory> =
        Arc::new(zeroclaw_memory::SqliteMemory::new("identity", tmp.path()).unwrap());
    let memory = Arc::new(StableMemory {
        actual: Arc::clone(&actual),
        calls: Default::default(),
    });
    let request_memory = Arc::clone(&actual);
    let source = StatefulRecipe {
        recipe: Box::new(move |inputs: crate::composition::NativeRecipeInputs<'_>| {
            assert!(Arc::ptr_eq(inputs.request.memory, &request_memory));
            assert!(inputs.sop_engine.is_some());
            Ok(crate::tools::AllToolsResult::from_prebuilt_tools(vec![
                Box::new(AuditProbe(
                    inputs
                        .sop_audit
                        .unwrap()
                        .downcast_arc::<SopAuditLogger>()
                        .unwrap(),
                )),
            ]))
        }),
        refuse_selection: false,
    };
    let caps = RuntimeCapabilities {
        memory: memory.clone(),
        tools: Arc::new(source),
        ..crate::composition::test_support::capabilities_with_providers(Arc::new(
            RecordingProviders::default(),
        ))
    };
    let agent = Agent::from_config_with_capabilities(&config, "test-agent", &caps, None)
        .await
        .unwrap();
    assert!(
        agent
            .execute_tool_for_test("source_probe", serde_json::json!({}))
            .await
            .unwrap()
            .unwrap()
            .success
    );
    assert_eq!(memory.calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert!(
        actual
            .get("sop_step_source-identity_1")
            .await
            .unwrap()
            .unwrap()
            .content
            .contains("actual-memory-identity")
    );

    let (engine, audit) = crate::sop::build_sop_engine(
        config.sop.clone(),
        &config.decision_models,
        &config.data_dir,
        &config.install_root_dir(),
        Arc::clone(&actual),
        Default::default(),
    );
    let expected_engine = Arc::downgrade(&engine);
    let expected_audit = Arc::downgrade(&audit);
    let source = StatefulRecipe {
        recipe: Box::new(move |inputs: crate::composition::NativeRecipeInputs<'_>| {
            assert!(Arc::ptr_eq(
                &inputs
                    .sop_engine
                    .as_ref()
                    .unwrap()
                    .downcast_arc::<std::sync::Mutex<crate::sop::SopEngine>>()
                    .unwrap(),
                &expected_engine.upgrade().unwrap()
            ));
            assert!(Arc::ptr_eq(
                &inputs
                    .sop_audit
                    .as_ref()
                    .unwrap()
                    .downcast_arc::<SopAuditLogger>()
                    .unwrap(),
                &expected_audit.upgrade().unwrap()
            ));
            Ok(crate::tools::AllToolsResult::from_prebuilt_tools(Vec::new()))
        }),
        refuse_selection: false,
    };
    let caps = RuntimeCapabilities {
        tools: Arc::new(source),
        ..caps
    };
    Agent::from_live_config_with_tui_env_and_principal_tools_and_capabilities(
        zeroclaw_config::live::LiveConfig::new(config).handle(),
        "test-agent",
        None,
        false,
        false,
        None,
        Some(engine.into()),
        Some(audit.into()),
        None,
        caps,
        None,
    )
    .await
    .unwrap();
    assert_eq!(memory.calls.load(std::sync::atomic::Ordering::SeqCst), 2);
}
