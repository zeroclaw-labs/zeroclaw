//! Dispatch gates for unit tests: the refusals a stop would make, without an
//! `EstopAuthority`. One definition for the tests of every module that asks
//! the process-wide gate, so the question each test puts to its gate reads the
//! same everywhere. Messages end in `refused by test gate` (work) and
//! `frozen by test gate` (tool).

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use zeroclaw_api::dispatch_gate::{DispatchDenied, DispatchGate};

/// Refuses the tools it names, or every tool; never refuses work.
pub(crate) struct FrozenTools(Option<Vec<&'static str>>);

impl FrozenTools {
    pub(crate) fn named(names: &[&'static str]) -> Self {
        Self(Some(names.to_vec()))
    }

    pub(crate) fn every() -> Self {
        Self(None)
    }
}

impl DispatchGate for FrozenTools {
    fn check_tool(&self, tool_name: &str) -> Result<(), DispatchDenied> {
        let frozen = match &self.0 {
            Some(names) => names.contains(&tool_name),
            None => true,
        };
        if frozen {
            Err(DispatchDenied::new(format!(
                "{tool_name} frozen by test gate"
            )))
        } else {
            Ok(())
        }
    }

    fn check_work(&self, _what: &str) -> Result<(), DispatchDenied> {
        Ok(())
    }
}

/// Allows the first `allowed` work checks and refuses every later one;
/// `checks()` is how many were asked. Never refuses a tool. With `allowed` of
/// zero it refuses all work.
pub(crate) struct WorkDeniedAfter {
    allowed: usize,
    asked: AtomicUsize,
}

impl WorkDeniedAfter {
    pub(crate) fn new(allowed: usize) -> Arc<Self> {
        Arc::new(Self {
            allowed,
            asked: AtomicUsize::new(0),
        })
    }

    pub(crate) fn after(allowed: usize) -> Arc<dyn DispatchGate> {
        Self::new(allowed)
    }

    pub(crate) fn all() -> Arc<dyn DispatchGate> {
        Self::new(0)
    }

    pub(crate) fn checks(&self) -> usize {
        self.asked.load(Ordering::SeqCst)
    }
}

impl DispatchGate for WorkDeniedAfter {
    fn check_tool(&self, _tool_name: &str) -> Result<(), DispatchDenied> {
        Ok(())
    }

    fn check_work(&self, what: &str) -> Result<(), DispatchDenied> {
        if self.asked.fetch_add(1, Ordering::SeqCst) < self.allowed {
            Ok(())
        } else {
            Err(DispatchDenied::new(format!("{what} refused by test gate")))
        }
    }
}
