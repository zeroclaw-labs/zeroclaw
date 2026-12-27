//! Select a primary route for an operator's idle chat socket. Never infer a
//! serving/fallback route, or substitute the configured default for an Agent.

use serde::Serialize;
use std::borrow::Cow;
use zeroclaw_config::schema::Config;
use zeroclaw_providers::openai_codex::usage::is_native_codex_usage_route;
use zeroclaw_runtime::agent::Agent;

/// Return whether a warm socket's installed route supports Codex usage checks.
pub(super) fn supports_installed(agent: &Agent) -> bool {
    installed(agent).is_some_and(|(config, route)| is_native_codex_usage_route(config, route))
}

/// Return whether a cold socket's configured route supports Codex usage checks.
pub(super) fn supports_configured(config: &Config, alias: &str) -> bool {
    configured(config, alias).is_some_and(|route| is_native_codex_usage_route(config, route))
}

/// The primary route an operator's chat frames describe. It names the route
/// turns start on; serving and fallback routes are reported per turn instead.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub(super) struct ActiveRouteSummary {
    /// Primary model reference (installed on a warm socket, configured
    /// on a cold one).
    pub primary_provider_ref: Option<String>,
    /// Primary concrete model name when not a `hint:` / unset.
    pub primary_model: Option<String>,
    /// True when effort routing, query classification, or a `hint:` makes the
    /// selection prompt-dependent.
    pub prompt_routed: bool,
}

/// Summarize a warm socket's installed route.
pub(super) fn active_route_installed(agent: &Agent) -> ActiveRouteSummary {
    installed_facts(agent).map_or_else(ActiveRouteSummary::default, |facts| facts.summary())
}

/// Summarize a cold socket's configured route.
pub(super) fn active_route_configured(config: &Config, alias: &str) -> ActiveRouteSummary {
    configured_facts(config, alias)
        .map_or_else(ActiveRouteSummary::default, |facts| facts.summary())
}

/// A warm socket uses the installed provider and the generation it belongs to.
pub(super) fn installed(agent: &Agent) -> Option<(&Config, &str)> {
    let facts = installed_facts(agent)?;
    facts
        .is_fixed_primary()
        .then_some((facts.config, facts.provider_ref))
}

/// On a cold socket there is no Agent or session override to consult.
pub(super) fn configured<'a>(config: &'a Config, alias: &str) -> Option<&'a str> {
    let facts = configured_facts(config, alias)?;
    facts.is_fixed_primary().then_some(facts.provider_ref)
}

struct RouteFacts<'a> {
    config: &'a Config,
    provider_ref: &'a str,
    model: Cow<'a, str>,
    prompt_routed: bool,
}

impl RouteFacts<'_> {
    fn is_fixed_primary(&self) -> bool {
        !self.model.trim().is_empty() && !self.prompt_routed
    }

    fn summary(&self) -> ActiveRouteSummary {
        let model = self.model.trim();
        ActiveRouteSummary {
            primary_provider_ref: Some(self.provider_ref.to_owned()),
            primary_model: (!model.is_empty() && !model.starts_with("hint:"))
                .then(|| model.to_owned()),
            prompt_routed: self.prompt_routed,
        }
    }
}

fn installed_facts(agent: &Agent) -> Option<RouteFacts<'_>> {
    let route = agent.installed_model_route();
    if route.has_supplied_capabilities || route.model_provider.is_empty() {
        return None;
    }
    let config = route.config?;
    // Effort routing follows the switch generation when it contains the agent;
    // the classifier, by contrast, uses the settings retained at construction.
    let effort = config.resolved_agent_config(route.agent_alias).map_or_else(
        || route.runtime.effort_routing.is_some(),
        |agent| agent.resolved.effort_routing.is_some(),
    );
    Some(RouteFacts {
        config,
        provider_ref: route.model_provider,
        model: Cow::Borrowed(route.model),
        prompt_routed: is_prompt_routed(
            config,
            route.model,
            route.automatic_model_routing && effort,
            route.query_classification_enabled || route.runtime.auto_classify.is_some(),
        ),
    })
}

