//! The durable run/task control-plane — supervised lifecycle for delegated and
//! subagent runs.

pub mod authority;
pub mod boot;
pub mod global;
pub mod goal_task;
pub mod reaper;
pub mod task_registry;
pub mod task_store_sqlite;

pub use authority::is_authoritative;
pub use boot::ControlPlaneHandle;
#[doc(hidden)]
pub use boot::ControlPlaneRecoveryOwner;
pub use global::control_plane;
pub(crate) use global::non_daemon_control_plane;
#[doc(hidden)]
pub use global::{init_control_plane, spawn_control_plane_reaper};
pub use goal_task::{
    GoalAccountingState, GoalBlocker, GoalBlockerKind, GoalPauseReason, GoalPauseState,
    GoalTaskRecord, GoalTaskRegistry, GoalTransitionResult, TaskContinuationContext,
    TaskContinuationConversationScope, TaskGoal,
};
pub use task_registry::{
    TaskKind, TaskProgress, TaskProgressTool, TaskRecord, TaskRegistry, TaskSnapshot, TaskStatus,
};
pub use task_store_sqlite::SqliteTaskStore;

/// Resolve the durable parent task for a newly admitted child row.
///
/// The identity comes from the runtime-owned task-local installed around the
/// sending turn, never from tool arguments. When the parent row is still
/// readable, the child depth is one hop below it; a missing parent still
/// records the causal id so lineage is not dropped.
pub(crate) async fn current_parent_link(registry: &dyn TaskRegistry) -> (Option<String>, u32) {
    let Some(parent_id) = zeroclaw_spawn::current_durable_task_id() else {
        return (None, 0);
    };
    let depth = match registry.get(&parent_id).await {
        Ok(Some(parent)) => parent.depth.saturating_add(1),
        Ok(None) | Err(_) => 1,
    };
    (Some(parent_id), depth)
}
