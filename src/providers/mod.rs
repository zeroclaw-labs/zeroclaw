//! ModelProvider subsystem — re-exported from `rusty-providers`.

pub use rusty_providers::*;

// Keep traits.rs as a file module so its #[cfg(test)] block compiles.
#[path = "traits.rs"]
pub mod traits;
