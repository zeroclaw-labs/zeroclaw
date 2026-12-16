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
    BoxedLiveSopAction, LiveSopDirective, LiveSopExecuteStep, LiveSopStopTicket, LiveStepOutcome,
    SopAuditHandle, SopEngineHandle, SopRuntimePort, SopToolBuildRequest, StepScopeFilter,
};

use super::audit::SopAuditLogger;
use super::engine::{OrphanedRunSettlement, SopEngine};
use super::executor::QueuedSopAction;
use super::types::{SopRunAction, SopStep, SopStepResult, SopStepStatus};

impl From<Arc<Mutex<SopEngine>>> for SopEngineHandle {
    fn from(engine: Arc<Mutex<SopEngine>>) -> Self {
        Self::new(engine)
    }
}

impl From<Arc<SopAuditLogger>> for SopAuditHandle {
    fn from(audit: Arc<SopAuditLogger>) -> Self {
        Self::new(audit)
    }
}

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
}

struct DefaultSopRuntimePort;

struct GoalStopTicket {
    engine: Arc<Mutex<SopEngine>>,
    run_id: String,
    unstarted: OrphanedRunSettlement,
    begun: OrphanedRunSettlement,
}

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

    fn prepare_goal_live_action(
        &self,
        action: &BoxedLiveSopAction,
        pending: &VecDeque<BoxedLiveSopAction>,
    ) -> Result<Option<LiveSopStopTicket>> {
        let mut current = None;
        let result: Result<Option<LiveSopStopTicket>> = (|| {
            let queued = action
                .downcast_ref::<QueuedSopAction>()
                .ok_or_else(|| anyhow::Error::msg("unexpected Goal live SOP action payload"))?;
            let SopRunAction::ExecuteStep { run_id, step, .. } = &queued.action else {
                return Ok(None);
            };
            let mut engine = queued.engine.lock().unwrap_or_else(|e| e.into_inner());
            let unstarted = engine.goal_operation_stop_settlement(run_id, step.number, false)?;
            let begun = match engine
                .validate_goal_live_step(run_id)
                .and_then(|()| engine.goal_operation_stop_settlement(run_id, step.number, true))
            {
                Ok(begun) => begun,
                Err(error) => {
                    current = Some((Arc::clone(&queued.engine), run_id.clone(), unstarted));
                    return Err(error);
                }
            };
            Ok(Some(Box::new(GoalStopTicket {
                engine: Arc::clone(&queued.engine),
                run_id: run_id.clone(),
                unstarted,
                begun,
            }) as LiveSopStopTicket))
        })();
        result.map_err(|mut error| {
            let mut seen = HashSet::new();
            if let Some((engine, run_id, settlement)) = current {
                seen.insert((Arc::as_ptr(&engine) as usize, run_id.clone()));
                if let Err(cleanup) = engine
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .settle_orphaned_run(&run_id, settlement)
                {
                    error = error.context(format!("Goal SOP cleanup for {run_id}: {cleanup:#}"));
                }
            }
            for diagnostic in settle_goal_pending(pending, &mut seen) {
                error = error.context(diagnostic);
            }
            error
        })
    }

    fn settle_goal_live_actions(
        &self,
        current: Option<(LiveSopStopTicket, bool)>,
        pending: &VecDeque<BoxedLiveSopAction>,
    ) -> Vec<String> {
        let mut seen = HashSet::new();
        let mut diagnostics = Vec::new();
        if let Some((ticket, begun)) = current {
            if let Ok(ticket) = ticket.downcast::<GoalStopTicket>() {
                let GoalStopTicket {
                    engine,
                    run_id,
                    unstarted,
                    begun: started,
                } = *ticket;
                seen.insert((Arc::as_ptr(&engine) as usize, run_id.clone()));
                let settlement = if begun { started } else { unstarted };
                if let Err(error) = engine
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .settle_orphaned_run(&run_id, settlement)
                {
                    diagnostics.push(format!("Goal SOP cleanup for {run_id}: {error:#}"));
                }
            } else {
                diagnostics.push("unexpected Goal SOP stop ticket".into());
            }
        }
        diagnostics.extend(settle_goal_pending(pending, &mut seen));
        diagnostics
    }

    async fn audit_goal_live_stop(
        &self,
        continuation: BoxedLiveSopAction,
        outcome: LiveStepOutcome,
    ) -> Result<()> {
        let cont = continuation
            .downcast::<LiveStepContinuation>()
            .map_err(|_| anyhow::Error::msg("unexpected live SOP step continuation"))?;
        let result = SopStepResult {
            step_number: cont.step_number,
            status: SopStepStatus::Failed,
            output: outcome.output,
            started_at: cont.started_at,
            completed_at: Some(super::engine::now_iso8601()),
            effective_agent: outcome.effective_agent,
            tool_calls: outcome.tool_calls,
        };
        super::executor::audit_sop_step(cont.audit.as_deref(), &cont.run_id, &result, None).await;
        Ok(())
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
}

fn settle_goal_pending(
    pending: &VecDeque<BoxedLiveSopAction>,
    seen: &mut HashSet<(usize, String)>,
) -> Vec<String> {
    let mut diagnostics = Vec::new();
    for action in pending {
        let Some(queued) = action.downcast_ref::<QueuedSopAction>() else {
            diagnostics.push("unexpected queued Goal SOP action".into());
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
        let mut engine = queued.engine.lock().unwrap_or_else(|e| e.into_inner());
        if let Err(error) = engine
            .goal_operation_stop_settlement(run_id, step, false)
            .and_then(|settlement| engine.settle_orphaned_run(run_id, settlement))
        {
            diagnostics.push(format!("Goal SOP queued cleanup for {run_id}: {error:#}"));
        }
    }
    diagnostics
}

pub(crate) fn default_sop_runtime_port() -> Arc<dyn SopRuntimePort> {
    Arc::new(DefaultSopRuntimePort)
}
