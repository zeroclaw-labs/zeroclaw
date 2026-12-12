//! Canonical model inputs and explicit temporary CLI selections. Historical
//! configuration is normalized in migration before these consumers run.

use anyhow::{Context, Result, ensure};
use serde_json::json;
use zeroclaw_api::capability::Capability;

use super::{ModelDefinition, ModelRef, ProviderId, ProviderRegistry};
use crate::schema::Config;

impl Config {
    /// A gateway save replaces desired connections without installing new
    /// transports. Remember the installed revision across unrelated edits
    /// and deletion/recreation. A fresh load starts with no deferred changes.
    pub fn defer_replaced_chat_connections(&mut self, previous: &Self) -> Result<()> {
        let mut pending = previous.queued_chat_connections.clone();
        for (id, old) in &previous.providers.connections {
            if !old.supports(Capability::Chat) || pending.contains_key(id) {
                continue;
            }
            let desired = self.providers.connections.get(id);
            if desired.is_none() || serde_json::to_value(old)? != serde_json::to_value(desired)? {
                std::sync::Arc::make_mut(&mut pending)
                    .insert(id.clone(), super::editor::revision_token(old)?);
            }
        }
        for (id, installed) in previous.queued_chat_connections.iter() {
            if let Some(current) = self.providers.connections.get(id)
                && super::editor::revision_token(current)? == *installed
            {
                std::sync::Arc::make_mut(&mut pending).remove(id);
            }
        }
        self.queued_chat_connections = pending;
        Ok(())
    }

    /// Check only the transport that this provider will actually construct.
    pub fn check_chat_connection_ready(
        &self,
        registry: &ProviderRegistry,
        reference: &ModelRef,
    ) -> Result<()> {
        if !self.queued_chat_connections.is_empty() {
            let model = registry
                .models
                .get(reference)
                .context("missing chat model")?;
            ensure!(
                !self.queued_chat_connections.contains_key(model.provider()),
                "model {reference} requires a saved connection change. Reload the daemon or select another model."
            );
        }
        Ok(())
    }

    /// Preflight an agent default before the first session exists.
    pub fn check_chat_graph_ready(
        &self,
        registry: &ProviderRegistry,
        reference: &ModelRef,
    ) -> Result<()> {
        self.check_chat_connection_ready(registry, reference)?;
        for fallback in registry.fallback_chain(reference)? {
            self.check_chat_connection_ready(registry, &fallback)?;
        }
        Ok(())
    }

    /// Rename only the complete configured model key.
    pub fn renamed_model_input(&self, current: &str, old: &str, new: &str) -> Option<String> {
        (current == old).then(|| new.to_owned())
    }

    /// Materialize an effort scope from exact model keys. The admitted
    /// registry is already canonical; no profile expansion happens here.
    pub fn restrict_chat_inputs(
        &mut self,
        allowed: &std::collections::HashSet<String>,
    ) -> anyhow::Result<()> {
        let registry = self.provider_registry()?;
        let allowed = |key: &ModelRef| allowed.contains(key.as_str());
        self.providers.models = Default::default();
        self.providers.connections = registry.connections;
        for (key, model) in registry.models {
            if model.capability() != Capability::Chat || allowed(&key) {
                self.providers.models.insert_canonical_model(
                    key,
                    serde_json::from_value(serde_json::to_value(model)?)?,
                );
            }
        }
        self.providers.fallback.retain(|source, targets| {
            targets.retain(|target| allowed(target));
            allowed(source) && !targets.is_empty()
        });
        self.model_routes
            .retain(|route| allowed(&route.model_ref.as_str().into()));
        Ok(())
    }

    /// Resolve Gemini OAuth client input at the config boundary. New auth
    /// profiles select an exact connection or model key. Historical input
    /// has already been normalized before configuration admission.
    pub fn gemini_oauth_client_credentials(
        &self,
        profile: &str,
    ) -> Result<Option<(String, String)>> {
        let registry = self.provider_registry()?;
        let connection =
            if let Some(connection) = registry.connections.get(&ProviderId::from(profile)) {
                connection
            } else if let Some(model) = registry.models.get(&ModelRef::from(profile)) {
                registry
                    .connections
                    .get(model.provider())
                    .context("OAuth model has no connection")?
            } else {
                return Ok(None);
            };
        let super::ProviderConnection::Gemini(connection) = connection else {
            anyhow::bail!("OAuth profile must select a Gemini connection");
        };
        Ok(match &connection.auth {
            Some(super::GeminiAuth::OAuth {
                client_id,
                client_secret,
            }) => Some((
                client_id.clone().unwrap_or_default(),
                client_secret.clone().unwrap_or_default(),
            )),
            _ => None,
        })
    }

