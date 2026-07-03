//! ModelProvider subsystem — re-exported from `neuro-providers`.

pub use neuro_providers::*;

// Keep traits.rs as a file module so its #[cfg(test)] block compiles.
#[path = "traits.rs"]
pub mod traits;
