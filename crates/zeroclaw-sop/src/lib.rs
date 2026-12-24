//! Standard Operating Procedures (SOPs) for ZeroClaw agents.
//!
//! - [`sop`]: procedure loading, the run engine and its store, approvals,
//!   triggers, step capabilities, and the agent-facing `sop_*` tools.
//! - [`calendar`]: the calendar poller that raises missed-meeting events for
//!   SOP triggers.
//!
//! The agent loop and core tools reach this crate only through the port in
//! `zeroclaw_kernel::ports::sop`. This crate depends on the kernel, never on
//! `zeroclaw-runtime`.

// Carried over from `zeroclaw-runtime`, which allowed these for the same code.
#![allow(clippy::to_string_in_format_args, clippy::manual_inspect)]
#![cfg_attr(not(test), deny(clippy::string_slice))]

pub(crate) use zeroclaw_i18n as i18n;
pub(crate) use zeroclaw_infra::health;
pub(crate) use zeroclaw_kernel::{agent, live_config_authority, ports, security, tools};

#[cfg(test)]
pub(crate) use zeroclaw_kernel::{
    LiveConfigAuthority, approval, composition, hooks, observability, platform,
};

pub mod calendar;
pub mod sop;

/// Register this crate's port with the kernel, for tests that run the agent
/// loop or build the tool registry.
#[cfg(test)]
pub(crate) fn install_default_ports() {
    let _ = zeroclaw_kernel::ports::sop::register_sop_port(sop::default_sop_runtime_port());
}
