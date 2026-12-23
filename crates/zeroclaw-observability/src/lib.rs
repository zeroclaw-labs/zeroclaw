//! Observability for ZeroClaw agents.
//!
//! This crate provides:
//!
//! - [`Observer`], [`ObserverEvent`], [`ObserverMetric`] traits and the
//!   `zeroclaw_api::observability_traits` re-export (the observer contract).
//! - Concrete observers: [`NoopObserver`], [`LogObserver`],
//!   [`VerboseObserver`], [`MultiObserver`], and optionally
//!
//!   `PrometheusObserver` and `OtelObserver` (the latter only with the
//!   `observability-otel` feature).
//! - [`create_observer`] — the factory that builds the right observer from
//!   `ObservabilityConfig`.
//! - [`AgentTurnGuard`] and [`FlushGuard`] — lifecycle brackets for
//!   turn-scoped and invocation-scoped telemetry.
//! - [`EventBus`], [`BroadcastObserver`], [`EventBuffer`] — the process-wide
//!   event bus for SSE / RPC delivery.
//! - [`process_stats`] — self-process RSS / CPU% sampling.
//! - [`cost`] — cost tracking and token-budget types (re-exported from
//!   `zeroclaw-config` for the `types` submodule).
//!
//! The crate is designed to be a leaf-level dependency of `zeroclaw-runtime`
//! and `zeroclaw-gateway`, without pulling in the agent loop or tool
//! dispatch.

#![cfg_attr(not(test), deny(clippy::string_slice))]

pub mod cost;
pub mod observability;
pub mod process_stats;

// Re-export the top-level observability API for ergonomic access.
#[cfg(feature = "observability-otel")]
pub use observability::otel::OtelObserver;
#[cfg(feature = "observability-prometheus")]
pub use observability::prometheus::PrometheusObserver;
pub use observability::traits::ObserverMetric;
pub use observability::{
    AgentTurnGuard, BroadcastHookGuard, BroadcastObserver, EventBuffer, EventBus, FlushGuard,
    LogObserver, MultiObserver, NoopObserver, Observer, ObserverEvent, VerboseObserver,
    clear_broadcast_hook, create_observer, set_broadcast_hook, set_scoped_broadcast_hook,
};
