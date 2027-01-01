/// The provider a search is dispatched to. Names and aliases are owned by
/// `zeroclaw_config::web_search_providers`, which config validation also uses.
pub use zeroclaw_config::web_search_providers::WebSearchProvider as WebSearchProviderRoute;

/// Provider HTTP-failure status surfaced to the agent via the error message's
/// `search_status=` tag. Only the classes `classify_http_status` actually
/// produces appear here — no speculative variants (wire-or-remove).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchStatus {
    Blocked,
    Unavailable,
    ClientError,
}

impl SearchStatus {
    /// Stable lowercase tag embedded in the agent-visible error message
    /// (`search_status=<tag>`). This is an error-text tag, not a structured
    /// wire or log-attr contract — the runtime forwards the error as opaque text.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Blocked => "blocked",
            Self::Unavailable => "unavailable",
            Self::ClientError => "client_error",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WebSearchProviderResolution {
    pub route: WebSearchProviderRoute,
    pub canonical_provider: &'static str,
    pub used_fallback: bool,
}

pub const DEFAULT_WEB_SEARCH_PROVIDER: &str = WebSearchProviderRoute::DEFAULT.canonical_name();

/// Resolve a configured provider name. Config validation refuses unknown names
/// while `[web_search]` is enabled, so the fallback only covers a tool built
/// from an unvalidated name; it still routes to the default provider and says
/// so through `used_fallback`.
pub fn resolve_web_search_provider(raw_model_provider: &str) -> WebSearchProviderResolution {
    match WebSearchProviderRoute::from_config_name(raw_model_provider) {
        Some(route) => WebSearchProviderResolution {
            route,
            canonical_provider: route.canonical_name(),
            used_fallback: false,
        },
        None => WebSearchProviderResolution {
            route: WebSearchProviderRoute::DEFAULT,
            canonical_provider: DEFAULT_WEB_SEARCH_PROVIDER,
            used_fallback: true,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BRAVE_PROVIDER: &str = "brave";
    const SEARXNG_PROVIDER: &str = "searxng";
    const TAVILY_PROVIDER: &str = "tavily";
    const JINA_PROVIDER: &str = "jina";
    const BOCHA_PROVIDER: &str = "bocha";
    const ANYSEARCH_PROVIDER: &str = "anysearch";
    const SERPLY_PROVIDER: &str = "serply";
    const KEENABLE_PROVIDER: &str = "keenable";
    const FIRECRAWL_PROVIDER: &str = "firecrawl";
    const AUTOM_PROVIDER: &str = "autom";
    const SOFYA_PROVIDER: &str = "sofya";
    const SEARCHAPI_PROVIDER: &str = "searchapi";
    const TINYFISH_PROVIDER: &str = "tinyfish";

    #[test]
    fn duckduckgo_lite_requires_an_explicit_selection() {
        for name in [
            "duckduckgo-lite",
            "duckduckgo_lite",
            " DDG-Lite ",
            "ddg_lite",
        ] {
            let resolved = resolve_web_search_provider(name);
            assert_eq!(resolved.route, WebSearchProviderRoute::DuckDuckGoLite);
            assert_eq!(resolved.canonical_provider, "duckduckgo-lite");
            assert!(!resolved.used_fallback);
        }
        for name in ["", "default", "ddg", "duckduckgo"] {
            let resolved = resolve_web_search_provider(name);
            assert_eq!(resolved.route, WebSearchProviderRoute::DuckDuckGo);
            assert_eq!(resolved.canonical_provider, "duckduckgo");
            assert!(!resolved.used_fallback);
        }
    }

    #[test]
    fn resolve_aliases_to_duckduckgo() {
        let ddg_aliases = ["duckduckgo", "ddg", "duck-duck-go", "duck_duck_go"];
        for alias in ddg_aliases {
            let resolved = resolve_web_search_provider(alias);
            assert_eq!(resolved.route, WebSearchProviderRoute::DuckDuckGo);
            assert_eq!(resolved.canonical_provider, DEFAULT_WEB_SEARCH_PROVIDER);
            assert!(!resolved.used_fallback);
        }
    }

    #[test]
    fn resolve_aliases_to_brave() {
        let brave_aliases = ["brave", "brave-search", "brave_search"];
        for alias in brave_aliases {
            let resolved = resolve_web_search_provider(alias);
            assert_eq!(resolved.route, WebSearchProviderRoute::Brave);
            assert_eq!(resolved.canonical_provider, BRAVE_PROVIDER);
            assert!(!resolved.used_fallback);
        }
    }

    #[test]
    fn resolve_aliases_to_searxng() {
        let searxng_aliases = ["searxng", "searx", "searx-ng", "searx_ng"];
        for alias in searxng_aliases {
            let resolved = resolve_web_search_provider(alias);
            assert_eq!(resolved.route, WebSearchProviderRoute::SearXNG);
            assert_eq!(resolved.canonical_provider, SEARXNG_PROVIDER);
            assert!(!resolved.used_fallback);
        }
    }

    #[test]
    fn resolve_aliases_to_tavily() {
        let tavily_aliases = ["tavily", "tavily-search", "tavily_search"];
        for alias in tavily_aliases {
            let resolved = resolve_web_search_provider(alias);
            assert_eq!(resolved.route, WebSearchProviderRoute::Tavily);
            assert_eq!(resolved.canonical_provider, TAVILY_PROVIDER);
            assert!(!resolved.used_fallback);
        }
    }

    #[test]
    fn resolve_aliases_to_jina() {
        let jina_aliases = ["jina", "jina-ai", "jina_ai"];
        for alias in jina_aliases {
            let resolved = resolve_web_search_provider(alias);
            assert_eq!(resolved.route, WebSearchProviderRoute::Jina);
            assert_eq!(resolved.canonical_provider, JINA_PROVIDER);
            assert!(!resolved.used_fallback);
        }
    }

    #[test]
    fn resolve_aliases_to_bocha() {
        let bocha_aliases = [
            "bocha",
            "bochaai",
            "bocha-ai",
            "bocha_ai",
            "bocha-search",
            "bocha_search",
        ];
        for alias in bocha_aliases {
            let resolved = resolve_web_search_provider(alias);
            assert_eq!(resolved.route, WebSearchProviderRoute::Bocha);
            assert_eq!(resolved.canonical_provider, BOCHA_PROVIDER);
            assert!(!resolved.used_fallback);
        }
    }

    #[test]
    fn resolve_aliases_to_anysearch() {
        for alias in ["anysearch", "any-search", "any_search"] {
            let resolved = resolve_web_search_provider(alias);
            assert_eq!(resolved.route, WebSearchProviderRoute::AnySearch);
            assert_eq!(resolved.canonical_provider, ANYSEARCH_PROVIDER);
            assert!(!resolved.used_fallback);
        }
    }

    #[test]
    fn resolve_aliases_to_serply() {
        let serply_aliases = [
            "serply",
            "serply-search",
            "serply_search",
            "serply-io",
            "serply_io",
        ];
        for alias in serply_aliases {
            let resolved = resolve_web_search_provider(alias);
            assert_eq!(resolved.route, WebSearchProviderRoute::Serply);
            assert_eq!(resolved.canonical_provider, SERPLY_PROVIDER);
            assert!(!resolved.used_fallback);
        }
    }

    #[test]
    fn resolve_aliases_to_keenable() {
        let keenable_aliases = ["keenable", "keenable-search", "keenable_search"];
        for alias in keenable_aliases {
            let resolved = resolve_web_search_provider(alias);
            assert_eq!(resolved.route, WebSearchProviderRoute::Keenable);
            assert_eq!(resolved.canonical_provider, KEENABLE_PROVIDER);
            assert!(!resolved.used_fallback);
        }
    }

    #[test]
    fn resolves_contextdev_only_when_selected() {
        for alias in ["contextdev", " Context.dev ", "context-dev", "context_dev"] {
            let resolved = resolve_web_search_provider(alias);
            assert_eq!(resolved.route, WebSearchProviderRoute::ContextDev);
            assert_eq!(resolved.canonical_provider, "contextdev");
            assert!(!resolved.used_fallback);
        }
        assert_eq!(
            resolve_web_search_provider("default").route,
            WebSearchProviderRoute::DuckDuckGo
        );
    }

    #[test]
    fn resolves_parallel() {
        assert_eq!(
            resolve_web_search_provider("parallel").route,
            WebSearchProviderRoute::Parallel
        );
    }

    #[test]
    fn resolve_aliases_to_firecrawl() {
        let firecrawl_aliases = ["firecrawl", "firecrawl-search", "firecrawl_search"];
        for alias in firecrawl_aliases {
            let resolved = resolve_web_search_provider(alias);
            assert_eq!(resolved.route, WebSearchProviderRoute::Firecrawl);
            assert_eq!(resolved.canonical_provider, FIRECRAWL_PROVIDER);
            assert!(!resolved.used_fallback);
        }
    }

    #[test]
    fn resolve_aliases_to_specstream() {
        let specstream_aliases = [
            "specstream",
            "SpecStream",
            "specstream-search",
            "specstream_search",
        ];
        for alias in specstream_aliases {
            let resolved = resolve_web_search_provider(alias);
            assert_eq!(resolved.route, WebSearchProviderRoute::SpecStream);
            assert_eq!(resolved.canonical_provider, "specstream");
            assert!(!resolved.used_fallback);
        }
    }

    #[test]
    fn resolve_aliases_to_autom() {
        for alias in ["autom", "autom-dev", "autom_dev", " Autom "] {
            let resolved = resolve_web_search_provider(alias);
            assert_eq!(resolved.route, WebSearchProviderRoute::Autom);
            assert_eq!(resolved.canonical_provider, AUTOM_PROVIDER);
            assert!(!resolved.used_fallback);
        }
    }

    #[test]
    fn resolve_aliases_to_sofya() {
        let sofya_aliases = ["sofya", "sofya-search", "sofya_search"];
        for alias in sofya_aliases {
            let resolved = resolve_web_search_provider(alias);
            assert_eq!(resolved.route, WebSearchProviderRoute::Sofya);
            assert_eq!(resolved.canonical_provider, SOFYA_PROVIDER);
            assert!(!resolved.used_fallback);
        }
    }

    #[test]
    fn resolve_aliases_to_searchapi() {
        for alias in ["searchapi", "searchapi-io", "searchapi_io", " SearchApi "] {
            let resolved = resolve_web_search_provider(alias);
            assert_eq!(resolved.route, WebSearchProviderRoute::SearchApi);
            assert_eq!(resolved.canonical_provider, SEARCHAPI_PROVIDER);
            assert!(!resolved.used_fallback);
        }
    }

    #[test]
    fn resolve_aliases_to_tinyfish() {
        for alias in [
            "tinyfish",
            "tinyfish-search",
            "tinyfish_search",
            " TinyFish ",
        ] {
            let resolved = resolve_web_search_provider(alias);
            assert_eq!(resolved.route, WebSearchProviderRoute::TinyFish);
            assert_eq!(resolved.canonical_provider, TINYFISH_PROVIDER);
            assert!(!resolved.used_fallback);
        }
    }

    #[test]
    fn resolve_aliases_to_perplexity() {
        let perplexity_aliases = ["perplexity", "perplexity-search", "perplexity_search"];
        for alias in perplexity_aliases {
            let resolved = resolve_web_search_provider(alias);
            assert_eq!(resolved.route, WebSearchProviderRoute::Perplexity);
            assert_eq!(resolved.canonical_provider, "perplexity");
            assert!(!resolved.used_fallback);
        }
    }

    #[test]
    fn resolve_aliases_to_exa() {
        for alias in ["exa", " Exa ", "exa-search", "exa_search"] {
            let resolved = resolve_web_search_provider(alias);
            assert_eq!(resolved.route, WebSearchProviderRoute::Exa);
            assert_eq!(resolved.canonical_provider, "exa");
            assert!(!resolved.used_fallback);
        }
    }

    #[test]
    fn resolve_aliases_to_gainflow() {
        let gainflow_aliases = [
            "gainflow",
            " Gainflow ",
            "gainflow-search",
            "gainflow_search",
        ];
        for alias in gainflow_aliases {
            let resolved = resolve_web_search_provider(alias);
            assert_eq!(resolved.route, WebSearchProviderRoute::Gainflow);
            assert_eq!(resolved.canonical_provider, "gainflow");
            assert!(!resolved.used_fallback);
        }
    }

    #[test]
    fn resolve_unknown_provider_falls_back_to_default() {
        let resolved = resolve_web_search_provider("bing");
        assert_eq!(resolved.route, WebSearchProviderRoute::DuckDuckGo);
        assert_eq!(resolved.canonical_provider, DEFAULT_WEB_SEARCH_PROVIDER);
        assert!(resolved.used_fallback);

        let resolved2 = resolve_web_search_provider("searxng-plus");
        assert_eq!(resolved2.route, WebSearchProviderRoute::DuckDuckGo);
        assert_eq!(resolved2.canonical_provider, DEFAULT_WEB_SEARCH_PROVIDER);
        assert!(resolved2.used_fallback);
    }

    #[test]
    fn empty_and_default_route_to_duckduckgo_without_fallback() {
        for alias in ["", "default"] {
            let r = resolve_web_search_provider(alias);
            assert_eq!(r.route, WebSearchProviderRoute::DuckDuckGo);
            assert_eq!(r.canonical_provider, DEFAULT_WEB_SEARCH_PROVIDER);
            // An explicit empty / "default" is the configured default, not an
            // unknown-provider fallback (so it must not set used_fallback).
            assert!(!r.used_fallback);
        }
    }

    #[test]
    fn resolution_trims_whitespace_and_ignores_case() {
        let r = resolve_web_search_provider("  BRAVE  ");
        assert_eq!(r.route, WebSearchProviderRoute::Brave);
        assert!(!r.used_fallback);

        let r = resolve_web_search_provider("Tavily-Search");
        assert_eq!(r.route, WebSearchProviderRoute::Tavily);
        assert!(!r.used_fallback);
    }

    #[test]
    fn search_status_as_str_returns_stable_tags() {
        // The agent-visible error tag depends on these exact lowercase strings.
        assert_eq!(SearchStatus::Blocked.as_str(), "blocked");
        assert_eq!(SearchStatus::Unavailable.as_str(), "unavailable");
        assert_eq!(SearchStatus::ClientError.as_str(), "client_error");
    }
}