fn configured_facts<'a>(config: &'a Config, alias: &str) -> Option<RouteFacts<'a>> {
    let agent = config.agent(alias).filter(|agent| agent.enabled)?;
    let registry = config.provider_registry().ok()?;
    let provider = registry
        .resolve_chat(&agent.model_provider.as_str().into())
        .ok()?;
    let model = provider.upstream_model().unwrap_or_default();
    let runtime = config.runtime_profile_for_agent(alias);
    Some(RouteFacts {
        config,
        provider_ref: agent.model_provider.as_str(),
        model: Cow::Owned(model.to_owned()),
        prompt_routed: is_prompt_routed(
            config,
            model,
            runtime.is_some_and(|profile| profile.effort_routing.is_some()),
            runtime.is_some_and(|profile| profile.auto_classify.is_some())
                || config.query_classification.enabled,
        ),
    })
}

fn is_prompt_routed(config: &Config, model: &str, effort: bool, classify: bool) -> bool {
    effort || model.trim().starts_with("hint:") || (classify && !config.model_routes.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use zeroclaw_config::schema::{
        AliasedAgentConfig, ModelRouteConfig, QueryClassificationConfig,
    };
    use zeroclaw_providers::ollama::OllamaModelProvider;
    use zeroclaw_runtime::{
        agent::{AgentBuilder, dispatcher::NativeToolDispatcher},
        composition::{BoundCapabilities, RuntimeCapabilities},
        observability::NoopObserver,
        tools::scoped::ScopedToolRegistry,
    };

    fn config() -> Config {
        let mut config = Config {
            providers: serde_json::from_value(serde_json::json!({
                "connections": {"primary": {"kind":"openai"}},
                "models": {"openai.configured": {"capability":"chat", "provider":"primary", "model":"fixture-model"}}
            })).unwrap(),
            ..Default::default()
        };
        config.agents.insert(
            "web".into(),
            AliasedAgentConfig {
                model_provider: "openai.configured".into(),
                runtime_profile: "fixture".into(),
                ..Default::default()
            },
        );
        config
            .runtime_profiles
            .insert("fixture".into(), Default::default());
        config
    }

    fn hint() -> ModelRouteConfig {
        ModelRouteConfig {
            hint: "reasoning".into(),
            model_ref: "openai.configured".into(),
        }
    }

    #[test]
    fn cold_route_requires_an_enabled_agent_and_a_resolved_concrete_model() {
        let mut cfg = config();
        assert_eq!(configured(&cfg, "web"), Some("openai.configured"));
        assert!(configured(&cfg, "missing").is_none());
        cfg.agents.get_mut("web").unwrap().enabled = false;
        assert!(configured(&cfg, "web").is_none());
        cfg.agents.get_mut("web").unwrap().enabled = true;
        cfg.agents.get_mut("web").unwrap().model_provider = "openai.missing".into();
        assert!(configured(&cfg, "web").is_none());
        cfg.agents.get_mut("web").unwrap().model_provider = "openai.configured".into();
        cfg.model_routes.push(hint());
        for model in [
            None,
            Some(" "),
            Some(" hint:reasoning "),
            Some("hint:unknown"),
        ] {
            let mut providers = serde_json::to_value(&cfg.providers).unwrap();
            providers["models"]["openai.configured"]["model"] = serde_json::json!(model);
            cfg.providers = serde_json::from_value(providers).unwrap();
            assert!(configured(&cfg, "web").is_none());
        }
    }

    #[test]
    fn cold_route_refuses_prompt_dependent_selection() {
        let mut cfg = config();
        cfg.runtime_profiles
            .get_mut("fixture")
            .unwrap()
            .effort_routing = Some(Default::default());
        assert!(configured(&cfg, "web").is_none());
        cfg.runtime_profiles
            .get_mut("fixture")
            .unwrap()
            .effort_routing = None;
        cfg.query_classification.enabled = true;
        assert_eq!(configured(&cfg, "web"), Some("openai.configured"));
        cfg.model_routes.push(hint());
        assert!(configured(&cfg, "web").is_none());
        cfg.query_classification.enabled = false;
        cfg.runtime_profiles
            .get_mut("fixture")
            .unwrap()
            .auto_classify = Some(Default::default());
        assert!(configured(&cfg, "web").is_none());
    }

    // Installed provider deliberately differs from the agent's configured default.
    fn builder() -> AgentBuilder {
        Agent::builder()
            .agent_alias("web".into())
            .model_provider(Box::new(OllamaModelProvider::builder("installed").build()))
            .model_provider_name("ollama.installed".into())
            .model_name("fixture-local".into())
            .tools(ScopedToolRegistry::from_raw_for_test(vec![]))
            .exclude_memory(true)
            .observer(Arc::new(NoopObserver))
            .tool_dispatcher(Box::new(NativeToolDispatcher))
    }

    fn with_generation(builder: AgentBuilder, config: Arc<Config>) -> Agent {
        builder
            .provider_switch_config(zeroclaw_runtime::agent::agent::ProviderSwitchConfig {
                config: Some(config),
                ..Default::default()
            })
            .build()
            .unwrap()
    }

    #[test]
    fn warm_route_uses_only_the_installed_native_selection() {
        let mut cfg = config();
        cfg.model_routes.push(hint());
        assert_eq!(configured(&cfg, "web"), Some("openai.configured"));
        let cfg = Arc::new(cfg);
        assert!(installed(&builder().build().unwrap()).is_none());
        let mut agent = with_generation(builder(), cfg.clone());
        let (generation, route) = installed(&agent).unwrap();
        assert!(std::ptr::eq(generation, cfg.as_ref()));
        assert_eq!(route, "ollama.installed");
        for model in [
            "",
            " ",
            " hint:reasoning ",
            "hint:reasoning",
            "hint:unknown",
        ] {
            agent.set_model_name(model.into());
            assert!(installed(&agent).is_none());
        }
        let agent = with_generation(builder().model_provider_name(String::new()), cfg.clone());
        assert!(installed(&agent).is_none());

        let supplied = with_generation(
            builder().supplied_capabilities(BoundCapabilities {
                capabilities: RuntimeCapabilities::config_backed_with_observer(Arc::new(
                    NoopObserver,
                )),
                principal: None,
            }),
            cfg,
        );
        assert!(installed(&supplied).is_none());
    }

    #[test]
    fn warm_route_uses_installed_effort_and_classification_settings() {
        let mut cfg = config();
        cfg.model_routes.push(hint());
        cfg.runtime_profiles
            .get_mut("fixture")
            .unwrap()
            .effort_routing = Some(Default::default());
        let cfg = Arc::new(cfg);
        let mut agent = with_generation(builder(), cfg.clone());
        assert!(installed(&agent).is_none());
        agent.disable_automatic_model_routing();
        assert_eq!(installed(&agent).unwrap().1, "ollama.installed");

        let mut auto = AliasedAgentConfig::default();
        auto.resolved.auto_classify = Some(Default::default());
        for classifier in [
            builder().config(auto),
            builder().classification_config(QueryClassificationConfig {
                enabled: true,
                ..Default::default()
            }),
        ] {
            let mut agent = with_generation(classifier, cfg.clone());
            agent.disable_automatic_model_routing();
            assert!(installed(&agent).is_none());
        }
    }

    fn summary(provider_ref: &str, model: Option<&str>, prompt_routed: bool) -> ActiveRouteSummary {
        ActiveRouteSummary {
            primary_provider_ref: Some(provider_ref.into()),
            primary_model: model.map(str::to_owned),
            prompt_routed,
        }
    }

    #[test]
    fn active_route_configured_reports_fixed_and_prompt_routed_primaries() {
        let mut cfg = config();
        let fixed = summary("openai.configured", Some("fixture-model"), false);
        // Fixed metered, then fixed native Codex: the summary names the same
        // primary either way; only the Codex flag differs.
        assert_eq!(active_route_configured(&cfg, "web"), fixed);
        let mut providers = serde_json::to_value(&cfg.providers).unwrap();
        providers["connections"]["primary"]["auth"] = serde_json::json!({"mode":"codex"});
        cfg.providers = serde_json::from_value(providers).unwrap();
        assert_eq!(active_route_configured(&cfg, "web"), fixed);
        assert!(supports_configured(&cfg, "web"));

        let mut effort = cfg.clone();
        effort
            .runtime_profiles
            .get_mut("fixture")
            .unwrap()
            .effort_routing = Some(Default::default());
        assert_eq!(
            active_route_configured(&effort, "web"),
            summary("openai.configured", Some("fixture-model"), true)
        );

        let mut classified = cfg.clone();
        classified.model_routes.push(hint());
        classified
            .runtime_profiles
            .get_mut("fixture")
            .unwrap()
            .auto_classify = Some(Default::default());
        assert_eq!(
            active_route_configured(&classified, "web"),
            summary("openai.configured", Some("fixture-model"), true)
        );

        for (model, prompt_routed) in [(Some("hint:reasoning"), true), (None, false)] {
            let mut providers = serde_json::to_value(&cfg.providers).unwrap();
            providers["models"]["openai.configured"]["model"] = serde_json::json!(model);
            cfg.providers = serde_json::from_value(providers).unwrap();
            assert_eq!(
                active_route_configured(&cfg, "web"),
                summary("openai.configured", None, prompt_routed)
            );
        }

        assert_eq!(
            active_route_configured(&cfg, "missing"),
            ActiveRouteSummary::default()
        );
    }

    #[test]
    fn active_route_installed_reports_the_installed_selection() {
        let mut cfg = config();
        cfg.model_routes.push(hint());
        let agent = builder().build().unwrap();
        assert_eq!(
            active_route_installed(&agent),
            ActiveRouteSummary::default(),
            "no config generation, nothing to classify against"
        );
        let mut agent = with_generation(builder(), Arc::new(cfg.clone()));
        assert_eq!(
            active_route_installed(&agent),
            summary("ollama.installed", Some("fixture-local"), false)
        );
        agent.set_model_name("hint:reasoning".into());
        assert_eq!(
            active_route_installed(&agent),
            summary("ollama.installed", None, true)
        );

        cfg.runtime_profiles
            .get_mut("fixture")
            .unwrap()
            .effort_routing = Some(Default::default());
        let effort = with_generation(builder(), Arc::new(cfg.clone()));
        assert_eq!(
            active_route_installed(&effort),
            summary("ollama.installed", Some("fixture-local"), true)
        );

        let mut auto = AliasedAgentConfig::default();
        auto.resolved.auto_classify = Some(Default::default());
        let mut classified = with_generation(builder().config(auto), Arc::new(cfg));
        classified.disable_automatic_model_routing();
        assert_eq!(
            active_route_installed(&classified),
            summary("ollama.installed", Some("fixture-local"), true)
        );
    }

    #[test]
    fn supports_helpers_require_a_fixed_native_codex_route() {
        let mut cfg = config();
        assert!(!supports_configured(&cfg, "web"));
        let mut providers = serde_json::to_value(&cfg.providers).unwrap();
        providers["connections"]["primary"]["auth"] = serde_json::json!({"mode":"codex"});
        cfg.providers = serde_json::from_value(providers).unwrap();
        assert!(supports_configured(&cfg, "web"));

        let cfg = Arc::new(cfg);
        let ollama = with_generation(builder(), cfg.clone());
        assert!(!supports_installed(&ollama));

        let codex = || builder().model_provider_name("openai.configured".into());
        assert!(supports_installed(&with_generation(codex(), cfg.clone())));

        let mut prompt_routed = cfg.as_ref().clone();
        prompt_routed
            .runtime_profiles
            .get_mut("fixture")
            .unwrap()
            .effort_routing = Some(Default::default());
        assert!(!supports_configured(&prompt_routed, "web"));

        let prompt_routed_agent = with_generation(codex(), Arc::new(prompt_routed));
        assert!(!supports_installed(&prompt_routed_agent));

        let mut auto_cfg = AliasedAgentConfig::default();
        auto_cfg.resolved.auto_classify = Some(Default::default());
        let mut routed_cfg = cfg.as_ref().clone();
        routed_cfg.model_routes.push(hint());
        let auto_agent = with_generation(codex().config(auto_cfg), Arc::new(routed_cfg));
        assert!(!supports_installed(&auto_agent));

        let mut custom_uri = cfg.as_ref().clone();
        let mut providers = serde_json::to_value(&custom_uri.providers).unwrap();
        providers["connections"]["primary"]["uri"] = serde_json::json!("https://proxy.example/v1");
        custom_uri.providers = serde_json::from_value(providers).unwrap();
        let custom_uri_agent = with_generation(codex(), Arc::new(custom_uri));
        assert!(!supports_installed(&custom_uri_agent));
    }
}
