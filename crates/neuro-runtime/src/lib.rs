#![allow(
    clippy::to_string_in_format_args,
    clippy::useless_format,
    clippy::manual_inspect
)]
//! Agent runtime — orchestration, security, observability, cron, SOP, skills, hardware, and more.

pub mod aiworkers_onboard;
pub mod cli_input;
/// Locale table rendered from repo-root `locales.toml` by
/// `cargo generate installers runtime-locales`. Generated, not hand-edited.
mod generated_locales;
pub mod identity;
pub mod live_config_authority;
pub mod migration;
pub mod util;

pub mod agent;
pub mod agent_lifecycle;
pub mod agents_ui;
pub mod approval;
pub mod browse;
pub mod calendar;
pub mod composition;
pub mod control_plane;
pub mod cost;
pub mod cron;
pub mod daemon;
pub mod doctor;
pub mod enroll;
pub mod health;
pub mod heartbeat;
pub mod hooks;
pub mod i18n;
pub mod integrations;
pub mod knopka_ui;
pub mod observability;
pub mod ops;
pub mod peers;
pub mod platform;
pub mod plugin_runtime;
#[cfg(feature = "plugins-wasm")]
pub(crate) mod plugin_state;
pub mod process_stats;
pub mod quickstart;
pub mod rag;
pub mod relay;
pub mod relay_dashboard;
pub mod restart;
pub mod role_personas;
pub mod routines;
pub mod rpc;
pub mod security;
pub mod service;
pub mod skills;
pub mod sop;
pub mod subagent;
pub mod telegram_ui;
pub mod terminal;
pub mod tools;
pub mod trust;
pub mod tunnel;
pub mod verifiable_intent;
pub mod vpn;

pub use live_config_authority::{AgentExecutionCapability, LiveConfigAuthority};

pub mod config_application;
