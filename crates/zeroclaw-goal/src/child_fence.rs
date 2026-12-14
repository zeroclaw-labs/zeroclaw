//! Process-local admission for Goal-owned foreground children.
//!
//! V1 permits one foreground child at a time. This state deliberately remains
//! local to an isolated Goal parent turn: a later concurrent-child supervisor
//! can replace its capacity without changing durable task or ledger state.

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, OnceLock};

use anyhow::Result;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

tokio::task_local! {
    static GOAL_CHILD_FENCE: Option<Arc<GoalChildFence>>;
}

#[derive(Debug)]
struct GoalChildFence {
    permits: Arc<Semaphore>,
    accepts_children: bool,
    input: OnceLock<crate::GoalPendingInput>,
}

impl GoalChildFence {
    fn open() -> Arc<Self> {
        Arc::new(Self {
            permits: Arc::new(Semaphore::new(1)),
            accepts_children: true,
            input: OnceLock::new(),
        })
    }

    fn closed() -> Arc<Self> {
        Arc::new(Self {
            permits: Arc::new(Semaphore::new(0)),
            accepts_children: false,
            input: OnceLock::new(),
        })
    }

    async fn acquire(self: &Arc<Self>) -> Result<GoalChildGuard> {
        anyhow::ensure!(
            self.accepts_children,
            "Goal mode V1 does not admit a nested foreground child"
        );
        Ok(GoalChildGuard {
            _permit: Arc::clone(&self.permits).acquire_owned().await?,
        })
    }
}

/// Guard held from Goal-child admission through inline child execution.
#[must_use = "dropping the guard releases Goal foreground-child admission"]
pub struct GoalChildGuard {
    _permit: OwnedSemaphorePermit,
}

/// Returns a guard only inside a Goal parent or child turn. Ordinary turns
/// retain their existing child-concurrency behavior.
pub async fn admit_goal_child() -> Result<Option<GoalChildGuard>> {
    let Some(fence) = GOAL_CHILD_FENCE.try_with(Clone::clone).ok().flatten() else {
        return Ok(None);
    };
    fence.acquire().await.map(Some)
}

/// Whether the current task is inside any isolated Goal turn.
pub fn is_goal_scoped() -> bool {
    GOAL_CHILD_FENCE
        .try_with(|fence| fence.is_some())
        .unwrap_or(false)
}

/// Called only by the authorized native ask_user dispatch. Neither a tool
/// result string nor a verifier payload can populate this slot.
pub fn request_input(question: String, choices: Vec<String>) -> Result<()> {
    let fence = GOAL_CHILD_FENCE
        .try_with(Clone::clone)
        .ok()
        .flatten()
        .filter(|fence| fence.accepts_children)
        .ok_or_else(|| anyhow::Error::msg("Only the Goal parent can request input"))?;
    let input = crate::GoalPendingInput::new(question, choices)?;
    fence
        .input
        .set(input)
        .map_err(|_| anyhow::Error::msg("Goal input already requested"))
}

/// The current turn's accepted request, not a pending answer queue.
pub fn pending_input() -> Option<crate::GoalPendingInput> {
    GOAL_CHILD_FENCE
        .try_with(|fence| fence.as_ref()?.input.get().cloned())
        .ok()
        .flatten()
}

/// Installs an open child-admission scope for one isolated Goal parent turn.
pub async fn scope_goal_parent<F: Future>(future: F) -> F::Output {
    GOAL_CHILD_FENCE
        .scope(Some(GoalChildFence::open()), future)
        .await
}

/// Re-scopes an inline child so it cannot recursively create Goal-owned work.
/// Its tool batches retain Goal accounting and execute serially.
pub async fn scope_goal_child<'a, T>(future: Pin<Box<dyn Future<Output = T> + Send + 'a>>) -> T {
    if is_goal_scoped() {
        GOAL_CHILD_FENCE
            .scope(Some(GoalChildFence::closed()), future)
            .await
    } else {
        future.await
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::{admit_goal_child, scope_goal_child, scope_goal_parent};

    #[tokio::test]
    async fn ask_user_is_parent_only_and_single_use() {
        let ask = || super::request_input("Amend the plan?".into(), vec![]);
        assert!(ask().is_err());
        scope_goal_parent(async {
            scope_goal_child(Box::pin(async { assert!(ask().is_err()) })).await;
            assert!(super::pending_input().is_none());
            ask().unwrap();
            assert!(ask().is_err());
            assert_eq!(super::pending_input().unwrap().question, "Amend the plan?");
        })
        .await;
        assert!(super::pending_input().is_none());
    }

    #[tokio::test]
    async fn parent_scope_serializes_foreground_children() {
        scope_goal_parent(async {
            let active = Arc::new(AtomicUsize::new(0));
            let maximum = Arc::new(AtomicUsize::new(0));
            let first = {
                let active = Arc::clone(&active);
                let maximum = Arc::clone(&maximum);
                async move {
                    let _guard = admit_goal_child().await.unwrap().unwrap();
                    let current = active.fetch_add(1, Ordering::SeqCst) + 1;
                    maximum.fetch_max(current, Ordering::SeqCst);
                    tokio::task::yield_now().await;
                    active.fetch_sub(1, Ordering::SeqCst);
                }
            };
            let second = {
                let active = Arc::clone(&active);
                let maximum = Arc::clone(&maximum);
                async move {
                    let _guard = admit_goal_child().await.unwrap().unwrap();
                    let current = active.fetch_add(1, Ordering::SeqCst) + 1;
                    maximum.fetch_max(current, Ordering::SeqCst);
                    tokio::task::yield_now().await;
                    active.fetch_sub(1, Ordering::SeqCst);
                }
            };
            tokio::join!(first, second);
            assert_eq!(maximum.load(Ordering::SeqCst), 1);
        })
        .await;
    }

    #[tokio::test]
    async fn child_scope_rejects_recursive_goal_children() {
        scope_goal_parent(async {
            let _guard = admit_goal_child().await.unwrap().unwrap();
            scope_goal_child(Box::pin(async {
                let error = match admit_goal_child().await {
                    Ok(_) => panic!("nested Goal child admission must be rejected"),
                    Err(error) => error,
                };
                assert!(error.to_string().contains("nested foreground child"));
            }))
            .await;
        })
        .await;
    }

    #[tokio::test]
    async fn independent_parent_scopes_do_not_share_a_permit() {
        let first = scope_goal_parent(async {
            let _guard = admit_goal_child().await.unwrap().unwrap();
            tokio::task::yield_now().await;
        });
        let second = scope_goal_parent(async {
            let _guard = admit_goal_child().await.unwrap().unwrap();
            tokio::task::yield_now().await;
        });
        tokio::join!(first, second);
    }
}
