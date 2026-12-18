//! Cron-owned tool implementations.

use zeroclaw_api::attribution::ToolKind;
use zeroclaw_api::tool_attribution;

pub mod cron_add;
pub(crate) mod cron_common;
pub mod cron_list;
pub mod cron_remove;
pub mod cron_run;
pub mod cron_runs;
pub mod cron_update;
pub mod schedule;

pub use cron_add::CronAddTool;
pub use cron_list::CronListTool;
pub use cron_remove::CronRemoveTool;
pub use cron_run::CronRunTool;
pub use cron_runs::CronRunsTool;
pub use cron_update::CronUpdateTool;
pub use schedule::ScheduleTool;

tool_attribution!(CronAddTool, ToolKind::Plugin);
tool_attribution!(CronListTool, ToolKind::Plugin);
tool_attribution!(CronRemoveTool, ToolKind::Plugin);
tool_attribution!(CronRunTool, ToolKind::Plugin);
tool_attribution!(CronRunsTool, ToolKind::Plugin);
tool_attribution!(CronUpdateTool, ToolKind::Plugin);
tool_attribution!(ScheduleTool, ToolKind::Plugin);
