//! SOP-owned tool implementations.

use zeroclaw_api::attribution::ToolKind;
use zeroclaw_api::tool_attribution;

pub mod sop_advance;
pub mod sop_approve;
pub mod sop_execute;
pub mod sop_list;
pub mod sop_status;
pub mod sop_workshop;

pub use sop_advance::SopAdvanceTool;
pub use sop_approve::SopApproveTool;
pub use sop_execute::SopExecuteTool;
pub use sop_list::SopListTool;
pub use sop_status::SopStatusTool;
pub use sop_workshop::SopWorkshopTool;

tool_attribution!(SopAdvanceTool, ToolKind::SopAdvance);
tool_attribution!(SopApproveTool, ToolKind::SopApprove);
tool_attribution!(SopExecuteTool, ToolKind::SopExecute);
tool_attribution!(SopListTool, ToolKind::SopList);
tool_attribution!(SopStatusTool, ToolKind::SopStatus);
