//! SOP runtime port, opaque handles, and task-local step execution seams.
//!
//! Kernel modules (`agent/`, core `tools/`, `composition`) interact with the
//! SOP subsystem strictly through this module so they carry zero direct imports
//! of `crate::sop`.

use std::any::Any;
use std::collections::VecDeque;
use std::fmt;
use std::future::Future;
use std::sync::{Arc, Mutex, OnceLock};

use anyhow::Result;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use zeroclaw_api::memory_traits::PrincipalScope;
use zeroclaw_api::tool::Tool;
use zeroclaw_config::schema::Config;
use zeroclaw_infra::redact::{scrub_credentials, scrub_credentials_value};
use zeroclaw_infra::truncate::truncate_tool_result;
use zeroclaw_memory::Memory;
use zeroclaw_tools::session_memory::SessionMemoryRoute;

use crate::live_config_authority::{AgentExecutionAdmission, AgentExecutionCapability};

const MAX_STEP_TOOL_CALLS: usize = 256;
const MAX_STEP_TOOL_OUTPUT_CHARS: usize = 4096;

// ── Opaque SOP engine / audit handles ──────────────────────────────────

/// Type-erased SOP engine handle carried across kernel boundaries
/// (`composition`, `agent`, `tools`) without importing `crate::sop`.
#[derive(Clone)]
pub struct SopEngineHandle(Arc<dyn Any + Send + Sync>);

impl SopEngineHandle {
    /// Wrap a concrete SOP engine `Arc` in an opaque handle.
    #[must_use]
    pub fn new<T: Send + Sync + 'static>(inner: Arc<T>) -> Self {
        Self(inner)
    }

    /// Recover the underlying concrete `Arc<T>` when the type matches.
    #[must_use]
    pub fn downcast_arc<T: Send + Sync + 'static>(&self) -> Option<Arc<T>> {
        Arc::downcast::<T>(Arc::clone(&self.0)).ok()
    }
}

impl<T: Send + Sync + 'static> From<Arc<T>> for SopEngineHandle {
    fn from(inner: Arc<T>) -> Self {
        Self::new(inner)
    }
}

impl fmt::Debug for SopEngineHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SopEngineHandle").finish_non_exhaustive()
    }
}

/// Type-erased SOP audit logger handle carried across kernel boundaries.
#[derive(Clone)]
pub struct SopAuditHandle(Arc<dyn Any + Send + Sync>);

impl SopAuditHandle {
    /// Wrap a concrete SOP audit logger `Arc` in an opaque handle.
    #[must_use]
    pub fn new<T: Send + Sync + 'static>(inner: Arc<T>) -> Self {
        Self(inner)
    }

    /// Recover the underlying concrete `Arc<T>` when the type matches.
    #[must_use]
    pub fn downcast_arc<T: Send + Sync + 'static>(&self) -> Option<Arc<T>> {
        Arc::downcast::<T>(Arc::clone(&self.0)).ok()
    }
}

impl<T: Send + Sync + 'static> From<Arc<T>> for SopAuditHandle {
    fn from(inner: Arc<T>) -> Self {
        Self::new(inner)
    }
}

impl fmt::Debug for SopAuditHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SopAuditHandle").finish_non_exhaustive()
    }
}

// ── Step scope filter + canonical task-local ───────────────────────────

/// Tool-exclusion filter carried across a headless or live SOP step turn and
/// inherited by any child runs spawned inside that step.
pub trait StepScopeFilter: Any + Send + Sync + fmt::Debug {
    /// Tools this step may not call, resolved against `registry_names`.
    fn excluded(&self, registry_names: &[String]) -> Vec<String>;

    /// Downcast escape hatch for SOP-owned callers/tests inspecting the concrete scope.
    fn as_any(&self) -> &dyn Any;
}

/// Cheaply cloneable handle to an active [`StepScopeFilter`].
pub type ActiveStepScopeHandle = Arc<dyn StepScopeFilter>;

#[cfg(test)]
#[derive(Debug)]
pub(crate) struct TestStepScope {
    pub run_id: String,
    pub step_number: u32,
    pub allow: Option<Vec<String>>,
    pub deny: Vec<String>,
}

