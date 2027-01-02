use std::fmt;
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use parking_lot::Mutex;
use tokio::task_local;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExecutionTreeBudgetRole {
    Root,
    Child,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExecutionTreeReservation {
    Iteration,
    FinalCompletion,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExecutionTreeBudgetExhausted;

impl fmt::Display for ExecutionTreeBudgetExhausted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("execution tree iteration budget exhausted")
    }
}

impl std::error::Error for ExecutionTreeBudgetExhausted {}

#[derive(Clone, Debug)]
pub struct ExecutionTreeBudget {
    remaining: Arc<Mutex<usize>>,
    role: ExecutionTreeBudgetRole,
    local_limits: Vec<Arc<AtomicUsize>>,
    owns_local_completion: bool,
}

task_local! {
    static ACTIVE_EXECUTION_TREE_BUDGET: Option<ExecutionTreeBudget>;
}

impl ExecutionTreeBudget {
    #[must_use]
    pub fn from_limit(limit: Option<usize>) -> Option<Self> {
        limit.filter(|&limit| limit > 0).map(Self::root)
    }

    #[must_use]
    pub fn root(limit: usize) -> Self {
        assert!(limit > 0, "execution tree budget must be positive");
        Self {
            remaining: Arc::new(Mutex::new(limit)),
            role: ExecutionTreeBudgetRole::Root,
            local_limits: Vec::new(),
            owns_local_completion: false,
        }
    }

    #[must_use]
    pub fn child(&self) -> Self {
        Self {
            remaining: Arc::clone(&self.remaining),
            role: ExecutionTreeBudgetRole::Child,
            local_limits: self.local_limits.clone(),
            owns_local_completion: false,
        }
    }

    /// Reserve a bounded subtree of the shared allowance. The child can use
    /// its own final slot for a tools-free completion, but never the origin's.
    #[must_use]
    pub fn child_with_limit(&self, limit: Option<usize>) -> Self {
        let mut child = self.child();
        if let Some(limit) = limit.filter(|&limit| limit > 0) {
            child.local_limits.push(Arc::new(AtomicUsize::new(limit)));
            child.owns_local_completion = true;
        }
        child
    }

    /// An already-assembled session can retain a smaller configured limit
    /// than the live config used to construct its incoming budget view.
    #[must_use]
    pub(crate) fn tighten_to_limit(mut self, limit: Option<usize>) -> Self {
        let Some(limit) = limit.filter(|&limit| limit > 0) else {
            return self;
        };
        let mut remaining = self.remaining.lock();
        if self.role == ExecutionTreeBudgetRole::Root {
            *remaining = (*remaining).min(limit);
        } else if self.owns_local_completion {
            if let Some(local) = self.local_limits.last() {
                local.fetch_min(limit, Ordering::Relaxed);
            }
        } else {
            self.local_limits.push(Arc::new(AtomicUsize::new(limit)));
            self.owns_local_completion = true;
        }
        drop(remaining);
        self
    }

    #[must_use]
    pub fn role(&self) -> ExecutionTreeBudgetRole {
        self.role
    }

    #[must_use]
    pub fn remaining(&self) -> usize {
        let remaining = self.remaining.lock();
        self.local_limits
            .iter()
            .fold(*remaining, |available, limit| {
                available.min(limit.load(Ordering::Relaxed))
            })
    }

    #[must_use]
    pub fn is_exhausted(&self) -> bool {
        self.next_reservation(*self.remaining.lock()).is_err()
    }

    fn next_reservation(
        &self,
        remaining: usize,
    ) -> Result<ExecutionTreeReservation, ExecutionTreeBudgetExhausted> {
        let mut reservation = match (self.role, remaining) {
            (_, 0) | (ExecutionTreeBudgetRole::Child, 1) => {
                return Err(ExecutionTreeBudgetExhausted);
            }
            (ExecutionTreeBudgetRole::Root, 1) => ExecutionTreeReservation::FinalCompletion,
            _ => ExecutionTreeReservation::Iteration,
        };
        for (index, limit) in self.local_limits.iter().enumerate() {
            let owns_completion =
                self.owns_local_completion && index + 1 == self.local_limits.len();
            match (owns_completion, limit.load(Ordering::Relaxed)) {
                (_, 0) | (false, 1) => return Err(ExecutionTreeBudgetExhausted),
                (true, 1) => reservation = ExecutionTreeReservation::FinalCompletion,
                _ => {}
            }
        }
        Ok(reservation)
    }

    pub fn reserve(&self) -> Result<ExecutionTreeReservation, ExecutionTreeBudgetExhausted> {
        // A reservation consumes the origin and every enclosing local limit
        // together. All views serialize through the same origin lock, so a
        // failed reservation never spends part of the allowance.
        let mut remaining = self.remaining.lock();
        let reservation = self.next_reservation(*remaining)?;
        *remaining -= 1;
        for limit in &self.local_limits {
            limit.fetch_sub(1, Ordering::Relaxed);
        }
        Ok(reservation)
    }

    #[must_use]
    pub fn current() -> Option<Self> {
        ACTIVE_EXECUTION_TREE_BUDGET
            .try_with(Clone::clone)
            .ok()
            .flatten()
    }

    pub async fn scope<F>(budget: Self, future: F) -> F::Output
    where
        F: Future,
    {
        Self::scope_optional(Some(budget), future).await
    }

    pub async fn scope_optional<F>(budget: Option<Self>, future: F) -> F::Output
    where
        F: Future,
    {
        // An uncapped independent turn must hide an enclosing caller's budget.
        ACTIVE_EXECUTION_TREE_BUDGET.scope(budget, future).await
    }
}

