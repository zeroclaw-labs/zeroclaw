//! The runtime's native tool recipe.
//!
//! Tier-1 and tier-2 tools stay runtime-constructed. The application layer
//! selects this recipe from its config-backed `ToolSource`; it does not copy
//! the factory. Provider and memory construction live in the application
//! crate, not here.

use std::sync::Arc;

use zeroclaw_api::tool::Tool;

use super::{NativeRegistryRecipe, ToolRequest, ToolSource};

/// Every tool is still built by the runtime's own registry, so the
/// config-backed set supplies none of its own.
pub struct NoSuppliedTools;

impl ToolSource for NoSuppliedTools {
    fn native_recipe<'s>(
        &'s self,
        _request: &ToolRequest<'_>,
    ) -> anyhow::Result<Option<&'s NativeRegistryRecipe>> {
        Ok(Some(&native_compat_registry))
    }

    fn tools(&self, _request: &ToolRequest<'_>) -> anyhow::Result<Vec<Box<dyn Tool>>> {
        Ok(Vec::new())
    }
}

/// The runtime's native recipe: builds the native registry from the request's
/// config with the caller's own handles. It reads configuration facts only;
/// the policy, runtime and memory come from the request unchanged.
pub fn native_compat_registry(
    inputs: super::NativeRecipeInputs<'_>,
) -> anyhow::Result<crate::tools::AllToolsResult> {
    let super::NativeRecipeInputs {
        request,
        workspace_dir,
        canvas_store,
        is_subagent_caller,
        forwarded_environment: tui_env,
        sop_engine,
        sop_audit,
        live_config,
        execution_capability,
        acp_sessions,
        session_prompts,
    } = inputs;
    let config = request.config.as_ref();
    let risk_profile = config
        .risk_profile_for_agent(request.agent_alias)
        .ok_or_else(|| anyhow::Error::msg("native registry risk profile is not configured"))?;
    let composio_key = config
        .composio
        .enabled
        .then_some(config.composio.api_key.as_deref())
        .flatten();
    let composio_entity = config
        .composio
        .enabled
        .then_some(config.composio.entity_id.as_str());
    let fallback_key = config
        .resolved_model_provider_for_agent(request.agent_alias)
        .and_then(|(_, _, provider)| provider.api_key.as_deref());
    crate::tools::all_tools_with_runtime_context(
        Arc::clone(request.config),
        request.security,
        risk_profile,
        request.agent_alias,
        Arc::clone(request.runtime),
        Arc::clone(request.memory),
        composio_key,
        composio_entity,
        &config.browser,
        &config.http_request,
        &config.web_fetch,
        workspace_dir,
        &config.agents,
        fallback_key,
        config,
        canvas_store,
        is_subagent_caller,
        tui_env,
        sop_engine,
        sop_audit,
        live_config,
        execution_capability,
        acp_sessions,
        session_prompts,
    )
}