#[cfg(test)]
impl TestStepScope {
    pub(crate) fn allowing(
        run_id: impl Into<String>,
        step_number: u32,
        allow: &[&str],
    ) -> ActiveStepScopeHandle {
        Arc::new(Self {
            run_id: run_id.into(),
            step_number,
            allow: Some(allow.iter().map(|name| (*name).to_string()).collect()),
            deny: Vec::new(),
        })
    }

    pub(crate) fn control_only(run_id: impl Into<String>) -> ActiveStepScopeHandle {
        Arc::new(Self {
            run_id: run_id.into(),
            step_number: 1,
            allow: None,
            deny: Vec::new(),
        })
    }
}

#[cfg(test)]
impl StepScopeFilter for TestStepScope {
    fn excluded(&self, registry_names: &[String]) -> Vec<String> {
        let mut out: Vec<String> = SOP_TOOL_NAMES
            .iter()
            .map(|name| (*name).to_string())
            .collect();
        for name in registry_names {
            let denied = self.deny.iter().any(|d| d == name)
                || self
                    .allow
                    .as_ref()
                    .is_some_and(|allow| !allow.iter().any(|a| a == name));
            if denied && !out.iter().any(|existing| existing == name) {
                out.push(name.clone());
            }
        }
        out
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

tokio::task_local! {
    /// The active SOP step scope in force on this task.
    ///
    /// Set once around a headless step's `agent::run` by the SOP driver. Tools
    /// that spawn nested work capture [`active_step_scope`] and restore it via
    /// [`with_inherited_step_scope`] so child runs never widen the step boundary.
    static ACTIVE_STEP_SCOPE: ActiveStepScopeHandle;
}

/// Run `future` with `scope` as the active SOP step scope on this task.
pub async fn with_active_step_scope<T>(
    scope: ActiveStepScopeHandle,
    future: impl Future<Output = T>,
) -> T {
    ACTIVE_STEP_SCOPE.scope(scope, future).await
}

/// Re-establish an inherited step scope on a spawned task. `None` runs `future` unchanged.
pub async fn with_inherited_step_scope<T>(
    scope: Option<ActiveStepScopeHandle>,
    future: impl Future<Output = T>,
) -> T {
    match scope {
        Some(scope) => with_active_step_scope(scope, future).await,
        None => future.await,
    }
}

/// The active SOP step scope on this task, if any.
#[must_use]
pub fn active_step_scope() -> Option<ActiveStepScopeHandle> {
    ACTIVE_STEP_SCOPE.try_with(Arc::clone).ok()
}

// ── Step tool-call capture DTO + canonical task-local ──────────────────

/// One tool invocation executed during an LLM-driven SOP step.
///
/// Captured by the turn loop when a step sink is active on the current task so
/// authoring surfaces can replay the sequence and map data between calls.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema-export", derive(schemars::JsonSchema))]
pub struct StepToolCall {
    /// Zero-based invocation order within the step.
    pub index: u32,
    pub tool: String,
    /// Arguments the tool actually received.
    pub args: serde_json::Value,
    pub success: bool,
    /// Display text of the tool output.
    pub output: String,
    /// Structured output when the tool declared one (`ToolOutput::data`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_data: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Wall-clock duration in milliseconds.
    #[serde(default)]
    pub duration_ms: u64,
}

/// Ordered tool invocations captured while a live or headless SOP step's nested
/// tool loop runs. Scoped per step so concurrent runs never interleave.
pub type StepCallSink = Arc<Mutex<Vec<StepToolCall>>>;

tokio::task_local! {
    static LIVE_STEP_CALL_SINK: Option<StepCallSink>;
}

/// Create a fresh step tool-call capture sink.
#[must_use]
pub fn new_step_call_sink() -> StepCallSink {
    Arc::new(Mutex::new(Vec::new()))
}

/// Scope `sink` on the current task so executed tool calls are captured into it.
pub async fn scope_step_call_sink<T>(sink: StepCallSink, future: impl Future<Output = T>) -> T {
    LIVE_STEP_CALL_SINK.scope(Some(sink), future).await
}

/// True when a SOP step capture sink is active on this task.
#[must_use]
pub fn step_capture_active() -> bool {
    LIVE_STEP_CALL_SINK
        .try_with(|sink| sink.is_some())
        .unwrap_or(false)
}

/// Record one executed tool call into the innermost active step sink.
/// No-op outside a SOP step capture scope.
#[allow(clippy::too_many_arguments)]
pub fn record_step_tool_call(
    tool: &str,
    args: &serde_json::Value,
    success: bool,
    output: String,
    output_data: Option<serde_json::Value>,
    error: Option<&str>,
    duration_ms: u64,
) {
    let _ = LIVE_STEP_CALL_SINK.try_with(|sink| {
        if let Some(sink) = sink
            && let Ok(mut calls) = sink.lock()
        {
            if calls.len() >= MAX_STEP_TOOL_CALLS {
                return;
            }
            let index = u32::try_from(calls.len()).unwrap_or(u32::MAX);
            let scrubbed_args = scrub_credentials(&args.to_string());
            let args = serde_json::from_str(&scrubbed_args).unwrap_or(serde_json::Value::Null);
            let output =
                truncate_tool_result(&scrub_credentials(&output), MAX_STEP_TOOL_OUTPUT_CHARS);
            let output_data = output_data.map(scrub_credentials_value);
            calls.push(StepToolCall {
                index,
                tool: tool.to_string(),
                args,
                success,
                output,
                output_data,
                error: error.map(scrub_credentials),
                duration_ms,
            });
        }
    });
}

/// Drain all captured tool calls from `sink`.
#[must_use]
pub fn drain_step_calls(sink: &StepCallSink) -> Vec<StepToolCall> {
    match sink.lock() {
        Ok(mut calls) => std::mem::take(&mut *calls),
        Err(poisoned) => std::mem::take(&mut *poisoned.into_inner()),
    }
}

// ── Live SOP action queue + driver directives ──────────────────────────

/// Type-erased live SOP action queued by SOP tools during a turn.
pub type BoxedLiveSopAction = Box<dyn Any + Send>;

/// An owner-bound stop settlement for a live step; only its port can consume it.
pub type LiveSopStopTicket = Box<dyn Any + Send>;

/// Per-turn queue capturing live SOP actions emitted by SOP tools.
pub type LiveActionQueue = Arc<Mutex<VecDeque<BoxedLiveSopAction>>>;

tokio::task_local! {
    static LIVE_SOP_ACTION_QUEUE: Option<LiveActionQueue>;
}

/// Create a fresh live SOP action queue for one turn-loop iteration.
#[must_use]
pub fn new_live_action_queue() -> LiveActionQueue {
    Arc::new(Mutex::new(VecDeque::new()))
}

/// Scope `queue` on the current task so SOP tools can enqueue follow-up actions.
pub async fn scope_live_action_queue<T>(
    queue: LiveActionQueue,
    future: impl Future<Output = T>,
) -> T {
    LIVE_SOP_ACTION_QUEUE.scope(Some(queue), future).await
}

/// Push a live SOP action onto the innermost active turn queue (no-op outside a turn).
pub fn enqueue_live_action_boxed(action: BoxedLiveSopAction) {
    let _ = LIVE_SOP_ACTION_QUEUE.try_with(|queue| {
        if let Some(queue) = queue
            && let Ok(mut queue) = queue.lock()
        {
            queue.push_back(action);
        }
    });
}

/// Drain all queued live SOP actions from `queue`.
#[must_use]
pub fn drain_live_actions(queue: &LiveActionQueue) -> Vec<BoxedLiveSopAction> {
    match queue.lock() {
        Ok(mut queue) => queue.drain(..).collect(),
        Err(poisoned) => poisoned.into_inner().drain(..).collect(),
    }
}

/// Payload for [`LiveSopDirective::ExecuteStep`].
pub struct LiveSopExecuteStep {
    pub run_id: String,
    pub step_number: u32,
    pub step_agent: Option<String>,
    pub context: String,
    pub execution_admission: Option<AgentExecutionAdmission>,
    pub run_owner: Option<PrincipalScope>,
    pub engine: SopEngineHandle,
    pub run_audit: Option<SopAuditHandle>,
    pub step_scope: ActiveStepScopeHandle,
    pub continuation: BoxedLiveSopAction,
}

/// Directive returned by [`SopRuntimePort::poll_live_action`] while driving a
/// queued live SOP action inside the agent turn loop.
pub enum LiveSopDirective {
    /// Run an LLM-driven SOP step in the enclosing (or cross-agent re-assembled)
    /// turn loop, then report the outcome via [`SopRuntimePort::complete_live_step`].
    ExecuteStep(Box<LiveSopExecuteStep>),
    /// A deterministic step completed; yield to the runtime and poll `next_action`.
    YieldAndContinue { next_action: BoxedLiveSopAction },
    /// The action paused (approval / checkpoint / pending) or reached a terminal state.
    Done,
}

/// Outcome of executing a [`LiveSopDirective::ExecuteStep`] in the turn loop.
pub struct LiveStepOutcome {
    pub success: bool,
    pub output: String,
    pub effective_agent: Option<String>,
    pub tool_calls: Vec<StepToolCall>,
}

/// Inputs required to construct SOP tools for an agent tool registry.
pub struct SopToolBuildRequest<'a> {
    pub sop_engine: &'a SopEngineHandle,
    pub sop_audit: Option<&'a SopAuditHandle>,
    pub session_memory: &'a Arc<SessionMemoryRoute>,
    pub agent_alias: &'a str,
    pub root_config: &'a Config,
}

// ── Narrow SopRuntimePort trait ────────────────────────────────────────

/// Narrow port decoupling kernel modules (`agent/`, core `tools/`, `composition`)
/// from the `sop` subsystem.
#[async_trait]
pub trait SopRuntimePort: Send + Sync {
    /// Build a locally owned `(SopEngineHandle, SopAuditHandle)` pair for native
    /// tool construction when `[sop]` is enabled and no caller-owned handle was supplied.
    fn build_sop_engine(
        &self,
        config: &Config,
        memory: Arc<dyn Memory>,
        execution_capability: Option<AgentExecutionCapability>,
    ) -> Option<(SopEngineHandle, SopAuditHandle)>;

