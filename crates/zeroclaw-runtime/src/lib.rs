#![allow(
    clippy::to_string_in_format_args,
    clippy::useless_format,
    clippy::manual_inspect
)]
#![recursion_limit = "256"]
//! Agent runtime — orchestration, security, observability, cron, SOP, skills, hardware, and more.

pub use zeroclaw_i18n as i18n;
pub use zeroclaw_infra::cli_input;

pub mod identity;
pub mod live_config_authority;
pub use zeroclaw_infra::util;

pub mod agent;
pub mod agent_lifecycle;
pub mod announcement;
// Re-export approval and security from zeroclaw-security crate.
// The `approval` and `security` modules now live in `crates/zeroclaw-security`;
// re-exports here preserve existing `crate::approval::*` / `crate::security::*`
// paths so internal code and open PRs don't churn on move days.
pub use zeroclaw_config::browse;
pub use zeroclaw_security::approval;

pub mod calendar;
pub mod composition;
pub mod control_plane;
// Re-export observability from zeroclaw-observability crate.
// The `observability`, `process_stats`, and `cost` modules now live in
// `crates/zeroclaw-observability`; re-exports here preserve the existing
// `crate::observability::*` / `crate::process_stats::*` / `crate::cost::*`
// paths so internal code and open PRs don't churn on move days.
pub use zeroclaw_observability::cost;
pub mod observability {
    pub use zeroclaw_observability::observability::*;

    pub fn create_observer(
        config: &zeroclaw_config::schema::ObservabilityConfig,
    ) -> Box<dyn Observer> {
        create_observer_with_tool_scrubber(config, crate::agent::loop_::scrub_for_export)
    }
}
pub use zeroclaw_observability::process_stats;
pub mod cron;
pub mod daemon;
pub mod doctor;
pub mod enroll;
pub use zeroclaw_infra::health;
pub mod heartbeat;
pub mod hooks;
pub use zeroclaw_providers::integrations;
pub mod peers;
pub mod platform;
pub mod plugin_runtime;
#[cfg(feature = "plugins-wasm")]
pub(crate) mod plugin_state;
pub mod ports;
pub mod quickstart;
pub use zeroclaw_memory::rag;
pub mod relay;
pub mod relay_dashboard;
pub use zeroclaw_infra::restart;
pub mod rpc;
pub use zeroclaw_security::security;
pub use zeroclaw_service as service;
pub mod skills;
pub mod sop;
pub mod subagent;
pub mod tools;
pub use zeroclaw_tools::verifiable_intent;
pub use zeroclaw_tunnel as tunnel;

pub use live_config_authority::{AgentExecutionCapability, LiveConfigAuthority};

pub mod config_application;
