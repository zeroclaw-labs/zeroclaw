//! Compatibility re-exports for the session persistence contract.
//!
//! The contract lives in `zeroclaw-api`; concrete backends remain in this
//! crate. Keeping this module preserves the existing public import path while
//! making the dependency direction explicit.

pub use zeroclaw_api::session_backend::*;
