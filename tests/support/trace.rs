//! JSON trace fixture types — re-exported from the shipped `rusty-eval` crate.
//!
//! These types were promoted out of this test-only module into `rusty-eval`
//! (Phase 0 of the agent eval harness) so they ship as a product feature backing
//! `rusty eval`. The re-export keeps existing test imports
//! (`super::trace::LlmTrace`, etc.) working unchanged.

pub use rusty_eval::case::{
    LlmTrace, TraceExpects, TraceResponse, TraceStep, TraceToolCall, TraceTurn,
};
