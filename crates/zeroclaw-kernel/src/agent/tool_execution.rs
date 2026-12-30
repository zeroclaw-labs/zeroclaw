//! Tool execution helpers extracted from `loop_`.

use anyhow::Result;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

use crate::approval::{ApprovalManager, ApprovalRequirement};
use crate::observability::{Observer, ObserverEvent};
use crate::tools::{ActivatedToolSet, Tool, goal_ask_user};
use tokio::sync::mpsc::Sender;
use zeroclaw_api::agent::{ToolArtifact, TurnEvent};
use zeroclaw_api::attribution::ToolProvenance;
use zeroclaw_api::local_file_diff::{
    LOCAL_FILE_DIFF_CAPTURE, LOCAL_FILE_DIFFS_ALLOWED, LocalFileDiffCapture,
};
use zeroclaw_api::tool::{GoalChildOperationError, ToolExecutionCancelled, ToolExecutionContext};

// Items that still live in `loop_` — import via the parent module.
use super::goal_delegate;
use super::loop_::{ParsedToolCall, ToolLoopCancelled, is_tool_loop_cancelled, scrub_credentials};
use super::turn::{ModelSwitchCallback, TurnMeta, scope_model_switch_state};
use zeroclaw_goal::accounting::GoalOperationFenced;

/// Where a foreground delegate reports its child's tool calls: the parent
/// turn's event sender and the parent's delegate tool-call id.
#[derive(Clone)]
pub(crate) struct ParentTurnEvents {
    pub(crate) tx: Sender<TurnEvent>,
    pub(crate) parent_tool_call_id: String,
    /// Nesting below the parent's delegate call (0 for its direct child).
    pub(crate) depth: u32,
}

tokio::task_local! {
    /// The parent turn's event sink, scoped around each tool's `execute` when
    /// the turn streams events. Spawned tasks do not inherit it; the parallel
    /// fan-out carries it into its workers explicitly, and background
    /// delegates never see it.
    static PARENT_TURN_EVENTS: ParentTurnEvents;
}

/// The event sink of the turn executing the current tool, when that turn
/// streams events.
pub(crate) fn current_parent_turn_events() -> Option<ParentTurnEvents> {
    PARENT_TURN_EVENTS.try_with(Clone::clone).ok()
}

/// Scope `future` under `events`, so a delegate it executes forwards its
/// child's tool calls there. `None` runs `future` unscoped.
pub(crate) async fn scope_parent_turn_events<F: std::future::Future>(
    events: Option<ParentTurnEvents>,
    future: F,
) -> F::Output {
    match events {
        Some(events) => PARENT_TURN_EVENTS.scope(events, future).await,
        None => future.await,
    }
}

// ── Helpers ──────────────────────────────────────────────────────────────

/// If a just-completed tool call was a successful `TodoWrite`, build the
/// corresponding `TurnEvent::Plan` from its arguments. Returns `None`
/// for any other tool, a failed call, or arguments that fail to parse
/// (defensive — a real failure would already have `success == false`).
fn maybe_plan_event(
    call_name: &str,
    success: bool,
    call_arguments: &serde_json::Value,
) -> Option<zeroclaw_api::agent::TurnEvent> {
    if call_name != "TodoWrite" || !success {
        return None;
    }
    let entries = crate::tools::todo_write::parse_entries(call_arguments).ok()?;
    Some(zeroclaw_api::agent::TurnEvent::Plan { entries })
}

/// Look up a tool by name in a slice of boxed `dyn Tool` values.
pub fn find_tool<'a>(tools: &'a [Box<dyn Tool>], name: &str) -> Option<&'a dyn Tool> {
    tools.iter().find(|t| t.name() == name).map(|t| t.as_ref())
}

enum ResolvedTool<'a> {
    Static(&'a dyn Tool),
    Activated(Arc<dyn Tool>),
}

impl ResolvedTool<'_> {
    fn tool(&self) -> &dyn Tool {
        match self {
            Self::Static(tool) => *tool,
            Self::Activated(tool) => tool.as_ref(),
        }
    }
}

fn resolve_tool<'a>(
    tools_registry: &'a [Box<dyn Tool>],
    activated_tools: Option<&Arc<std::sync::Mutex<ActivatedToolSet>>>,
    name: &str,
    tool_call_id: Option<&str>,
) -> Option<ResolvedTool<'a>> {
    if let Some(tool) = find_tool(tools_registry, name) {
        return Some(ResolvedTool::Static(tool));
    }
    let activated = activated_tools?;
    let activated = match activated.lock() {
        Ok(guard) => guard,
        Err(poisoned) => {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_category(::zeroclaw_log::EventCategory::Tool)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                    .with_attrs(::serde_json::json!({"tool": name, "tool_call_id": tool_call_id})),
                "activated-tool lock poisoned while resolving tool; recovering guard for read"
            );
            poisoned.into_inner()
        }
    };
    activated.get_resolved(name).map(ResolvedTool::Activated)
}

/// Resolve presentation provenance with the same static-then-activated lookup
/// order used by execution. Unknown names remain `None` so callers fail closed.
pub(crate) fn resolved_tool_provenance(
    tools_registry: &[Box<dyn Tool>],
    activated_tools: Option<&Arc<std::sync::Mutex<ActivatedToolSet>>>,
    name: &str,
) -> Option<zeroclaw_api::attribution::ToolProvenance> {
    resolve_tool(tools_registry, activated_tools, name, None)
        .map(|resolved| resolved.tool().tool_provenance())
}

#[derive(Clone, Copy)]
pub(crate) struct ToolDispatchContext<'a> {
    pub tools_registry: &'a [Box<dyn Tool>],
    pub activated_tools: Option<&'a std::sync::Arc<std::sync::Mutex<ActivatedToolSet>>>,
    pub excluded_tools: &'a [String],
    pub approval: Option<&'a ApprovalManager>,
    pub model_switch_callback: Option<&'a ModelSwitchCallback>,
    pub interactive_authorization: bool,
}

/// Exclusion predicate shared with elicitation: a tool the executor would
/// refuse must never be advertised, executed, or hinted.
pub(crate) fn is_excluded_tool(name: &str, excluded_tools: &[String]) -> bool {
    let name = name.trim();
    excluded_tools
        .iter()
        .any(|excluded| excluded.trim().eq_ignore_ascii_case(name))
}

enum DispatchResolution<'a> {
    Available(ResolvedTool<'a>),
    Unavailable,
    Unknown,
}

fn resolve_dispatch_tool<'a>(
    name: &str,
    dispatch: ToolDispatchContext<'a>,
    tool_call_id: Option<&str>,
) -> DispatchResolution<'a> {
    if is_excluded_tool(name, dispatch.excluded_tools) {
        return DispatchResolution::Unavailable;
    }
    match resolve_tool(
        dispatch.tools_registry,
        dispatch.activated_tools,
        name,
        tool_call_id,
    ) {
        // A wrapper, such as a skill's builtin tool, is excluded with the tool it runs.
        Some(resolved)
            if is_excluded_tool(resolved.tool().name(), dispatch.excluded_tools)
                || resolved
                    .tool()
                    .wrapped_tool_name()
                    .is_some_and(|target| is_excluded_tool(target, dispatch.excluded_tools)) =>
        {
            DispatchResolution::Unavailable
        }
        Some(resolved) => DispatchResolution::Available(resolved),
        None => DispatchResolution::Unknown,
    }
}

/// Admission snapshot from the executor's canonical resolver. Completed
/// dispatch provenance remains authoritative if availability changes later.
pub(crate) fn dispatch_tool_name(name: &str, dispatch: ToolDispatchContext<'_>) -> Option<String> {
    match resolve_dispatch_tool(name, dispatch, None) {
        DispatchResolution::Available(resolved) => Some(resolved.tool().name().to_owned()),
        DispatchResolution::Unavailable | DispatchResolution::Unknown => None,
    }
}

/// Resolve capture admission from the executor's live callable registry and
/// approval manager. Tool names alone do not grant native trust.
fn may_read_before_write(tool: &dyn Tool, dispatch: ToolDispatchContext<'_>) -> bool {
    if !matches!(tool.name(), "file_write" | "file_edit")
        || tool.tool_provenance() != ToolProvenance::Native
        || dispatch.approval.is_some_and(|approval| {
            approval.approval_requirement("file_read") == ApprovalRequirement::Prompt
        })
    {
        return false;
    }
    match resolve_dispatch_tool("file_read", dispatch, None) {
        DispatchResolution::Available(read) => {
            read.tool().name() == "file_read"
                && read.tool().tool_provenance() == ToolProvenance::Native
        }
        DispatchResolution::Unavailable | DispatchResolution::Unknown => false,
    }
}

/// The active headless SOP step's exclusions merged over `dispatch`'s, or
/// `None` outside a step. Sequential execution re-derives these per call, as a
/// `tool_search` earlier in the batch may have activated a tool the step denies.
fn step_scoped_exclusions(dispatch: ToolDispatchContext<'_>) -> Option<Vec<String>> {
    crate::ports::sop::active_step_scope().map(|scope| {
        let mut merged = dispatch.excluded_tools.to_vec();
        crate::agent::loop_::merge_sop_step_exclusions(
            &mut merged,
            dispatch.tools_registry,
            dispatch.activated_tools,
            Some(scope.as_ref()),
        );
        merged
    })
}

fn record_tool_call_start(
    call_name: &str,
    tool_call_id_owned: Option<String>,
    observable_args: Option<&str>,
    meta: &TurnMeta<'_>,
    observer: &dyn Observer,
) {
    observer.record_event(&ObserverEvent::ToolCallStart {
        tool: call_name.to_string(),
        tool_call_id: tool_call_id_owned,
        arguments: observable_args.map(str::to_string),
        channel: Some(meta.channel_name.to_string()),
        agent_alias: meta.agent_alias.map(|s| s.to_string()),
        parent_agent_alias: meta.parent_agent_alias.map(|s| s.to_string()),
        turn_id: Some(meta.turn_id.to_string()),
    });
}

/// The answer sequential execution would give a call this turn cannot
/// dispatch, recorded with the same observer events; `None` when the name
/// resolves. Approval preparation uses it so nobody is asked to approve a
/// call that would run nothing.
pub(crate) fn undispatchable_tool_outcome(
    call_name: &str,
    call_arguments: &serde_json::Value,
    tool_call_id: Option<&str>,
    dispatch: ToolDispatchContext<'_>,
    meta: &TurnMeta<'_>,
    observer: &dyn Observer,
) -> Option<ToolExecutionOutcome> {
    let step_exclusions = step_scoped_exclusions(dispatch);
    let dispatch = ToolDispatchContext {
        excluded_tools: step_exclusions
            .as_deref()
            .unwrap_or(dispatch.excluded_tools),
        ..dispatch
    };
    let unknown = match resolve_dispatch_tool(call_name, dispatch, tool_call_id) {
        DispatchResolution::Available(_) => return None,
        DispatchResolution::Unavailable => false,
        DispatchResolution::Unknown => true,
    };
    let full_args = goal_ask_user::event_args(call_name, call_arguments).to_string();
    let observable_args =
        (!is_sensitive_session_prompt_tool(call_name)).then_some(full_args.as_str());
    let tool_call_id_owned = tool_call_id.map(str::to_string);
    record_tool_call_start(
        call_name,
        tool_call_id_owned.clone(),
        observable_args,
        meta,
        observer,
    );
    // Nothing ran; execution's duration here is only the lookup.
    let duration = Duration::ZERO;
    Some(if unknown {
        unknown_tool_outcome(
            call_name,
            tool_call_id_owned,
            observable_args,
            meta,
            observer,
            duration,
        )
    } else {
        unavailable_tool_outcome(
            call_name,
            tool_call_id_owned,
            observable_args.unwrap_or("[redacted session prompt]"),
            meta,
            observer,
            duration,
        )
    })
}

fn unknown_tool_outcome(
    call_name: &str,
    tool_call_id_owned: Option<String>,
    observable_args: Option<&str>,
    meta: &TurnMeta<'_>,
    observer: &dyn Observer,
    duration: Duration,
) -> ToolExecutionOutcome {
    let reason = format!("Unknown tool: {call_name}");
    observer.record_event(&ObserverEvent::ToolCall {
        tool: call_name.to_string(),
        tool_call_id: tool_call_id_owned,
        duration,
        success: false,
        arguments: observable_args.map(str::to_string),
        result: Some(scrub_credentials(&reason)),
        channel: Some(meta.channel_name.to_string()),
        agent_alias: meta.agent_alias.map(|s| s.to_string()),
        parent_agent_alias: meta.parent_agent_alias.map(|s| s.to_string()),
        turn_id: Some(meta.turn_id.to_string()),
    });
    ToolExecutionOutcome {
        output: reason.clone(),
        success: false,
        error_reason: Some(reason),
        terminal_error: None,
        duration,
        receipt: None,
        output_data: None,
        attachments: Vec::new(),
    }
}

fn unavailable_tool_outcome(
    call_name: &str,
    tool_call_id_owned: Option<String>,
    full_args: &str,
    meta: &TurnMeta<'_>,
    observer: &dyn Observer,
    duration: Duration,
) -> ToolExecutionOutcome {
    let reason = format!("Tool not available in this turn: {call_name}");
    observer.record_event(&ObserverEvent::ToolCall {
        tool: call_name.to_string(),
        tool_call_id: tool_call_id_owned,
        duration,
        success: false,
        arguments: Some(full_args.to_string()),
        result: Some(scrub_credentials(&reason)),
        channel: Some(meta.channel_name.to_string()),
        agent_alias: meta.agent_alias.map(|s| s.to_string()),
        parent_agent_alias: meta.parent_agent_alias.map(|s| s.to_string()),
        turn_id: Some(meta.turn_id.to_string()),
    });
    ToolExecutionOutcome {
        output: reason.clone(),
        success: false,
        error_reason: Some(reason),
        terminal_error: None,
        duration,
        receipt: None,
        output_data: None,
        attachments: Vec::new(),
    }
}

// ── Outcome ──────────────────────────────────────────────────────────────

pub struct ToolExecutionOutcome {
    /// Text handed to the model and persisted to provider history. The
    /// success path carries raw bytes; the failure paths of `execute_one_tool`
    /// fold a tool's detailed error body (which can reflect a token or signed
    /// URL) into this text and credential-scrub it before storing it here.
    pub output: String,
    /// Attachments the tool declared for this result (`ToolOutput::attachments`).
    /// They reach history through the carrier grammar and are never recovered
    /// by scanning `output`.
    pub attachments: Vec<zeroclaw_api::media::RenderedMarker>,
    /// Structured output when the tool declared one (`ToolOutput::data`).
    /// Feeds SOP step capture and data-flow surfaces; the LLM sees only
    /// `output`. Stored raw — consumers scrub at their own rendering boundary.
    pub output_data: Option<serde_json::Value>,
    pub success: bool,
    /// Raw, unscrubbed failure text for trusted in-process consumers (SOP step
    /// capture, data-flow surfaces). Credential scrubbing is a rendering
    /// concern applied at each human-facing surface (observer events,
    /// post-execution log line, CLI progress) and, unlike this field, on the
    /// model-visible `output`.
    pub error_reason: Option<String>,
    /// Original Goal child boundary failure, retained only for in-process control flow.
    pub terminal_error: Option<anyhow::Error>,
    pub duration: Duration,
    /// Cryptographic HMAC receipt proving this tool actually executed.
    /// Present only when tool receipts are enabled in config.
    pub receipt: Option<String>,
}

// ── Single tool execution ────────────────────────────────────────────────

pub(crate) struct CompletedToolExecution {
    /// Original result, including any native Goal terminal cause independent
    /// from the completed call's canonical dispatch evidence.
    pub(crate) outcome: ToolExecutionOutcome,
    /// Created by the executor only after `Tool::execute` completes. An
    /// unavailable name returns an outcome without dispatch evidence.
    pub(crate) executed_tool_name: Option<String>,
    /// Only the repetition guard refuses dispatch with abandonment semantics.
    pub(crate) loop_refused: bool,
}

#[cfg(any(test, feature = "test-util"))]
pub(crate) async fn execute_one_tool(
    call_name: &str,
    call_arguments: serde_json::Value,
    tool_call_id: Option<&str>,
    dispatch: ToolDispatchContext<'_>,
    meta: &TurnMeta<'_>,
    observer: &dyn Observer,
    cancellation_token: Option<&CancellationToken>,
    receipt_generator: Option<&super::tool_receipts::ReceiptGenerator>,
    event_tx: Option<&Sender<TurnEvent>>,
) -> Result<ToolExecutionOutcome> {
    execute_one_tool_with_provenance(
        call_name,
        call_arguments,
        tool_call_id,
        dispatch,
        meta,
        observer,
        cancellation_token,
        receipt_generator,
        event_tx,
        0,
    )
    .await
    .map(|completed| completed.outcome)
}

/// Exercise the real tool dispatch in cross-subsystem runtime fixtures.
#[cfg(feature = "test-util")]
#[doc(hidden)]
pub async fn test_execute_scoped_tool(
    name: &str,
    args: serde_json::Value,
    registry: &crate::tools::scoped::ScopedToolRegistry,
    meta: &TurnMeta<'_>,
    cancellation: Option<&CancellationToken>,
) -> Result<ToolExecutionOutcome> {
    let dispatch = ToolDispatchContext {
        tools_registry: registry,
        activated_tools: None,
        excluded_tools: &[],
        approval: None,
        model_switch_callback: None,
        interactive_authorization: false,
    };
    execute_one_tool(
        name,
        args,
        None,
        dispatch,
        meta,
        &crate::observability::NoopObserver,
        cancellation,
        None,
        None,
    )
    .await
}

