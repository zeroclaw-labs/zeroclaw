//! Workspace architecture-invariant test entry. Each submodule here is a
//! detector that fails the workspace test suite when the corresponding
//! invariant is violated. See AGENTS.md "Single Source Of Truth" for
//! context on why these gates exist.

#[path = "architecture/no_duplicate_state.rs"]
mod no_duplicate_state;

#[path = "architecture/config_save_isolation.rs"]
mod config_save_isolation;

#[path = "architecture/release_workflow.rs"]
mod release_workflow;

#[path = "architecture/cli_fluent_coverage.rs"]
mod cli_fluent_coverage;

#[path = "architecture/desktop_release.rs"]
mod desktop_release;

#[path = "architecture/container_release.rs"]
mod container_release;

#[path = "architecture/publish_contract.rs"]
mod publish_contract;

#[path = "architecture/ci_runner_labels.rs"]
mod ci_runner_labels;

#[path = "architecture/auth_boundary.rs"]
mod auth_boundary;

#[path = "architecture/rpc_proto_boundary.rs"]
mod rpc_proto_boundary;

#[path = "architecture/pairing_state_load.rs"]
mod pairing_state_load;

#[path = "architecture/desktop_proto_boundary.rs"]
mod desktop_proto_boundary;
#[path = "architecture/stream_error_terminal.rs"]
mod stream_error_terminal;

#[path = "architecture/gateway_feature_edges.rs"]
mod gateway_feature_edges;

#[path = "architecture/channel_typing_lifecycle.rs"]
mod channel_typing_lifecycle;
