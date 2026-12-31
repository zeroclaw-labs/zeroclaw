//! Application composition and the narrow bridge to the existing turn engine.
//! Kernel never depends on runtime or constructs concrete capabilities.
#[cfg(feature = "agent-runtime")]
mod cli;
#[cfg(feature = "agent-runtime")]
pub use zeroclaw_session_host::NativeSessionHub;
#[cfg(all(test, feature = "agent-runtime"))]
mod tests;
#[cfg(feature = "agent-runtime")]
pub use cli::{new_cli_session, open_cli_session};
