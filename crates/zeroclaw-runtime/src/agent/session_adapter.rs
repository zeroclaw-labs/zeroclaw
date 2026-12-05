//! Agent-specific provider installation and conversation conversion.
//! Session decisions and durable control remain owned by the kernel.
use super::*;
use zeroclaw_api::session_events::capture::{ContextSnapshot, ContextSummaryExecutor};

pub(super) use zeroclaw_providers::factory::SessionModelProvider;

pub fn build_session_model_provider_with_capabilities(
    capabilities: &crate::composition::RuntimeCapabilities,
    config: &zeroclaw_config::schema::Config,
    agent_alias: &str,
    provider_ref: &str,
    model_override: Option<&str>,
    principal: Option<&zeroclaw_api::principal::PrincipalId>,
) -> Result<SessionModelProvider> {
    let model = zeroclaw_providers::factory::resolve_session_model_name(
        config,
        provider_ref,
        model_override,
    )?;
    let provider = capabilities.model_provider(&crate::composition::ProviderRequest {
        config,
        agent_alias,
        provider_ref: Some(provider_ref),
        model: Some(&model),
        principal,
    })?;
    let route_resolver =
        zeroclaw_providers::model_route_resolver(provider_ref, &config.model_routes, &model);
    Ok(SessionModelProvider {
        provider,
        provider_ref: provider_ref.into(),
        model,
        route_resolver,
    })
}

/// Retain the actual base route only while a turn temporarily replaces it.
/// Restoring on drop also covers a cancelled or dropped turn future.
pub(super) struct RestoreTurnModel<'a> {
    pub(super) agent: &'a mut Agent,
    pub(super) base: Option<SessionModelProvider>,
}

impl Drop for RestoreTurnModel<'_> {
    fn drop(&mut self) {
        if let Some(binding) = self.base.take() {
            self.agent.install_model_binding(binding);
        }
    }
}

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
        SessionModelProvider {
            provider: std::mem::replace(&mut self.model_provider, binding.provider),
            provider_ref: std::mem::replace(&mut self.model_provider_name, binding.provider_ref),
            model: std::mem::replace(&mut self.model_name, binding.model),
            route_resolver: std::mem::replace(
                &mut self.model_route_resolver,
                binding.route_resolver,
            ),
        }
    }

    pub(super) async fn apply_observed_model_switch(
        &mut self,
        current_model: &str,
        routed_provider: Option<&str>,
        provider: String,
        model: String,
        turn_base: Option<&mut Option<SessionModelProvider>>,
    ) -> Result<Option<String>> {
        use zeroclaw_api::session_events::capture::{ModelChangeDisposition, ModelRouteMode};
        use zeroclaw_kernel::session::model_selection::ResolvedModelSelection;
        let selection = ResolvedModelSelection {
            provider_ref: provider.clone(),
            model: model.clone(),
            route_mode: if self.automatic_model_routing {
                ModelRouteMode::Automatic
            } else {
                ModelRouteMode::Manual
            },
            route_credentials: true,
        };
        let prepared = self.prepare_model_switch(
            routed_provider.is_none().then_some(current_model),
            &selection,
        );
        selection
            .observe(match &prepared {
                Ok(_) if turn_base.is_some() => ModelChangeDisposition::AppliedForTurn,
                Ok(_) => ModelChangeDisposition::Applied,
                Err(error) => ModelChangeDisposition::Rejected {
                    reason_key: "model_switch_construction_failed".into(),
                    diagnostic: Some(Self::session_execution_diagnostic(error)),
                },
            })
            .await?;
        match prepared {
            Ok(Some(binding)) => {
                let previous = self.install_model_binding(binding);
                if let Some(base) = turn_base {
                    base.get_or_insert(previous);
                }
                Ok(Some(model))
            }
            Ok(None) => Ok(None),
            Err(error) => {
                ::zeroclaw_log::record!(ERROR,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({"error":Self::session_execution_diagnostic(&error)})),
                    "model_switch_construction_failed");
                Ok(None)
            }
        }
    }

    /// Restore a committed selection using the provider's canonical route
    /// configuration. Credential bytes are resolved here, never from history.
    pub fn restore_session_model_selection(
        &mut self,
        selection: zeroclaw_api::session_events::capture::ModelOverrideSelection,
    ) -> Result<()> {
        use zeroclaw_api::session_events::capture::ModelRouteMode;
        use zeroclaw_kernel::session::model_selection::ResolvedModelSelection;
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
        selection: &zeroclaw_kernel::session::model_selection::ResolvedModelSelection,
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
            let provider = if selection.route_credentials {
                bound
                    .capabilities
                    .providers
                    .switched_model_provider(&request)?
            } else {
                bound.capabilities.providers.model_provider(&request)?
            };
            return Ok(Some(SessionModelProvider {
                provider: Box::new(provider),
                provider_ref: new_model_provider.into(),
                model: new_model.into(),
                route_resolver: zeroclaw_providers::model_route_resolver(
                    new_model_provider,
                    &config.model_routes,
                    new_model,
                ),
            }));
        }
        if selection.route_credentials {
            zeroclaw_providers::factory::build_switched_model_provider(
                config,
                &self.agent_alias,
                new_model_provider,
                new_model,
            )
        } else {
            zeroclaw_providers::factory::build_session_model_provider(
                config,
                new_model_provider,
                Some(new_model),
            )
        }
        .map(Some)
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