    /// Normalize catalog CLI input; exact model keys always take precedence.
    pub fn chat_catalog_ref(&self, reference: &str) -> Result<ModelRef> {
        let reference = reference.trim();
        let registry = self.provider_registry()?;
        let exact = ModelRef::from(reference);
        if registry.models.contains_key(&exact) {
            registry.resolve_chat(&exact)?;
            return Ok(exact);
        }
        if !reference.contains(['.', ':']) {
            let default = ModelRef::from(format!("{reference}.default"));
            if registry.models.contains_key(&default) {
                registry.resolve_chat(&default)?;
                return Ok(default);
            }
        }
        self.chat_registry_for_input(None, reference)?;
        Ok(exact)
    }

    /// Resolve a model or adapt a bare/URL CLI input for this construction only.
    /// The returned registry is an ephemeral view, never a second live source.
    pub fn chat_registry_for_input(
        &self,
        agent: Option<&str>,
        reference: &str,
    ) -> Result<ProviderRegistry> {
        let reference = reference.trim();
        let mut registry = self.provider_registry()?;
        let key = ModelRef::from(reference);
        if registry.models.contains_key(&key) {
            registry.resolve_chat(&key)?;
            return Ok(registry);
        }
        let (family, uri) = reference
            .split_once(':')
            .map_or((reference, None), |(family, uri)| (family, Some(uri)));
        let codex_auth = family == "openai-codex";
        let family = match family {
            "anthropic-custom" => "anthropic",
            "openai-compatible" | "openai_compatible" => "custom",
            // Codex is an authentication mode of the OpenAI adapter, not a
            // separate provider connection kind. Keep the public CLI spelling
            // while constructing the typed OpenAI connection.
            "openai-codex" => "openai",
            other => other,
        };
        // Only the config migration recognizes historical vendor spellings.
        // Every other dot belongs to a registered key, never profile ancestry.
        ensure!(
            !family.contains('.'),
            "unknown model reference `{reference}`"
        );
        let selected_ref = agent
            .and_then(|agent| self.agent(agent))
            .map(|agent| ModelRef::from(agent.model_provider.as_str()));
        let selected = selected_ref
            .as_ref()
            .and_then(|key| registry.models.get(key))
            .cloned();
        let selected_options = selected_ref
            .as_ref()
            .and_then(|key| registry.resolve_chat(key).ok())
            .map(|selected| selected.options);
        if let Some(model) = selected.as_ref()
            && registry
                .connections
                .get(model.provider())
                .is_some_and(|connection| connection.kind() == family)
        {
            if let Some(key) = selected_ref.as_ref() {
                self.check_chat_connection_ready(&registry, key)?;
            }
            let mut model = model.clone();
            if uri.is_some() || codex_auth {
                let mut connection = serde_json::to_value(&registry.connections[model.provider()])?;
                if let Some(uri) = uri {
                    ensure!(
                        uri.starts_with("http://") || uri.starts_with("https://"),
                        "invalid provider URL"
                    );
                    connection["uri"] = uri.into();
                }
                if codex_auth {
                    connection["auth"] = json!({"mode": "codex"});
                }
                let mut provider = ProviderId::from(format!("temporary.{reference}"));
                while registry.connections.contains_key(&provider) {
                    provider = ProviderId::from(format!("temporary.{}", provider.as_str()));
                }
                let ModelDefinition::Chat(chat) = &mut model else {
                    anyhow::bail!("selected model must support chat");
                };
                chat.provider = provider.clone();
                registry
                    .connections
                    .insert(provider, serde_json::from_value(connection)?);
            }
            if let Some(targets) = selected_ref
                .as_ref()
                .and_then(|reference| registry.fallback.get(reference))
                .cloned()
            {
                registry.fallback.insert(key.clone(), targets);
            }
            registry.models.insert(key, model);
            registry.validate()?;
            return Ok(registry);
        }
        let mut connection = json!({"kind":family});
        if let Some(uri) = uri {
            ensure!(
                uri.starts_with("http://") || uri.starts_with("https://"),
                "invalid provider URL"
            );
            connection["uri"] = uri.into();
        }
        if codex_auth {
            connection["auth"] = json!({"mode": "codex"});
        }
        let mut model = json!({"capability":"chat", "provider":""});
        // Preserve model policy when a CLI transport override inherits its model
        // from an agent, while constructing the requested connection afresh.
        if let Some(ModelDefinition::Chat(selected)) = selected {
            let selected = serde_json::to_value(selected)?;
            for field in ["model", "metadata"] {
                if let Some(value) = selected.get(field) {
                    model[field] = value.clone();
                }
            }
        }
        if let Some(options) = selected_options {
            model["options"] = serde_json::to_value(options)?;
        }
        let mut provider = ProviderId::from(format!("temporary.{reference}"));
        while registry.connections.contains_key(&provider) {
            provider = ProviderId::from(format!("temporary.{}", provider.as_str()));
        }
        model["provider"] = provider.as_str().into();
        let connection = serde_json::from_value(connection)?;
        let model: ModelDefinition<serde_json::Value> = serde_json::from_value(model)?;
        let model = model.associate(&connection)?;
        registry.connections.insert(provider, connection);
        if let Some(targets) = selected_ref
            .as_ref()
            .and_then(|reference| registry.fallback.get(reference))
            .cloned()
        {
            registry.fallback.insert(key.clone(), targets);
        }
        registry.models.insert(key, model);
        registry.validate()?;
        Ok(registry)
    }

