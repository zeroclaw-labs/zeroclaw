//! The runtime's native tool recipe.
//!
//! Tier-1 and tier-2 tools stay runtime-constructed. The application layer
//! selects this recipe from its config-backed `ToolSource`; it does not copy
//! the factory. Provider and memory construction live in the application
//! crate, not here.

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
    let risk_profile = inputs
        .request
        .config
        .risk_profile_for_agent(inputs.request.agent_alias)
        .ok_or_else(|| anyhow::Error::msg("native registry risk profile is not configured"))?;
    crate::tools::build_native_registry(inputs, risk_profile)
}
