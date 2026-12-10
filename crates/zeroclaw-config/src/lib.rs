//! Configuration schema, secrets, and related types for ZeroClaw.

// `to_string()` inside `record!` `format!` args is the deliberate pattern
// for crossing a Serialize→string boundary; clippy can't tell those from
// redundant calls, so the lint is silenced at the crate root.
#![allow(clippy::to_string_in_format_args)]
#![allow(clippy::useless_format)]

pub mod agent_bundle;
pub mod alias_refs;
pub mod api_error;
pub mod autonomy;
pub mod browse;
pub mod builtin_tools;
pub mod comment_writer;
pub mod cost;
pub mod domain_matcher;
mod edit_validation;
pub mod env_overrides;
pub mod field_visibility;
pub mod goal;
pub mod helpers;
pub mod live;
pub mod migration;
pub mod multi_agent;
pub mod opt_in_tools;
pub mod pairing;
pub mod paths;
pub mod platform;
pub mod policy;
pub mod presets;
pub mod provider_aliases;
pub mod providers;
pub mod scattered_types;
pub mod schema;
#[cfg(feature = "schema-export")]
pub mod schema_markdown;
pub mod secrets;
pub mod sections;
pub mod setup;
pub mod skill_bundles;
pub mod traits;
pub mod typed_value;
pub mod validation_warnings;
pub mod web_search_providers;
pub mod write_lock;

/// Shim module so `Configurable` derive macro's generated `crate::config::*` paths resolve.
/// The macro was written assuming it runs inside the root crate where `mod config` exists.
pub mod config {
    pub use crate::helpers::*;
    pub use crate::traits::*;
}

/// Shim module so `Configurable` derive macro's generated `crate::security::*` paths resolve.
pub mod security {
    pub use crate::policy::SecurityPolicy;
    pub use crate::secrets::SecretStore;
}

/// A receiver of the process-wide log capture, for tests that assert on
/// emitted events. The capture is installed once for the whole test binary:
/// `zeroclaw_log::subscribe_or_install` checks for a channel and installs one
/// in two steps, so tests starting together could each install their own,
/// and every receiver but the last would hear nothing.
#[cfg(test)]
pub(crate) fn capture_log_events() -> tokio::sync::broadcast::Receiver<serde_json::Value> {
    static INSTALL: std::sync::Once = std::sync::Once::new();
    INSTALL.call_once(|| {
        ::zeroclaw_log::try_install_capture_subscriber();
        drop(::zeroclaw_log::subscribe_or_install());
    });
    ::zeroclaw_log::subscribe_or_install()
}
