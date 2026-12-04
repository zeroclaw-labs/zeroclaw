//! Model installation adapter for the runtime Agent. The kernel owns durable
//! selection semantics; provider construction stays with the configured source.
use super::*;
use zeroclaw_api::session_events::capture::{
    ModelChangeDisposition, ModelOverrideSelection, ModelRouteMode,
};
use zeroclaw_kernel::session::model_selection::ResolvedModelSelection;

impl Agent {
    fn prepare_model_switch(
        &self,
        current_effective_model: &str,
        routed_provider_name: Option<&str>,
        new_model_provider: &str,
        new_model: &str,
    ) -> Result<Option<SessionModelProvider>> {
        // A turn-local provider can serve the same model string as the base
        // provider. An explicit switch must still install the requested handle.
        if routed_provider_name.is_none()
            && new_model_provider == self.model_provider_name
            && new_model == current_effective_model
        {
            return Ok(None);
        }
        let config = self.provider_switch_config.as_ref()
            .and_then(|config| config.config.as_ref())
            .ok_or_else(|| anyhow::Error::msg(
                "model_switch requested but agent has no provider_switch_config; cannot rebuild provider safely"))?;
        let (provider, resolver) = if let Some(supplied) = self.supplied_capabilities.as_ref() {
            let provider = supplied.capabilities.providers.switched_model_provider(
                &crate::composition::ProviderRequest {
                    config,
                    agent_alias: &self.agent_alias,
                    provider_ref: Some(new_model_provider),
                    model: Some(new_model),
                    principal: supplied.principal.as_ref(),
                },
            )?;
            (
                Box::new(provider) as Box<dyn ModelProvider>,
                zeroclaw_providers::model_route_resolver(
                    new_model_provider,
                    &config.model_routes,
                    new_model,
                ),
            )
        } else {
            config_switch_provider(config, &self.agent_alias, new_model_provider, new_model)?
        };
        Ok(Some((
            provider,
            new_model_provider.into(),
            new_model.into(),
            resolver,
        )))
    }

    fn install_model_binding(&mut self, binding: SessionModelProvider) {
        let (provider, provider_ref, model, resolver) = binding;
        self.model_provider = provider;
        self.model_provider_name = provider_ref;
        self.model_name = model;
        self.model_route_resolver = resolver;
    }

    pub(super) async fn try_apply_model_switch(
        &mut self,
        current_effective_model: &str,
        routed_provider_name: Option<&str>,
        new_model_provider: String,
        new_model: String,
    ) -> Result<Option<String>> {
        let prepared = self.prepare_model_switch(
            current_effective_model,
            routed_provider_name,
            &new_model_provider,
            &new_model,
        );
        // Do not install a new route unless its selection observation commits.
        // Rejected construction is also durable, with the original diagnostic.
        ResolvedModelSelection {
            provider_ref: new_model_provider,
            model: new_model.clone(),
            route_mode: if self.automatic_model_routing {
                ModelRouteMode::Automatic
            } else {
                ModelRouteMode::Manual
            },
        }
        .observe(match &prepared {
            Ok(_) => ModelChangeDisposition::Applied,
            Err(error) => ModelChangeDisposition::Rejected {
                reason_key: "model_switch_construction_failed".into(),
                diagnostic: Some(format!("{error:#}")),
            },
        })
        .await
        .map_err(zeroclaw_api::session_events::capture::capture_stopped)?;
        match prepared {
            Ok(Some(binding)) => {
                self.install_model_binding(binding);
                Ok(Some(new_model))
            }
            Ok(None) => Ok(None),
            Err(error) => {
                ::zeroclaw_log::record!(
                    ERROR,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({"err": error.to_string()})),
                    "model_switch_construction_failed"
                );
                Ok(None)
            }
        }
    }

    /// Restore only the committed selection. Endpoint, credentials and current
    /// model defaults are resolved from the Agent's canonical config generation.
    pub fn restore_session_model_selection(
        &mut self,
        selection: ModelOverrideSelection,
    ) -> Result<()> {
        self.sync_config_generation();
        let resolved = ResolvedModelSelection::resolve(selection, || {
            let config = self
                .full_config()
                .ok_or_else(|| anyhow::Error::msg("session_default_model_configuration_missing"))?;
            let (family, alias, entry) = config
                .resolved_model_provider_for_agent(&self.agent_alias)
                .ok_or_else(|| anyhow::Error::msg("session_default_model_profile_missing"))?;
            let model = entry
                .model
                .clone()
                .ok_or_else(|| anyhow::Error::msg("session_default_model_missing"))?;
            Ok((format!("{family}.{alias}"), model))
        })?;
        if let Some(binding) = self.prepare_model_switch(
            &self.model_name,
            None,
            &resolved.provider_ref,
            &resolved.model,
        )? {
            self.install_model_binding(binding);
        }
        self.automatic_model_routing = resolved.route_mode == ModelRouteMode::Automatic;
        Ok(())
    }
}
