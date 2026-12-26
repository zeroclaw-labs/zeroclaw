// Capabilities built from config by today's `create_*` factories.
//
// This is the application layer's recipe. The runtime's compatibility
// adapters call it through the factory `composition::install` registers, so
// an adapter builds the same provider, memory and observer it did when this
// module lived in `zeroclaw-runtime`. The native tool recipe stays in the
// runtime: tier-1 and tier-2 tools are still runtime-constructed, and
// `NoSuppliedTools` selects that recipe instead of copying it.
//
// Inner module docs are ordinary comments so runtime integration tests can
// `include!` this file without a second copy of the recipe.

use std::sync::Arc;

use async_trait::async_trait;
use zeroclaw_api::channel::Channel;
use zeroclaw_api::memory_traits::Memory;
use zeroclaw_api::model_provider::ModelProvider;
use zeroclaw_api::tool::Tool;
use zeroclaw_config::schema::Config;
use zeroclaw_runtime::composition::{
    ChannelSource, MemoryRequest, MemorySource, NativeRegistryRecipe, ProviderRequest,
    ProviderSource, RuntimeCapabilities, ToolRequest, ToolSource,
};

pub fn capabilities_with_observer(
    observer: Arc<dyn zeroclaw_api::observability_traits::Observer>,
) -> RuntimeCapabilities {
    RuntimeCapabilities {
        providers: Arc::new(ConfigProviders),
        memory: Arc::new(ConfigMemory),
        tools: Arc::new(NoSuppliedTools),
        channels: Arc::new(NoOutboundChannels),
        observer,
    }
}

pub fn capabilities(config: &Config) -> RuntimeCapabilities {
    capabilities_with_observer(Arc::from(zeroclaw_runtime::observability::create_observer(
        &config.observability,
    )))
}

pub fn unobserved_capabilities() -> RuntimeCapabilities {
    capabilities_with_observer(Arc::new(zeroclaw_runtime::observability::NoopObserver))
}

/// Builds the routed, resilient provider the turn loop and the agent built,
/// and the agent's config-snapshot provider on a model switch.
pub struct ConfigProviders;

impl ProviderSource for ConfigProviders {
    fn model_provider(
        &self,
        request: &ProviderRequest<'_>,
    ) -> anyhow::Result<Arc<dyn ModelProvider>> {
        let provider_ref = request
            .provider_ref
            .or_else(|| {
                request
                    .config
                    .agent(request.agent_alias)
                    .map(|agent| agent.model_provider.as_str())
            })
            .ok_or_else(|| {
                anyhow::Error::msg(format!("agents.{} is not configured", request.agent_alias))
            })?;
        zeroclaw_providers::model::build_model(
            request.config,
            request.agent_alias,
            provider_ref,
            request.model,
        )
        .map(|model| Arc::from(model.into_provider()))
    }

    fn vision_model_provider(
        &self,
        request: &ProviderRequest<'_>,
    ) -> anyhow::Result<Arc<dyn ModelProvider>> {
        let Some(provider_ref) = request.provider_ref else {
            return self.model_provider(request);
        };
        let resolved = zeroclaw_providers::model::build_raw_provider(
            request.config,
            provider_ref,
            zeroclaw_providers::model::ProviderOverrides {
                model: request.model,
                ..Default::default()
            },
        )?;
        Ok(Arc::from(resolved.provider))
    }
}

/// Opens the agent's memory. Embedding resolves its own connection credentials
/// independently of the agent's chat model.
pub struct ConfigMemory;

#[async_trait]
impl MemorySource for ConfigMemory {
    async fn memory(&self, request: &MemoryRequest<'_>) -> anyhow::Result<Arc<dyn Memory>> {
        zeroclaw_memory::create_memory_for_agent(request.config, request.agent_alias).await
    }
}

/// Selects the runtime's native tool recipe and supplies no extra tools.
///
/// Tier-3 tools are still built inside that recipe until the tool-feature
/// split. The application owns the choice to select it.
pub struct NoSuppliedTools;

impl ToolSource for NoSuppliedTools {
    fn native_recipe<'s>(
        &'s self,
        _request: &ToolRequest<'_>,
    ) -> anyhow::Result<Option<&'s NativeRegistryRecipe>> {
        Ok(Some(
            &zeroclaw_runtime::composition::defaults::native_compat_registry,
        ))
    }

    fn tools(&self, _request: &ToolRequest<'_>) -> anyhow::Result<Vec<Box<dyn Tool>>> {
        Ok(Vec::new())
    }
}

/// The config-backed channel source. Despite its name it serves one channel:
/// the `cli` alias, from the CLI channel factory the application registered.
/// Every other alias is `None`; outbound channels are not routed through it.
pub struct NoOutboundChannels;

impl ChannelSource for NoOutboundChannels {
    fn channel(&self, alias: &str) -> Option<Arc<dyn Channel>> {
        (alias == "cli")
            .then(|| zeroclaw_runtime::agent::loop_::CLI_CHANNEL_FN.get())
            .flatten()
            .map(|factory| Arc::from(factory()))
    }
}