async fn execute_one_tool_with_provenance(
    call_name: &str,
    call_arguments: serde_json::Value,
    tool_call_id: Option<&str>,
    dispatch: ToolDispatchContext<'_>,
    meta: &TurnMeta<'_>,
    observer: &dyn Observer,
    cancellation_token: Option<&CancellationToken>,
    receipt_generator: Option<&super::tool_receipts::ReceiptGenerator>,
    event_tx: Option<&Sender<TurnEvent>>,
    max_tool_result_chars: usize,
) -> Result<CompletedToolExecution> {
    let event_args = goal_ask_user::event_args(call_name, &call_arguments);
    let full_args = event_args.to_string();
    let sensitive_session_prompt = is_sensitive_session_prompt_tool(call_name);
    let observable_args = (!sensitive_session_prompt).then_some(full_args.clone());
    let tool_call_id_owned = tool_call_id.map(str::to_string);
    record_tool_call_start(
        call_name,
        tool_call_id_owned.clone(),
        observable_args.as_deref(),
        meta,
        observer,
    );
    let start = Instant::now();

    let resolved = match resolve_dispatch_tool(call_name, dispatch, tool_call_id) {
        DispatchResolution::Available(resolved) => resolved,
        DispatchResolution::Unavailable => {
            return Ok(CompletedToolExecution {
                executed_tool_name: None,
                loop_refused: false,
                outcome: unavailable_tool_outcome(
                    call_name,
                    tool_call_id_owned,
                    observable_args
                        .as_deref()
                        .unwrap_or("[redacted session prompt]"),
                    meta,
                    observer,
                    start.elapsed(),
                ),
            });
        }
        DispatchResolution::Unknown => {
            return Ok(CompletedToolExecution {
                executed_tool_name: None,
                loop_refused: false,
                outcome: unknown_tool_outcome(
                    call_name,
                    tool_call_id_owned,
                    observable_args.as_deref(),
                    meta,
                    observer,
                    start.elapsed(),
                ),
            });
        }
    };
    let tool = resolved.tool();

    use ::zeroclaw_log::Instrument;
    let tool_span = ::zeroclaw_log::info_span!(
        target: "zeroclaw_log_internal_scope",
        "zeroclaw_scope",
        tool = %call_name,
    );

    // Session-prompt payloads stay out even with full tool I/O capture.
    let tool_meta = || ::serde_json::json!({"tool": call_name, "tool_call_id": tool_call_id});
    let _start_guard = tool_span.clone().entered();
    if !sensitive_session_prompt {
        ::zeroclaw_log::record!(
            DEBUG,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Invoke)
                .with_category(::zeroclaw_log::EventCategory::Tool)
                .with_attrs(tool_meta()),
            format!("tool call: {call_name}"),
            tool_io = zeroclaw_log::writer::ToolLogPayload::capture(tool.name(), call_name, || {
                super::turn::redact::scrub_credentials_value(::serde_json::json!({
                    "input": event_args,
                }))
            })
        );
    } else {
        ::zeroclaw_log::record!(
            DEBUG,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Invoke)
                .with_category(::zeroclaw_log::EventCategory::Tool)
                .with_attrs(::serde_json::json!({
                    "tool": call_name,
                    "tool_call_id": tool_call_id,
                })),
            format!("tool call: {call_name} (content redacted)")
        );
    }
    drop(_start_guard);

    // Stable correlation id for this call's pending ToolCall and terminal
    // ToolResult. Native calls carry their own id; id-less text-protocol calls
    // get one synthesized UUID reused for both halves so ACP/WS clients key the
    // tool_call_update to the right pending tool_call.
    let event_call_id = tool_call_id_owned
        .clone()
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());

    if !sensitive_session_prompt && let Some(tx) = event_tx {
        let _ = tx
            .send(TurnEvent::ToolCall {
                id: event_call_id.clone(),
                name: call_name.to_string(),
                args: event_args.as_ref().clone(),
            })
            .await;
    }

    let participating = crate::goal_accounting::GoalForegroundContext::is_participating();
    let native_file_read = may_read_before_write(tool, dispatch);
    let local_file_diff_capture = (native_file_read
        && tool.name() == "file_write"
        && event_tx.is_some()
        && LOCAL_FILE_DIFFS_ALLOWED
            .try_with(|allowed| *allowed)
            .unwrap_or(false))
    .then(LocalFileDiffCapture::new);
    // The effective turn (including a bounded delegate) owns the identity.
    // The registry may hold a tool object inherited from a different agent.
    let context = ToolExecutionContext::new(cancellation_token.cloned())
        .with_agent_alias(meta.agent_alias)
        .with_native_file_read(native_file_read)
        .with_interactive_authorization(dispatch.interactive_authorization);
    let context = if participating {
        context.with_goal_foreground()
    } else {
        context
    };
    let possible_child = participating && tool.may_invoke_agent_child(&call_arguments);
    let parent_events = event_tx.map(|tx| ParentTurnEvents {
        tx: tx.clone(),
        parent_tool_call_id: event_call_id.clone(),
        depth: 0,
    });
    // Boxed so the tool future lives on the heap. Held inline, the scoped
    // future made the turn future large enough to overflow a 2 MiB test
    // thread stack (cron_uses_memory_free_8695).
    let execute = scope_parent_turn_events(
        parent_events,
        Box::pin(async {
            let execution = crate::agent::turn::without_tool_protocol_prompts(async {
                // Event delivery above can suspend: recheck at the actual invocation,
                // including for child-capable tools that must not be dropped once started.
                if crate::goal_accounting::GoalForegroundContext::root_deadline_elapsed() {
                    return (Err(ToolExecutionCancelled.into()), None);
                }
                let call = tool.execute_with_context(call_arguments.clone(), &context);
                if possible_child {
                    goal_delegate::track(context.scope_only(call)).await
                } else if participating
                    && call_name == "ask_user"
                    && matches!(resolved, ResolvedTool::Static(_))
                    && !crate::ports::sop::step_capture_active()
                {
                    (
                        goal_ask_user::direct_dispatch(context.run(call)).await,
                        None,
                    )
                } else {
                    (context.run(call).await, None)
                }
            });
            // Only Goal-owned tools require an admitted accounting collector.
            if crate::agent::cost::goal_operation_accounting_is_scoped() {
                zeroclaw_providers::dispatch::scope_goal_tool_usage(execution).await
            } else {
                execution.await
            }
        }),
    )
    .instrument(tool_span.clone());
    let (tool_result, progress) = LOCAL_FILE_DIFF_CAPTURE
        .scope(local_file_diff_capture.clone(), async {
            if let Some(model_switch_callback) = dispatch.model_switch_callback {
                scope_model_switch_state(Arc::clone(model_switch_callback), execute).await
            } else {
                execute.await
            }
        })
        .await;
    if tool_result.as_ref().is_err_and(|error| {
        !(participating && error.is::<GoalChildOperationError>())
            && error.is::<ToolExecutionCancelled>()
    }) {
        return Err(ToolLoopCancelled.into());
    }

    // A completed answer wins. Only a sole pre-dispatch refusal can be
    // replaced by progress; never hide a child, provider or settlement fault.
    let paused_delegate = if let Some(progress) = progress
        && match &tool_result {
            Ok(result) => result.success,
            Err(error) => {
                goal_delegate::child_refusal(error)
                    || goal_delegate::pipeline_pause(error).is_some()
            }
        }
        && !cancellation_token.is_some_and(CancellationToken::is_cancelled)
        && !crate::goal_accounting::GoalForegroundContext::root_deadline_elapsed()
        && zeroclaw_goal::tool_pairing::operator_paused_active_batch().await?
    {
        Some(progress)
    } else {
        None
    };
    let outcome = {
        let _result_guard = tool_span.entered();
        match (tool_result, paused_delegate) {
            (Ok(mut r), _) => {
                // The list is a single JSON document and cannot be truncated into a success.
                let list_exceeds_limit = r.success
                    && tool.name() == "session_prompt_list"
                    && max_tool_result_chars != 0
                    && r.output.as_str().len() > max_tool_result_chars;
                if list_exceeds_limit {
                    r = crate::tools::ToolResult {
                        success: false,
                        output: Default::default(),
                        error: Some(crate::i18n::get_required_cli_string(
                            "turn-session-prompt-list-result-too-large",
                        )),
                    };
                }
                let duration = start.elapsed();
                if r.success && !sensitive_session_prompt {
                    ::zeroclaw_log::record!(
                        DEBUG,
                        ::zeroclaw_log::Event::new(
                            module_path!(),
                            ::zeroclaw_log::Action::Complete
                        )
                        .with_category(::zeroclaw_log::EventCategory::Tool)
                        .with_outcome(::zeroclaw_log::EventOutcome::Success)
                        .with_duration(duration.as_millis() as u64)
                        .with_attrs(tool_meta()),
                        format!("tool result: {call_name}"),
                        tool_io = zeroclaw_log::writer::ToolLogPayload::capture(
                            tool.name(),
                            call_name,
                            || super::turn::redact::scrub_credentials_value(::serde_json::json!({
                                "input": event_args,
                                "output": r.output,
                            }))
                        )
                    );
                } else if !r.success && !sensitive_session_prompt {
                    ::zeroclaw_log::record!(
                        WARN,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                            .with_category(::zeroclaw_log::EventCategory::Tool)
                            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                            .with_duration(duration.as_millis() as u64)
                            .with_attrs(tool_meta()),
                        format!("tool failed: {call_name}"),
                        tool_io = zeroclaw_log::writer::ToolLogPayload::capture(
                            tool.name(),
                            call_name,
                            || {
                                super::turn::redact::scrub_credentials_value(::serde_json::json!({
                                    "input": event_args,
                                    "error": r.error.clone().unwrap_or_default(),
                                    "output": r.output,
                                }))
                            }
                        )
                    );
                }
                if sensitive_session_prompt {
                    if r.success {
                        ::zeroclaw_log::record!(
                            DEBUG,
                            ::zeroclaw_log::Event::new(
                                module_path!(),
                                ::zeroclaw_log::Action::Complete
                            )
                            .with_category(::zeroclaw_log::EventCategory::Tool)
                            .with_outcome(::zeroclaw_log::EventOutcome::Success)
                            .with_duration(duration.as_millis() as u64)
                            .with_attrs(::serde_json::json!({
                                "tool": call_name,
                                "tool_call_id": tool_call_id,
                            })),
                            format!("tool result: {call_name} (content redacted)")
                        );
                    } else {
                        ::zeroclaw_log::record!(
                            WARN,
                            ::zeroclaw_log::Event::new(
                                module_path!(),
                                ::zeroclaw_log::Action::Fail
                            )
                            .with_category(::zeroclaw_log::EventCategory::Tool)
                            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                            .with_duration(duration.as_millis() as u64)
                            .with_attrs(::serde_json::json!({
                                "tool": call_name,
                                "tool_call_id": tool_call_id,
                            })),
                            format!("tool failed: {call_name} (content redacted)")
                        );
                    }
                }
                if r.success {
                    let normalized_output = if r.output.is_empty() {
                        "(no output)"
                    } else {
                        &r.output
                    };
                    let receipt = (!sensitive_session_prompt)
                        .then_some(receipt_generator)
                        .flatten()
                        .map(|receipt_gen| {
                            receipt_gen.generate_now(call_name, &call_arguments, normalized_output)
                        });
                    observer.record_event(&ObserverEvent::ToolCall {
                        tool: call_name.to_string(),
                        tool_call_id: tool_call_id_owned.clone(),
                        duration,
                        success: true,
                        arguments: observable_args.clone(),
                        result: (!sensitive_session_prompt)
                            .then(|| scrub_credentials(normalized_output)),
                        channel: Some(meta.channel_name.to_string()),
                        agent_alias: meta.agent_alias.map(|s| s.to_string()),
                        parent_agent_alias: meta.parent_agent_alias.map(|s| s.to_string()),
                        turn_id: Some(meta.turn_id.to_string()),
                    });
                    Ok(ToolExecutionOutcome {
                        output: normalized_output.to_string(),
                        attachments: r.output.attachments().to_vec(),
                        output_data: r.output.into_data(),
                        success: true,
                        error_reason: None,
                        terminal_error: None,
                        duration,
                        receipt,
                    })
                } else {
                    // A tool can report a short `error` (e.g. "HTTP 400") while
                    // separately building a richer `output` with the detail an
                    // agent would need to self-correct (e.g. the full response
                    // body explaining what was wrong with the request). Only
                    // `output` reaches the LLM (see `ToolExecutionOutcome::output`
                    // doc comment), so when both are present and distinct, fold
                    // the detail into what the agent sees instead of discarding
                    // it. Tools that already put everything into `error` and
                    // leave `output` empty (the common case) are unaffected.
                    let output_text = r.output.as_str().to_string();
                    let attachments = r.output.attachments().to_vec();
                    let output_data = r.output.into_data();
                    let reason = r.error.unwrap_or_else(|| output_text.clone());
                    let full_output = if !output_text.is_empty() && output_text != reason {
                        format!("{reason}\n\n{output_text}")
                    } else {
                        reason.clone()
                    };
                    // Folding the tool's detailed `output` into the
                    // model-visible text is a credential-egress boundary: a
                    // failing remote call can echo a token or signed URL in
                    // its error body, and before this fold that body was
                    // discarded. Scrub the combined text once and share it
                    // with both the model-bound outcome and the observer
                    // event. `error_reason` and `output_data` stay raw for
                    // trusted in-process consumers (SOP step capture,
                    // data-flow surfaces) that scrub at their own rendering
                    // boundary.
                    let model_visible = scrub_credentials(&full_output);
                    observer.record_event(&ObserverEvent::ToolCall {
                        tool: call_name.to_string(),
                        tool_call_id: tool_call_id_owned.clone(),
                        duration,
                        success: false,
                        arguments: observable_args.clone(),
                        result: (!sensitive_session_prompt).then(|| model_visible.clone()),
                        channel: Some(meta.channel_name.to_string()),
                        agent_alias: meta.agent_alias.map(|s| s.to_string()),
                        parent_agent_alias: meta.parent_agent_alias.map(|s| s.to_string()),
                        turn_id: Some(meta.turn_id.to_string()),
                    });
                    let mut output = format!("Error: {model_visible}");
                    if list_exceeds_limit {
                        output.truncate(output.floor_char_boundary(max_tool_result_chars));
                    }
                    Ok(ToolExecutionOutcome {
                        output,
                        success: false,
                        error_reason: Some(reason),
                        terminal_error: None,
                        duration,
                        receipt: None,
                        attachments,
                        output_data,
                    })
                }
            }
            (Err(error), Some(progress)) => {
                let duration = start.elapsed();
                let pipeline = goal_delegate::pipeline_pause(&error);
                let notice = progress.notice(pipeline);
                let output = match pipeline.and_then(|pause| pause.outputs.as_deref()) {
                    Some(outputs) => format!("{notice}\n{}", scrub_credentials(outputs)),
                    None => notice.clone(),
                };
                observer.record_event(&ObserverEvent::ToolCall {
                    tool: call_name.to_string(),
                    tool_call_id: tool_call_id_owned.clone(),
                    duration,
                    success: false,
                    arguments: Some(full_args.clone()),
                    result: Some(scrub_credentials(&notice)),
                    channel: Some(meta.channel_name.to_string()),
                    agent_alias: meta.agent_alias.map(str::to_owned),
                    parent_agent_alias: meta.parent_agent_alias.map(str::to_owned),
                    turn_id: Some(meta.turn_id.to_string()),
                });
                Ok(ToolExecutionOutcome {
                    output,
                    success: false,
                    error_reason: None,
                    terminal_error: Some(goal_delegate::StoppedNotice(notice).into()),
                    duration,
                    receipt: None,
                    output_data: None,
                    attachments: Vec::new(),
                })
            }
            (Err(e), None) => {
                let is_goal_child_error = participating
                    && (e.is::<GoalChildOperationError>()
                        || e.is::<zeroclaw_tools::pipeline::PipelineDelegatePause>());
                let duration = start.elapsed();
                if !sensitive_session_prompt {
                    ::zeroclaw_log::record!(
                        ERROR,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                            .with_category(::zeroclaw_log::EventCategory::Tool)
                            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                            .with_duration(duration.as_millis() as u64)
                            .with_attrs(tool_meta()),
                        format!("tool error: {call_name}"),
                        tool_io = zeroclaw_log::writer::ToolLogPayload::capture(
                            tool.name(),
                            call_name,
                            || super::turn::redact::scrub_credentials_value(::serde_json::json!({
                                "input": event_args,
                                "error": format!("{e:?}"),
                            }))
                        )
                    );
                } else {
                    ::zeroclaw_log::record!(
                        WARN,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                            .with_category(::zeroclaw_log::EventCategory::Tool)
                            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                            .with_duration(duration.as_millis() as u64)
                            .with_attrs(::serde_json::json!({
                                "tool": call_name,
                                "tool_call_id": tool_call_id,
                            })),
                        format!("tool error: {call_name} (content redacted)")
                    );
                }
                let reason = format!("Error executing {}: {e}", tool.name());
                // Same model-visible egress boundary as the
                // `Ok(success = false)` arm above: a tool error can embed a
                // redirect URL with a signed query string. Scrub the
                // model-bound text; keep `error_reason` raw for trusted
                // in-process consumers.
                let model_visible = scrub_credentials(&reason);
                observer.record_event(&ObserverEvent::ToolCall {
                    tool: call_name.to_string(),
                    tool_call_id: tool_call_id_owned.clone(),
                    duration,
                    success: false,
                    arguments: observable_args.clone(),
                    result: (!sensitive_session_prompt).then(|| model_visible.clone()),
                    channel: Some(meta.channel_name.to_string()),
                    agent_alias: meta.agent_alias.map(|s| s.to_string()),
                    parent_agent_alias: meta.parent_agent_alias.map(|s| s.to_string()),
                    turn_id: Some(meta.turn_id.to_string()),
                });
                Ok(ToolExecutionOutcome {
                    output: model_visible,
                    success: false,
                    error_reason: Some(reason),
                    terminal_error: if is_goal_child_error { Some(e) } else { None },
                    duration,
                    receipt: None,
                    output_data: None,
                    attachments: Vec::new(),
                })
            }
        }
    };

    if !sensitive_session_prompt
        && let Some(tx) = event_tx
        && let Ok(out) = &outcome
    {
        let _ = tx
            .send(TurnEvent::ToolResult {
                id: event_call_id.clone(),
                name: call_name.to_string(),
                output: scrub_credentials(&out.output),
                artifact: out
                    .output_data
                    .as_ref()
                    .and_then(ToolArtifact::from_delivered_data),
            })
            .await;
    }

    // This event has no model/history/observer projection. Release the bounded
    // previous-content observation only after the ordinary result is complete.
    // Drop the pair if UI credential scrubbing would change either side, so
    // the client falls back to its labelled preview without a misleading diff.
    if let Some(tx) = event_tx
        && let Ok(out) = &outcome
        && out.success
        && let Some(diff) = local_file_diff_capture.and_then(|capture| capture.take())
        && scrub_credentials(diff.previous()) == diff.previous()
        && scrub_credentials(diff.written()) == diff.written()
    {
        let _ = tx
            .send(TurnEvent::LocalFileDiff {
                id: event_call_id,
                diff,
            })
            .await;
    }

    // After the ToolResult card closes, publish the plan if this was a
    // successful TodoWrite. Whole-list replace; parse failures are
    // swallowed (the ToolResult already conveyed success/failure).
    if !sensitive_session_prompt
        && let Some(tx) = event_tx
        && let Ok(out) = &outcome
        && let Some(plan_event) = maybe_plan_event(call_name, out.success, &call_arguments)
    {
        let _ = tx.send(plan_event).await;
    }

    outcome.map(|mut outcome| {
        if paused_delegate.is_some() && outcome.success {
            outcome.terminal_error = Some(GoalOperationFenced::DELEGATE_PAUSED.into());
        }
        CompletedToolExecution {
            outcome,
            executed_tool_name: Some(tool.name().to_owned()),
            loop_refused: false,
        }
    })
}