    /// Validate an exact capability-model key; no legacy name rewriting.
    pub fn capability_model_ref(
        &self,
        reference: &str,
        capability: Capability,
    ) -> Result<ModelRef> {
        let registry = self.provider_registry()?;
        let key = ModelRef::from(reference.trim());
        registry.selection(&key, capability)?;
        Ok(key)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn fixture() -> Config {
        let mut config = Config {
            providers: serde_json::from_value(json!({
                "connections": {
                    "gateway.Prod": {"kind":"custom", "uri":"https://original.invalid/v1", "auth":{"mode":"api_key", "api_key":"fixture-key"}, "extra_headers":{"X-Route":"fixture"}},
                    "speech.local": {"kind":"custom", "uri":"https://speech.invalid/v1"}
                },
                "models": {
                    "chat.Fast.v2": {"capability":"chat", "provider":"gateway.Prod", "model":"wire-fast", "options":{"temperature":0.3}, "metadata":{"context_window":8192}},
                    "chat.Backup": {"capability":"chat", "provider":"gateway.Prod", "model":"wire-backup", "options":{"temperature":0.8}},
                    "audio.ref": {"capability":"asr", "provider":"speech.local", "model":"whisper-1"}
                },
                "fallback":{"chat.Fast.v2":["chat.Backup"]}
            })).unwrap(),
            ..Config::default()
        };
        config.agents.insert(
            "agent".into(),
            crate::schema::AliasedAgentConfig {
                model_provider: "chat.Fast.v2".into(),
                ..Default::default()
            },
        );
        config
    }

    #[test]
    fn queued_connection_blocks_new_direct_and_fallback_bindings_until_reload() {
        let mut original = fixture();
        let mut registry = serde_json::to_value(&original.providers).unwrap();
        registry["connections"]["backup.host"] = json!({
            "kind": "custom", "uri": "https://backup.invalid/v1"
        });
        registry["models"]["chat.Backup"]["provider"] = json!("backup.host");
        registry["models"]["chat.Independent"] = json!({
            "capability": "chat", "provider": "gateway.Prod", "model": "unrelated"
        });
        original.providers = serde_json::from_value(registry.clone()).unwrap();
        registry["connections"]["backup.host"]["uri"] = json!("https://replaced.invalid/v1");
        let mut saved = original.clone();
        saved.providers = serde_json::from_value(registry).unwrap();
        saved.defer_replaced_chat_connections(&original).unwrap();
        let mut later = saved.clone();
        later.gateway.port = 42618;
        later.defer_replaced_chat_connections(&saved).unwrap();
        let effective = later.provider_registry().unwrap();
        for reference in ["chat.Backup", "chat.Fast.v2"] {
            let error = later
                .check_chat_graph_ready(&effective, &reference.into())
                .unwrap_err();
            assert!(error.to_string().contains("Reload the daemon"));
        }
        later
            .check_chat_graph_ready(&effective, &"chat.Independent".into())
            .unwrap();
        later
            .check_chat_connection_ready(&effective, &"chat.Fast.v2".into())
            .unwrap();
        let mut restored = original.clone();
        restored.defer_replaced_chat_connections(&later).unwrap();
        assert!(restored.queued_chat_connections.is_empty());
        let mut removed = original.clone();
        removed.providers.connections.remove("backup.host");
        removed.defer_replaced_chat_connections(&original).unwrap();
        let mut reintroduced = saved.clone();
        reintroduced
            .defer_replaced_chat_connections(&removed)
            .unwrap();
        assert!(
            reintroduced
                .check_chat_graph_ready(&effective, &"chat.Backup".into())
                .is_err()
        );
        let disk = toml::to_string(&later).unwrap();
        assert!(!disk.contains("queued_chat_connections"));
        let reloaded = crate::migration::migrate_to_current(&disk).unwrap();
        reloaded
            .check_chat_graph_ready(
                &reloaded.provider_registry().unwrap(),
                &"chat.Fast.v2".into(),
            )
            .unwrap();
    }

    #[test]
    fn retired_vendor_spellings_are_not_interpreted_by_consumers() {
        let config = Config::default();
        for input in ["google", "aws-bedrock", "llama.cpp"] {
            assert!(config.chat_registry_for_input(None, input).is_err());
        }
    }

    #[test]
    fn openai_codex_cli_input_uses_openai_codex_auth() {
        let config = Config::default();
        let registry = config
            .chat_registry_for_input(None, "openai-codex")
            .unwrap();
        let model = registry
            .resolve_chat(&ModelRef::from("openai-codex"))
            .unwrap();
        assert_eq!(model.selection.connection.kind(), "openai");
        let connection = serde_json::to_value(model.selection.connection).unwrap();
        assert_eq!(connection["auth"]["mode"], "codex");
    }

    #[test]
    fn exact_model_names_never_expand_or_rename_by_prefix() {
        let config = fixture();
        assert!(config.chat_registry_for_input(None, "chat.Fast.v2").is_ok());
        assert!(config.chat_registry_for_input(None, "chat.Fast").is_err());
        assert_eq!(
            config.renamed_model_input("chat.Fast.v2", "chat.Fast", "other"),
            None
        );
        assert!(
            config
                .capability_model_ref("chat.Fast.v2", Capability::Asr)
                .is_err()
        );
        assert!(config.chat_registry_for_input(None, "audio.ref").is_err());
    }

    #[test]
    fn legacy_only_models_are_available_to_canonical_pickers() {
        let mut config = Config {
            providers: serde_json::from_value(json!({
                "models": {"openai": {"primary.prod": {"model": "legacy-chat"}}}
            }))
            .unwrap(),
            ..Config::default()
        };
        crate::migration::normalize_test_input(&mut config);
        let source = crate::traits::AliasSource::ModelProviders;
        assert_eq!(
            config.resolve_alias_source(source),
            vec!["openai.primary.prod"]
        );
        config
            .providers
            .connections
            .extend(fixture().providers.connections);
        config.providers.models.insert_canonical_model(
            "chat.independent".into(),
            serde_json::from_value(json!({
                "capability":"chat", "provider":"gateway.Prod", "model":"other"
            }))
            .unwrap(),
        );
        assert_eq!(
            config.resolve_alias_source(source),
            vec!["chat.independent", "openai.primary.prod"]
        );
    }

    #[test]
    fn explicit_canonical_capability_mismatch_never_uses_a_prefixed_alternative() {
        let mut config = fixture();
        config.providers.models.insert_canonical_model(
            "asr.chat.Fast.v2".into(),
            serde_json::from_value(json!({
                "capability":"asr", "provider":"speech.local", "model":"whisper-1"
            }))
            .unwrap(),
        );
        let error = config
            .capability_model_ref("chat.Fast.v2", Capability::Asr)
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("model capability does not match the consumer")
        );
    }

