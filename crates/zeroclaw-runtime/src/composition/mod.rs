//! Compatibility re-export of `zeroclaw_kernel::composition`.

pub use zeroclaw_kernel::composition::*;

#[cfg(all(test, unix))]
mod supplied_only_traps;