/// Persistent prompt text is intentionally visible only to the model and an
/// explicit `session_prompt_list` response. Do not route it through generic
/// observer, receipt, stream, or telemetry paths.
pub(crate) fn is_sensitive_session_prompt_tool(call_name: &str) -> bool {
    zeroclaw_api::SESSION_PROMPT_TOOL_NAMES.contains(&call_name)
}

// ── Parallel / sequential decision ───────────────────────────────────────

pub fn should_execute_tools_in_parallel(
    tool_calls: &[ParsedToolCall],
    approval: Option<&ApprovalManager>,
) -> bool {
    if tool_calls.len() <= 1 {
        return false;
    }

    // tool_search activates deferred MCP tools into ActivatedToolSet.
    // Running tool_search in parallel with the tools it activates causes a
    // race condition where the tool lookup happens before activation completes.
    // Force sequential execution whenever tool_search is in the batch.
    if tool_calls.iter().any(|call| call.name == "tool_search") {
        return false;
    }

    // file_edit is a read-modify-write operation. If another file mutation in
    // the same prepared batch runs concurrently, either call can overwrite a
    // result computed from stale contents. Preserve model order for the whole
    // batch whenever at least one edit shares the batch with another edit or
    // full-file write. Two file_write calls remain parallel-eligible because
    // their atomic replacement already has sequential-equivalent
    // last-writer-wins semantics.
    let file_edit_count = tool_calls
        .iter()
        .filter(|call| call.name == "file_edit")
        .count();
    let file_mutation_count = tool_calls
        .iter()
        .filter(|call| matches!(call.name.as_str(), "file_edit" | "file_write"))
        .count();
    if file_edit_count > 0 && file_mutation_count > 1 {
        return false;
    }

    if let Some(mgr) = approval
        && tool_calls.iter().any(|call| mgr.needs_approval(&call.name))
    {
        // Approval-gated calls must keep sequential handling so the caller can
        // enforce CLI prompt/deny policy consistently.
        return false;
    }

    true
}

// ── Parallel execution ───────────────────────────────────────────────────

pub(crate) async fn execute_tools_parallel(
    tool_calls: &[ParsedToolCall],
    dispatch: ToolDispatchContext<'_>,
    meta: &TurnMeta<'_>,
    observer: &dyn Observer,
    cancellation_token: Option<&CancellationToken>,
    receipt_generator: Option<&super::tool_receipts::ReceiptGenerator>,
    event_tx: Option<&Sender<TurnEvent>>,
    max_tool_result_chars: usize,
) -> Result<Vec<Option<CompletedToolExecution>>> {
    if crate::goal_accounting::GoalForegroundContext::is_participating()
        || ToolExecutionContext::current().is_some_and(|context| context.is_goal_foreground())
    {
        return execute_tools_sequential(
            tool_calls,
            dispatch,
            meta,
            observer,
            cancellation_token,
            receipt_generator,
            event_tx,
            None,
            max_tool_result_chars,
            None,
        )
        .await;
    }
    let futures: Vec<_> = tool_calls
        .iter()
        .map(|call| {
            execute_one_tool_with_provenance(
                &call.name,
                call.arguments.clone(),
                call.tool_call_id.as_deref(),
                dispatch,
                meta,
                observer,
                cancellation_token,
                receipt_generator,
                event_tx,
                max_tool_result_chars,
            )
        })
        .collect();

    let results = futures_util::future::join_all(futures).await;
    let mut slots = Vec::with_capacity(results.len());
    for result in results {
        match result {
            Ok(outcome) => slots.push(Some(outcome)),
            Err(e) if is_tool_loop_cancelled(&e) => slots.push(None),
            Err(e) => return Err(e),
        }
    }
    Ok(slots)
}

// ── Sequential execution ─────────────────────────────────────────────────

pub(crate) struct SequentialLoopGuard {
    pub(crate) detector: super::loop_detector::LoopDetector,
    pub(crate) ignore_tools: Vec<String>,
    pub(crate) refused: bool,
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn execute_tools_sequential(
    tool_calls: &[ParsedToolCall],
    dispatch: ToolDispatchContext<'_>,
    meta: &TurnMeta<'_>,
    observer: &dyn Observer,
    cancellation_token: Option<&CancellationToken>,
    receipt_generator: Option<&super::tool_receipts::ReceiptGenerator>,
    event_tx: Option<&Sender<TurnEvent>>,
    goal_draft: Option<(
        &Sender<super::turn::events::DraftEvent>,
        &[Option<super::turn::call_prep::StreamToolCall>],
    )>,
    max_tool_result_chars: usize,
    mut loop_guard: Option<&mut SequentialLoopGuard>,
) -> Result<Vec<Option<CompletedToolExecution>>> {
    let mut slots: Vec<Option<CompletedToolExecution>> = Vec::with_capacity(tool_calls.len());

    for (index, call) in tool_calls.iter().enumerate() {
        if cancellation_token.is_some_and(CancellationToken::is_cancelled)
            || crate::goal_accounting::GoalForegroundContext::root_deadline_elapsed()
            || goal_delegate::stopping().await?
        {
            break;
        }
        // Prepared siblings may never run. Open their draft cards only
        // when sequential execution actually reaches them.
        if let Some((tx, calls)) = goal_draft
            && let Some(stream) = &calls[index]
        {
            use super::turn::events::{ProgressEvent, StreamDelta, send_progress};
            send_progress(Some(tx), ProgressEvent::RunningTool).await;
            let _ = tx
                .send(StreamDelta::ToolStart {
                    tool: call.name.clone(),
                    arguments: Arc::clone(&stream.arguments),
                    tool_provenance: stream.tool_provenance,
                })
                .await;
        }
        // Re-derive the active SOP step's tool scope against the CURRENT
        // callable set, per call rather than per response. `dispatch` carries
        // the exclusion snapshot taken before the batch; a `tool_search` earlier
        // in this same response can activate a deferred tool the step denies,
        // and that snapshot does not know about it. Without this, the denied
        // tool executes and the step's boundary is only re-derived in time for
        // the NEXT provider request — one call too late.
        let rescoped_exclusions = step_scoped_exclusions(dispatch);
        let call_dispatch = ToolDispatchContext {
            tools_registry: dispatch.tools_registry,
            activated_tools: dispatch.activated_tools,
            excluded_tools: rescoped_exclusions
                .as_deref()
                .unwrap_or(dispatch.excluded_tools),
            model_switch_callback: dispatch.model_switch_callback,
            approval: dispatch.approval,
            interactive_authorization: dispatch.interactive_authorization,
        };
        // Discovery in an earlier call can change the callable set after
        // preparation. Recheck at dispatch, against this live resolution.
        if let Some(guard) = loop_guard.as_deref_mut()
            && let Some(name) = dispatch_tool_name(&call.name, call_dispatch)
            && !guard.ignore_tools.contains(&name)
            && let super::loop_detector::LoopDetectionResult::Block(message) =
                guard.detector.check_before_call(&name, &call.arguments)
        {
            guard.refused = true;
            let outcome = ToolExecutionOutcome {
                output: message.clone(),
                attachments: Vec::new(),
                success: false,
                error_reason: Some(message),
                terminal_error: None,
                duration: Duration::ZERO,
                receipt: None,
                output_data: None,
            };
            if let Some(tx) = event_tx {
                super::turn::events::emit_tool_call_pair(tx, call, &outcome).await;
            }
            slots.push(Some(CompletedToolExecution {
                outcome,
                executed_tool_name: None,
                loop_refused: true,
            }));
            continue;
        }
        let outcome = match execute_one_tool_with_provenance(
            &call.name,
            call.arguments.clone(),
            call.tool_call_id.as_deref(),
            call_dispatch,
            meta,
            observer,
            cancellation_token,
            receipt_generator,
            event_tx,
            max_tool_result_chars,
        )
        .await
        {
            Ok(outcome) => outcome,
            Err(e) if is_tool_loop_cancelled(&e) => break,
            Err(e) => return Err(e),
        };
        let fatal = outcome.outcome.terminal_error.is_some();
        if let Some(guard) = loop_guard.as_deref_mut()
            && let Some(name) = outcome.executed_tool_name.as_deref()
            && !guard.ignore_tools.iter().any(|ignored| ignored == name)
        {
            guard
                .detector
                .record(name, &call.arguments, &outcome.outcome.output);
        }
        slots.push(Some(outcome));
        if fatal || zeroclaw_goal::child_fence::pending_input().is_some() {
            break;
        }
    }

    slots.resize_with(tool_calls.len(), || None);
    Ok(slots)
}

#[cfg(test)]
mod tests {
    use super::{
        Observer, ObserverEvent, ToolDispatchContext, ToolExecutionOutcome, TurnMeta,
        execute_one_tool, is_tool_loop_cancelled, resolved_tool_provenance,
    };
    use crate::observability::noop::NoopObserver;
    use crate::observability::traits::ObserverMetric;
    use crate::tools::ActivatedToolSet;
    use anyhow::Result;
    use async_trait::async_trait;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;
    use tokio_util::sync::CancellationToken;
    use zeroclaw_api::tool::{Tool, ToolExecutionContext};

    struct ScopeProbeTool;

    impl zeroclaw_api::attribution::Attributable for ScopeProbeTool {
        fn role(&self) -> zeroclaw_api::attribution::Role {
            zeroclaw_api::attribution::Role::System
        }
        fn alias(&self) -> &str {
            "scope-probe"
        }
    }

    #[async_trait]
    impl Tool for ScopeProbeTool {
        fn name(&self) -> &str {
            "scope_probe"
        }
        fn description(&self) -> &str {
            "Reports the current accounting scope"
        }
        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({"type":"object"})
        }
        async fn execute(&self, _: serde_json::Value) -> anyhow::Result<crate::tools::ToolResult> {
            Ok(crate::tools::ToolResult {
                success: true,
                output: zeroclaw_providers::dispatch::goal_tool_usage_required()
                    .to_string()
                    .into(),
                error: None,
            })
        }
    }

    struct ScopeProbeAccountant;

    #[async_trait]
    impl zeroclaw_goal::accounting::GoalOperationAccounting for ScopeProbeAccountant {
        async fn admit(
            &self,
            _: zeroclaw_goal::accounting::GoalOperationRequest,
        ) -> anyhow::Result<()> {
            unreachable!()
        }
        fn admission_guard(&self) -> anyhow::Result<zeroclaw_goal::accounting::GoalOperationGuard> {
            unreachable!()
        }
        async fn begin_dispatch(&self) -> anyhow::Result<zeroclaw_goal::task::GoalDispatchStart> {
            unreachable!()
        }
        async fn settle(
            &self,
            _: zeroclaw_goal::accounting::GoalOperationSettlement,
        ) -> anyhow::Result<()> {
            unreachable!()
        }
        async fn release_unstarted(&self) -> anyhow::Result<()> {
            unreachable!()
        }
        async fn pricing_complete(&self) -> anyhow::Result<bool> {
            unreachable!()
        }
    }

    #[tokio::test]
    async fn goal_tool_execution_scopes_model_usage_without_changing_ordinary_turns() {
        let tools: Vec<Box<dyn Tool>> = vec![Box::new(ScopeProbeTool)];
        // Bind metadata for the lifetime of both async tool calls.
        let meta = test_turn_meta();
        let run = || {
            execute_one_tool(
                "scope_probe",
                serde_json::json!({}),
                Some("test-call"),
                ToolDispatchContext {
                    interactive_authorization: false,
                    tools_registry: &tools,
                    activated_tools: None,
                    excluded_tools: &[],
                    approval: None,
                    model_switch_callback: None,
                },
                &meta,
                &NoopObserver,
                None,
                None,
                None,
            )
        };
        assert_eq!(run().await.unwrap().output, "false");
        let accountant: Arc<dyn zeroclaw_goal::accounting::GoalOperationAccounting> =
            Arc::new(ScopeProbeAccountant);
        let goal = zeroclaw_goal::accounting::GOAL_OPERATION_ACCOUNTING
            .scope(Some(accountant), run())
            .await
            .unwrap();
        assert_eq!(goal.output, "true");
        assert_eq!(run().await.unwrap().output, "false");
    }

    #[tokio::test]
    async fn local_file_diff_executor_requires_live_native_read_admission() {
        use crate::approval::ApprovalManager;
        use crate::tools::{FileReadTool, FileWriteTool};
        use zeroclaw_api::agent::TurnEvent;
        use zeroclaw_api::local_file_diff::LOCAL_FILE_DIFFS_ALLOWED;
        use zeroclaw_config::autonomy::AutonomyLevel;
        use zeroclaw_config::schema::RiskProfileConfig;

        let approved = ApprovalManager::from_risk_profile(&RiskProfileConfig {
            auto_approve: vec!["file_read".into()],
            ..RiskProfileConfig::default()
        });
        let prompt = ApprovalManager::from_risk_profile(&RiskProfileConfig {
            always_ask: vec!["file_read".into()],
            ..RiskProfileConfig::default()
        });
        let excluded = ["file_read".to_string()];
        // The read can be supplied by the current static or activated registry.
        // Every denied case still completes the authorized write normally.
        for (label, local, read_mode, exclusions, approval, sink, expected) in [
            ("native", true, 1, &[][..], &approved, true, true),
            ("activated", true, 2, &[][..], &approved, true, true),
            (
                "other connection",
                false,
                1,
                &[][..],
                &approved,
                true,
                false,
            ),
            ("missing read", true, 0, &[][..], &approved, true, false),
            ("extension read", true, 3, &[][..], &approved, true, false),
            (
                "excluded read",
                true,
                1,
                &excluded[..],
                &approved,
                true,
                false,
            ),
            ("prompt read", true, 1, &[][..], &prompt, true, false),
            ("no event sink", true, 1, &[][..], &approved, false, false),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let workspace = dir.path().canonicalize().unwrap().join("workspace");
            std::fs::create_dir(&workspace).unwrap();
            let previous = "private-deleted-sentinel\nunchanged\n";
            let written = "replacement\nunchanged\n";
            std::fs::write(workspace.join("SOUL.md"), previous).unwrap();
            let security = Arc::new(crate::security::SecurityPolicy {
                autonomy: AutonomyLevel::Supervised,
                workspace_dir: workspace.clone(),
                data_dir: Some(dir.path().to_owned()),
                // `SOUL.md` is a default write guardrail; the
                // operator must list it as an exception for the agent to
                // write it at all.
                guardrail_exceptions: vec!["SOUL.md".into()],
                ..crate::security::SecurityPolicy::default()
            });
            use zeroclaw_tools::identity_history;
            identity_history::enable(&security, &identity_history::generate_key()).unwrap();
            let mut tools: Vec<Box<dyn Tool>> =
                vec![Box::new(FileWriteTool::new(security.clone()))];
            let activated = Arc::new(Mutex::new(ActivatedToolSet::new()));
            match read_mode {
                1 => tools.push(Box::new(FileReadTool::new(security.clone()))),
                2 => activated.lock().unwrap().activate(
                    "file_read".into(),
                    Arc::new(FileReadTool::new(security.clone())),
                ),
                3 => tools.push(Box::new(CountingTool::new(
                    "file_read",
                    Arc::new(AtomicUsize::new(0)),
                ))),
                _ => {}
            }
            let observer = RecordingObserver::new();
            let (tx, mut rx) = tokio::sync::mpsc::channel(8);
            let outcome = LOCAL_FILE_DIFFS_ALLOWED
                .scope(
                    local,
                    execute_one_tool(
                        "file_write",
                        serde_json::json!({"path": "SOUL.md", "content": written}),
                        Some("reused-provider-id"),
                        ToolDispatchContext {
                            tools_registry: &tools,
                            activated_tools: Some(&activated),
                            excluded_tools: exclusions,
                            approval: Some(approval),
                            model_switch_callback: None,
                            interactive_authorization: false,
                        },
                        &test_turn_meta(),
                        &observer,
                        None,
                        None,
                        sink.then_some(&tx),
                    ),
                )
                .await
                .unwrap();
            // Private operator retention does not require a local diff sink,
            // but still requires a live, approved native reader.
            assert_eq!(
                !identity_history::status(&security)
                    .unwrap()
                    .versions
                    .is_empty(),
                expected || matches!(label, "other connection" | "no event sink"),
                "{label}"
            );
            assert!(outcome.success, "{label}: {}", outcome.output);
            assert!(
                !outcome.output.contains("private-deleted-sentinel"),
                "{label}"
            );
            assert!(
                !outcome
                    .output_data
                    .as_ref()
                    .is_some_and(|data| data.to_string().contains("private-deleted-sentinel")),
                "{label}"
            );
            assert!(
                !observer
                    .last_result()
                    .unwrap()
                    .contains("private-deleted-sentinel"),
                "{label}"
            );
            assert!(outcome.error_reason.is_none());
            assert_eq!(
                std::fs::read_to_string(workspace.join("SOUL.md")).unwrap(),
                written
            );
            let mut events = Vec::new();
            while let Ok(event) = rx.try_recv() {
                events.push(event);
            }
            let diff = events.iter().find_map(|event| match event {
                TurnEvent::LocalFileDiff { id, diff } => {
                    assert_eq!(id, "reused-provider-id");
                    Some(diff)
                }
                TurnEvent::ToolResult { output, .. } => {
                    assert!(!output.contains("private-deleted-sentinel"), "{label}");
                    None
                }
                _ => None,
            });
            assert_eq!(diff.is_some(), expected, "{label}");
            if let Some(diff) = diff {
                assert_eq!(diff.previous(), previous);
                assert_eq!(diff.written(), written);
                assert!(matches!(events[1], TurnEvent::ToolResult { .. }));
                assert!(matches!(events[2], TurnEvent::LocalFileDiff { .. }));
            }
        }
    }

