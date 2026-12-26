//! Test-only copy of the historical config-backed provider and memory recipe.
//!
//! Production construction lives in the application crate
//! (`src/composition/config_backed.rs`). Unit tests and `test-util` builds
//! install this copy when the application has not registered its factory, so
//! in-crate adapter tests keep today's construction. Keep the two recipes in
//! lockstep; the application file is canonical.

use std::sync::Arc;

use async_trait::async_trait;
use zeroclaw_api::memory_traits::Memory;
use zeroclaw_api::model_provider::ModelProvider;
use zeroclaw_config::schema::Config;

use super::{MemoryRequest, MemorySource, ProviderRequest, ProviderSource, RuntimeCapabilities};

pub(super) fn capabilities_with_observer(
    observer: Arc<dyn zeroclaw_api::observability_traits::Observer>,
) -> RuntimeCapabilities {
    RuntimeCapabilities {
        providers: Arc::new(ConfigProviders),
        memory: Arc::new(ConfigMemory),
        tools: Arc::new(super::defaults::NoSuppliedTools),
        channels: Arc::new(super::defaults::NoOutboundChannels),
        observer,
    }
}

pub(super) fn capabilities(config: &Config) -> RuntimeCapabilities {
    capabilities_with_observer(Arc::from(crate::observability::create_observer(
        &config.observability,
    )))
}

pub(super) fn unobserved_capabilities() -> RuntimeCapabilities {
    capabilities_with_observer(Arc::new(crate::observability::NoopObserver))
}

struct ConfigProviders;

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
struct ConfigMemory;

#[async_trait]
impl MemorySource for ConfigMemory {
    async fn memory(&self, request: &MemoryRequest<'_>) -> anyhow::Result<Arc<dyn Memory>> {
        zeroclaw_memory::create_memory_for_agent(request.config, request.agent_alias).await
    }
}
