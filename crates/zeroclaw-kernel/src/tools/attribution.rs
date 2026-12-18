use zeroclaw_api::attribution::{Attributable, Role, ToolKind, ToolProvenance};
use zeroclaw_api::tool_attribution;

use crate::tools::ArcToolRef;
use crate::tools::delegate::DelegateTool;
use crate::tools::deliver_file::DeliverFileTool;
use crate::tools::file_read::FileReadTool;
use crate::tools::model_switch::ModelSwitchTool;
use crate::tools::security_ops::SecurityOpsTool;
use crate::tools::send_message_to_peer::SendMessageToPeerTool;
use crate::tools::shell::ShellTool;
use crate::tools::spawn_subagent::SpawnSubagentTool;

tool_attribution!(DelegateTool, ToolKind::Plugin);
tool_attribution!(DeliverFileTool, ToolKind::Plugin);
tool_attribution!(FileReadTool, ToolKind::Plugin);
tool_attribution!(ModelSwitchTool, ToolKind::Plugin);
tool_attribution!(SecurityOpsTool, ToolKind::Plugin);
tool_attribution!(SendMessageToPeerTool, ToolKind::Plugin);
tool_attribution!(ShellTool, ToolKind::Shell);
tool_attribution!(SpawnSubagentTool, ToolKind::SpawnSubagent);

impl Attributable for ArcToolRef {
    fn role(&self) -> Role {
        self.0.role()
    }
    fn alias(&self) -> &str {
        self.0.alias()
    }
    fn tool_provenance(&self) -> ToolProvenance {
        self.0.tool_provenance()
    }
}