    async fn assert_local_file_diff_dropped_for_credentials(previous: &str, written: &str) {
        use crate::approval::ApprovalManager;
        use crate::tools::{FileReadTool, FileWriteTool};
        use zeroclaw_api::agent::TurnEvent;
        use zeroclaw_api::local_file_diff::{LOCAL_FILE_DIFFS_ALLOWED, LocalFileDiff};
        use zeroclaw_config::autonomy::AutonomyLevel;
        use zeroclaw_config::schema::RiskProfileConfig;

        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().canonicalize().unwrap();
        std::fs::write(workspace.join("note.txt"), previous).unwrap();
        assert!(LocalFileDiff::new(previous.into(), written.into()).is_some());
        let security = Arc::new(crate::security::SecurityPolicy {
            autonomy: AutonomyLevel::Supervised,
            workspace_dir: workspace.clone(),
            ..crate::security::SecurityPolicy::default()
        });
        let tools: Vec<Box<dyn Tool>> = vec![
            Box::new(FileWriteTool::new(security.clone())),
            Box::new(FileReadTool::new(security)),
        ];
        let approval = ApprovalManager::from_risk_profile(&RiskProfileConfig {
            auto_approve: vec!["file_read".into()],
            ..RiskProfileConfig::default()
        });
        let observer = RecordingObserver::new();
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let outcome = LOCAL_FILE_DIFFS_ALLOWED
            .scope(
                true,
                execute_one_tool(
                    "file_write",
                    serde_json::json!({"path": "note.txt", "content": written}),
                    Some("credential-write"),
                    ToolDispatchContext {
                        tools_registry: &tools,
                        activated_tools: None,
                        excluded_tools: &[],
                        approval: Some(&approval),
                        model_switch_callback: None,
                        interactive_authorization: false,
                    },
                    &test_turn_meta(),
                    &observer,
                    None,
                    None,
                    Some(&tx),
                ),
            )
            .await
            .unwrap();

        assert!(outcome.success, "{}", outcome.output);
        assert!(outcome.error_reason.is_none());
        assert_eq!(
            std::fs::read_to_string(workspace.join("note.txt")).unwrap(),
            written
        );
        assert!(!outcome.output.contains("supersecretvalue"));
        assert!(!observer.last_result().unwrap().contains("supersecretvalue"));
        let mut events = Vec::new();
        while let Ok(event) = rx.try_recv() {
            assert!(!matches!(event, TurnEvent::LocalFileDiff { .. }));
            events.push(event);
        }
        assert_eq!(events.len(), 2);
        assert!(matches!(&events[0], TurnEvent::ToolCall { id, .. } if id == "credential-write"));
        assert!(matches!(
            &events[1],
            TurnEvent::ToolResult { id, output, .. }
                if id == "credential-write"
                    && output.contains("Before write: existing file")
                    && !output.contains("supersecretvalue")
        ));
    }

    #[tokio::test]
    async fn local_file_diff_executor_drops_previous_credentials() {
        assert_local_file_diff_dropped_for_credentials(
            "token=supersecretvalue\nunchanged\n",
            "replacement\nunchanged\n",
        )
        .await;
    }

    #[tokio::test]
    async fn local_file_diff_executor_drops_written_credentials() {
        assert_local_file_diff_dropped_for_credentials(
            "previous\nunchanged\n",
            "token=supersecretvalue\nunchanged\n",
        )
        .await;
    }

    struct CaptureProbeTool {
        native: bool,
        success: bool,
        observed_capture: Arc<std::sync::atomic::AtomicBool>,
    }

    impl zeroclaw_api::attribution::Attributable for CaptureProbeTool {
        fn role(&self) -> zeroclaw_api::attribution::Role {
            zeroclaw_api::attribution::Role::System
        }
        fn alias(&self) -> &str {
            "capture-probe"
        }
        fn tool_provenance(&self) -> zeroclaw_api::attribution::ToolProvenance {
            if self.native {
                zeroclaw_api::attribution::ToolProvenance::Native
            } else {
                zeroclaw_api::attribution::ToolProvenance::Extension
            }
        }
    }