    #[test]
    fn explicit_url_rebuilds_connection_and_preserves_complete_selected_policy() {
        let config = fixture();
        let reference = "custom:https://override.invalid/v1";
        let registry = config
            .chat_registry_for_input(Some("agent"), reference)
            .unwrap();
        let model = registry.resolve_chat(&reference.into()).unwrap();
        assert_eq!(
            model.selection.connection.uri(),
            Some("https://override.invalid/v1")
        );
        assert_eq!(model.selection.connection.api_key(), Some("fixture-key"));
        assert_eq!(
            model.selection.connection.extra_headers().unwrap()["X-Route"],
            "fixture"
        );
        assert_eq!(model.upstream_model(), Some("wire-fast"));
        assert!(
            matches!(model.options.temperature, Some(crate::provider_registry::Override::Set(value)) if value == 0.3)
        );
        assert_eq!(
            registry.fallback_chain(&reference.into()).unwrap(),
            vec!["chat.Backup".into()]
        );
        assert_eq!(
            registry
                .resolve_chat(&"chat.Backup".into())
                .unwrap()
                .upstream_model(),
            Some("wire-backup")
        );
        assert_eq!(
            config.provider_registry().unwrap().connections["gateway.Prod"].uri(),
            Some("https://original.invalid/v1")
        );
    }

