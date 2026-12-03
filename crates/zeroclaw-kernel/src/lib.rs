<<<<<<< HEAD
#![allow(
    clippy::to_string_in_format_args,
    clippy::useless_format,
    clippy::manual_inspect
)]
#![cfg_attr(not(test), deny(clippy::string_slice))]
//! Core ZeroClaw kernel: agent loop, runtime composition, control plane,
//! live config authority, hooks, identity, peers, subagent orchestration,
//! narrow subsystem ports, and core agent-callable tools.
=======
//! Session execution owner. Adapters supply capabilities; history never executes effects.
pub mod session;
>>>>>>> b6115ffa3d (feat(kernel): add durable session execution coordinator)

pub use zeroclaw_i18n as i18n;
pub use zeroclaw_infra::cli_input;
pub use zeroclaw_infra::util;
pub use zeroclaw_memory::rag;
pub use zeroclaw_observability::cost;
pub use zeroclaw_observability::observability;
pub use zeroclaw_observability::process_stats;
pub mod approval;
pub use zeroclaw_security::security;
pub use zeroclaw_service as service;
pub use zeroclaw_tools::verifiable_intent;

pub mod agent;
pub mod announcement;
pub mod composition;
pub mod config_application;
pub mod control_plane;
pub mod hooks;
pub mod identity;
pub mod live_config_authority;
pub mod peers;
pub mod platform;
pub mod plugin_runtime;
#[cfg(feature = "plugins-wasm")]
pub(crate) mod plugin_state;
pub mod ports;
pub mod subagent;
pub mod tools;

pub use live_config_authority::{AgentExecutionCapability, LiveConfigAuthority};
=======
pub mod approval_gate;
pub mod tool_execution;
>>>>>>> b6115ffa3d (feat(kernel): add durable session execution coordinator)