    /// Register SOP tools (`sop_list`, `sop_execute`, `sop_advance`, `sop_approve`,
    /// `sop_status`, and optionally `sop_workshop`) gated through `should_register`.
    fn register_sop_tools(
        &self,
        request: SopToolBuildRequest<'_>,
        should_register: &mut dyn FnMut(&str) -> bool,
        push_tool: &mut dyn FnMut(Arc<dyn Tool>),
    );

    /// Inspect and advance a queued live SOP action one step, returning whether the
    /// turn loop should execute an LLM step, yield and continue, or stop.
    fn poll_live_action(
        &self,
        action: BoxedLiveSopAction,
        agent_alias: Option<&str>,
        deterministic_steps_driven: &mut usize,
    ) -> Result<LiveSopDirective>;

    /// Record the outcome of an executed live SOP step into the engine + audit log
    /// and return the follow-up live action to poll next.
    async fn complete_live_step(
        &self,
        continuation: BoxedLiveSopAction,
        outcome: LiveStepOutcome,
    ) -> Result<BoxedLiveSopAction>;

    /// Bind Goal cleanup before polling an action. On rejection, the port must
    /// settle any bound unstarted step and the remaining queue before returning.
    fn prepare_goal_live_action(
        &self,
        _action: &BoxedLiveSopAction,
        _pending: &VecDeque<BoxedLiveSopAction>,
    ) -> Result<Option<LiveSopStopTicket>> {
        anyhow::bail!("SOP port does not support Goal-owned live actions")
    }

