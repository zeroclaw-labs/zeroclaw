//! Default [`SopRuntimePort`] implementation backed by `crate::sop`.

use std::any::Any;
use std::collections::{HashSet, VecDeque};
use std::sync::{Arc, Mutex};

use anyhow::Result;
use async_trait::async_trait;
use zeroclaw_api::tool::Tool;
use zeroclaw_config::schema::Config;
use zeroclaw_memory::Memory;

use crate::live_config_authority::AgentExecutionCapability;
use crate::ports::sop::{
    BoxedLiveSopAction, LiveSopDirective, LiveSopExecuteStep, LiveStepOutcome, SopAuditHandle,
    SopEngineHandle, SopRuntimePort, SopToolBuildRequest, StepScopeFilter,
};

use super::audit::SopAuditLogger;
use super::engine::{OrphanedRunSettlement, SopEngine};
use super::executor::QueuedSopAction;
use super::types::{SopRunAction, SopStep, SopStepResult, SopStepStatus};

/// Live step scope filter resolving `SOP_CONTROL_TOOLS` plus the step's
/// declared scope against the engine's config.
struct LiveStepScopeFilter {
    engine: Arc<Mutex<SopEngine>>,
    run_id: String,
    step: SopStep,
}

impl std::fmt::Debug for LiveStepScopeFilter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LiveStepScopeFilter")
            .field("run_id", &self.run_id)
            .field("step", &self.step.number)
            .finish_non_exhaustive()
    }
}

impl StepScopeFilter for LiveStepScopeFilter {
    fn excluded(&self, registry_names: &[String]) -> Vec<String> {
        let mut excluded: Vec<String> = super::active_scope::SOP_CONTROL_TOOLS
            .iter()
            .map(|t| (*t).to_string())
            .collect();

        let active_scope = {
            let engine = match self.engine.lock() {
                Ok(engine) => engine,
                Err(poisoned) => {
                    ::zeroclaw_log::record!(
                        WARN,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                            .with_category(::zeroclaw_log::EventCategory::Tool)
                            .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                            .with_attrs(::serde_json::json!({
                                "run_id": self.run_id,
                                "step": self.step.number,
                            })),
                        "SOP engine lock poisoned while resolving step tool scope; recovering guard for read"
                    );
                    poisoned.into_inner()
                }
            };
            super::active_scope::resolve_active_step_scope(
                &self.run_id,
                &self.step,
                engine.config(),
                registry_names,
            )
        };

        if let Some(active_scope) = active_scope {
            for tool in active_scope.excluded {
                if !excluded.iter().any(|e| e.eq_ignore_ascii_case(&tool)) {
                    excluded.push(tool);
                }
            }
        }
        excluded.sort();
        excluded
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

struct LiveStepContinuation {
    engine: Arc<Mutex<SopEngine>>,
    audit: Option<Arc<SopAuditLogger>>,
    run_audit: Option<Arc<SopAuditLogger>>,
    run_id: String,
    step_number: u32,
    started_at: String,
    goal_settlement: Option<OrphanedRunSettlement>,
}

pub(super) fn settle_stopped_sop_work(
    current: Option<(&Arc<Mutex<SopEngine>>, &str, OrphanedRunSettlement)>,
    pending: &VecDeque<BoxedLiveSopAction>,
) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut diagnostics = Vec::new();
    if let Some((engine, run_id, settlement)) = current {
        seen.insert((Arc::as_ptr(engine) as usize, run_id.to_owned()));
        let mut guard = engine
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Err(error) = guard.settle_orphaned_run(run_id, settlement) {
            diagnostics.push(format!("Goal SOP cleanup for {run_id}: {error:#}"));
        }
    }
    for action in pending {
        let Some(queued) = action.downcast_ref::<QueuedSopAction>() else {
            diagnostics.push("unexpected queued Goal SOP action payload".to_owned());
            continue;
        };
        let (run_id, step) = match &queued.action {
            SopRunAction::ExecuteStep { run_id, step, .. }
            | SopRunAction::DeterministicStep { run_id, step, .. } => (run_id, step.number),
            _ => continue,
        };
        if !seen.insert((Arc::as_ptr(&queued.engine) as usize, run_id.clone())) {
            continue;
        }
        let mut guard = queued
            .engine
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let cleanup = guard
            .goal_operation_stop_settlement(run_id, step, false)
            .and_then(|kind| guard.settle_orphaned_run(run_id, kind));
        if let Err(error) = cleanup {
            diagnostics.push(format!("Goal SOP queued cleanup for {run_id}: {error:#}"));
        }
    }
    diagnostics
}

struct DefaultSopRuntimePort;

#[async_trait]
impl SopRuntimePort for DefaultSopRuntimePort {
    fn build_sop_engine(
        &self,
        config: &Config,
        memory: Arc<dyn Memory>,
        execution_capability: Option<AgentExecutionCapability>,
    ) -> Option<(SopEngineHandle, SopAuditHandle)> {
        let (engine, audit) = super::build_sop_engine_with_capability(
            config.sop.clone(),
            &config.decision_models,
            &config.data_dir,
            &config.install_root_dir(),
            memory,
            Default::default(),
            execution_capability,
        );
        Some((engine.into(), audit.into()))
    }

