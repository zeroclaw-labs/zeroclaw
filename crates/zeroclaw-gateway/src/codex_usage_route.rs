//! Select a primary route for an operator's idle chat socket. Never infer a
//! serving/fallback route, or substitute the configured default for an Agent.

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

/// A warm socket uses the installed provider and the generation it belongs to.
pub(super) fn installed(agent: &Agent) -> Option<(&Config, &str)> {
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
    is_fixed_primary(
        config,
        route.model,
        route.automatic_model_routing && effort,
        route.query_classification_enabled || route.runtime.auto_classify.is_some(),
    )
    .then_some((config, route.model_provider))
}

/// On a cold socket there is no Agent or session override to consult.
pub(super) fn configured<'a>(config: &'a Config, alias: &str) -> Option<&'a str> {
    let agent = config.agent(alias).filter(|agent| agent.enabled)?;
    let (_, _, provider) = config.resolved_model_provider_for_agent(alias)?;
    let model = provider.model.as_deref()?;
    let runtime = config.runtime_profile_for_agent(alias);
    is_fixed_primary(
        config,
        model,
        runtime.is_some_and(|profile| profile.effort_routing.is_some()),
        runtime.is_some_and(|profile| profile.auto_classify.is_some())
            || config.query_classification.enabled,
    )
    .then_some(agent.model_provider.as_str())
}

fn is_fixed_primary(config: &Config, model: &str, effort: bool, classify: bool) -> bool {
    let model = model.trim();
    !model.is_empty()
        && !(effort || model.starts_with("hint:") || (classify && !config.model_routes.is_empty()))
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
        let mut config = Config::default();
        config
            .providers
            .models
            .ensure("openai", "configured")
            .unwrap()
            .model = Some("fixture-model".into());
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
            model_provider: "openai.configured".into(),
            model: "other-model".into(),
            ..Default::default()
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
            cfg.providers
                .models
                .openai
                .get_mut("configured")
                .unwrap()
                .base
                .model = model.map(str::to_owned);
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

    #[test]
    fn warm_route_uses_only_the_installed_native_selection() {
        let mut cfg = config();
        cfg.model_routes.push(hint());
        assert_eq!(configured(&cfg, "web"), Some("openai.configured"));
        let cfg = Arc::new(cfg);
        let mut agent = builder().build().unwrap();
        assert!(installed(&agent).is_none());
        agent.set_config_generation(cfg.clone());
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
        agent.set_model_name("fixture-local".into());
        agent.set_model_provider_name(String::new());
        assert!(installed(&agent).is_none());

        let mut supplied = builder()
            .supplied_capabilities(BoundCapabilities {
                capabilities: RuntimeCapabilities::config_backed_with_observer(Arc::new(
                    NoopObserver,
                )),
                principal: None,
            })
            .build()
            .unwrap();
        supplied.set_config_generation(cfg);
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
        let mut agent = builder().build().unwrap();
        agent.set_config_generation(cfg.clone());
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
            let mut agent = classifier.build().unwrap();
            agent.set_config_generation(cfg.clone());
            agent.disable_automatic_model_routing();
            assert!(installed(&agent).is_none());
        }
    }

    #[test]
    fn supports_helpers_require_a_fixed_native_codex_route() {
        let mut cfg = config();
        assert!(!supports_configured(&cfg, "web"));
        cfg.providers
            .models
            .openai
            .get_mut("configured")
            .unwrap()
            .base
            .requires_openai_auth = true;
        assert!(supports_configured(&cfg, "web"));

        let cfg = Arc::new(cfg);
        let mut ollama = builder().build().unwrap();
        ollama.set_config_generation(cfg.clone());
        assert!(!supports_installed(&ollama));

        ollama.set_model_provider_name("openai.configured".into());
        assert!(supports_installed(&ollama));

        let mut prompt_routed = cfg.as_ref().clone();
        prompt_routed
            .runtime_profiles
            .get_mut("fixture")
            .unwrap()
            .effort_routing = Some(Default::default());
        assert!(!supports_configured(&prompt_routed, "web"));

        let mut prompt_routed_agent = builder().build().unwrap();
        prompt_routed_agent.set_config_generation(Arc::new(prompt_routed));
        prompt_routed_agent.set_model_provider_name("openai.configured".into());
        assert!(!supports_installed(&prompt_routed_agent));

        let mut auto_cfg = AliasedAgentConfig::default();
        auto_cfg.resolved.auto_classify = Some(Default::default());
        let mut routed_cfg = cfg.as_ref().clone();
        routed_cfg.model_routes.push(hint());
        let mut auto_agent = builder().config(auto_cfg).build().unwrap();
        auto_agent.set_config_generation(Arc::new(routed_cfg));
        auto_agent.set_model_provider_name("openai.configured".into());
        assert!(!supports_installed(&auto_agent));

        let mut custom_uri = cfg.as_ref().clone();
        custom_uri
            .providers
            .models
            .openai
            .get_mut("configured")
            .unwrap()
            .base
            .uri = Some("https://proxy.example/v1".into());
        let mut custom_uri_agent = builder().build().unwrap();
        custom_uri_agent.set_config_generation(Arc::new(custom_uri));
        custom_uri_agent.set_model_provider_name("openai.configured".into());
        assert!(!supports_installed(&custom_uri_agent));
    }
}