    #[test]
    fn temporary_chat_inputs_resolve_extraction_from_the_executing_agent() {
        let config: Config = serde_json::from_value(json!({
            "providers": {
                "connections": {"gateway.prod": {"kind": "custom"}},
                "model_presets": {"text.tools": {
                    "capability": "chat",
                    "options": {"extract_text_reasoning": true, "extract_text_tool_calls": true}
                }},
                "models": {
                    "chat.text": {
                        "capability": "chat", "provider": "gateway.prod", "model": "wire",
                        "preset": "text.tools"
                    },
                    "chat.native": {
                        "capability": "chat", "provider": "gateway.prod", "model": "wire",
                        "options": {"extract_text_reasoning": false, "extract_text_tool_calls": false}
                    }
                }
            },
            "agents": {
                "text-agent": {"model_provider": "chat.text"},
                "native-agent": {"model_provider": "chat.native"}
            }
        })).unwrap();
        for (agent, enabled) in [("text-agent", true), ("native-agent", false)] {
            for input in [
                "custom",
                "custom:https://override.invalid/v1",
                "openai",
                "openai:https://override.invalid/v1",
            ] {
                let registry = config.chat_registry_for_input(Some(agent), input).unwrap();
                let expected = registry
                    .resolve_chat(&input.into())
                    .unwrap()
                    .text_extraction();
                let actual = config.model_input_text_extraction(Some(agent), input);
                assert_eq!(actual, expected, "{agent}: {input}");
                assert_eq!(actual.reasoning, Some(enabled), "{agent}: {input}");
                assert_eq!(actual.tool_calls, enabled, "{agent}: {input}");
            }
        }
        // Exact model keys retain their own options, regardless of the agent.
        assert!(
            config
                .model_input_text_extraction(Some("native-agent"), "chat.text")
                .tool_calls
        );
        assert!(
            !config
                .model_input_text_extraction(Some("text-agent"), "chat.native")
                .tool_calls
        );
        assert!(
            !config
                .provider_registry()
                .unwrap()
                .models
                .contains_key("custom")
        );
    }

    #[test]
    fn explicit_url_keeps_connection_associated_model_extra() {
        let config: Config = serde_json::from_value(json!({
            "providers": {
                "connections": {"anthropic.prod": {
                    "kind": "anthropic"
                }},
                "models": {"chat.deployed": {
                    "capability": "chat", "provider": "anthropic.prod", "model": "upstream",
                    "extra": {"server_fallback_models": ["upstream-backup"]}
                }}
            },
            "agents": {"agent": {"model_provider": "chat.deployed"}}
        }))
        .unwrap();
        let reference = "anthropic:https://override.invalid";
        let registry = config
            .chat_registry_for_input(Some("agent"), reference)
            .unwrap();
        let selected = registry.resolve_chat(&reference.into()).unwrap();
        let ModelDefinition::Chat(model) = selected.selection.model else {
            panic!("expected a chat model");
        };
        assert!(matches!(
            &model.extra,
            Some(crate::provider_registry::ChatModelExtra::Anthropic(extra))
                if extra.server_fallback_models == ["upstream-backup"]
        ));
        assert_eq!(
            selected.selection.connection.uri(),
            Some("https://override.invalid")
        );
        assert_eq!(selected.upstream_model(), Some("upstream"));
    }

    #[test]
    fn effort_scope_retains_only_explicit_chat_keys_and_their_admitted_edges() {
        let mut config = fixture();
        config
            .restrict_chat_inputs(&["chat.Fast.v2".to_owned()].into_iter().collect())
            .unwrap();
        let registry = config.provider_registry().unwrap();
        assert!(registry.models.contains_key("chat.Fast.v2"));
        assert!(!registry.models.contains_key("chat.Backup"));
        assert!(registry.models.contains_key("audio.ref"));
        assert!(registry.fallback.is_empty());
    }
}
