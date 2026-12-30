//! Private evidence from one synchronous Goal delegation. The durable Goal
//! record, never this task-local scope, decides whether the operator paused.
use std::cell::Cell;
use std::future::Future;

use anyhow::Result;
use zeroclaw_goal::accounting::GoalOperationFenced;
use zeroclaw_goal::tool_pairing::operator_paused_active_batch;
use zeroclaw_tools::pipeline::PipelineDelegatePause;

/// Only locally produced status may reach a draft. Returned tool data,
/// including outputs of completed pipeline steps, is not progress text.
#[derive(Debug, thiserror::Error)]
#[error("Delegate stopped at an operator pause")]
pub(crate) struct StoppedNotice(pub String);

impl StoppedNotice {
    pub(crate) fn from_error(error: &anyhow::Error) -> Option<&Self> {
        if error.chain().len() != 1 {
            return None;
        }
        error.downcast_ref::<Self>()
    }
}

pub(crate) fn child_refusal(error: &anyhow::Error) -> bool {
    error.is::<zeroclaw_api::tool::GoalChildOperationError>()
        && (GoalOperationFenced::defer_model_admission_error(error)
            || GoalOperationFenced::is_unstarted_tool_batch_refusal(error))
}

pub(super) fn pipeline_pause(error: &anyhow::Error) -> Option<&PipelineDelegatePause> {
    error
        .root_cause()
        .downcast_ref::<PipelineDelegatePause>()
        .filter(|_| error.chain().len() == 1)
}

pub(crate) async fn signal_pipeline(result: &Result<zeroclaw_api::tool::ToolResult>) -> Result<()> {
    if !zeroclaw_tools::pipeline::in_delegate_step() {
        return Ok(());
    }
    let answer = match result {
        Ok(tool) if tool.success => true,
        Err(error) if child_refusal(error) => false,
        _ => return Ok(()),
    };
    if !crate::goal_accounting::GoalForegroundContext::root_deadline_elapsed()
        && !zeroclaw_api::tool::ToolExecutionContext::current()
            .and_then(|context| context.cancellation_token().cloned())
            .is_some_and(|token| token.is_cancelled())
        && stopping().await?
    {
        zeroclaw_tools::pipeline::signal_delegate_pause(answer, child_refusal);
    }
    Ok(())
}

#[derive(Clone, Copy, Default)]
pub(super) struct Progress {
    steps: usize,
    succeeded: usize,
    failed: usize,
}

tokio::task_local! {
    static ACTIVE: Cell<Option<Progress>>;
}

pub(super) async fn track<F: Future>(call: F) -> (F::Output, Option<Progress>) {
    ACTIVE
        .scope(Cell::new(None), async {
            let result = call.await;
            (result, ACTIVE.with(Cell::get))
        })
        .await
}

// Called only by the actual synchronous delegate, after child admission.
// Tool names, arguments and other child-capable tools cannot opt in.
pub(crate) fn begin() {
    let _ = ACTIVE.try_with(|slot| slot.set(Some(Progress::default())));
}

fn update(f: impl FnOnce(&mut Progress)) {
    let _ = ACTIVE.try_with(|slot| {
        if let Some(mut progress) = slot.get() {
            f(&mut progress);
            slot.set(Some(progress));
        }
    });
}

pub(super) fn settled_step() {
    update(|p| p.steps += 1);
}

pub(super) fn paired_tools(succeeded: usize, failed: usize) {
    update(|p| {
        p.succeeded += succeeded;
        p.failed += failed;
    });
}

pub(super) async fn stopping() -> Result<bool> {
    if ACTIVE.try_with(Cell::get).ok().flatten().is_none() {
        return Ok(false);
    }
    operator_paused_active_batch().await
}

pub(super) async fn before_next_step() -> Result<()> {
    if stopping().await? {
        return Err(GoalOperationFenced::NOT_RUNNING.into());
    }
    Ok(())
}

impl Progress {
    pub(super) fn notice(self, pipeline: Option<&PipelineDelegatePause>) -> String {
        let Some(pause) = pipeline else {
            return self.report();
        };
        let summary = crate::i18n::get_required_cli_string_with_args(
            if pause.answer {
                "turn-pipeline-stopped-after-delegate"
            } else {
                "turn-pipeline-stopped-during-delegate"
            },
            &[("completed", &pause.completed.to_string())],
        );
        if pause.answer {
            summary
        } else {
            format!("{summary} {}", self.report())
        }
    }

    pub(super) fn report(self) -> String {
        crate::i18n::get_required_cli_string_with_args(
            "turn-delegate-stopped",
            &[
                ("steps", &self.steps.to_string()),
                ("succeeded", &self.succeeded.to_string()),
                ("failed", &self.failed.to_string()),
            ],
        )
    }
}