    /// Discharge Goal-owned actions without invoking ordinary retry or Goto.
    /// Report every failed settlement; an empty diagnostic list certifies cleanup.
    fn settle_goal_live_actions(
        &self,
        current: Option<(LiveSopStopTicket, bool)>,
        pending: &VecDeque<BoxedLiveSopAction>,
    ) -> Vec<String> {
        if current.is_none() && pending.is_empty() {
            Vec::new()
        } else {
            vec!["SOP port does not support Goal stop settlement".into()]
        }
    }

    /// Audit a failed step after settlement without advancing its run.
    async fn audit_goal_live_stop(
        &self,
        _continuation: BoxedLiveSopAction,
        _outcome: LiveStepOutcome,
    ) -> Result<()> {
        anyhow::bail!("SOP port does not support Goal stop audit")
    }
}

/// First-party SOP tool names always owned by [`SopRuntimePort`].
pub const SOP_TOOL_NAMES: &[&str] = &[
    "sop_list",
    "sop_execute",
    "sop_advance",
    "sop_approve",
    "sop_status",
];

/// Opt-in SOP authoring tool name reserved when procedural memory is enabled.
pub const SOP_WORKSHOP_TOOL_NAME: &str = "sop_workshop";

/// Fail-closed no-op implementation used when no SOP subsystem is installed.
///
/// Reserves first-party SOP tool names via `should_register` without
/// constructing any tools so supplied tools or WASM plugins cannot claim those
/// names when the SOP subsystem is absent.
#[derive(Debug, Default)]
pub struct NoopSopRuntimePort;

#[async_trait]
impl SopRuntimePort for NoopSopRuntimePort {
    fn build_sop_engine(
        &self,
        _config: &Config,
        _memory: Arc<dyn Memory>,
        _execution_capability: Option<AgentExecutionCapability>,
    ) -> Option<(SopEngineHandle, SopAuditHandle)> {
        None
    }

