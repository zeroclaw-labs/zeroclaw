//! Agent-specific provider installation and conversation conversion.
//! Session decisions and durable control remain owned by the kernel.
use super::*;
use zeroclaw_api::session_events::capture::{ContextSnapshot, ContextSummaryExecutor};

impl Agent {
    fn install_working_context(&mut self, context: ContextSnapshot, system: String) {
        let mut history = Vec::with_capacity(context.messages.len() + 1);
        history.push(ConversationMessage::Chat(ChatMessage::system(system)));
        history.extend(context.messages);
        self.history = history;
        self.history_has_trim_breadcrumb = context.history_has_trim_breadcrumb.unwrap_or(false);
    }

    pub fn restore_session_context(&mut self, context: ContextSnapshot) -> Result<()> {
        let system = self.build_system_prompt()?;
        self.install_working_context(context, system);
        Ok(())
    }

    /// Install a complete route and return the actual previous binding for
    /// callers that need turn-local restoration.
    fn install_model_binding(&mut self, binding: SessionModelProvider) -> SessionModelProvider {
        let (provider, provider_ref, model, route_resolver) = binding;
        (
            std::mem::replace(&mut self.model_provider, provider),
            std::mem::replace(&mut self.model_provider_name, provider_ref),
            std::mem::replace(&mut self.model_name, model),
            std::mem::replace(&mut self.model_route_resolver, route_resolver),
        )
    }

    /// Restore a committed selection using the provider's canonical route
    /// configuration. Credential bytes are resolved here, never from history.
    pub fn restore_session_model_selection(
        &mut self,
        selection: zeroclaw_api::session_events::capture::ModelOverrideSelection,
    ) -> Result<()> {
        use crate::session::model_selection::ResolvedModelSelection;
        use zeroclaw_api::session_events::capture::ModelRouteMode;
        self.sync_config_generation();
        let selection = ResolvedModelSelection::resolve(selection, || {
            let config = self
                .provider_switch_config
                .as_ref()
                .and_then(|config| config.config.as_ref())
                .ok_or_else(|| anyhow::Error::msg("session_default_model_configuration_missing"))?;
            let (family, alias, entry) = config
                .resolved_model_provider_for_agent(&self.agent_alias)
                .ok_or_else(|| anyhow::Error::msg("session_default_model_profile_missing"))?;
            Ok((
                format!("{family}.{alias}"),
                entry
                    .model
                    .clone()
                    .ok_or_else(|| anyhow::Error::msg("session_default_model_missing"))?,
            ))
        })?;
        // Rebuild even for the same model: credentials may have changed since
        // admission, or the explicit choice may now select the profile key.
        if let Some(binding) = self.prepare_model_switch(None, &selection)? {
            self.install_model_binding(binding);
        }
        self.automatic_model_routing = selection.route_mode == ModelRouteMode::Automatic;
        Ok(())
    }

    fn prepare_model_switch(
        &self,
        current_effective_model: Option<&str>,
        selection: &crate::session::model_selection::ResolvedModelSelection,
    ) -> Result<Option<SessionModelProvider>> {
        let new_model_provider = selection.provider_ref.as_str();
        let new_model = selection.model.as_str();
        if (current_effective_model == Some(new_model)
            || (self.provider_switch_config.is_none() && new_model == self.model_name))
            && new_model_provider == self.model_provider_name
        {
            return Ok(None);
        }
        let config = self.provider_switch_config.as_ref()
            .and_then(|config| config.config.as_ref())
            .ok_or_else(|| anyhow::Error::msg(
                "model_switch requested but agent has no provider_switch_config; cannot rebuild provider safely"))?;
        if let Some(bound) = &self.supplied_capabilities {
            let request = crate::composition::ProviderRequest {
                config,
                agent_alias: &self.agent_alias,
                provider_ref: Some(new_model_provider),
                model: Some(new_model),
                principal: bound.principal.as_ref(),
            };
            let provider = bound.capabilities.providers.model_provider(&request)?;
            return Ok(Some((
                Box::new(provider),
                new_model_provider.into(),
                new_model.into(),
                zeroclaw_providers::model_route_resolver(
                    new_model_provider,
                    &config.model_routes,
                    new_model,
                ),
            )));
        }
        super::build_session_model_provider(config, new_model_provider, Some(new_model)).map(Some)
    }

    /// Manual native compaction uses the existing provider dispatch and lane.
    /// The kernel records the frozen source, actual attempt and ordered result.
    pub async fn compact_native_context(
        &mut self,
        native: Arc<dyn zeroclaw_api::session_events::capture::SessionContextPort>,
    ) -> Result<usize> {
        // Finish fallible local preparation before the durable operation, so
        // a committed summary can always replace this Agent's projection.
        let system = self.build_system_prompt()?;
        let provider = self.model_provider.as_ref();
        let provider_ref = self.model_provider_name.as_str();
        let model = self.model_name.as_str();
        let temperature = self.temperature;
        let summarize: ContextSummaryExecutor<'_> = Box::new(move |conversation| {
            Box::pin(async move {
                // Preserve structured calls, results and reasoning until the
                // provider's own final protocol conversion.
                let messages: Vec<_> = conversation
                    .iter()
                    .flat_map(ConversationMessage::chat_messages)
                    .collect();
                let response = zeroclaw_providers::dispatch::with_exact_dispatch_route(
                    provider_ref.to_owned(),
                    model.to_owned(),
                    zeroclaw_providers::dispatch::ProviderDispatch::from_ref(provider).chat(
                        zeroclaw_api::model_provider::ChatRequest {
                            messages: &messages,
                            tools: None,
                            thinking: None,
                            thinking_level: None,
                        },
                        model,
                        temperature,
                    ),
                )
                .await?;
                Ok(response.text_or_empty().to_owned())
            })
        });
        let installed = native
            .summarize_context(
                zeroclaw_api::session_events::ProviderPurpose::Summary,
                summarize,
            )
            .await?;
        let count = installed.messages.len();
        self.install_working_context(installed, system);
        Ok(count)
    }
}
