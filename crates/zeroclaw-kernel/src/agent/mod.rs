#[allow(clippy::module_inception)]
pub mod agent;
pub(crate) mod approval_bridge;
pub mod classifier;
pub mod context_analyzer;
pub mod cost;
pub mod dispatcher;
pub mod eval;
pub mod execution_tree_budget;
pub mod history;
pub mod history_pruner;
pub mod history_trim;
pub mod loop_;
pub mod loop_detector;
pub mod memory_inject;
pub mod memory_strategy;
pub mod personality;
pub mod personality_templates;
pub mod pricing_catalog;
pub mod prompt;
pub mod system_prompt;
pub mod thinking;
pub(crate) mod tool_call_format;
pub mod tool_execution;
pub mod tool_receipts;
#[doc(hidden)]
pub mod turn;

pub use turn::context::TurnMeta;
pub use turn::{
    ContextWindowExceeded, append_safeguard_fallback_notice, context_window_exceeded_from_error,
    is_semantic_empty_terminal_completion,
    media_degrade::{
        degrade_media_in_message, degrade_media_in_messages, is_turn_opening_user_message,
    },
    redact::{is_credential_key, scrub_credentials_value},
    semantic_empty_terminal_completion_message, terminal_completion_error_message,
};
pub use turn::{SteeringAdmission, SteeringAdmit, SteeringInput, SteeringPosture};

/// Whether the runtime supplies the private `approved` argument for this tool.
pub(crate) fn is_runtime_approved_arg_tool(tool_name: &str) -> bool {
    zeroclaw_api::tool::takes_runtime_approval(tool_name)
}

pub(crate) fn set_runtime_approved_arg(
    tool_name: &str,
    args: &mut serde_json::Value,
    approved: bool,
) {
    if is_runtime_approved_arg_tool(tool_name)
        && let Some(args) = args.as_object_mut()
    {
        args.insert("approved".to_string(), serde_json::Value::Bool(approved));
    }
}

/// Borrow-only Attributable holding an agent alias.
/// Used by entry points (loop_::run, process_message, cron dispatch)
/// that don't construct a full `Agent` but still need to open an
/// `attribution_span!` carrying the agent's role + alias.
pub struct AgentAttribution<'a>(pub &'a str);

impl ::zeroclaw_api::attribution::Attributable for AgentAttribution<'_> {
    fn role(&self) -> ::zeroclaw_api::attribution::Role {
        ::zeroclaw_api::attribution::Role::Agent
    }
    fn alias(&self) -> &str {
        self.0
    }
}

#[allow(unused_imports)]
pub use agent::{Agent, AgentBuildContext, AgentBuilder, TurnEvent};
#[allow(unused_imports)]
pub use loop_::{
    AgentCapabilitySource, AgentRunRequest, process_message, process_message_with_capabilities,
    process_message_with_live_config, run, run_with_capabilities, run_with_capability_source,
    run_with_request,
};

#[cfg(test)]
mod tests;

#[cfg(test)]
mod qwen_video_tests;

#[cfg(test)]
mod turn_characterization;

#[cfg(any(test, feature = "test-util"))]
pub mod turn_fixtures;