    fn register_sop_tools(
        &self,
        request: SopToolBuildRequest<'_>,
        should_register: &mut dyn FnMut(&str) -> bool,
        _push_tool: &mut dyn FnMut(Arc<dyn Tool>),
    ) {
        for name in SOP_TOOL_NAMES {
            let _ = should_register(name);
        }
        if request.root_config.sop.procedural_memory_enabled {
            let _ = should_register(SOP_WORKSHOP_TOOL_NAME);
        }
    }

    fn poll_live_action(
        &self,
        _action: BoxedLiveSopAction,
        _agent_alias: Option<&str>,
        _deterministic_steps_driven: &mut usize,
    ) -> Result<LiveSopDirective> {
        Ok(LiveSopDirective::Done)
    }

    async fn complete_live_step(
        &self,
        _continuation: BoxedLiveSopAction,
        _outcome: LiveStepOutcome,
    ) -> Result<BoxedLiveSopAction> {
        anyhow::bail!("SOP runtime port is not installed")
    }
}

static SOP_PORT: OnceLock<Arc<dyn SopRuntimePort>> = OnceLock::new();
static NOOP_SOP_PORT: NoopSopRuntimePort = NoopSopRuntimePort;

/// Register the process-wide SOP runtime port.
///
/// Intended to be called once during process startup by the composition root:
/// this is a process-wide, first-wins override covering SOP engine construction,
/// SOP tool registration, and live SOP step execution. Subsequent calls return
/// `false` and leave the initial port installed.
pub fn register_sop_port(port: Arc<dyn SopRuntimePort>) -> bool {
    SOP_PORT.set(port).is_ok()
}

/// Resolve the active SOP runtime port.
///
/// Returns the fail-closed [`NoopSopRuntimePort`] until the composition root
/// registers an implementation via [`register_sop_port`].
pub fn sop_port() -> &'static dyn SopRuntimePort {
    SOP_PORT
        .get()
        .map_or(&NOOP_SOP_PORT as &dyn SopRuntimePort, Arc::as_ref)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug)]
    struct StaticScope(Vec<String>);

    impl StepScopeFilter for StaticScope {
        fn excluded(&self, _registry_names: &[String]) -> Vec<String> {
            self.0.clone()
        }

        fn as_any(&self) -> &dyn Any {
            self
        }
    }

    #[test]
    fn opaque_handles_round_trip_concrete_arc_and_reject_mismatched_types() {
        let engine = Arc::new(42u32);
        let handle = SopEngineHandle::new(Arc::clone(&engine));
        let recovered = handle.downcast_arc::<u32>().expect("same type downcasts");
        assert!(Arc::ptr_eq(&engine, &recovered));
        assert!(handle.downcast_arc::<String>().is_none());

        let audit = Arc::new("audit".to_string());
        let audit_handle = SopAuditHandle::new(Arc::clone(&audit));
        let recovered_audit = audit_handle
            .downcast_arc::<String>()
            .expect("same type downcasts");
        assert!(Arc::ptr_eq(&audit, &recovered_audit));
        assert!(audit_handle.downcast_arc::<u32>().is_none());
    }

    #[tokio::test]
    async fn active_step_scope_propagates_and_inherits() {
        assert!(active_step_scope().is_none());
        let scope: ActiveStepScopeHandle = Arc::new(StaticScope(vec!["shell".into()]));
        with_active_step_scope(Arc::clone(&scope), async {
            let active = active_step_scope().expect("scope active inside task local");
            assert_eq!(active.excluded(&[]), vec!["shell".to_string()]);
        })
        .await;
        assert!(active_step_scope().is_none());

        with_inherited_step_scope(Some(scope), async {
            let inherited = active_step_scope().expect("inherited scope active");
            assert_eq!(inherited.excluded(&[]), vec!["shell".to_string()]);
        })
        .await;
    }

    #[tokio::test]
    async fn step_call_sink_captures_and_drains_calls() {
        assert!(!step_capture_active());
        let sink = new_step_call_sink();
        scope_step_call_sink(Arc::clone(&sink), async {
            assert!(step_capture_active());
            record_step_tool_call(
                "file_read",
                &serde_json::json!({"path": "README.md"}),
                true,
                "ok".into(),
                None,
                None,
                12,
            );
        })
        .await;
        assert!(!step_capture_active());

        let calls = drain_step_calls(&sink);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].tool, "file_read");
        assert_eq!(calls[0].duration_ms, 12);
    }

    #[tokio::test]
    async fn live_action_queue_captures_and_drains() {
        let queue = new_live_action_queue();
        scope_live_action_queue(Arc::clone(&queue), async {
            enqueue_live_action_boxed(Box::new(7usize));
        })
        .await;
        let drained = drain_live_actions(&queue);
        assert_eq!(drained.len(), 1);
        assert_eq!(*drained[0].downcast_ref::<usize>().unwrap(), 7);
    }

    #[tokio::test]
    async fn noop_sop_port_fails_closed() {
        let noop = NoopSopRuntimePort;
        let mut config = Config::default();
        let mem: Arc<dyn Memory> = Arc::new(zeroclaw_memory::NoneMemory::new("test"));
        assert!(noop.build_sop_engine(&config, mem, None).is_none());

        let engine_handle = SopEngineHandle::new(Arc::new(()));
        let session_memory = Arc::new(SessionMemoryRoute::default());
        let mut reserved = Vec::new();
        let mut tools = Vec::new();
        noop.register_sop_tools(
            SopToolBuildRequest {
                sop_engine: &engine_handle,
                sop_audit: None,
                session_memory: &session_memory,
                agent_alias: "default",
                root_config: &config,
            },
            &mut |name| {
                reserved.push(name.to_string());
                true
            },
            &mut |t| tools.push(t),
        );
        assert!(tools.is_empty());
        assert_eq!(
            reserved,
            vec![
                "sop_list",
                "sop_execute",
                "sop_advance",
                "sop_approve",
                "sop_status",
            ]
        );

        config.sop.procedural_memory_enabled = true;
        reserved.clear();
        noop.register_sop_tools(
            SopToolBuildRequest {
                sop_engine: &engine_handle,
                sop_audit: None,
                session_memory: &session_memory,
                agent_alias: "default",
                root_config: &config,
            },
            &mut |name| {
                reserved.push(name.to_string());
                true
            },
            &mut |t| tools.push(t),
        );
        assert!(tools.is_empty());
        assert_eq!(
            reserved,
            vec![
                "sop_list",
                "sop_execute",
                "sop_advance",
                "sop_approve",
                "sop_status",
                "sop_workshop",
            ]
        );

        let mut driven = 0;
        assert!(matches!(
            noop.poll_live_action(Box::new(()), None, &mut driven)
                .unwrap(),
            LiveSopDirective::Done
        ));

        let err = noop
            .complete_live_step(
                Box::new(()),
                LiveStepOutcome {
                    success: true,
                    output: String::new(),
                    effective_agent: None,
                    tool_calls: Vec::new(),
                },
            )
            .await;
        assert!(err.is_err());
    }
}