    fn register_sop_tools(
        &self,
        request: SopToolBuildRequest<'_>,
        should_register: &mut dyn FnMut(&str) -> bool,
        push_tool: &mut dyn FnMut(Arc<dyn Tool>),
    ) {
        let Some(sop_engine) = request.sop_engine.downcast_arc::<Mutex<SopEngine>>() else {
            return;
        };
        let sop_audit = request
            .sop_audit
            .and_then(|audit| audit.downcast_arc::<SopAuditLogger>());

        if should_register("sop_list") {
            push_tool(Arc::new(super::tools::SopListTool::new(Arc::clone(
                &sop_engine,
            ))));
        }

        if let Some(ref sop_audit) = sop_audit {
            // The audit logger follows the session too: once it is pinned to an
            // owner, run payloads and step outputs are audited on that owner's
            // plane rather than through the shared logger captured here.
            if should_register("sop_execute") {
                push_tool(Arc::new(
                    super::tools::SopExecuteTool::new(Arc::clone(&sop_engine))
                        .with_audit(Arc::clone(sop_audit))
                        .with_session_memory(Arc::clone(request.session_memory))
                        .with_initiator(request.agent_alias),
                ));
            }
            if should_register("sop_advance") {
                push_tool(Arc::new(
                    super::tools::SopAdvanceTool::new(Arc::clone(&sop_engine))
                        .with_audit(Arc::clone(sop_audit))
                        .with_session_memory(Arc::clone(request.session_memory)),
                ));
            }
            if should_register("sop_approve") {
                push_tool(Arc::new(
                    super::tools::SopApproveTool::new(Arc::clone(&sop_engine))
                        .with_agent_alias(request.agent_alias)
                        .with_audit(Arc::clone(sop_audit))
                        .with_session_memory(Arc::clone(request.session_memory)),
                ));
            }
        } else {
            if should_register("sop_execute") {
                push_tool(Arc::new(
                    super::tools::SopExecuteTool::new(Arc::clone(&sop_engine))
                        .with_session_memory(Arc::clone(request.session_memory))
                        .with_initiator(request.agent_alias),
                ));
            }
            if should_register("sop_advance") {
                push_tool(Arc::new(
                    super::tools::SopAdvanceTool::new(Arc::clone(&sop_engine))
                        .with_session_memory(Arc::clone(request.session_memory)),
                ));
            }
            if should_register("sop_approve") {
                push_tool(Arc::new(
                    super::tools::SopApproveTool::new(Arc::clone(&sop_engine))
                        .with_session_memory(Arc::clone(request.session_memory))
                        .with_agent_alias(request.agent_alias),
                ));
            }
        }

        if should_register("sop_status") {
            push_tool(Arc::new(
                super::tools::SopStatusTool::new(Arc::clone(&sop_engine))
                    .with_session_memory(Arc::clone(request.session_memory))
                    .with_collector(super::SopMetricsCollector::shared()),
            ));
        }

        if request.root_config.sop.procedural_memory_enabled && should_register("sop_workshop") {
            push_tool(Arc::new(super::tools::SopWorkshopTool::new(
                Arc::clone(&sop_engine),
                request.root_config.install_root_dir(),
            )));
        }
    }

