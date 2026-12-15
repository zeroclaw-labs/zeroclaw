//! Narrow runtime port decoupling core `tools/` from the `cron` subsystem.

use std::sync::{Arc, OnceLock};

use zeroclaw_api::runtime_traits::RuntimeAdapter;
use zeroclaw_api::tool::Tool;
use zeroclaw_config::policy::SecurityPolicy;
use zeroclaw_config::schema::Config;

use crate::composition::CapabilitySlot;
use crate::live_config_authority::AgentExecutionCapability;

/// Inputs required to construct cron tools for an agent tool registry.
pub struct CronToolBuildRequest<'a> {
    pub config: &'a Arc<Config>,
    pub root_config_shared: &'a Arc<Config>,
    pub security: &'a Arc<SecurityPolicy>,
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

/// Fail-closed no-op implementation used when no cron subsystem is installed.
#[derive(Debug, Default)]
pub struct NoopCronRuntimePort;

impl CronRuntimePort for NoopCronRuntimePort {
    fn register_cron_tools(
        &self,
        _request: &CronToolBuildRequest<'_>,
        _should_register: &mut dyn FnMut(&str) -> bool,
        _push_tool: &mut dyn FnMut(Arc<dyn Tool>),
        _push_capability_slot: &mut dyn FnMut(CapabilitySlot),
    ) {
    }

    fn register_schedule_tool(
        &self,
        _request: &CronToolBuildRequest<'_>,
        _should_register: &mut dyn FnMut(&str) -> bool,
        _push_tool: &mut dyn FnMut(Arc<dyn Tool>),
    ) {
    }
}

static CRON_PORT: OnceLock<Arc<dyn CronRuntimePort>> = OnceLock::new();

/// Register the process-wide cron runtime port. The first registration wins.
pub fn register_cron_port(port: Arc<dyn CronRuntimePort>) -> bool {
    CRON_PORT.set(port).is_ok()
}

/// Resolve the active cron runtime port.
pub fn cron_port() -> &'static dyn CronRuntimePort {
    CRON_PORT
        .get_or_init(crate::cron::default_cron_runtime_port)
        .as_ref()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::NativeRuntime;

    #[test]
    fn noop_cron_port_registers_no_tools() {
        let noop = NoopCronRuntimePort;
        let cfg = Arc::new(Config::default());
        let security = Arc::new(SecurityPolicy::default());
        let runtime: Arc<dyn RuntimeAdapter> = Arc::new(NativeRuntime::new());
        let req = CronToolBuildRequest {
            config: &cfg,
            root_config_shared: &cfg,
            security: &security,
            agent_alias: "default",
            runtime: &runtime,
            execution_capability: None,
            has_shell_access: true,
        };
        let mut tools = Vec::new();
        let mut slots = Vec::new();
        noop.register_cron_tools(&req, &mut |_| true, &mut |t| tools.push(t), &mut |s| {
            slots.push(s)
        });
        noop.register_schedule_tool(&req, &mut |_| true, &mut |t| tools.push(t));
        assert!(tools.is_empty());
        assert!(slots.is_empty());
    }
}
