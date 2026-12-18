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
        let config = request.config;
        let agent_entry = config.resolved_model_provider_for_agent(request.agent_alias);
        let provider_ref = match request.provider_ref {
            Some(provider_ref) => provider_ref.to_string(),
            None => agent_entry
                .map(|(family, alias, _)| format!("{family}.{alias}"))
                .ok_or_else(|| {
                    anyhow::Error::msg(format!(
                        "agents.{}.model_provider does not resolve to a configured \
                         [providers.models.<type>.<alias>] entry",
                        request.agent_alias
                    ))
                })?,
        };
        let target_entry = provider_ref
            .split_once('.')
            .and_then(|(family, alias)| config.providers.models.find(family, alias));
        let model = request
            .model
            .map(str::to_string)
            .or_else(|| {
                target_entry
                    .and_then(|entry| entry.model.as_deref())
                    .map(str::trim)
                    .filter(|model| !model.is_empty())
                    .map(str::to_string)
            })
            .ok_or_else(|| {
                anyhow::Error::msg(format!(
                    "model_provider `{provider_ref}` has no `model` configured and no model \
                     was requested"
                ))
            })?;

        let credential_entry = target_entry.or(agent_entry.map(|(_, _, entry)| entry));
        let api_key = credential_entry.and_then(|entry| entry.api_key.as_deref());
        let uri = credential_entry.and_then(|entry| entry.uri.as_deref());

        let agent_options = match agent_entry {
            Some((family, alias, _)) => {
                zeroclaw_providers::provider_runtime_options_for_alias(config, family, alias)
            }
            None => {
                zeroclaw_providers::provider_runtime_options_for_agent(config, request.agent_alias)
            }
        };
        let options =
            zeroclaw_providers::options_for_provider_ref(config, &provider_ref, &agent_options);

        let provider = zeroclaw_providers::create_routed_model_provider_with_options(
            config,
            &provider_ref,
            api_key,
            uri,
            &config.reliability,
            &config.model_routes,
            &model,
            &options,
        )?;
        Ok(Arc::from(provider))
    }

    fn switched_model_provider(
        &self,
        request: &ProviderRequest<'_>,
    ) -> anyhow::Result<Arc<dyn ModelProvider>> {
        let (Some(provider_ref), Some(model)) = (request.provider_ref, request.model) else {
            return self.model_provider(request);
        };
        let (provider, _resolver) = crate::agent::agent::config_switch_provider(
            request.config,
            request.agent_alias,
            provider_ref,
            model,
        )?;
        Ok(Arc::from(provider))
    }

    fn vision_model_provider(
        &self,
        request: &ProviderRequest<'_>,
    ) -> anyhow::Result<Arc<dyn ModelProvider>> {
        let Some(provider_ref) = request.provider_ref else {
            return self.model_provider(request);
        };
        let resolved = zeroclaw_providers::create_model_provider_from_ref_with_model(
            request.config,
            provider_ref,
        )?;
        Ok(Arc::from(resolved.provider))
    }
}

struct ConfigMemory;

#[async_trait]
impl MemorySource for ConfigMemory {
    async fn memory(&self, request: &MemoryRequest<'_>) -> anyhow::Result<Arc<dyn Memory>> {
        let api_key = request
            .config
            .resolved_model_provider_for_agent(request.agent_alias)
            .and_then(|(_, _, entry)| entry.api_key.as_deref());
        match request.live_config {
            Some(live) => {
                zeroclaw_memory::create_memory_for_agent_live(live, request.agent_alias, api_key)
                    .await
            }
            None => {
                zeroclaw_memory::create_memory_for_agent(
                    request.config,
                    request.agent_alias,
                    api_key,
                )
                .await
            }
        }
    }
}
