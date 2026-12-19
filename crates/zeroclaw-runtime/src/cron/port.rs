//! Default [`CronRuntimePort`] implementation backed by `crate::cron::tools`.

use std::sync::Arc;

use zeroclaw_api::tool::Tool;

use crate::composition::CapabilitySlot;
use crate::ports::cron::{CronRuntimePort, CronToolBuildRequest};

struct DefaultCronRuntimePort;

impl CronRuntimePort for DefaultCronRuntimePort {
    fn register_cron_tools(
        &self,
        request: &CronToolBuildRequest<'_>,
        should_register: &mut dyn FnMut(&str) -> bool,
        push_tool: &mut dyn FnMut(Arc<dyn Tool>),
        push_capability_slot: &mut dyn FnMut(CapabilitySlot),
    ) {
        if should_register("cron_add") {
            push_tool(Arc::new(
                super::tools::CronAddTool::new_with_runtime(
                    Arc::clone(request.config),
                    Arc::clone(request.security),
                    request.agent_alias,
                    Arc::clone(request.runtime),
                )
                .with_peer_group_resolver(Arc::clone(&request.peer_groups)),
            ));
        }
        if should_register("cron_list") {
            push_tool(Arc::new(super::tools::CronListTool::new(
                Arc::clone(request.config),
                request.agent_alias,
            )));
        }
        if should_register("cron_remove") {
            push_tool(Arc::new(super::tools::CronRemoveTool::new(
                Arc::clone(request.config),
                Arc::clone(request.security),
                request.agent_alias,
            )));
        }
        if should_register("cron_update") {
            push_tool(Arc::new(
                super::tools::CronUpdateTool::new_with_runtime(
                    Arc::clone(request.config),
                    Arc::clone(request.security),
                    request.agent_alias,
                    Arc::clone(request.runtime),
                )
                .with_peer_group_resolver(Arc::clone(&request.peer_groups)),
            ));
        }
        if should_register("cron_run") {
            let tool = super::tools::CronRunTool::new_with_runtime_and_capability(
                Arc::clone(request.config),
                Arc::clone(request.security),
                request.agent_alias,
                Arc::clone(request.runtime),
                request.execution_capability.clone(),
            );
            push_capability_slot(tool.capabilities_slot());
            push_tool(Arc::new(tool));
        }
        if should_register("cron_runs") {
            push_tool(Arc::new(super::tools::CronRunsTool::new(
                Arc::clone(request.config),
                request.agent_alias,
            )));
        }
    }

    fn register_schedule_tool(
        &self,
        request: &CronToolBuildRequest<'_>,
        should_register: &mut dyn FnMut(&str) -> bool,
        push_tool: &mut dyn FnMut(Arc<dyn Tool>),
    ) {
        // `schedule` creates shell-only jobs, so it needs a shell like `shell` does.
        if request.has_shell_access {
            if should_register("schedule") {
                push_tool(Arc::new(super::tools::ScheduleTool::new_with_runtime(
                    Arc::clone(request.security),
                    Arc::clone(request.root_config_shared),
                    request.agent_alias,
                    Arc::clone(request.runtime),
                )));
            }
        } else {
            let _ = should_register("schedule");
        }
    }
}

pub(crate) fn default_cron_runtime_port() -> Arc<dyn CronRuntimePort> {
    Arc::new(DefaultCronRuntimePort)
}
