#![allow(
    clippy::to_string_in_format_args,
    clippy::useless_format,
    clippy::manual_inspect
)]
#![recursion_limit = "256"]
#![cfg_attr(not(test), deny(clippy::string_slice))]
//! Agent runtime — orchestration, security, observability, cron, SOP, skills, hardware, and more.

pub use zeroclaw_i18n as i18n;
pub use zeroclaw_infra::cli_input;

pub use zeroclaw_infra::util;
pub use zeroclaw_kernel::identity;
pub use zeroclaw_kernel::live_config_authority;

// Re-export kernel modules from zeroclaw-kernel crate.
// These modules now live in `crates/zeroclaw-kernel`; re-exports here preserve
// existing `zeroclaw_runtime::*` paths so downstream crates and open PRs don't
// churn on move days.
pub use zeroclaw_kernel::agent;
pub mod agent_lifecycle;
pub use zeroclaw_kernel::announcement;
// Re-export approval and security from zeroclaw-security crate.
// The `approval` and `security` modules now live in `crates/zeroclaw-security`;
// re-exports here preserve existing `crate::approval::*` / `crate::security::*`
// paths so internal code and open PRs don't churn on move days.
pub use zeroclaw_config::browse;
pub use zeroclaw_security::approval;

pub mod composition;
pub use zeroclaw_kernel::control_plane;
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
pub use zeroclaw_kernel::hooks;
pub use zeroclaw_kernel::peers;
pub use zeroclaw_kernel::platform;
pub use zeroclaw_kernel::plugin_runtime;
pub use zeroclaw_kernel::ports;
pub use zeroclaw_providers::integrations;
pub mod quickstart;
pub use zeroclaw_memory::rag;
pub mod relay;
pub mod relay_dashboard;
pub use zeroclaw_infra::restart;
pub mod rpc;
pub use zeroclaw_security::security;
pub use zeroclaw_service as service;
// Re-export skills from zeroclaw-skills crate.
// The `skills` module now lives in `crates/zeroclaw-skills`; this re-export
// preserves existing `zeroclaw_runtime::skills::*` and `crate::skills::*`
// paths so downstream crates and open PRs don't churn on move days.
pub use zeroclaw_skills as skills;

pub use zeroclaw_kernel::subagent;
// The SOP and calendar modules now live in `crates/zeroclaw-sop`; re-exports here
// preserve existing `zeroclaw_runtime::sop::*` and `zeroclaw_runtime::calendar::*`
// paths so downstream crates and open PRs don't churn on move days.
pub use zeroclaw_sop::{calendar, sop};
pub mod tools;
pub use zeroclaw_tools::verifiable_intent;
pub use zeroclaw_tunnel as tunnel;

pub use zeroclaw_kernel::config_application;
pub use zeroclaw_kernel::{AgentExecutionCapability, LiveConfigAuthority};

/// Register the default `cron`, `skills`, and `sop` runtime ports with `zeroclaw-kernel`.
///
/// Registration is first-wins per port and is intended to be called once during
/// process startup by the composition root (`zeroclaw::composition::install`),
/// or by integration tests exercising full subsystem wiring through `zeroclaw-kernel`.
pub fn install_default_ports() {
    let _ = zeroclaw_kernel::ports::cron::register_cron_port(cron::default_cron_runtime_port());
    let _ =
        zeroclaw_kernel::ports::skills::register_skill_port(skills::default_skill_runtime_port());
    let _ = zeroclaw_kernel::ports::sop::register_sop_port(sop::default_sop_runtime_port());
}