    fn poll_live_action(
        &self,
        action: BoxedLiveSopAction,
        agent_alias: Option<&str>,
        deterministic_steps_driven: &mut usize,
    ) -> Result<LiveSopDirective> {
        let queued = action
            .downcast::<QueuedSopAction>()
            .map_err(|_| anyhow::Error::msg("unexpected live SOP action payload"))?;
        let QueuedSopAction {
            engine,
            audit,
            action,
        } = *queued;

        match action {
            SopRunAction::ExecuteStep {
                run_id,
                step,
                context,
                execution_witness,
            } => {
                let goal_settlement =
                    if crate::goal_accounting::GoalForegroundContext::is_participating() {
                        use zeroclaw_kernel::agent::turn::GoalToolPhaseIntegrityError;

                        let mut guard = engine
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        let settlement = guard
                            .goal_operation_stop_settlement(&run_id, step.number, false)
                            .map_err(|error| {
                                error.context(GoalToolPhaseIntegrityError(
                                    "live SOP action has no exact held cleanup binding",
                                ))
                            })?;
                        if let Err(error) = guard.validate_goal_live_step(&run_id) {
                            let mut error = error.context(GoalToolPhaseIntegrityError(
                                "live SOP action lost its admitted revision",
                            ));
                            if let Err(cleanup_error) =
                                guard.settle_orphaned_run(&run_id, settlement)
                            {
                                error = error.context(format!(
                                    "Goal SOP cleanup for {run_id}: {cleanup_error:#}"
                                ));
                            }
                            return Err(error);
                        }
                        Some(guard.goal_operation_stop_settlement(&run_id, step.number, true)?)
                    } else {
                        None
                    };
                let managed = match engine.lock() {
                    Ok(guard) => guard.has_execution_capability(),
                    Err(poisoned) => poisoned.into_inner().has_execution_capability(),
                };
                if managed && execution_witness.is_none() {
                    return Err(anyhow::Error::msg(
                        "managed SOP ExecuteStep is missing its authority witness",
                    ));
                }
                let execution_admission = execution_witness
                    .as_ref()
                    .map(|witness| {
                        let alias = step.agent.as_deref().or(agent_alias).ok_or_else(|| {
                            ::zeroclaw_log::record!(
                                WARN,
                                ::zeroclaw_log::Event::new(
                                    module_path!(),
                                    ::zeroclaw_log::Action::Reject
                                )
                                .with_category(::zeroclaw_log::EventCategory::Agent)
                                .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                                .with_attrs(::serde_json::json!({
                                    "run_id": run_id,
                                    "step": step.number,
                                })),
                                "managed SOP step has no executing agent"
                            );
                            anyhow::Error::msg("managed SOP step has no executing agent")
                        })?;
                        witness.admit(alias).map_err(anyhow::Error::from)
                    })
                    .transpose()?;

                let started_at = super::engine::now_iso8601();
                let run_owner = {
                    let guard = match engine.lock() {
                        Ok(guard) => guard,
                        Err(poisoned) => poisoned.into_inner(),
                    };
                    guard
                        .get_run(&run_id)
                        .and_then(|run| run.memory_owner.clone())
                };
                let run_audit = super::audit::audit_for_run(audit.clone(), run_owner.as_ref());
                let step_number = step.number;
                let step_agent = step.agent.clone();
                let step_scope = Arc::new(LiveStepScopeFilter {
                    engine: Arc::clone(&engine),
                    run_id: run_id.clone(),
                    step,
                });

                let engine_handle = SopEngineHandle::from(Arc::clone(&engine));
                let run_audit_handle = run_audit.clone().map(SopAuditHandle::from);
                let continuation = Box::new(LiveStepContinuation {
                    engine,
                    audit,
                    run_audit,
                    run_id: run_id.clone(),
                    step_number,
                    started_at,
                    goal_settlement,
                });

                Ok(LiveSopDirective::ExecuteStep(Box::new(
                    LiveSopExecuteStep {
                        run_id,
                        step_number,
                        step_agent,
                        context,
                        execution_admission,
                        run_owner,
                        engine: engine_handle,
                        run_audit: run_audit_handle,
                        step_scope,
                        continuation,
                    },
                )))
            }
            SopRunAction::WaitApproval { run_id, step, .. } => {
                ::zeroclaw_log::record!(
                    INFO,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_attrs(::serde_json::json!({
                            "run_id": run_id,
                            "step": step.number,
                        })),
                    "SOP live executor paused for approval"
                );
                Ok(LiveSopDirective::Done)
            }
            SopRunAction::DeterministicStep { ref run_id, .. } => {
                let run_id = run_id.clone();
                if *deterministic_steps_driven >= super::executor::MAX_HEADLESS_DRIVE_STEPS {
                    super::executor::fail_exhausted_step_budget(&engine, &run_id);
                    return Ok(LiveSopDirective::Done);
                }
                *deterministic_steps_driven += 1;
                let next = {
                    let mut guard = match engine.lock() {
                        Ok(guard) => guard,
                        Err(poisoned) => poisoned.into_inner(),
                    };
                    guard.advance_headless_deterministic_step(&run_id, action)?
                };
                Ok(LiveSopDirective::YieldAndContinue {
                    next_action: Box::new(QueuedSopAction {
                        engine,
                        audit,
                        action: next,
                    }),
                })
            }
            SopRunAction::CheckpointWait { run_id, step, .. } => {
                ::zeroclaw_log::record!(
                    INFO,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_attrs(::serde_json::json!({
                            "run_id": run_id,
                            "step": step.number,
                        })),
                    "SOP live executor paused at checkpoint"
                );
                Ok(LiveSopDirective::Done)
            }
            SopRunAction::Pending {
                run_id,
                step,
                reason,
                ..
            } => {
                ::zeroclaw_log::record!(
                    INFO,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_attrs(::serde_json::json!({
                            "run_id": run_id,
                            "step": step,
                            "reason": reason,
                        })),
                    "SOP live executor pending on step dependencies"
                );
                Ok(LiveSopDirective::Done)
            }
            SopRunAction::Completed { run_id, sop_name } => {
                ::zeroclaw_log::record!(
                    INFO,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_attrs(::serde_json::json!({
                            "run_id": run_id,
                            "sop_name": sop_name,
                        })),
                    "SOP live executor completed run"
                );
                Ok(LiveSopDirective::Done)
            }
            SopRunAction::Cancelled { run_id, sop_name } => {
                ::zeroclaw_log::record!(
                    INFO,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Cancel)
                        .with_attrs(::serde_json::json!({
                            "run_id": run_id,
                            "sop_name": sop_name,
                        })),
                    "SOP live executor observed cancelled run"
                );
                Ok(LiveSopDirective::Done)
            }
            SopRunAction::Failed {
                run_id,
                sop_name,
                reason,
            } => {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({
                            "run_id": run_id,
                            "sop_name": sop_name,
                            "reason": reason,
                        })),
                    "SOP live executor failed run"
                );
                Ok(LiveSopDirective::Done)
            }
        }
    }

    async fn complete_live_step(
        &self,
        continuation: BoxedLiveSopAction,
        outcome: LiveStepOutcome,
    ) -> Result<BoxedLiveSopAction> {
        let cont = continuation
            .downcast::<LiveStepContinuation>()
            .map_err(|_| anyhow::Error::msg("unexpected live SOP step continuation"))?;
        let LiveStepContinuation {
            engine,
            audit,
            run_audit,
            run_id,
            step_number,
            started_at,
            goal_settlement: _,
        } = *cont;

        let completed_at = super::engine::now_iso8601();
        let step_result = SopStepResult {
            step_number,
            status: if outcome.success {
                SopStepStatus::Completed
            } else {
                SopStepStatus::Failed
            },
            output: outcome.output,
            started_at,
            completed_at: Some(completed_at),
            effective_agent: outcome.effective_agent,
            tool_calls: outcome.tool_calls,
        };

        let (next_action, finished_run) =
            super::executor::advance_sop_step(&engine, &run_id, step_result.clone())?;
        super::executor::audit_sop_step(
            run_audit.as_deref(),
            &run_id,
            &step_result,
            finished_run.as_ref(),
        )
        .await;

        Ok(Box::new(QueuedSopAction {
            engine,
            audit,
            action: next_action,
        }))
    }

    fn stop_live_goal_queue(&self, pending: &VecDeque<BoxedLiveSopAction>) -> Vec<String> {
        settle_stopped_sop_work(None, pending)
    }

    async fn stop_live_goal_step(
        &self,
        continuation: BoxedLiveSopAction,
        outcome: LiveStepOutcome,
        pending: VecDeque<BoxedLiveSopAction>,
    ) -> Vec<String> {
        let Ok(cont) = continuation.downcast::<LiveStepContinuation>() else {
            let mut diagnostics = vec!["unexpected live Goal SOP step continuation".to_owned()];
            diagnostics.extend(settle_stopped_sop_work(None, &pending));
            return diagnostics;
        };
        let LiveStepContinuation {
            engine,
            run_audit,
            run_id,
            step_number,
            started_at,
            goal_settlement,
            ..
        } = *cont;
        let diagnostics = if let Some(settlement) = goal_settlement {
            settle_stopped_sop_work(Some((&engine, &run_id, settlement)), &pending)
        } else {
            let mut diagnostics = vec!["active Goal SOP step has no cleanup binding".to_owned()];
            diagnostics.extend(settle_stopped_sop_work(None, &pending));
            diagnostics
        };
        let step_result = SopStepResult {
            step_number,
            status: SopStepStatus::Failed,
            output: outcome.output,
            started_at,
            completed_at: Some(super::engine::now_iso8601()),
            effective_agent: outcome.effective_agent,
            tool_calls: outcome.tool_calls,
        };
        super::executor::audit_sop_step(run_audit.as_deref(), &run_id, &step_result, None).await;
        diagnostics
    }
}

pub(crate) fn default_sop_runtime_port() -> Arc<dyn SopRuntimePort> {
    Arc::new(DefaultSopRuntimePort)
}