#[cfg(test)]
mod tests {
    use super::{
        ExecutionTreeBudget, ExecutionTreeBudgetExhausted, ExecutionTreeBudgetRole,
        ExecutionTreeReservation,
    };
    use std::sync::Arc;

    #[test]
    fn omitted_budget_is_disabled() {
        assert!(ExecutionTreeBudget::from_limit(None).is_none());
    }

    #[test]
    fn root_owns_the_final_slot() {
        let root = ExecutionTreeBudget::root(2);
        assert_eq!(root.reserve(), Ok(ExecutionTreeReservation::Iteration));
        assert_eq!(
            root.reserve(),
            Ok(ExecutionTreeReservation::FinalCompletion)
        );
        assert_eq!(root.reserve(), Err(ExecutionTreeBudgetExhausted));
        assert_eq!(root.remaining(), 0);
    }

    #[test]
    fn child_cannot_consume_the_final_slot_or_wrap() {
        let root = ExecutionTreeBudget::root(2);
        let child = root.child();
        assert_eq!(child.reserve(), Ok(ExecutionTreeReservation::Iteration));
        assert_eq!(child.reserve(), Err(ExecutionTreeBudgetExhausted));
        assert_eq!(root.remaining(), 1);
        assert_eq!(root.role(), ExecutionTreeBudgetRole::Root);
    }

    #[test]
    fn bounded_child_preserves_both_completion_slots() {
        let root = ExecutionTreeBudget::root(6);
        let target = root.child_with_limit(Some(2));
        let descendant = target.child();
        assert_eq!(
            descendant.reserve(),
            Ok(ExecutionTreeReservation::Iteration)
        );
        assert_eq!(descendant.reserve(), Err(ExecutionTreeBudgetExhausted));
        assert_eq!(
            target.reserve(),
            Ok(ExecutionTreeReservation::FinalCompletion)
        );
        assert!(target.is_exhausted());
        assert_eq!(root.remaining(), 4);

        let target = root.child_with_limit(Some(10));
        for _ in 0..3 {
            assert_eq!(target.reserve(), Ok(ExecutionTreeReservation::Iteration));
        }
        assert!(target.is_exhausted());
        assert_eq!(target.reserve(), Err(ExecutionTreeBudgetExhausted));
        assert_eq!(
            root.reserve(),
            Ok(ExecutionTreeReservation::FinalCompletion)
        );
    }

    #[test]
    fn tightening_a_scoped_limit_keeps_the_stricter_existing_allowance() {
        let root = ExecutionTreeBudget::root(8).tighten_to_limit(Some(5));
        assert_eq!(root.remaining(), 5);
        let scoped = root.child_with_limit(Some(4));
        let target = scoped.clone().tighten_to_limit(Some(2));
        assert_eq!(scoped.remaining(), 2);
        assert_eq!(target.reserve(), Ok(ExecutionTreeReservation::Iteration));
        let target = target.tighten_to_limit(Some(3));
        assert_eq!(
            target.reserve(),
            Ok(ExecutionTreeReservation::FinalCompletion)
        );
        assert!(target.is_exhausted());
        assert_eq!(root.remaining(), 3);

        let target = root.child().tighten_to_limit(Some(1));
        assert_eq!(
            target.reserve(),
            Ok(ExecutionTreeReservation::FinalCompletion)
        );
        assert_eq!(root.remaining(), 2);
    }

    #[test]
    fn bounded_child_descendants_share_the_local_limit_concurrently() {
        let root = ExecutionTreeBudget::root(20);
        let target = root.child_with_limit(Some(4));
        let workers: Vec<_> = (0..16)
            .map(|_| {
                let child = target.child();
                std::thread::spawn(move || child.reserve().is_ok())
            })
            .collect();
        let reservations = workers
            .into_iter()
            .filter_map(|w| w.join().ok())
            .filter(|r| *r)
            .count();
        assert_eq!(reservations, 3);
        assert_eq!(
            target.reserve(),
            Ok(ExecutionTreeReservation::FinalCompletion)
        );
        assert_eq!(root.remaining(), 16);
    }

    #[test]
    fn concurrent_children_leave_one_slot_for_root() {
        let root = Arc::new(ExecutionTreeBudget::root(32));
        let mut workers = Vec::new();
        for _ in 0..64 {
            let child = root.child();
            workers.push(std::thread::spawn(move || child.reserve().is_ok()));
        }
        let reservations = workers
            .into_iter()
            .filter_map(|worker| worker.join().ok())
            .filter(|reserved| *reserved)
            .count();
        assert_eq!(reservations, 31);
        assert_eq!(root.remaining(), 1);
        assert_eq!(
            root.reserve(),
            Ok(ExecutionTreeReservation::FinalCompletion)
        );
        assert_eq!(root.remaining(), 0);
    }

    #[tokio::test]
    async fn task_local_scope_is_awaited_but_not_detached() {
        let root = ExecutionTreeBudget::root(2);
        assert!(ExecutionTreeBudget::current().is_none());

        ExecutionTreeBudget::scope(root, async {
            assert_eq!(
                ExecutionTreeBudget::current().map(|budget| budget.role()),
                Some(ExecutionTreeBudgetRole::Root)
            );
            ExecutionTreeBudget::scope_optional(None, async {
                tokio::task::yield_now().await;
                assert!(ExecutionTreeBudget::current().is_none());
            })
            .await;
            assert_eq!(ExecutionTreeBudget::current().unwrap().remaining(), 2);
            let detached = ::zeroclaw_spawn::spawn!(async { ExecutionTreeBudget::current() })
                .await
                .expect("detached budget probe should join");
            assert!(detached.is_none());
        })
        .await;

        assert!(ExecutionTreeBudget::current().is_none());
    }
}
