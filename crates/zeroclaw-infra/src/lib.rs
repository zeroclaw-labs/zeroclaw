//! Channel infrastructure: session backends, debouncing, and stall watchdog.
//! These are cross-cutting utilities used by multiple channel implementations.

#![cfg_attr(not(test), deny(clippy::string_slice))]

pub mod acp_session_store;
pub mod cli_input;
pub mod conversation_owners;
pub mod cost_ledger;
pub mod cron_expr;
pub mod debounce;
pub mod gateway_session;
pub mod health;
pub mod net_guard;
pub mod redact;
pub mod restart;
pub mod session_backend;
pub mod session_events;
pub mod session_prompts;
pub mod session_queue;
pub mod session_repository;
pub mod session_sqlite;
pub mod session_store;
pub mod shell_output;
pub mod stall_watchdog;
pub mod truncate;
pub mod util;

use std::net::SocketAddr;

pub fn effective_gateway_bind_socket_addr(host: &str, port: u16) -> SocketAddr {
    parse_gateway_bind_socket_addr(host, port)
        .unwrap_or_else(|_| fallback_gateway_bind_socket_addr(port))
}

pub fn parse_gateway_bind_socket_addr(
    host: &str,
    port: u16,
) -> Result<SocketAddr, std::net::AddrParseError> {
    format!("{host}:{port}").parse()
}

pub fn fallback_gateway_bind_socket_addr(port: u16) -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], port))
}

pub mod session_backend_factory;
pub use session_backend_factory::{make_session_backend, recover_abandoned_session_turns};
