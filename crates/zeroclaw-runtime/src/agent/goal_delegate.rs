//! Private evidence from one synchronous Goal delegation. The durable Goal
//! record, never this task-local scope, decides whether the operator paused.
use std::cell::Cell;
use std::future::Future;

use anyhow::Result;
use zeroclaw_goal::accounting::GoalOperationFenced;
use zeroclaw_goal::tool_pairing::operator_paused_active_batch;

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