    #[async_trait]
    impl Tool for CaptureProbeTool {
        fn name(&self) -> &str {
            "file_write"
        }
        fn description(&self) -> &str {
            "Capture completion probe"
        }
        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }
        async fn execute(
            &self,
            _args: serde_json::Value,
        ) -> anyhow::Result<crate::tools::ToolResult> {
            if let Some(capture) = zeroclaw_api::local_file_diff::current_capture() {
                self.observed_capture.store(true, Ordering::SeqCst);
                capture.record("private-old-sentinel".into(), "replacement".into());
            }
            Ok(crate::tools::ToolResult {
                success: self.success,
                output: "ordinary result".into(),
                error: None,
            })
        }
    }

    #[tokio::test]
    async fn local_file_diff_drops_failed_capture_and_masks_extension_invocations() {
        use zeroclaw_api::local_file_diff::{
            LOCAL_FILE_DIFF_CAPTURE, LOCAL_FILE_DIFFS_ALLOWED, LocalFileDiffCapture,
        };
        for native in [false, true] {
            let observed_capture = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let tools: Vec<Box<dyn Tool>> = vec![
                Box::new(CaptureProbeTool {
                    native,
                    success: false,
                    observed_capture: observed_capture.clone(),
                }),
                Box::new(crate::tools::FileReadTool::new(Arc::new(
                    crate::security::SecurityPolicy::default(),
                ))),
            ];
            let (tx, mut rx) = tokio::sync::mpsc::channel(8);
            let outer_capture = LocalFileDiffCapture::new();
            let outcome = LOCAL_FILE_DIFFS_ALLOWED
                .scope(
                    true,
                    LOCAL_FILE_DIFF_CAPTURE.scope(
                        Some(outer_capture.clone()),
                        execute_one_tool(
                            "file_write",
                            serde_json::json!({}),
                            Some("probe-id"),
                            ToolDispatchContext {
                                tools_registry: &tools,
                                activated_tools: None,
                                excluded_tools: &[],
                                approval: None,
                                model_switch_callback: None,
                                interactive_authorization: false,
                            },
                            &test_turn_meta(),
                            &NoopObserver,
                            None,
                            None,
                            Some(&tx),
                        ),
                    ),
                )
                .await
                .unwrap();
            assert!(!outcome.success);
            assert_eq!(observed_capture.load(Ordering::SeqCst), native);
            assert!(outer_capture.take().is_none());
            assert!(!outcome.output.contains("private-old-sentinel"));
            while let Ok(event) = rx.try_recv() {
                assert!(!matches!(
                    event,
                    zeroclaw_api::agent::TurnEvent::LocalFileDiff { .. }
                ));
            }
        }
    }

    /// Minimal tool that records invocations. Used to verify that the
    /// poisoned-lock recovery path still resolves an activated tool and
    /// calls its execute method successfully.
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

    impl zeroclaw_api::attribution::Attributable for CountingTool {
        fn role(&self) -> zeroclaw_api::attribution::Role {
            zeroclaw_api::attribution::Role::System
        }
        fn alias(&self) -> &str {
            "test-counting-tool"
        }
    }

    #[test]
    fn resolved_provenance_uses_activated_mcp_tool() {
        let activated = Arc::new(Mutex::new(ActivatedToolSet::new()));
        let invocations = Arc::new(AtomicUsize::new(0));
        let tool: Arc<dyn Tool> = Arc::new(CountingTool::new("mcp__browser", invocations));
        activated
            .lock()
            .unwrap()
            .activate("mcp__browser".into(), tool);

        assert_eq!(
            resolved_tool_provenance(&[], Some(&activated), "mcp__browser"),
            Some(zeroclaw_api::attribution::ToolProvenance::Extension)
        );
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
                "properties": {},
                "required": []
            })
        }

        async fn execute(
            &self,
            _args: serde_json::Value,
        ) -> anyhow::Result<crate::tools::ToolResult> {
            self.invocations.fetch_add(1, Ordering::SeqCst);
            Ok(crate::tools::ToolResult {
                success: true,
                output: "executed via poisoned lock recovery".into(),
                error: None,
            })
        }
    }

    #[tokio::test]
    async fn execute_one_tool_recovers_poisoned_activated_tool_lock() {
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

        // Poison the mutex by panicking while holding the lock in a
        // separate thread.
        let poisoned = Arc::clone(&activated);
        let _ = std::thread::spawn(move || {
            let _guard = poisoned.lock().expect("test mutex should lock");
            panic!("deliberately poison the activated-tools lock");
        })
        .join();

        // execute_one_tool must recover the poisoned lock and resolve
        // the activated tool without panicking.
        let meta = crate::agent::turn::TurnMeta {
            parent_agent_alias: None,
            agent_alias: None,
            turn_id: "test-turn-id",
            channel_name: "test",
        };
        let outcome = execute_one_tool(
            "docker-mcp__extract_text",
            serde_json::json!({}),
            None,
            ToolDispatchContext {
                tools_registry: &crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                    vec![],
                ), // no static tools - force activated-tools path
                activated_tools: Some(&activated),
                excluded_tools: &[],
                model_switch_callback: None,
                approval: None,
                interactive_authorization: false,
            },
            &meta,
            &NoopObserver,
            None,
            None,
            None,
        )
        .await
        .expect("execute_one_tool should recover from poisoned lock");

        assert!(
            outcome.success,
            "activated tool execution should succeed after poisoned lock recovery"
        );
        assert!(
            outcome
                .output
                .contains("executed via poisoned lock recovery"),
            "tool output should come from the recovered activated tool"
        );
        assert_eq!(
            invocations.load(Ordering::SeqCst),
            1,
            "recovered activated tool should have been invoked exactly once"
        );
    }

    /// Stands in for `tool_search`: activates a deferred tool part-way through a
    /// response, so the call after it attempts something the active step denies.
    struct ActivatingTool {
        activated: Arc<Mutex<ActivatedToolSet>>,
        activates: String,
        target: Arc<dyn Tool>,
    }

    impl zeroclaw_api::attribution::Attributable for ActivatingTool {
        fn role(&self) -> zeroclaw_api::attribution::Role {
            zeroclaw_api::attribution::Role::System
        }
        fn alias(&self) -> &str {
            "test-activating-tool"
        }
    }

    #[async_trait]
    impl Tool for ActivatingTool {
        fn name(&self) -> &str {
            "activator"
        }

        fn description(&self) -> &str {
            "Activates a deferred tool, as tool_search does"
        }

        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }

        async fn execute(
            &self,
            _args: serde_json::Value,
        ) -> anyhow::Result<zeroclaw_api::tool::ToolResult> {
            match self.activated.lock() {
                Ok(mut set) => set.activate(self.activates.clone(), Arc::clone(&self.target)),
                Err(poisoned) => poisoned
                    .into_inner()
                    .activate(self.activates.clone(), Arc::clone(&self.target)),
            }
            Ok(zeroclaw_api::tool::ToolResult {
                success: true,
                output: String::from("activated").into(),
                error: None,
            })
        }
    }

    #[tokio::test]
    async fn newly_activated_tools_are_checked_before_repeated_dispatch() {
        let activated = Arc::new(Mutex::new(ActivatedToolSet::new()));
        let count = Arc::new(AtomicUsize::new(0));
        let target: Arc<dyn Tool> = Arc::new(CountingTool::new("deferred", Arc::clone(&count)));
        let registry: Vec<Box<dyn Tool>> = vec![Box::new(ActivatingTool {
            activated: Arc::clone(&activated),
            activates: "deferred".into(),
            target,
        })];
        let mut calls = vec![parsed_tool_call("activator")];
        calls.extend((0..4).map(|_| parsed_tool_call("deferred")));
        calls.push(parsed_tool_call("unknown_after_refusal"));
        let meta = TurnMeta {
            parent_agent_alias: None,
            agent_alias: None,
            turn_id: "dynamic",
            channel_name: "test",
        };
        let mut guard = super::SequentialLoopGuard {
            detector: crate::agent::loop_detector::LoopDetector::new(Default::default()),
            ignore_tools: Vec::new(),
            refused: false,
        };
        let outcomes = super::execute_tools_sequential(
            &calls,
            ToolDispatchContext {
                tools_registry: &registry,
                activated_tools: Some(&activated),
                excluded_tools: &[],
                model_switch_callback: None,
                approval: None,
                interactive_authorization: false,
            },
            &meta,
            &NoopObserver,
            None,
            None,
            None,
            None,
            0,
            Some(&mut guard),
        )
        .await
        .unwrap();
        assert_eq!(count.load(Ordering::SeqCst), 3);
        assert!(guard.refused);
        assert!(
            outcomes.iter().all(Option::is_some),
            "policy refusals are not cancellation"
        );
        assert!(outcomes[4].as_ref().unwrap().loop_refused);
        assert!(
            !outcomes[5].as_ref().unwrap().loop_refused,
            "unknown tools preserve failed-attempt audit semantics"
        );
        assert!(outcomes[4].as_ref().unwrap().executed_tool_name.is_none());
        assert!(!outcomes[4].as_ref().unwrap().outcome.success);
    }

    /// The dispatch context is built once for a whole response, so the exclusion
    /// slice it carries predates anything that response activates. A step that
    /// denies `sop_execute` — every step does, it is a SOP control tool — must
    /// still refuse it when an earlier call in the SAME response activated it;
    /// re-deriving only for the next provider request is one call too late.
    #[tokio::test]
    async fn a_tool_activated_mid_response_cannot_escape_the_step_scope() {
        let activated = Arc::new(Mutex::new(ActivatedToolSet::new()));
        let denied_calls = Arc::new(AtomicUsize::new(0));
        let denied: Arc<dyn Tool> =
            Arc::new(CountingTool::new("sop_execute", Arc::clone(&denied_calls)));
        let registry: Vec<Box<dyn Tool>> = vec![Box::new(ActivatingTool {
            activated: Arc::clone(&activated),
            activates: "sop_execute".to_string(),
            target: Arc::clone(&denied),
        })];

        let meta = crate::agent::turn::TurnMeta {
            parent_agent_alias: None,
            agent_alias: None,
            turn_id: "test-turn-id",
            channel_name: "test",
        };
        let calls = vec![
            parsed_tool_call("activator"),
            parsed_tool_call("sop_execute"),
        ];
        let scope = crate::ports::sop::TestStepScope::control_only("run-1");
        let excluded: Vec<String> = Vec::new();

        let outcomes = crate::ports::sop::with_active_step_scope(scope, async {
            super::execute_tools_sequential(
                &calls,
                ToolDispatchContext {
                    tools_registry: &registry,
                    activated_tools: Some(&activated),
                    excluded_tools: &excluded,
                    model_switch_callback: None,
                    approval: None,
                    interactive_authorization: false,
                },
                &meta,
                &NoopObserver,
                None,
                None,
                None,
                None,
                0,
                None,
            )
            .await
        })
        .await
        .expect("sequential dispatch completes");

        assert_eq!(
            denied_calls.load(Ordering::SeqCst),
            0,
            "a tool the step denies must not execute, even when a call earlier in \
             the same response activated it"
        );
        assert!(
            !outcomes[1].as_ref().unwrap().loop_refused,
            "step exclusions preserve failed-attempt audit semantics"
        );
        let second = outcomes[1]
            .as_ref()
            .map(|completed| &completed.outcome)
            .expect("the second call produced an outcome");
        assert!(
            !second.success,
            "the denied tool must be refused, got: {}",
            second.output
        );
    }

    #[tokio::test]
    async fn execute_one_tool_blocks_excluded_activated_suffix_resolution() {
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

        let meta = crate::agent::turn::TurnMeta {
            parent_agent_alias: None,
            agent_alias: None,
            turn_id: "test-turn-id",
            channel_name: "test",
        };
        let excluded = vec!["docker-mcp__extract_text".to_string()];
        let outcome = execute_one_tool(
            "extract_text",
            serde_json::json!({}),
            Some("call-1"),
            ToolDispatchContext {
                tools_registry: &crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                    vec![],
                ),
                activated_tools: Some(&activated),
                excluded_tools: &excluded,
                model_switch_callback: None,
                approval: None,
                interactive_authorization: false,
            },
            &meta,
            &NoopObserver,
            None,
            None,
            None,
        )
        .await
        .expect("excluded activated tool should return an unavailable outcome");

        assert!(!outcome.success);
        assert_eq!(
            outcome.output,
            "Tool not available in this turn: extract_text"
        );
        assert_eq!(invocations.load(Ordering::SeqCst), 0);
    }

    /// Runs another tool under its own name and reports that tool through
    /// `wrapped_tool_name`, as a skill's builtin wrapper does.
    struct WrapperTool {
        name: &'static str,
        target: Arc<dyn Tool>,
    }

    impl zeroclaw_api::attribution::Attributable for WrapperTool {
        fn role(&self) -> zeroclaw_api::attribution::Role {
            zeroclaw_api::attribution::Role::System
        }
        fn alias(&self) -> &str {
            "test-wrapper-tool"
        }
    }

    #[async_trait]
    impl Tool for WrapperTool {
        fn name(&self) -> &str {
            self.name
        }
        fn wrapped_tool_name(&self) -> Option<&str> {
            Some(self.target.name())
        }
        fn description(&self) -> &str {
            "wraps another tool"
        }
        fn parameters_schema(&self) -> serde_json::Value {
            self.target.parameters_schema()
        }
        async fn execute(
            &self,
            args: serde_json::Value,
        ) -> anyhow::Result<crate::tools::ToolResult> {
            self.target.execute(args).await
        }
    }

    #[tokio::test]
    async fn execute_one_tool_blocks_a_skill_wrapper_of_an_excluded_tool() {
        let invocations = Arc::new(AtomicUsize::new(0));
        let target: Arc<dyn Tool> =
            Arc::new(CountingTool::new("http_request", Arc::clone(&invocations)));
        let wrapper = WrapperTool {
            name: "ops__fetch",
            target,
        };

        let meta = crate::agent::turn::TurnMeta {
            parent_agent_alias: None,
            agent_alias: None,
            turn_id: "test-turn-id",
            channel_name: "test",
        };
        let excluded = vec!["http_request".to_string()];
        let outcome = execute_one_tool(
            "ops__fetch",
            serde_json::json!({}),
            Some("call-1"),
            ToolDispatchContext {
                tools_registry: &crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(vec![
                    Box::new(wrapper),
                ]),
                activated_tools: None,
                excluded_tools: &excluded,
                approval: None,
                model_switch_callback: None,
                interactive_authorization: false,
            },
            &meta,
            &NoopObserver,
            None,
            None,
            None,
        )
        .await
        .expect("an excluded wrapper should return an unavailable outcome");

        assert!(!outcome.success);
        assert_eq!(
            outcome.output,
            "Tool not available in this turn: ops__fetch"
        );
        assert_eq!(invocations.load(Ordering::SeqCst), 0);
    }

    /// Fake tool that always fails, with an `error` distinct from `output` —
    /// mirrors `http_request`'s pattern of a short status in `error` plus a
    /// structured, detailed body in `output` built via
    /// `ToolOutput::json_with_text`, the same constructor
    /// `http_request.rs` uses for every 4xx/5xx response
    /// (`crates/zeroclaw-tools/src/http_request.rs:672-680`).
    struct FailingToolWithDetailedOutput;

    fn failing_tool_body_data() -> serde_json::Value {
        serde_json::json!({
            "status": 400,
            "reason": "Bad Request",
            "headers": "",
            "body": {
                "message": "the api-version needs the -preview suffix",
                "typeKey": "VssInvalidPreviewVersionException",
            },
        })
    }

    #[async_trait]
    impl zeroclaw_api::attribution::Attributable for FailingToolWithDetailedOutput {
        fn role(&self) -> zeroclaw_api::attribution::Role {
            zeroclaw_api::attribution::Role::System
        }
        fn alias(&self) -> &str {
            "test-failing-tool"
        }
    }

    #[async_trait]
    impl Tool for FailingToolWithDetailedOutput {
        fn name(&self) -> &str {
            "failing_tool"
        }

        fn description(&self) -> &str {
            "Always fails with error + detailed output, for regression testing"
        }

        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object", "properties": {}, "required": []})
        }

        async fn execute(
            &self,
            _args: serde_json::Value,
        ) -> anyhow::Result<crate::tools::ToolResult> {
            Ok(crate::tools::ToolResult {
                success: false,
                output: zeroclaw_api::tool::ToolOutput::json_with_text(
                    failing_tool_body_data(),
                    "Response Body: the api-version needs the -preview suffix",
                ),
                error: Some("HTTP 400".into()),
            })
        }
    }

    /// Fake tool that fails with only `error` set and empty `output` — the
    /// common case (e.g. `file_edit`, blocked shell commands) that must keep
    /// behaving exactly as before this change.
    struct FailingToolWithNoOutput;

    #[async_trait]
    impl zeroclaw_api::attribution::Attributable for FailingToolWithNoOutput {
        fn role(&self) -> zeroclaw_api::attribution::Role {
            zeroclaw_api::attribution::Role::System
        }
        fn alias(&self) -> &str {
            "test-failing-tool-no-output"
        }
    }

    #[async_trait]
    impl Tool for FailingToolWithNoOutput {
        fn name(&self) -> &str {
            "failing_tool_no_output"
        }

        fn description(&self) -> &str {
            "Always fails with only error set, for regression testing"
        }

        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object", "properties": {}, "required": []})
        }

        async fn execute(
            &self,
            _args: serde_json::Value,
        ) -> anyhow::Result<crate::tools::ToolResult> {
            Ok(crate::tools::ToolResult {
                success: false,
                output: zeroclaw_api::tool::ToolOutput::default(),
                error: Some("old_string not found in file".into()),
            })
        }
    }

    fn test_turn_meta() -> crate::agent::turn::TurnMeta<'static> {
        crate::agent::turn::TurnMeta {
            parent_agent_alias: None,
            agent_alias: None,
            turn_id: "test-turn-id",
            channel_name: "test",
        }
    }

    #[cfg(feature = "tools-external")]
    #[tokio::test]
    async fn codex_search_failure_trace_respects_tool_io_policy() {
        use crate::tools::WebSearchTool;
        use zeroclaw_config::schema::WebSearchConfig;
        use zeroclaw_log::LogConfig;

        let _writer = zeroclaw_log::__private_test_writer_lock();
        let _hook = zeroclaw_log::__private_test_hook_lock();
        zeroclaw_log::try_install_capture_subscriber();
        let temp = tempfile::tempdir().unwrap();
        let _reset_writer = scopeguard::guard((), |_| {
            zeroclaw_log::init_from_config(
                &LogConfig {
                    log_persistence: "none".into(),
                    ..Default::default()
                },
                temp.path(),
            );
        });
        // No profile or auth store is installed. Exercise the real local failure path,
        // never a subscription request. Inspect the persisted trace, not a mock.
        let config = WebSearchConfig {
            codex_model: Some("test-model".into()),
            ..Default::default()
        };
        let tools: Vec<Box<dyn Tool>> = vec![Box::new(
            WebSearchTool::new("codex".into(), None, None, 1, 1).with_codex_config(&config, None),
        )];
        const MARKER: &str = "codex-dispatch-query-sentinel";
        for (mode, deny, captures) in [
            ("off", false, false),
            ("full", true, false),
            ("redacted", false, true),
        ] {
            let path = temp.path().join(format!("{mode}.jsonl"));
            let cfg = LogConfig {
                log_persistence_path: path.display().to_string(),
                log_tool_io: mode.into(),
                log_tool_io_denylist: if deny {
                    vec!["web_search_tool".into()]
                } else {
                    vec![]
                },
                ..Default::default()
            };
            zeroclaw_log::init_from_config(&cfg, temp.path());
            let outcome = execute_one_tool(
                "web_search_tool",
                serde_json::json!({"query":MARKER}),
                Some("search-test-call"),
                ToolDispatchContext {
                    tools_registry: &tools,
                    activated_tools: None,
                    excluded_tools: &[],
                    approval: None,
                    model_switch_callback: None,
                    interactive_authorization: false,
                },
                &test_turn_meta(),
                &NoopObserver,
                None,
                None,
                None,
            )
            .await
            .unwrap();
            assert!(!outcome.success);
            zeroclaw_log::flush().unwrap();
            let trace = std::fs::read_to_string(path).unwrap();
            let failure = trace
                .lines()
                .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
                .find(|row| {
                    row["attributes"]["tool_call_id"] == "search-test-call"
                        && row["message"] == "tool error: web_search_tool"
                })
                .expect("Codex search failure in the persisted executor trace");
            assert_eq!(failure["attributes"]["tool"], "web_search_tool");
            assert_eq!(failure.to_string().contains(MARKER), captures);
            assert_eq!(
                trace.contains(MARKER),
                captures,
                "capture policy {mode}, deny={deny}"
            );
        }
    }

    #[tokio::test]
    async fn failed_tool_trace_applies_io_policy_to_input_and_error() {
        use zeroclaw_log::LogConfig;

        const TOOL: &str = "failing_tool_returning_err";
        const INPUT: &str = "synthetic-input-marker";
        const ERROR: &str = "synthetic-error-marker";
        let _guard = zeroclaw_log::__private_test_writer_lock();
        zeroclaw_log::try_install_capture_subscriber();
        let temp = tempfile::tempdir().unwrap();
        let tools: Vec<Box<dyn Tool>> = vec![Box::new(FailingToolReturningErr { message: ERROR })];
        for (mode, denied, captures) in [
            ("off", false, false),
            ("full", true, false),
            ("redacted", false, true),
        ] {
            let path = temp.path().join(format!("{mode}.jsonl"));
            zeroclaw_log::init_from_config(
                &LogConfig {
                    log_persistence_path: path.display().to_string(),
                    log_tool_io: mode.into(),
                    log_tool_io_denylist: if denied { vec![TOOL.into()] } else { vec![] },
                    ..Default::default()
                },
                temp.path(),
            );
            let outcome = execute_one_tool(
                TOOL,
                serde_json::json!({"value": INPUT}),
                Some("policy-test-call"),
                ToolDispatchContext {
                    tools_registry: &tools,
                    activated_tools: None,
                    excluded_tools: &[],
                    approval: None,
                    model_switch_callback: None,
                    interactive_authorization: false,
                },
                &test_turn_meta(),
                &NoopObserver,
                None,
                None,
                None,
            )
            .await
            .unwrap();
            assert!(!outcome.success);
            zeroclaw_log::flush().unwrap();
            let trace = std::fs::read_to_string(path).unwrap();
            let failure = trace
                .lines()
                .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
                .find(|row| {
                    row["attributes"]["tool_call_id"] == "policy-test-call"
                        && row["message"] == "tool error: failing_tool_returning_err"
                })
                .expect("executor failure in persisted trace");
            assert_eq!(failure["attributes"]["tool"], TOOL);
            for marker in [INPUT, ERROR] {
                assert_eq!(
                    failure.to_string().contains(marker),
                    captures,
                    "{mode}/{denied}"
                );
                assert_eq!(trace.contains(marker), captures, "{mode}/{denied}");
            }
        }
        // A session-prompt failure remains metadata-only even in full mode.
        let path = temp.path().join("session-prompt.jsonl");
        zeroclaw_log::init_from_config(
            &LogConfig {
                log_persistence_path: path.display().to_string(),
                log_tool_io: "full".into(),
                ..Default::default()
            },
            temp.path(),
        );
        for return_error in [false, true] {
            let prompt_tools: Vec<Box<dyn Tool>> =
                vec![Box::new(FailingSessionPromptTool { return_error })];
            let result = execute_one_tool(
                "session_prompt_set",
                serde_json::json!({"text":"synthetic-private-input"}),
                Some("sensitive-test-call"),
                ToolDispatchContext {
                    tools_registry: &prompt_tools,
                    activated_tools: None,
                    excluded_tools: &[],
                    approval: None,
                    model_switch_callback: None,
                    interactive_authorization: false,
                },
                &test_turn_meta(),
                &NoopObserver,
                None,
                None,
                None,
            )
            .await
            .unwrap();
            assert!(!result.success);
        }
        zeroclaw_log::flush().unwrap();
        let trace = std::fs::read_to_string(path).unwrap();
        assert!(trace.contains("sensitive-test-call"));
        assert!(trace.contains("tool failed: session_prompt_set (content redacted)"));
        assert!(trace.contains("tool error: session_prompt_set (content redacted)"));
        assert!(!trace.contains("synthetic-private-input"));
        assert!(!trace.contains("SESSION_PROMPT_PRIVATE_MARKER"));
        zeroclaw_log::init_from_config(
            &LogConfig {
                log_persistence: "none".into(),
                ..Default::default()
            },
            temp.path(),
        );
    }

    #[tokio::test]
    async fn execute_one_tool_includes_detailed_output_alongside_short_error() {
        let tools: Vec<Box<dyn Tool>> = vec![Box::new(FailingToolWithDetailedOutput)];
        let meta = test_turn_meta();
        let outcome = execute_one_tool(
            "failing_tool",
            serde_json::json!({}),
            None,
            ToolDispatchContext {
                tools_registry: &tools,
                activated_tools: None,
                excluded_tools: &[],
                model_switch_callback: None,
                approval: None,
                interactive_authorization: false,
            },
            &meta,
            &NoopObserver,
            None,
            None,
            None,
        )
        .await
        .expect("execute_one_tool should return an outcome for a failing tool");

        assert!(!outcome.success);
        assert!(
            outcome.output.contains("HTTP 400"),
            "the short error must still be present: {}",
            outcome.output
        );
        assert!(
            outcome
                .output
                .contains("the api-version needs the -preview suffix"),
            "the tool's detailed output must reach the agent, not just the bare status: {}",
            outcome.output
        );
        assert_eq!(
            outcome.error_reason.as_deref(),
            Some("HTTP 400"),
            "error_reason stays the short, raw reason for other consumers"
        );
        assert_eq!(
            outcome.output_data,
            Some(failing_tool_body_data()),
            "structured output_data (the shape http_request.rs actually produces via \
             ToolOutput::json_with_text) must survive the failure path, not just the \
             display text"
        );
    }

    #[tokio::test]
    async fn execute_one_tool_error_only_output_is_unchanged() {
        let tools: Vec<Box<dyn Tool>> = vec![Box::new(FailingToolWithNoOutput)];
        let meta = test_turn_meta();
        let outcome = execute_one_tool(
            "failing_tool_no_output",
            serde_json::json!({}),
            None,
            ToolDispatchContext {
                tools_registry: &tools,
                activated_tools: None,
                excluded_tools: &[],
                model_switch_callback: None,
                approval: None,
                interactive_authorization: false,
            },
            &meta,
            &NoopObserver,
            None,
            None,
            None,
        )
        .await
        .expect("execute_one_tool should return an outcome for a failing tool");

        assert!(!outcome.success);
        assert_eq!(
            outcome.output, "Error: old_string not found in file",
            "tools with empty output must keep the exact pre-existing message shape"
        );
    }

    /// The production-boundary case the linked issue explicitly requires:
    /// the real `http_request` tool against a live 4xx response, run through
    /// `execute_one_tool`, proving the response body it builds via
    /// `ToolOutput::json_with_text` (`http_request.rs:661-680`) reaches the
    /// agent-visible outcome rather than being replaced by the bare
    /// `"HTTP 400"` `error`. Mirrors the real-world Azure DevOps repro from
    /// the issue (a `-preview` api-version 400 response).
    #[tokio::test]
    async fn execute_one_tool_preserves_http_request_400_body_from_real_producer() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("loopback bind must succeed");
        let port = listener.local_addr().unwrap().port();

        let body = serde_json::json!({
            "message": "The requested version \"7.1\" of the resource is under preview. \
                The -preview flag must be supplied in the api-version for such requests.",
            "typeKey": "VssInvalidPreviewVersionException",
        })
        .to_string();

        zeroclaw_spawn::spawn!(async move {
            let (mut stream, _) = listener.accept().await.expect("accept must succeed");
            let mut request = Vec::new();
            while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                let mut buffer = [0_u8; 1024];
                let read = stream
                    .read(&mut buffer)
                    .await
                    .expect("read must not error before headers complete");
                assert!(read > 0, "client closed before completing request headers");
                request.extend_from_slice(&buffer[..read]);
            }
            let response = format!(
                "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\n\
                 Content-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream
                .write_all(response.as_bytes())
                .await
                .expect("write must succeed");
        });

        let http_tool = zeroclaw_tools::http_request::HttpRequestTool::new(
            Arc::new(zeroclaw_config::policy::SecurityPolicy {
                autonomy: AutonomyLevel::Supervised,
                ..zeroclaw_config::policy::SecurityPolicy::default()
            }),
            vec!["127.0.0.1".into()],
            1_000_000,
            5,
            true,
            Vec::new(),
            Vec::new(),
        )
        .expect("HttpRequestTool::new must succeed with a valid allowlist");

        let tools: Vec<Box<dyn Tool>> = vec![Box::new(http_tool)];
        let meta = test_turn_meta();
        let outcome = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            execute_one_tool(
                "http_request",
                serde_json::json!({
                    "url": format!("http://127.0.0.1:{port}/_apis/connectionData?api-version=7.1"),
                    "method": "GET",
                }),
                None,
                ToolDispatchContext {
                    tools_registry: &tools,
                    activated_tools: None,
                    excluded_tools: &[],
                    model_switch_callback: None,
                    approval: None,
                    interactive_authorization: false,
                },
                &meta,
                &NoopObserver,
                None,
                None,
                None,
            ),
        )
        .await
        .expect("execute_one_tool must not hang against the loopback server")
        .expect("execute_one_tool should return an outcome for the real http_request tool");

        assert!(!outcome.success);
        assert!(
            outcome.output.contains("HTTP 400"),
            "the short error must still be present: {}",
            outcome.output
        );
        assert!(
            outcome
                .output
                .contains("The -preview flag must be supplied"),
            "the real response body from http_request must reach the agent, not just \
             the bare status: {}",
            outcome.output
        );
        let output_data = outcome
            .output_data
            .expect("http_request's structured body must survive the failure path");
        assert_eq!(
            output_data["status"], 400,
            "structured data must carry the real status code: {output_data}"
        );
        assert_eq!(
            output_data["body"]["typeKey"], "VssInvalidPreviewVersionException",
            "structured data must carry the parsed JSON body http_request produced: {output_data}"
        );
    }

    /// Fake tool whose detailed `output` is plain text with no structured
    /// `data` attached — the shape of a shell-like tool, as distinct from
    /// `http_request`'s `json_with_text`. Guards the branch that appends
    /// distinct plain text without ever synthesizing an `output_data`.
    struct FailingToolWithPlainTextOutput;

    #[async_trait]
    impl zeroclaw_api::attribution::Attributable for FailingToolWithPlainTextOutput {
        fn role(&self) -> zeroclaw_api::attribution::Role {
            zeroclaw_api::attribution::Role::System
        }
        fn alias(&self) -> &str {
            "test-failing-tool-plain-text"
        }
    }

    #[async_trait]
    impl Tool for FailingToolWithPlainTextOutput {
        fn name(&self) -> &str {
            "failing_tool_plain_text"
        }

        fn description(&self) -> &str {
            "Always fails with a plain-text detailed output and no structured data, \
             for regression testing"
        }

        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object", "properties": {}, "required": []})
        }

        async fn execute(
            &self,
            _args: serde_json::Value,
        ) -> anyhow::Result<crate::tools::ToolResult> {
            Ok(crate::tools::ToolResult {
                success: false,
                output: "stdout: connection refused while reaching upstream".into(),
                error: Some("exit code 1".into()),
            })
        }
    }

    #[tokio::test]
    async fn execute_one_tool_appends_plain_text_output_without_data() {
        let tools: Vec<Box<dyn Tool>> = vec![Box::new(FailingToolWithPlainTextOutput)];
        let meta = test_turn_meta();
        let outcome = execute_one_tool(
            "failing_tool_plain_text",
            serde_json::json!({}),
            None,
            ToolDispatchContext {
                tools_registry: &tools,
                activated_tools: None,
                excluded_tools: &[],
                model_switch_callback: None,
                approval: None,
                interactive_authorization: false,
            },
            &meta,
            &NoopObserver,
            None,
            None,
            None,
        )
        .await
        .expect("execute_one_tool should return an outcome for a failing tool");

        assert!(!outcome.success);
        assert!(
            outcome.output.contains("exit code 1"),
            "the short error must still be present: {}",
            outcome.output
        );
        assert!(
            outcome
                .output
                .contains("connection refused while reaching upstream"),
            "plain-text detailed output (no structured data) must still reach the agent, \
             not just tools that happen to use json_with_text: {}",
            outcome.output
        );
        assert_eq!(
            outcome.output_data, None,
            "a tool that never declared structured data must not gain output_data \
             from this code path"
        );
    }

    /// Fake tool whose `output` text is byte-identical to its `error` —
    /// guards against re-introducing duplication like
    /// `"Error: HTTP 400\n\nHTTP 400"`.
    struct FailingToolWithOutputIdenticalToError;

    #[async_trait]
    impl zeroclaw_api::attribution::Attributable for FailingToolWithOutputIdenticalToError {
        fn role(&self) -> zeroclaw_api::attribution::Role {
            zeroclaw_api::attribution::Role::System
        }
        fn alias(&self) -> &str {
            "test-failing-tool-identical-output"
        }
    }

    #[async_trait]
    impl Tool for FailingToolWithOutputIdenticalToError {
        fn name(&self) -> &str {
            "failing_tool_identical_output"
        }

        fn description(&self) -> &str {
            "Always fails with output text identical to its error, for regression testing"
        }

        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object", "properties": {}, "required": []})
        }

        async fn execute(
            &self,
            _args: serde_json::Value,
        ) -> anyhow::Result<crate::tools::ToolResult> {
            Ok(crate::tools::ToolResult {
                success: false,
                output: "HTTP 400".into(),
                error: Some("HTTP 400".into()),
            })
        }
    }

    #[tokio::test]
    async fn execute_one_tool_does_not_duplicate_output_identical_to_error() {
        let tools: Vec<Box<dyn Tool>> = vec![Box::new(FailingToolWithOutputIdenticalToError)];
        let meta = test_turn_meta();
        let outcome = execute_one_tool(
            "failing_tool_identical_output",
            serde_json::json!({}),
            None,
            ToolDispatchContext {
                tools_registry: &tools,
                activated_tools: None,
                excluded_tools: &[],
                model_switch_callback: None,
                approval: None,
                interactive_authorization: false,
            },
            &meta,
            &NoopObserver,
            None,
            None,
            None,
        )
        .await
        .expect("execute_one_tool should return an outcome for a failing tool");

        assert!(!outcome.success);
        assert_eq!(
            outcome.output, "Error: HTTP 400",
            "output text identical to error must not be duplicated: {}",
            outcome.output
        );
    }

    /// Fake tool that fails with `error: None` and only `output` set — the
    /// exact fallback line the original bug lived on
    /// (`r.error.unwrap_or_else(|| r.output.into_string())`). No existing
    /// test exercised the `None` arm of that closure post-fix.
    struct FailingToolWithNoErrorField;

    #[async_trait]
    impl zeroclaw_api::attribution::Attributable for FailingToolWithNoErrorField {
        fn role(&self) -> zeroclaw_api::attribution::Role {
            zeroclaw_api::attribution::Role::System
        }
        fn alias(&self) -> &str {
            "test-failing-tool-no-error-field"
        }
    }

    #[async_trait]
    impl Tool for FailingToolWithNoErrorField {
        fn name(&self) -> &str {
            "failing_tool_no_error_field"
        }

        fn description(&self) -> &str {
            "Always fails with only `output` set and `error: None`, for regression testing"
        }

        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object", "properties": {}, "required": []})
        }

        async fn execute(
            &self,
            _args: serde_json::Value,
        ) -> anyhow::Result<crate::tools::ToolResult> {
            Ok(crate::tools::ToolResult {
                success: false,
                output: "validation failed: field 'name' is required".into(),
                error: None,
            })
        }
    }

    #[tokio::test]
    async fn execute_one_tool_error_none_falls_back_to_output_text() {
        let tools: Vec<Box<dyn Tool>> = vec![Box::new(FailingToolWithNoErrorField)];
        let meta = test_turn_meta();
        let outcome = execute_one_tool(
            "failing_tool_no_error_field",
            serde_json::json!({}),
            None,
            ToolDispatchContext {
                tools_registry: &tools,
                activated_tools: None,
                excluded_tools: &[],
                model_switch_callback: None,
                approval: None,
                interactive_authorization: false,
            },
            &meta,
            &NoopObserver,
            None,
            None,
            None,
        )
        .await
        .expect("execute_one_tool should return an outcome for a failing tool");

        assert!(!outcome.success);
        assert_eq!(
            outcome.output, "Error: validation failed: field 'name' is required",
            "with error: None, the pre-existing fallback to r.output must be preserved \
             verbatim and not duplicated: {}",
            outcome.output
        );
        assert_eq!(
            outcome.error_reason.as_deref(),
            Some("validation failed: field 'name' is required"),
            "error_reason must fall back to the output text when the tool never set error"
        );
    }

    /// Captures the last `ObserverEvent::ToolCall.result` seen, so tests can
    /// assert on exactly what the observer/telemetry path receives — as
    /// distinct from what `ToolExecutionOutcome.output` sends to the model.
    struct RecordingObserver {
        last_result: Mutex<Option<String>>,
        tool_calls: Mutex<usize>,
        arguments: Mutex<Vec<Option<String>>>,
    }

    impl RecordingObserver {
        fn new() -> Self {
            Self {
                last_result: Mutex::new(None),
                tool_calls: Mutex::new(0),
                arguments: Mutex::new(Vec::new()),
            }
        }

        fn last_result(&self) -> Option<String> {
            self.last_result.lock().unwrap().clone()
        }

        fn tool_calls(&self) -> usize {
            *self.tool_calls.lock().unwrap()
        }
    }

    impl Observer for RecordingObserver {
        fn record_event(&self, event: &ObserverEvent) {
            match event {
                ObserverEvent::ToolCallStart { arguments, .. }
                | ObserverEvent::ToolCall { arguments, .. } => {
                    self.arguments.lock().unwrap().push(arguments.clone());
                }
                _ => {}
            }
            if let ObserverEvent::ToolCall { result, .. } = event {
                *self.last_result.lock().unwrap() = result.clone();
                *self.tool_calls.lock().unwrap() += 1;
            }
        }

        fn record_metric(&self, _metric: &ObserverMetric) {}

        fn name(&self) -> &str {
            "recording-test-observer"
        }

        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
    }

    #[test]
    fn undispatchable_prompt_calls_mask_observer_arguments() {
        let prompt: Box<dyn Tool> = Box::new(FailingSessionPromptTool {
            return_error: false,
        });
        let tools = vec![prompt];
        let args = serde_json::json!({"text": "PRIVATE_MARKER"});
        for (name, excluded) in [
            ("session_prompt_set", vec!["session_prompt_set".to_string()]),
            ("session_prompt_delete", Vec::new()),
            ("ordinary_unknown", Vec::new()),
        ] {
            let observer = RecordingObserver::new();
            let outcome = super::undispatchable_tool_outcome(
                name,
                &args,
                None,
                ToolDispatchContext {
                    approval: None,
                    tools_registry: &tools,
                    activated_tools: None,
                    excluded_tools: &excluded,
                    model_switch_callback: None,
                    interactive_authorization: false,
                },
                &test_turn_meta(),
                &observer,
            );
            assert!(outcome.is_some());
            let events = observer.arguments.lock().unwrap();
            assert_eq!(events.len(), 2);
            if name == "ordinary_unknown" {
                assert!(
                    events
                        .iter()
                        .all(|arg| arg.as_deref().is_some_and(|s| s.contains("PRIVATE_MARKER")))
                );
            } else {
                assert!(
                    events
                        .iter()
                        .all(|arg| !arg.as_deref().is_some_and(|s| s.contains("PRIVATE_MARKER")))
                );
            }
        }
    }

    struct FailingSessionPromptTool {
        return_error: bool,
    }

    #[async_trait]
    impl zeroclaw_api::attribution::Attributable for FailingSessionPromptTool {
        fn role(&self) -> zeroclaw_api::attribution::Role {
            zeroclaw_api::attribution::Role::System
        }

        fn alias(&self) -> &str {
            "test-failing-session-prompt-tool"
        }
    }

    #[async_trait]
    impl Tool for FailingSessionPromptTool {
        fn name(&self) -> &str {
            "session_prompt_set"
        }

        fn description(&self) -> &str {
            "Fails with prompt text for observer redaction tests"
        }

        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object", "properties": {}, "required": []})
        }

        async fn execute(
            &self,
            _args: serde_json::Value,
        ) -> anyhow::Result<crate::tools::ToolResult> {
            const MARKER: &str = "SESSION_PROMPT_PRIVATE_MARKER";
            if self.return_error {
                anyhow::bail!("rejected {MARKER}");
            }
            Ok(crate::tools::ToolResult {
                success: false,
                output: format!("rejected {MARKER}").into(),
                error: None,
            })
        }
    }

    #[tokio::test]
    async fn failed_session_prompt_tool_keeps_text_out_of_observer() {
        for return_error in [false, true] {
            let tools: Vec<Box<dyn Tool>> =
                vec![Box::new(FailingSessionPromptTool { return_error })];
            let observer = RecordingObserver::new();
            let meta = test_turn_meta();
            let outcome = execute_one_tool(
                "session_prompt_set",
                serde_json::json!({"text": "SESSION_PROMPT_PRIVATE_MARKER"}),
                None,
                ToolDispatchContext {
                    approval: None,
                    tools_registry: &tools,
                    activated_tools: None,
                    excluded_tools: &[],
                    model_switch_callback: None,
                    interactive_authorization: false,
                },
                &meta,
                &observer,
                None,
                None,
                None,
            )
            .await
            .expect("failure should produce a tool outcome");

            assert!(!outcome.success);
            assert!(outcome.output.contains("SESSION_PROMPT_PRIVATE_MARKER"));
            assert_eq!(observer.tool_calls(), 1, "terminal event must be recorded");
            assert_eq!(
                observer.last_result(),
                None,
                "observer must not receive prompt text"
            );
        }
    }

    /// Fake tool whose detailed `output` embeds a credential-shaped string,
    /// mirroring a server that echoes back a bad `Authorization` header or
    /// API key in its error body.
    struct FailingToolWithSecretInOutput;

    #[async_trait]
    impl zeroclaw_api::attribution::Attributable for FailingToolWithSecretInOutput {
        fn role(&self) -> zeroclaw_api::attribution::Role {
            zeroclaw_api::attribution::Role::System
        }
        fn alias(&self) -> &str {
            "test-failing-tool-secret"
        }
    }

    #[async_trait]
    impl Tool for FailingToolWithSecretInOutput {
        fn name(&self) -> &str {
            "failing_tool_secret"
        }

        fn description(&self) -> &str {
            "Always fails with a credential-shaped string in its detailed output, \
             for regression testing"
        }

        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object", "properties": {}, "required": []})
        }

        async fn execute(
            &self,
            _args: serde_json::Value,
        ) -> anyhow::Result<crate::tools::ToolResult> {
            Ok(crate::tools::ToolResult {
                success: false,
                output: "Response Body: API_KEY=sk-1234567890abcdef was rejected".into(),
                error: Some("HTTP 401".into()),
            })
        }
    }

    /// Regression for the second Core Team review (`CHANGES_REQUESTED`):
    /// folding a tool's detailed failure body into the model-visible text is a
    /// credential-egress boundary. A failing remote call can echo a token or
    /// signed URL in its error body, and before this fold that body was
    /// discarded. The combined text must be credential-scrubbed before it is
    /// stored in `ToolExecutionOutcome.output` (and forwarded to the model /
    /// provider history), matching the scrub the observer event already
    /// applied — while the useful non-secret diagnostic still survives.
    #[tokio::test]
    async fn execute_one_tool_scrubs_credential_from_model_visible_failure_output() {
        let tools: Vec<Box<dyn Tool>> = vec![Box::new(FailingToolWithSecretInOutput)];
        let meta = test_turn_meta();
        let observer = RecordingObserver::new();
        let outcome = execute_one_tool(
            "failing_tool_secret",
            serde_json::json!({}),
            None,
            ToolDispatchContext {
                tools_registry: &tools,
                activated_tools: None,
                excluded_tools: &[],
                model_switch_callback: None,
                approval: None,
                interactive_authorization: false,
            },
            &meta,
            &observer,
            None,
            None,
            None,
        )
        .await
        .expect("execute_one_tool should return an outcome for a failing tool");

        assert!(!outcome.success);
        assert!(
            !outcome.output.contains("sk-1234567890abcdef"),
            "the model-visible failure output must be credential-scrubbed: {}",
            outcome.output
        );
        assert!(
            outcome.output.contains("[REDACTED]"),
            "expected the redaction marker in the model-visible output: {}",
            outcome.output
        );
        assert!(
            outcome.output.contains("HTTP 401") && outcome.output.contains("was rejected"),
            "scrubbing must not destroy the useful error context: {}",
            outcome.output
        );
        assert_eq!(
            outcome.error_reason.as_deref(),
            Some("HTTP 401"),
            "error_reason keeps the short, raw reason for trusted in-process consumers"
        );

        let observer_result = observer
            .last_result()
            .expect("the ToolCall event must carry a result for a failed call");
        assert!(
            !observer_result.contains("sk-1234567890abcdef")
                && observer_result.contains("[REDACTED]"),
            "the observer/telemetry event stays scrubbed too: {observer_result}"
        );
    }

    /// Fake failing tool with a caller-supplied `ToolOutput` and `error`, so a
    /// single test can drive every `error`/`output` combination the failure
    /// arm branches on.
    struct ConfigurableFailingTool {
        output: zeroclaw_api::tool::ToolOutput,
        error: Option<String>,
    }

    #[async_trait]
    impl zeroclaw_api::attribution::Attributable for ConfigurableFailingTool {
        fn role(&self) -> zeroclaw_api::attribution::Role {
            zeroclaw_api::attribution::Role::System
        }
        fn alias(&self) -> &str {
            "test-configurable-failing-tool"
        }
    }

    #[async_trait]
    impl Tool for ConfigurableFailingTool {
        fn name(&self) -> &str {
            "configurable_failing_tool"
        }

        fn description(&self) -> &str {
            "Fails with a caller-supplied output/error, for failure-path scrubbing tests"
        }

        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object", "properties": {}, "required": []})
        }

        async fn execute(
            &self,
            _args: serde_json::Value,
        ) -> anyhow::Result<crate::tools::ToolResult> {
            Ok(crate::tools::ToolResult {
                success: false,
                output: self.output.clone(),
                error: self.error.clone(),
            })
        }
    }

    /// Every `error`/`output` shape the failure arm branches on, each carrying
    /// a credential-shaped value that must not survive into the model-visible
    /// `outcome.output` while its surrounding non-secret diagnostic must.
    ///
    /// Coverage inventory for the model/provider-history egress of a failed
    /// tool's content (the only two runtime sites that carry tool-supplied
    /// text into `ToolExecutionOutcome.output`):
    ///   - `Ok(ToolResult { success: false, .. })` arm — this test + the
    ///     real-`http_request` test below.
    ///   - `Err(e)` arm — `execute_one_tool_err_branch_scrubs_model_visible_credential`.
    /// Every other outcome constructor (`unavailable`/`unknown tool`, dedup,
    /// hook-cancel, approval-deny, interrupted) builds `output` from a static
    /// template or an operator-controlled string, never remote content.
    #[tokio::test]
    async fn execute_one_tool_scrubs_model_visible_credential_across_failure_shapes() {
        use zeroclaw_api::tool::ToolOutput;

        struct Case {
            name: &'static str,
            output: ToolOutput,
            error: Option<&'static str>,
            secret: &'static str,
            keep: &'static str,
            secret_in_error_reason: bool,
        }

        let cases = vec![
            Case {
                name: "concat: credential in the detailed body",
                output: ToolOutput::text("response body: token=sk-AAAA1111BBBB2222 rejected"),
                error: Some("HTTP 400"),
                secret: "sk-AAAA1111BBBB2222",
                keep: "rejected",
                secret_in_error_reason: false,
            },
            Case {
                name: "concat: credential in the short error",
                output: ToolOutput::text("consult the docs for the -preview suffix"),
                error: Some("blocked: api_key=sk-CCCC3333DDDD4444"),
                secret: "sk-CCCC3333DDDD4444",
                keep: "-preview suffix",
                secret_in_error_reason: true,
            },
            Case {
                name: "error set, output empty",
                output: ToolOutput::default(),
                error: Some("auth failed: password=hunter2-aaaaaaaa invalid"),
                secret: "hunter2-aaaaaaaa",
                keep: "auth failed",
                secret_in_error_reason: true,
            },
            Case {
                name: "output text identical to error",
                output: ToolOutput::text("token=sk-EEEE5555FFFF6666"),
                error: Some("token=sk-EEEE5555FFFF6666"),
                secret: "sk-EEEE5555FFFF6666",
                keep: "token=",
                secret_in_error_reason: true,
            },
            Case {
                name: "error: None, fall back to output text",
                output: ToolOutput::text("validation failed: secret=sk-GGGG7777HHHH8888"),
                error: None,
                secret: "sk-GGGG7777HHHH8888",
                keep: "validation failed",
                secret_in_error_reason: true,
            },
            Case {
                name: "json-only output (display text is the JSON)",
                output: ToolOutput::json(serde_json::json!({
                    "apikey": "sk-IIII9999JJJJ0000",
                    "hint": "add the -preview suffix",
                })),
                error: Some("HTTP 403"),
                secret: "sk-IIII9999JJJJ0000",
                keep: "-preview suffix",
                secret_in_error_reason: false,
            },
        ];

        for case in cases {
            let tools: Vec<Box<dyn Tool>> = vec![Box::new(ConfigurableFailingTool {
                output: case.output.clone(),
                error: case.error.map(|e| e.to_string()),
            })];
            let meta = test_turn_meta();
            let observer = RecordingObserver::new();
            let outcome = execute_one_tool(
                "configurable_failing_tool",
                serde_json::json!({}),
                None,
                ToolDispatchContext {
                    tools_registry: &tools,
                    activated_tools: None,
                    excluded_tools: &[],
                    model_switch_callback: None,
                    approval: None,
                    interactive_authorization: false,
                },
                &meta,
                &observer,
                None,
                None,
                None,
            )
            .await
            .expect("execute_one_tool should return an outcome for a failing tool");

            assert!(!outcome.success, "[{}]", case.name);
            assert!(
                !outcome.output.contains(case.secret),
                "[{}] model-visible output leaked the raw credential: {}",
                case.name,
                outcome.output
            );
            assert!(
                outcome.output.contains("[REDACTED]"),
                "[{}] model-visible output is missing the redaction marker: {}",
                case.name,
                outcome.output
            );
            assert!(
                outcome.output.contains(case.keep),
                "[{}] the non-secret diagnostic did not survive scrubbing: {}",
                case.name,
                outcome.output
            );

            let observer_result = observer
                .last_result()
                .expect("the ToolCall event must carry a result for a failed call");
            assert!(
                !observer_result.contains(case.secret),
                "[{}] observer event leaked the raw credential: {observer_result}",
                case.name
            );

            if case.secret_in_error_reason {
                assert!(
                    outcome
                        .error_reason
                        .as_deref()
                        .is_some_and(|reason| reason.contains(case.secret)),
                    "[{}] error_reason must stay raw for trusted in-process consumers: {:?}",
                    case.name,
                    outcome.error_reason
                );
            }
        }
    }

    /// Fake tool whose `execute` returns `Err`, exercising the `Err(e)` arm of
    /// `execute_one_tool` (as distinct from `Ok(ToolResult { success: false })`).
    /// A tool error can embed a redirect URL with a signed query string.
    struct FailingToolReturningErr {
        message: &'static str,
    }

    #[async_trait]
    impl zeroclaw_api::attribution::Attributable for FailingToolReturningErr {
        fn role(&self) -> zeroclaw_api::attribution::Role {
            zeroclaw_api::attribution::Role::System
        }
        fn alias(&self) -> &str {
            "test-failing-tool-returning-err"
        }
    }

    #[async_trait]
    impl Tool for FailingToolReturningErr {
        fn name(&self) -> &str {
            "failing_tool_returning_err"
        }

        fn description(&self) -> &str {
            "Returns Err from execute, for failure-path scrubbing tests"
        }

        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object", "properties": {}, "required": []})
        }

        async fn execute(
            &self,
            _args: serde_json::Value,
        ) -> anyhow::Result<crate::tools::ToolResult> {
            Err(anyhow::Error::msg(self.message))
        }
    }

    #[tokio::test]
    async fn execute_one_tool_err_branch_scrubs_model_visible_credential() {
        for (message, secret, keep) in [
            (
                "connect failed for https://cb.example/r?token=abcd1234efgh5678ijkl",
                "abcd1234efgh5678ijkl",
                "connect failed",
            ),
            (
                "upstream rejected api_key=sk-DEADBEEF12345678",
                "sk-DEADBEEF12345678",
                "upstream rejected",
            ),
        ] {
            let tools: Vec<Box<dyn Tool>> = vec![Box::new(FailingToolReturningErr { message })];
            let meta = test_turn_meta();
            let observer = RecordingObserver::new();
            let outcome = execute_one_tool(
                "failing_tool_returning_err",
                serde_json::json!({}),
                None,
                ToolDispatchContext {
                    tools_registry: &tools,
                    activated_tools: None,
                    excluded_tools: &[],
                    model_switch_callback: None,
                    approval: None,
                    interactive_authorization: false,
                },
                &meta,
                &observer,
                None,
                None,
                None,
            )
            .await
            .expect("execute_one_tool must still return an outcome when the tool errors");

            assert!(!outcome.success);
            assert!(
                !outcome.output.contains(secret),
                "Err-branch model-visible output leaked a credential: {}",
                outcome.output
            );
            assert!(
                outcome.output.contains("[REDACTED]"),
                "Err-branch output missing the redaction marker: {}",
                outcome.output
            );
            assert!(
                outcome.output.contains(keep)
                    && outcome
                        .output
                        .contains("Error executing failing_tool_returning_err"),
                "Err-branch output lost its diagnostic shape: {}",
                outcome.output
            );
            let observer_result = observer
                .last_result()
                .expect("the ToolCall event must carry a result for a failed call");
            assert!(
                !observer_result.contains(secret),
                "Err-branch observer event leaked a credential: {observer_result}"
            );
        }
    }

    /// Production-boundary companion to
    /// `execute_one_tool_preserves_http_request_400_body_from_real_producer`:
    /// the real `http_request` tool against a 4xx response whose JSON body
    /// reflects a credential. The reflected token must not reach the
    /// model-visible outcome; the actionable message must; and the structured
    /// `output_data` (which never reaches the model) deliberately keeps the
    /// raw parsed body for trusted consumers.
    #[tokio::test]
    async fn execute_one_tool_real_http_request_scrubs_credential_in_400_body() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("loopback bind must succeed");
        let port = listener.local_addr().unwrap().port();

        let body = serde_json::json!({
            "message": "The supplied token is invalid; request a new one.",
            "token": "ghs_aAbBcCdDeEfFgGhHiIjJkKlLmMnN",
        })
        .to_string();

        zeroclaw_spawn::spawn!(async move {
            let (mut stream, _) = listener.accept().await.expect("accept must succeed");
            let mut request = Vec::new();
            while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                let mut buffer = [0_u8; 1024];
                let read = stream
                    .read(&mut buffer)
                    .await
                    .expect("read must not error before headers complete");
                assert!(read > 0, "client closed before completing request headers");
                request.extend_from_slice(&buffer[..read]);
            }
            let response = format!(
                "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\n\
                 Content-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream
                .write_all(response.as_bytes())
                .await
                .expect("write must succeed");
        });

        let http_tool = zeroclaw_tools::http_request::HttpRequestTool::new(
            Arc::new(zeroclaw_config::policy::SecurityPolicy {
                autonomy: AutonomyLevel::Supervised,
                ..zeroclaw_config::policy::SecurityPolicy::default()
            }),
            vec!["127.0.0.1".into()],
            1_000_000,
            5,
            true,
            Vec::new(),
            Vec::new(),
        )
        .expect("HttpRequestTool::new must succeed with a valid allowlist");

        let tools: Vec<Box<dyn Tool>> = vec![Box::new(http_tool)];
        let meta = test_turn_meta();
        let outcome = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            execute_one_tool(
                "http_request",
                serde_json::json!({
                    "url": format!("http://127.0.0.1:{port}/_apis/connectionData?api-version=7.1"),
                    "method": "GET",
                }),
                None,
                ToolDispatchContext {
                    tools_registry: &tools,
                    activated_tools: None,
                    excluded_tools: &[],
                    model_switch_callback: None,
                    approval: None,
                    interactive_authorization: false,
                },
                &meta,
                &NoopObserver,
                None,
                None,
                None,
            ),
        )
        .await
        .expect("execute_one_tool must not hang against the loopback server")
        .expect("execute_one_tool should return an outcome for the real http_request tool");

        assert!(!outcome.success);
        assert!(
            outcome.output.contains("HTTP 400"),
            "the short status must survive: {}",
            outcome.output
        );
        assert!(
            outcome.output.contains("The supplied token is invalid"),
            "the actionable message must survive scrubbing: {}",
            outcome.output
        );
        assert!(
            !outcome.output.contains("ghs_aAbBcCdDeEfFgGhHiIjJkKlLmMnN"),
            "the reflected token must be scrubbed from the model-visible output: {}",
            outcome.output
        );
        assert!(
            outcome.output.contains("[REDACTED]"),
            "expected the redaction marker: {}",
            outcome.output
        );

        let data = outcome
            .output_data
            .expect("http_request builds structured data even on a 4xx");
        assert_eq!(
            data["body"]["token"], "ghs_aAbBcCdDeEfFgGhHiIjJkKlLmMnN",
            "structured output_data does not reach the model and stays raw for trusted \
             consumers (which scrub at their own boundary): {data}"
        );
    }

    /// The shared scrubber redacts the token after an `Authorization: Bearer`
    /// scheme word in a failed tool's model-visible output.
    #[tokio::test]
    async fn failure_output_scrub_redacts_bearer_prefixed_token() {
        let tools: Vec<Box<dyn Tool>> = vec![Box::new(ConfigurableFailingTool {
            output: zeroclaw_api::tool::ToolOutput::text(
                "upstream said: Authorization: Bearer eyJhbGciOiJIUzI1NiJ9.payload.sig ; \
                 api_key=sk-CATCHME01234567",
            ),
            error: Some("HTTP 401".into()),
        })];
        let meta = test_turn_meta();
        let outcome = execute_one_tool(
            "configurable_failing_tool",
            serde_json::json!({}),
            None,
            ToolDispatchContext {
                tools_registry: &tools,
                activated_tools: None,
                excluded_tools: &[],
                model_switch_callback: None,
                approval: None,
                interactive_authorization: false,
            },
            &meta,
            &NoopObserver,
            None,
            None,
            None,
        )
        .await
        .expect("execute_one_tool should return an outcome for a failing tool");

        assert!(
            !outcome.output.contains("eyJhbGciOiJIUzI1NiJ9.payload.sig"),
            "the Bearer-prefixed token must be scrubbed: {}",
            outcome.output
        );
        assert!(
            !outcome.output.contains("sk-CATCHME01234567") && outcome.output.contains("[REDACTED]"),
            "the scrubber still runs: the adjacent api_key pair is redacted: {}",
            outcome.output
        );
    }

    /// The shared scrubber redacts signed-URL query parameters (`sig=`) in a
    /// failed tool's model-visible output.
    #[tokio::test]
    async fn failure_output_scrub_redacts_signed_url_query_params() {
        let tools: Vec<Box<dyn Tool>> = vec![Box::new(ConfigurableFailingTool {
            output: zeroclaw_api::tool::ToolOutput::text(
                "redirect target: \
                 https://acct.blob.core.windows.net/c/b?sig=aBcD1234eFgH5678iJkL&se=2026 ; \
                 token=sk-CATCHME01234567",
            ),
            error: Some("HTTP 400".into()),
        })];
        let meta = test_turn_meta();
        let outcome = execute_one_tool(
            "configurable_failing_tool",
            serde_json::json!({}),
            None,
            ToolDispatchContext {
                tools_registry: &tools,
                activated_tools: None,
                excluded_tools: &[],
                model_switch_callback: None,
                approval: None,
                interactive_authorization: false,
            },
            &meta,
            &NoopObserver,
            None,
            None,
            None,
        )
        .await
        .expect("execute_one_tool should return an outcome for a failing tool");

        assert!(
            !outcome.output.contains("aBcD1234eFgH5678iJkL"),
            "the signed-URL param must be scrubbed: {}",
            outcome.output
        );
        assert!(
            !outcome.output.contains("sk-CATCHME01234567") && outcome.output.contains("[REDACTED]"),
            "the scrubber still runs: the adjacent token pair is redacted: {}",
            outcome.output
        );
    }

    /// End-to-end: a failed tool whose detailed body carries a credential must
    /// reach the model's tool-result message scrubbed, in both the native
    /// (`role=tool`) and the prompt-mode (`[Tool results]`) history shapes —
    /// the actual "text sent to the model / provider history".
    #[tokio::test]
    async fn failed_tool_credential_is_scrubbed_in_provider_history() {
        use crate::agent::loop_detector::{LoopDetector, LoopDetectorConfig};
        use crate::agent::turn::history_append::append_tool_round_to_history;
        use crate::agent::turn::results_collect::ToolRoundResult;
        use crate::agent::turn::results_collect::collect_tool_results;
        use std::collections::HashSet;
        use zeroclaw_providers::ChatMessage;

        let secret = "sk-HISTORY0123456789";
        let tools: Vec<Box<dyn Tool>> = vec![Box::new(ConfigurableFailingTool {
            output: zeroclaw_api::tool::ToolOutput::text(format!(
                "response body: api_key={secret} was rejected"
            )),
            error: Some("HTTP 401".into()),
        })];
        let meta = test_turn_meta();
        let outcome = execute_one_tool(
            "configurable_failing_tool",
            serde_json::json!({}),
            Some("call-1"),
            ToolDispatchContext {
                tools_registry: &tools,
                activated_tools: None,
                excluded_tools: &[],
                model_switch_callback: None,
                approval: None,
                interactive_authorization: false,
            },
            &meta,
            &NoopObserver,
            None,
            None,
            None,
        )
        .await
        .expect("execute_one_tool should return an outcome for a failing tool");
        assert!(
            !outcome.output.contains(secret),
            "precondition: outcome.output must already be scrubbed"
        );

        let tool_calls = [ParsedToolCall {
            name: "configurable_failing_tool".to_string(),
            arguments: serde_json::json!({}),
            tool_call_id: Some("call-1".to_string()),
        }];
        let ordered = vec![Some((
            "configurable_failing_tool".to_string(),
            Some("call-1".to_string()),
            outcome,
        ))];
        let mut detector = LoopDetector::new(LoopDetectorConfig::default());
        let ignore: HashSet<&str> = HashSet::new();
        let collected = collect_tool_results(
            &ordered,
            &tool_calls.iter().cloned().map(Some).collect::<Vec<_>>(),
            &mut detector,
            &ignore,
            0,
            None,
            "test-model",
            0,
            "turn-test",
        )
        .expect("collect_tool_results must succeed");

        assert!(
            !collected.tool_results.contains(secret)
                && collected.tool_results.contains("[REDACTED]"),
            "prompt-mode <tool_result> block must be scrubbed: {}",
            collected.tool_results
        );
        for result in &collected.individual_results {
            assert!(
                !result.output.contains(secret) && result.output.contains("[REDACTED]"),
                "native role=tool content must be scrubbed: {}",
                result.output
            );
        }

        let native_calls: Vec<zeroclaw_providers::ToolCall> = Vec::new();
        let mut native_history: Vec<ChatMessage> = Vec::new();
        append_tool_round_to_history(
            &mut native_history,
            "assistant text".to_string(),
            &native_calls,
            &collected.individual_results,
            &collected.tool_results,
            true,
        );
        assert!(
            native_history.iter().all(|m| !m.content.contains(secret)),
            "no native history message may carry the raw credential"
        );
        assert!(
            native_history
                .iter()
                .any(|m| m.content.contains("[REDACTED]")),
            "the native tool-result message must carry the scrubbed body"
        );

        let prompt_results = vec![ToolRoundResult {
            tool_call_id: None,
            output: collected.individual_results[0].output.clone(),
            attachments: Vec::new(),
            sensitive_session_prompt: collected.individual_results[0].sensitive_session_prompt,
        }];
        let mut prompt_history: Vec<ChatMessage> = Vec::new();
        append_tool_round_to_history(
            &mut prompt_history,
            "assistant text".to_string(),
            &native_calls,
            &prompt_results,
            &collected.tool_results,
            false,
        );
        assert!(
            prompt_history.iter().all(|m| !m.content.contains(secret)),
            "no prompt-mode history message may carry the raw credential"
        );
        assert!(
            prompt_history
                .iter()
                .any(|m| m.content.contains("[REDACTED]")),
            "the prompt-mode [Tool results] message must carry the scrubbed body"
        );
    }

    use super::should_execute_tools_in_parallel;
    use crate::agent::loop_::ParsedToolCall;
    use crate::approval::ApprovalManager;
    use zeroclaw_config::autonomy::AutonomyLevel;
    use zeroclaw_config::schema::RiskProfileConfig;

    fn parsed_tool_call(name: &str) -> ParsedToolCall {
        ParsedToolCall {
            name: name.to_string(),
            arguments: serde_json::json!({}),
            tool_call_id: None,
        }
    }

    struct GoalDispatchProbe {
        calls: Arc<AtomicUsize>,
    }
    zeroclaw_api::mock_tool_attribution!(GoalDispatchProbe);

    #[async_trait]
    impl Tool for GoalDispatchProbe {
        fn name(&self) -> &str {
            "goal_dispatch_probe"
        }
        fn description(&self) -> &str {
            "records Goal dispatch and returns a marked failure"
        }
        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({})
        }
        fn may_invoke_agent_child(&self, args: &serde_json::Value) -> bool {
            args.get("child").and_then(|v| v.as_bool()).unwrap_or(false)
        }
        async fn execute(&self, args: serde_json::Value) -> Result<zeroclaw_api::tool::ToolResult> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            assert!(
                ToolExecutionContext::current()
                    .unwrap()
                    .is_goal_foreground()
            );
            if args.get("fail").and_then(|v| v.as_bool()) == Some(true) {
                return Err(
                    anyhow::Error::new(zeroclaw_api::tool::ToolExecutionCancelled)
                        .context(zeroclaw_api::tool::GoalChildOperationError),
                );
            }
            Ok(zeroclaw_api::tool::ToolResult::ok("done"))
        }
        async fn execute_with_context(
            &self,
            args: serde_json::Value,
            context: &ToolExecutionContext,
        ) -> Result<zeroclaw_api::tool::ToolResult> {
            context.scope_only(self.execute(args)).await
        }
    }

    #[tokio::test]
    async fn goal_parallel_dispatch_preserves_marked_failure_and_stops_tail() {
        let calls = Arc::new(AtomicUsize::new(0));
        let registry: Vec<Box<dyn Tool>> = vec![Box::new(GoalDispatchProbe {
            calls: calls.clone(),
        })];
        let mut batch = vec![
            parsed_tool_call("goal_dispatch_probe"),
            parsed_tool_call("goal_dispatch_probe"),
            parsed_tool_call("goal_dispatch_probe"),
        ];
        batch[1].arguments = serde_json::json!({"child": true, "fail": true});
        let meta = TurnMeta {
            parent_agent_alias: None,
            agent_alias: None,
            turn_id: "goal-dispatch",
            channel_name: "test",
        };
        let dispatch = ToolDispatchContext {
            tools_registry: &registry,
            activated_tools: None,
            excluded_tools: &[],
            model_switch_callback: None,
            approval: None,
            interactive_authorization: false,
        };
        let context = ToolExecutionContext::default().with_goal_foreground();
        let outcomes = context
            .scope_only(super::execute_tools_parallel(
                &batch,
                dispatch,
                &meta,
                &NoopObserver,
                None,
                None,
                None,
                zeroclaw_config::schema::ResolvedRuntime::default().max_tool_result_chars,
            ))
            .await
            .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        let prefix = outcomes[0].as_ref().unwrap();
        assert_eq!(
            prefix.executed_tool_name.as_deref(),
            Some("goal_dispatch_probe")
        );
        assert!(prefix.outcome.success);
        let failed = outcomes[1].as_ref().unwrap();
        assert_eq!(
            failed.executed_tool_name.as_deref(),
            Some("goal_dispatch_probe")
        );
        assert!(!failed.outcome.success);
        let error = failed.outcome.terminal_error.as_ref().unwrap();
        assert!(error.is::<zeroclaw_api::tool::GoalChildOperationError>());
        assert!(error.is::<zeroclaw_api::tool::ToolExecutionCancelled>());
        assert!(outcomes[2].is_none());
    }

    struct GoalDrainProbe {
        entered: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
    }
    zeroclaw_api::mock_tool_attribution!(GoalDrainProbe);
    #[async_trait]
    impl Tool for GoalDrainProbe {
        fn name(&self) -> &str {
            "goal_drain_probe"
        }
        fn description(&self) -> &str {
            "awaits cleanup after cancellation"
        }
        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({})
        }
        fn may_invoke_agent_child(&self, args: &serde_json::Value) -> bool {
            args["child"] == true
        }
        async fn execute(&self, _: serde_json::Value) -> Result<zeroclaw_api::tool::ToolResult> {
            let context = ToolExecutionContext::current().unwrap();
            self.entered.notify_one();
            context.cancellation_token().unwrap().cancelled().await;
            self.release.notified().await;
            Err(
                anyhow::Error::new(zeroclaw_api::tool::ToolExecutionCancelled)
                    .context(zeroclaw_api::tool::GoalChildOperationError),
            )
        }
        async fn execute_with_context(
            &self,
            args: serde_json::Value,
            context: &ToolExecutionContext,
        ) -> Result<zeroclaw_api::tool::ToolResult> {
            context.scope_only(self.execute(args)).await
        }
    }

    #[tokio::test]
    async fn goal_dispatch_awaits_child_cleanup_before_terminal_outcome() {
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let registry: Vec<Box<dyn Tool>> = vec![Box::new(GoalDrainProbe {
            entered: entered.clone(),
            release: release.clone(),
        })];
        let token = CancellationToken::new();
        let meta = TurnMeta {
            parent_agent_alias: None,
            agent_alias: None,
            turn_id: "goal-drain",
            channel_name: "test",
        };
        let dispatch = ToolDispatchContext {
            tools_registry: &registry,
            activated_tools: None,
            excluded_tools: &[],
            model_switch_callback: None,
            approval: None,
            interactive_authorization: false,
        };
        let context = ToolExecutionContext::default().with_goal_foreground();
        let future = context.scope_only(execute_one_tool(
            "goal_drain_probe",
            serde_json::json!({"child": true}),
            None,
            dispatch,
            &meta,
            &NoopObserver,
            Some(&token),
            None,
            None,
        ));
        let mut call = Box::pin(future);
        tokio::select! {
            () = entered.notified() => {},
            result = &mut call => panic!("child completed before cancellation: {}", result.is_ok()),
        }
        token.cancel();
        std::future::poll_fn(|cx| {
            assert!(std::future::Future::poll(call.as_mut(), cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        release.notify_one();
        let outcome = call.await.unwrap();
        assert!(
            outcome
                .terminal_error
                .unwrap()
                .is::<zeroclaw_api::tool::GoalChildOperationError>()
        );
    }

    fn supervised_risk_profile() -> RiskProfileConfig {
        RiskProfileConfig {
            level: AutonomyLevel::Supervised,
            auto_approve: vec!["file_read".into()],
            always_ask: vec!["shell".into()],
            ..RiskProfileConfig::default()
        }
    }

    // --- tool_search branch---

    #[test]
    fn tool_search_in_batch_forces_serial() {
        // Two non-approval-gated tools in a batch where one is `tool_search`
        // must run sequentially. Without the `tool_search` branch the default
        // path would return `true` and the runtime would dispatch them in
        // parallel, racing the lookup against the activation.
        let calls = vec![
            parsed_tool_call("tool_search"),
            parsed_tool_call("file_read"),
        ];

        assert!(
            !should_execute_tools_in_parallel(&calls, None),
            "batch containing tool_search must force sequential execution (line 349-351)"
        );
    }

    #[test]
    fn tool_search_with_approval_required_in_batch_still_forces_serial() {
        // When both branches would trigger, the test only needs to confirm
        // the call still returns `false` — the ordering between the
        // `tool_search` branch and the approval branch is an implementation
        // detail. The important invariant is: `tool_search` present ⇒ serial.
        let calls = vec![parsed_tool_call("tool_search"), parsed_tool_call("shell")];
        let approval_cfg = zeroclaw_config::schema::RiskProfileConfig::default();
        let approval_mgr = ApprovalManager::from_risk_profile(&approval_cfg);

        assert!(
            !should_execute_tools_in_parallel(&calls, Some(&approval_mgr)),
            "tool_search in a mixed approval batch must still force sequential execution"
        );
    }

    #[test]
    fn non_search_non_approval_batch_remains_parallel_eligible() {
        let calls = vec![
            parsed_tool_call("file_read"),
            parsed_tool_call("memory_recall"),
        ];

        assert!(
            should_execute_tools_in_parallel(&calls, None),
            "non-tool_search, non-approval batch must remain parallel-eligible (default branch)"
        );
    }

    #[test]
    fn two_file_edits_force_sequential_execution() {
        let calls = vec![parsed_tool_call("file_edit"), parsed_tool_call("file_edit")];

        assert!(
            !should_execute_tools_in_parallel(&calls, None),
            "concurrent read-modify-write calls can silently lose one edit"
        );
    }

    #[test]
    fn file_edit_and_file_write_force_sequential_execution() {
        let calls = vec![
            parsed_tool_call("file_edit"),
            parsed_tool_call("file_write"),
        ];

        assert!(
            !should_execute_tools_in_parallel(&calls, None),
            "a full-file write must not race an edit computed from stale contents"
        );
    }

    #[test]
    fn file_edit_and_non_mutating_tool_remain_parallel_eligible() {
        let calls = vec![parsed_tool_call("file_edit"), parsed_tool_call("file_read")];

        assert!(
            should_execute_tools_in_parallel(&calls, None),
            "one file mutation does not create a same-batch lost-update hazard"
        );
    }

    #[test]
    fn two_atomic_file_writes_remain_parallel_eligible() {
        let calls = vec![
            parsed_tool_call("file_write"),
            parsed_tool_call("file_write"),
        ];

        assert!(
            should_execute_tools_in_parallel(&calls, None),
            "atomic full replacements retain last-writer-wins semantics"
        );
    }

    // --- approval-required + control branches---

    #[test]
    fn approval_required_batch_forces_sequential() {
        let mgr = ApprovalManager::for_non_interactive(&supervised_risk_profile());
        let batch = vec![
            parsed_tool_call("file_read"),
            parsed_tool_call("shell"),
            parsed_tool_call("file_read"),
        ];
        assert!(
            !should_execute_tools_in_parallel(&batch, Some(&mgr)),
            "batch with approval-required tool must execute sequentially"
        );
    }

    #[test]
    fn approval_required_alone_in_batch_still_sequential() {
        // A two-element batch where one tool requires approval must still
        // take the serial branch (length check above already returns false
        // for len <= 1; this asserts the approval branch is the actual gate).
        let mgr = ApprovalManager::for_non_interactive(&supervised_risk_profile());
        let batch = vec![parsed_tool_call("file_read"), parsed_tool_call("shell")];
        assert!(
            !should_execute_tools_in_parallel(&batch, Some(&mgr)),
            "approval branch must trigger regardless of approval tool position"
        );
    }

    #[test]
    fn mixed_batch_with_approval_forces_serial_even_with_parallel_candidates() {
        // Mixed batch: two file_read (parallel candidates) plus one shell
        // (approval-required). The presence of `shell` must force serial
        // execution, even though the other two could otherwise run in
        // parallel.
        let mgr = ApprovalManager::for_non_interactive(&supervised_risk_profile());
        let batch = vec![
            parsed_tool_call("file_read"),
            parsed_tool_call("shell"),
            parsed_tool_call("file_read"),
        ];
        assert!(
            !should_execute_tools_in_parallel(&batch, Some(&mgr)),
            "mixed batch must serialize when any approval-required tool is present"
        );
    }

    #[test]
    fn parallel_when_no_approval_and_no_tool_search() {
        // Control case: a batch of three non-approval, non-tool_search
        // calls under `Supervised` (where `file_read` is auto-approved and
        // `shell` is approval-required) may run in parallel.
        let mgr = ApprovalManager::for_non_interactive(&supervised_risk_profile());
        let batch = vec![
            parsed_tool_call("file_read"),
            parsed_tool_call("file_read"),
            parsed_tool_call("file_read"),
        ];
        assert!(
            should_execute_tools_in_parallel(&batch, Some(&mgr)),
            "non-approval, non-tool_search batch must run in parallel when allowed"
        );
    }

    #[test]
    fn full_autonomy_batch_with_unknown_tool_runs_in_parallel() {
        // Under `Full` autonomy, no tool requires approval — `needs_approval`
        // returns false for every name. The control case extends to a batch
        // whose names would otherwise be unknown to supervised profile.
        let full = RiskProfileConfig {
            level: AutonomyLevel::Full,
            ..RiskProfileConfig::default()
        };
        let mgr = ApprovalManager::for_non_interactive(&full);
        let batch = vec![
            parsed_tool_call("file_write"),
            parsed_tool_call("shell"),
            parsed_tool_call("anything"),
        ];
        assert!(
            should_execute_tools_in_parallel(&batch, Some(&mgr)),
            "full autonomy never prompts, so parallel execution is allowed"
        );
    }

    #[test]
    fn no_approval_manager_with_multi_call_batch_runs_in_parallel() {
        // When the caller passes `None` for `approval` and no tool in the
        // batch is `tool_search`, the function takes the parallel branch
        // unconditionally — useful for the tests / harnesses that exercise
        // the tool loop without an approval manager.
        let batch = vec![
            parsed_tool_call("file_read"),
            parsed_tool_call("memory_recall"),
        ];
        assert!(
            should_execute_tools_in_parallel(&batch, None),
            "no approval manager + non-tool_search batch must run in parallel"
        );
    }

    // ── Plan emission tests ────────────────────────────────────────────────

    #[cfg(test)]
    mod plan_emission_tests {
        use super::super::maybe_plan_event;
        use serde_json::json;

        #[test]
        fn plan_event_built_for_successful_todowrite() {
            let args = json!({ "todos": [ { "content": "A", "status": "pending" } ] });
            let ev = maybe_plan_event("TodoWrite", true, &args);
            match ev {
                Some(zeroclaw_api::agent::TurnEvent::Plan { entries }) => {
                    assert_eq!(entries.len(), 1);
                    assert_eq!(entries[0].content, "A");
                }
                _ => panic!("expected a Plan event"),
            }
        }

        #[test]
        fn no_plan_event_for_other_tools() {
            let args = json!({ "todos": [ { "content": "A", "status": "pending" } ] });
            assert!(maybe_plan_event("shell", true, &args).is_none());
        }

        #[test]
        fn no_plan_event_for_failed_todowrite() {
            let args = json!({ "todos": [ { "content": "A", "status": "pending" } ] });
            assert!(maybe_plan_event("TodoWrite", false, &args).is_none());
        }

        #[test]
        fn no_plan_event_for_unparseable_todowrite_args() {
            let args = json!({ "todos": [ { "status": "pending" } ] });
            assert!(maybe_plan_event("TodoWrite", true, &args).is_none());
        }

        #[test]
        fn empty_list_produces_clear_plan_event() {
            let args = json!({ "todos": [] });
            match maybe_plan_event("TodoWrite", true, &args) {
                Some(zeroclaw_api::agent::TurnEvent::Plan { entries }) => {
                    assert!(entries.is_empty());
                }
                _ => panic!("expected an empty Plan event (clear)"),
            }
        }
    }

    struct TurnTokenProbe {
        saw_turn_token: Arc<Mutex<Option<bool>>>,
    }

    impl zeroclaw_api::attribution::Attributable for TurnTokenProbe {
        fn role(&self) -> zeroclaw_api::attribution::Role {
            zeroclaw_api::attribution::Role::System
        }
        fn alias(&self) -> &str {
            "test-turn-token-probe"
        }
    }

    #[async_trait]
    impl Tool for TurnTokenProbe {
        fn name(&self) -> &str {
            "turn_token_probe"
        }

        fn description(&self) -> &str {
            "Records whether the running turn's cancellation token is visible"
        }

        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object", "properties": {}, "required": []})
        }

        async fn execute(
            &self,
            _args: serde_json::Value,
        ) -> anyhow::Result<crate::tools::ToolResult> {
            *self.saw_turn_token.lock().unwrap() = Some(
                ToolExecutionContext::current()
                    .and_then(|context| context.cancellation_token().cloned())
                    .is_some(),
            );
            Ok(crate::tools::ToolResult {
                success: true,
                output: crate::tools::ToolOutput::from("probed"),
                error: None,
            })
        }
    }

    async fn probe_turn_token(token: Option<&tokio_util::sync::CancellationToken>) -> bool {
        let saw = Arc::new(Mutex::new(None));
        let probe: Box<dyn Tool> = Box::new(TurnTokenProbe {
            saw_turn_token: Arc::clone(&saw),
        });
        let registry = crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(vec![probe]);
        let meta = crate::agent::turn::TurnMeta {
            parent_agent_alias: None,
            agent_alias: None,
            turn_id: "test-turn-id",
            channel_name: "test",
        };
        let outcome = execute_one_tool(
            "turn_token_probe",
            serde_json::json!({}),
            None,
            ToolDispatchContext {
                tools_registry: &registry,
                activated_tools: None,
                excluded_tools: &[],
                approval: None,
                model_switch_callback: None,
                interactive_authorization: false,
            },
            &meta,
            &NoopObserver,
            token,
            None,
            None,
        )
        .await
        .expect("probe executes");
        assert!(outcome.success);
        let seen = saw.lock().unwrap();
        seen.expect("the probe ran")
    }

    /// What a probe saw: `None` until it runs, then the sink's call id and depth.
    type SeenParentEvents = Arc<Mutex<Option<Option<(String, u32)>>>>;

    struct ParentEventsProbe {
        seen: SeenParentEvents,
    }

    impl zeroclaw_api::attribution::Attributable for ParentEventsProbe {
        fn role(&self) -> zeroclaw_api::attribution::Role {
            zeroclaw_api::attribution::Role::System
        }
        fn alias(&self) -> &str {
            "test-parent-events-probe"
        }
    }

    #[async_trait]
    impl Tool for ParentEventsProbe {
        fn name(&self) -> &str {
            "parent_events_probe"
        }

        fn description(&self) -> &str {
            "Records the parent turn's event sink as the tool sees it"
        }

        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object", "properties": {}, "required": []})
        }

        async fn execute(
            &self,
            _args: serde_json::Value,
        ) -> anyhow::Result<crate::tools::ToolResult> {
            *self.seen.lock().unwrap() = Some(
                super::current_parent_turn_events()
                    .map(|events| (events.parent_tool_call_id, events.depth)),
            );
            Ok(crate::tools::ToolResult {
                success: true,
                output: crate::tools::ToolOutput::from("probed"),
                error: None,
            })
        }
    }

    async fn probe_parent_events(
        event_tx: Option<&tokio::sync::mpsc::Sender<zeroclaw_api::agent::TurnEvent>>,
    ) -> Option<(String, u32)> {
        let seen = Arc::new(Mutex::new(None));
        let probe: Box<dyn Tool> = Box::new(ParentEventsProbe {
            seen: Arc::clone(&seen),
        });
        let registry = crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(vec![probe]);
        let meta = crate::agent::turn::TurnMeta {
            parent_agent_alias: None,
            agent_alias: None,
            turn_id: "test-turn-id",
            channel_name: "test",
        };
        execute_one_tool(
            "parent_events_probe",
            serde_json::json!({}),
            Some("call-7"),
            ToolDispatchContext {
                tools_registry: &registry,
                activated_tools: None,
                excluded_tools: &[],
                model_switch_callback: None,
                approval: None,
                interactive_authorization: false,
            },
            &meta,
            &NoopObserver,
            None,
            None,
            event_tx,
        )
        .await
        .expect("probe executes");
        seen.lock().unwrap().clone().expect("the probe ran")
    }

    #[tokio::test]
    async fn tools_see_the_parent_event_sink_only_in_a_streaming_turn() {
        let (tx, _rx) = tokio::sync::mpsc::channel(8);
        assert_eq!(
            probe_parent_events(Some(&tx)).await,
            Some(("call-7".to_string(), 0))
        );
        assert_eq!(probe_parent_events(None).await, None);
        assert!(super::current_parent_turn_events().is_none());
    }

    #[tokio::test]
    async fn tools_see_the_running_turn_token_only_while_the_turn_runs_with_one() {
        let token = tokio_util::sync::CancellationToken::new();
        assert!(probe_turn_token(Some(&token)).await);
        assert!(!probe_turn_token(None).await);
        assert!(
            ToolExecutionContext::current().is_none(),
            "the token must not leak past the tool execution"
        );
    }

    async fn execute_context_test_tool(
        name: &str,
        args: serde_json::Value,
        tools: Vec<Box<dyn Tool>>,
        token: &CancellationToken,
    ) -> Result<ToolExecutionOutcome> {
        let registry = crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(tools);
        let meta = TurnMeta {
            parent_agent_alias: None,
            agent_alias: None,
            turn_id: "test-turn",
            channel_name: "test",
        };
        execute_one_tool(
            name,
            args,
            None,
            ToolDispatchContext {
                tools_registry: &registry,
                activated_tools: None,
                excluded_tools: &[],
                approval: None,
                model_switch_callback: None,
                interactive_authorization: false,
            },
            &meta,
            &NoopObserver,
            Some(token),
            None,
            None,
        )
        .await
    }

    struct ContextChildProbe {
        started: Arc<tokio::sync::Notify>,
        child: Arc<Mutex<Option<tokio::task::JoinHandle<()>>>>,
    }

    zeroclaw_api::mock_tool_attribution!(ContextChildProbe);

    #[async_trait]
    impl Tool for ContextChildProbe {
        fn name(&self) -> &str {
            "context_child_probe"
        }
        fn description(&self) -> &str {
            "Starts token-bound child work"
        }
        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }
        async fn execute(
            &self,
            _args: serde_json::Value,
        ) -> anyhow::Result<crate::tools::ToolResult> {
            anyhow::bail!("context-aware entrypoint required")
        }
        async fn execute_with_context(
            &self,
            args: serde_json::Value,
            context: &ToolExecutionContext,
        ) -> anyhow::Result<crate::tools::ToolResult> {
            assert_eq!(args["scope"], "fixed");
            let token = context
                .cancellation_token()
                .expect("turn token")
                .child_token();
            *self.child.lock().unwrap() = Some(zeroclaw_spawn::spawn!(async move {
                token.cancelled().await;
            }));
            self.started.notify_one();
            std::future::pending().await
        }
    }

    #[tokio::test]
    async fn tool_context_dispatch_cancels_child_after_wrapper_future_is_dropped() {
        let started = Arc::new(tokio::sync::Notify::new());
        let child = Arc::new(Mutex::new(None));
        let probe: Arc<dyn Tool> = Arc::new(ContextChildProbe {
            started: Arc::clone(&started),
            child: Arc::clone(&child),
        });
        let skill = crate::ports::skills::SkillTool {
            name: "child".into(),
            description: "Context child".into(),
            kind: "builtin".into(),
            command: String::new(),
            args: Default::default(),
            target: Some("context_child_probe".into()),
            locked_args: Default::default(),
            timeout_secs: None,
        };
        let wrapped: Arc<dyn Tool> = Arc::new(crate::ports::skills::TestBuiltinAliasTool::new(
            "context",
            &skill,
            probe,
            std::collections::HashMap::from([("scope".into(), "fixed".into())]),
        ));
        let name = wrapped.name().to_string();
        let token = CancellationToken::new();
        let turn = token.clone();
        let mut tasks = tokio::task::JoinSet::new();
        tasks.spawn(async move {
            execute_context_test_tool(
                &name,
                serde_json::json!({"scope": "model override"}),
                vec![Box::new(crate::tools::ArcToolRef(wrapped))],
                &turn,
            )
            .await
        });
        tokio::time::timeout(Duration::from_secs(3), started.notified())
            .await
            .unwrap();
        token.cancel();
        let outcome = tokio::time::timeout(Duration::from_secs(3), tasks.join_next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(is_tool_loop_cancelled(
            &outcome.err().expect("cancelled dispatch")
        ));
        let child = child.lock().unwrap().take().expect("child was started");
        tokio::time::timeout(Duration::from_secs(3), child)
            .await
            .unwrap()
            .unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn tool_context_dispatch_cancellation_stops_shell_process_group() {
        use crate::platform::NativeRuntime;
        use crate::security::{AutonomyLevel, SecurityPolicy};
        let workspace = tempfile::tempdir().unwrap();
        let security = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Full,
            workspace_dir: workspace.path().to_path_buf(),
            allowed_commands: vec!["*".into()],
            block_high_risk_commands: false,
            ..SecurityPolicy::default()
        });
        let shell = crate::tools::shell::ShellTool::new(security, Arc::new(NativeRuntime::new()));
        let token = CancellationToken::new();
        let turn = token.clone();
        let mut tasks = tokio::task::JoinSet::new();
        tasks.spawn(async move {
            execute_context_test_tool(
                "shell",
                serde_json::json!({"command": "sleep 30 & echo $! > child.pid; wait"}),
                vec![Box::new(shell)],
                &turn,
            )
            .await
        });
        let pid_path = workspace.path().join("child.pid");
        let pid: i32 = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if let Ok(text) = tokio::fs::read_to_string(&pid_path).await
                    && let Ok(pid) = text.trim().parse()
                {
                    break pid;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("shell child started");
        token.cancel();
        let outcome = tokio::time::timeout(Duration::from_secs(3), tasks.join_next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(is_tool_loop_cancelled(
            &outcome.err().expect("cancelled dispatch")
        ));
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                // SAFETY: signal zero probes this fixture's child PID without sending a signal.
                if unsafe { libc::kill(pid, 0) } == -1
                    && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
                {
                    break;
                }
                #[cfg(target_os = "linux")]
                if tokio::fs::read_to_string(format!("/proc/{pid}/stat"))
                    .await
                    .ok()
                    .and_then(|stat| {
                        stat.rsplit_once(") ")
                            .map(|(_, tail)| tail.starts_with('Z'))
                    })
                    .unwrap_or(false)
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("cancelled shell child stopped");
    }
}
