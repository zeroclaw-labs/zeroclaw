//! Compatibility re-export of `zeroclaw_kernel::tools` plus subsystem tool modules.

pub use zeroclaw_kernel::tools::*;

pub use crate::cron::tools::{
    CronAddTool, CronListTool, CronRemoveTool, CronRunTool, CronRunsTool, CronUpdateTool,
    ScheduleTool, cron_add, cron_list, cron_remove, cron_run, cron_runs, cron_update, schedule,
};
pub use crate::skills::tools::{
    ReadSkillTool, SkillBuiltinTool, SkillHttpTool, SkillShellTool, read_skill, skill_http,
    skill_manage, skill_tool,
};
pub use crate::sop::tools::{
    SopAdvanceTool, SopApproveTool, SopExecuteTool, SopListTool, SopStatusTool, SopWorkshopTool,
    sop_advance, sop_approve, sop_execute, sop_list, sop_status, sop_workshop,
};

#[cfg(all(test, feature = "plugins-wasm-cranelift"))]
mod r5_namespace_tests;

#[cfg(test)]
#[path = "runtime_tests.rs"]
mod tests;

#[cfg(feature = "session-messages")]
pub use zeroclaw_tools::sessions::SessionsMessageTool;
