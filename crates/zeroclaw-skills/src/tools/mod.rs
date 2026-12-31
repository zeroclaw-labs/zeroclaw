//! Agent-callable tools owned by the skills subsystem.

pub mod read_skill;
pub mod skill_http;
pub mod skill_manage;
pub mod skill_tool;

pub use read_skill::ReadSkillTool;
pub use skill_http::SkillHttpTool;
pub use skill_manage::{SkillManageTool, SkillViewTool, SkillsListTool};
pub use skill_tool::{SkillBuiltinTool, SkillShellTool};

use zeroclaw_api::attribution::{Attributable, Role, ToolKind, ToolProvenance};
use zeroclaw_api::tool_attribution;

tool_attribution!(ReadSkillTool, ToolKind::Plugin);
tool_attribution!(SkillHttpTool, ToolKind::Plugin, ToolProvenance::Extension);
tool_attribution!(SkillsListTool, ToolKind::Plugin);
tool_attribution!(SkillViewTool, ToolKind::Plugin);
tool_attribution!(SkillManageTool, ToolKind::Plugin);
tool_attribution!(SkillShellTool, ToolKind::Plugin, ToolProvenance::Extension);

impl Attributable for SkillBuiltinTool {
    fn role(&self) -> Role {
        Role::Tool(ToolKind::Plugin)
    }

    fn alias(&self) -> &str {
        zeroclaw_api::tool::Tool::name(self)
    }

    // A skill controls this callable's public name, schema, and locked
    // arguments. It is therefore an extension presentation boundary even
    // when it delegates execution to a native target.
    fn tool_provenance(&self) -> ToolProvenance {
        ToolProvenance::Extension
    }
}
