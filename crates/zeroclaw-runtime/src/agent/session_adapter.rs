//! Installation adapters for the runtime Agent. The kernel owns committed
//! context and model selection; provider construction stays with its source.
use super::*;
use zeroclaw_api::session_events::capture::{
    ContextSnapshot, ContextSummaryExecutor, ModelChangeDisposition, ModelOverrideSelection,
    ModelRouteMode, SessionContextPort,
};
use zeroclaw_kernel::session::model_selection::ResolvedModelSelection;

impl Agent {
    /// Replace the local projection with the exact committed working context.
    /// Restoration must not append, infer breadcrumb ownership from text, or
    /// silently trim: subsequent maintenance records any retention change.
    pub fn restore_session_context(&mut self, context: ContextSnapshot) -> Result<()> {
        let system = self.build_system_prompt()?;
        self.install_working_context(context, system);
        Ok(())
    }

    fn install_working_context(&mut self, context: ContextSnapshot, system: String) {
        let mut history = Vec::with_capacity(context.messages.len() + 1);
        history.push(ConversationMessage::Chat(ChatMessage::system(system)));
        history.extend(context.messages);
        self.history = history;
        self.history_has_trim_breadcrumb = context.history_has_trim_breadcrumb.unwrap_or(false);
    }

    /// The session owner freezes, records and installs the summary. This
    /// adapter only executes its model request and restores the committed result.
    pub async fn compact_native_context(
        &mut self,
        native: &dyn SessionContextPort,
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
