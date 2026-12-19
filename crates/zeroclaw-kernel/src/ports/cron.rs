//! Narrow runtime port decoupling core `tools/` from the `cron` subsystem.

use std::sync::{Arc, OnceLock};

use zeroclaw_api::runtime_traits::RuntimeAdapter;
use zeroclaw_api::tool::Tool;
use zeroclaw_config::policy::SecurityPolicy;
use zeroclaw_config::schema::Config;

use crate::composition::CapabilitySlot;
use crate::live_config_authority::AgentExecutionCapability;

/// The conversation a channel turn is serving. Scoped by the channel
/// orchestrator around the whole turn, so `cron_add` / `cron_update` can tell
/// "announce back to this conversation" (the default) from a recipient the
/// model chose. The inbound sender was already authorized against the
/// agent's peer groups, so this conversation is trusted by construction;
/// `to` is a reply target (chat or channel id), not an `external_peers` entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeliveryOrigin {
    /// Registry key of the channel instance serving the turn.
    pub channel: String,
    /// The conversation's reply target.
    pub to: String,
    /// Webhook delivery carries the conversation ID separately from the recipient.
    pub thread_id: Option<String>,
}

tokio::task_local! {
    pub static TURN_DELIVERY_ORIGIN: Option<DeliveryOrigin>;
}

/// The origin of the turn currently executing a tool, if a channel scoped one.
pub fn current_delivery_origin() -> Option<DeliveryOrigin> {
    TURN_DELIVERY_ORIGIN.try_with(Clone::clone).ok().flatten()
}

/// Inputs required to construct cron tools for an agent tool registry.
pub struct CronToolBuildRequest<'a> {
    pub config: &'a Arc<Config>,
    pub root_config_shared: &'a Arc<Config>,
    pub security: &'a Arc<SecurityPolicy>,
    pub peer_groups: crate::tools::AgentPeerGroupResolver,
    pub agent_alias: &'a str,
    pub runtime: &'a Arc<dyn RuntimeAdapter>,
    pub execution_capability: Option<AgentExecutionCapability>,
    pub has_shell_access: bool,
}

/// Narrow port decoupling core `tools/` from the `cron` subsystem.
pub trait CronRuntimePort: Send + Sync {
    /// Register the cron management tools (`cron_add`, `cron_list`, `cron_remove`,
    /// `cron_update`, `cron_run`, `cron_runs`) gated through `should_register`.
    fn register_cron_tools(
        &self,
        request: &CronToolBuildRequest<'_>,
        should_register: &mut dyn FnMut(&str) -> bool,
        push_tool: &mut dyn FnMut(Arc<dyn Tool>),
        push_capability_slot: &mut dyn FnMut(CapabilitySlot),
    );

    /// Register the shell-backed `schedule` tool (or reserve its host name when
    /// `request.has_shell_access` is false), gated through `should_register`.
    fn register_schedule_tool(
        &self,
        request: &CronToolBuildRequest<'_>,
        should_register: &mut dyn FnMut(&str) -> bool,
        push_tool: &mut dyn FnMut(Arc<dyn Tool>),
    );
}

/// First-party cron management tool names owned by [`CronRuntimePort`].
pub const CRON_TOOL_NAMES: &[&str] = &[
    "cron_add",
    "cron_list",
    "cron_remove",
    "cron_update",
    "cron_run",
    "cron_runs",
];

/// First-party shell-backed schedule tool name owned by [`CronRuntimePort`].
pub const SCHEDULE_TOOL_NAME: &str = "schedule";

/// Fail-closed no-op implementation used when no cron subsystem is installed.
///
/// Reserves every first-party cron and schedule tool name via `should_register`
/// without constructing any tools so supplied tools or WASM plugins cannot
/// claim those names when the cron subsystem is absent.
#[derive(Debug, Default)]
pub struct NoopCronRuntimePort;

impl CronRuntimePort for NoopCronRuntimePort {
    fn register_cron_tools(
        &self,
        _request: &CronToolBuildRequest<'_>,
        should_register: &mut dyn FnMut(&str) -> bool,
        _push_tool: &mut dyn FnMut(Arc<dyn Tool>),
        _push_capability_slot: &mut dyn FnMut(CapabilitySlot),
    ) {
        for name in CRON_TOOL_NAMES {
            let _ = should_register(name);
        }
    }

    fn register_schedule_tool(
        &self,
        _request: &CronToolBuildRequest<'_>,
        should_register: &mut dyn FnMut(&str) -> bool,
        _push_tool: &mut dyn FnMut(Arc<dyn Tool>),
    ) {
        let _ = should_register(SCHEDULE_TOOL_NAME);
    }
}

static CRON_PORT: OnceLock<Arc<dyn CronRuntimePort>> = OnceLock::new();
static NOOP_CRON_PORT: NoopCronRuntimePort = NoopCronRuntimePort;

/// Register the process-wide cron runtime port. The first registration wins.
pub fn register_cron_port(port: Arc<dyn CronRuntimePort>) -> bool {
    CRON_PORT.set(port).is_ok()
}

/// Resolve the active cron runtime port.
///
/// Returns the fail-closed [`NoopCronRuntimePort`] until the composition root
/// registers an implementation via [`register_cron_port`].
pub fn cron_port() -> &'static dyn CronRuntimePort {
    CRON_PORT
        .get()
        .map_or(&NOOP_CRON_PORT as &dyn CronRuntimePort, Arc::as_ref)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::NativeRuntime;

    #[test]
    fn noop_cron_port_reserves_names_without_registering_tools() {
        let noop = NoopCronRuntimePort;
        let cfg = Arc::new(Config::default());
        let security = Arc::new(SecurityPolicy::default());
        let runtime: Arc<dyn RuntimeAdapter> = Arc::new(NativeRuntime::new());
        let req = CronToolBuildRequest {
            config: &cfg,
            root_config_shared: &cfg,
            security: &security,
            peer_groups: crate::tools::agent_peer_group_resolver(None, &cfg, "default"),
            agent_alias: "default",
            runtime: &runtime,
            execution_capability: None,
            has_shell_access: true,
        };
        let mut reserved = Vec::new();
        let mut tools = Vec::new();
        let mut slots = Vec::new();
        noop.register_cron_tools(
            &req,
            &mut |name| {
                reserved.push(name.to_string());
                true
            },
            &mut |t| tools.push(t),
            &mut |s| slots.push(s),
        );
        noop.register_schedule_tool(
            &req,
            &mut |name| {
                reserved.push(name.to_string());
                true
            },
            &mut |t| tools.push(t),
        );
        assert!(tools.is_empty());
        assert!(slots.is_empty());
        assert_eq!(
            reserved,
            vec![
                "cron_add",
                "cron_list",
                "cron_remove",
                "cron_update",
                "cron_run",
                "cron_runs",
                "schedule",
            ]
        );
    }
}
