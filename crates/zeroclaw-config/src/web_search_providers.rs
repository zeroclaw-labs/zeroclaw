//! Web search provider names accepted by `[web_search] search_provider`.
//!
//! Config validation and the `web_search` tool's dispatch both resolve names
//! here, so the set of names config accepts is exactly the set the tool can
//! route. Kept in config rather than in the tool crate so validation can use
//! it without a dependency on the tool crate.

/// A web search backend the `web_search` tool can dispatch to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WebSearchProvider {
    DuckDuckGo,
    DuckDuckGoLite,
    Brave,
    SearXNG,
    Tavily,
    Jina,
    Bocha,
    AnySearch,
    Serply,
    Keenable,
    Parallel,
    Firecrawl,
    SpecStream,
    Autom,
    Sofya,
    SearchApi,
    TinyFish,
    Perplexity,
    DeepSeek,
    ContextDev,
    Codex,
    Exa,
    Gainflow,
    AimlApi,
}

impl WebSearchProvider {
    /// Every provider, in the order the config docs list them.
    pub const ALL: [Self; 24] = [
        Self::DuckDuckGo,
        Self::DuckDuckGoLite,
        Self::Brave,
        Self::Tavily,
        Self::SearXNG,
        Self::Jina,
        Self::Bocha,
        Self::AnySearch,
        Self::Serply,
        Self::Parallel,
        Self::Keenable,
        Self::Firecrawl,
        Self::SpecStream,
        Self::Autom,
        Self::Sofya,
        Self::SearchApi,
        Self::TinyFish,
        Self::Perplexity,
        Self::DeepSeek,
        Self::ContextDev,
        Self::Codex,
        Self::Exa,
        Self::Gainflow,
        Self::AimlApi,
    ];

    /// The provider an empty or `default` setting selects.
    pub const DEFAULT: Self = Self::DuckDuckGo;

    /// The name the provider is reported under, and the one config docs use.
    pub const fn canonical_name(self) -> &'static str {
        match self {
            Self::DuckDuckGo => "duckduckgo",
            Self::DuckDuckGoLite => "duckduckgo-lite",
            Self::Brave => "brave",
            Self::SearXNG => "searxng",
            Self::Tavily => "tavily",
            Self::Jina => "jina",
            Self::Bocha => "bocha",
            Self::AnySearch => "anysearch",
            Self::Serply => "serply",
            Self::Keenable => "keenable",
            Self::Parallel => "parallel",
            Self::Firecrawl => "firecrawl",
            Self::SpecStream => "specstream",
            Self::Autom => "autom",
            Self::Sofya => "sofya",
            Self::SearchApi => "searchapi",
            Self::TinyFish => "tinyfish",
            Self::Perplexity => "perplexity",
            Self::DeepSeek => "deepseek",
            Self::ContextDev => "contextdev",
            Self::Codex => "codex",
            Self::Exa => "exa",
            Self::Gainflow => "gainflow",
            Self::AimlApi => "aimlapi",
        }
    }

    /// Resolve a configured name or alias, ignoring case and surrounding
    /// whitespace. An empty value or `default` is [`Self::DEFAULT`]. `None`
    /// means no provider answers to the name.
    pub fn from_config_name(raw: &str) -> Option<Self> {
        let normalized = raw.trim().to_ascii_lowercase();
        let provider = match normalized.as_str() {
            "" | "default" | "duckduckgo" | "ddg" | "duck-duck-go" | "duck_duck_go" => {
                Self::DuckDuckGo
            }
            "duckduckgo-lite" | "duckduckgo_lite" | "ddg-lite" | "ddg_lite" => Self::DuckDuckGoLite,
            "brave" | "brave-search" | "brave_search" => Self::Brave,
            "searxng" | "searx" | "searx-ng" | "searx_ng" => Self::SearXNG,
            "tavily" | "tavily-search" | "tavily_search" => Self::Tavily,
            "jina" | "jina-ai" | "jina_ai" => Self::Jina,
            "bocha" | "bochaai" | "bocha-ai" | "bocha_ai" | "bocha-search" | "bocha_search" => {
                Self::Bocha
            }
            "anysearch" | "any-search" | "any_search" => Self::AnySearch,
            "serply" | "serply-search" | "serply_search" | "serply-io" | "serply_io" => {
                Self::Serply
            }
            "keenable" | "keenable-search" | "keenable_search" => Self::Keenable,
            "parallel" => Self::Parallel,
            "firecrawl" | "firecrawl-search" | "firecrawl_search" => Self::Firecrawl,
            "specstream" | "specstream-search" | "specstream_search" => Self::SpecStream,
            "autom" | "autom-dev" | "autom_dev" => Self::Autom,
            "sofya" | "sofya-search" | "sofya_search" => Self::Sofya,
            "searchapi" | "searchapi-io" | "searchapi_io" => Self::SearchApi,
            "tinyfish" | "tinyfish-search" | "tinyfish_search" => Self::TinyFish,
            "perplexity" | "perplexity-search" | "perplexity_search" => Self::Perplexity,
            "deepseek" => Self::DeepSeek,
            "contextdev" | "context.dev" | "context-dev" | "context_dev" => Self::ContextDev,
            "codex" => Self::Codex,
            "exa" | "exa-search" | "exa_search" => Self::Exa,
            "gainflow" | "gainflow-search" | "gainflow_search" => Self::Gainflow,
            "aimlapi" | "aiml-api" | "aiml_api" => Self::AimlApi,
            _ => return None,
        };
        Some(provider)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_canonical_name_resolves_to_its_own_provider() {
        for provider in WebSearchProvider::ALL {
            assert_eq!(
                WebSearchProvider::from_config_name(provider.canonical_name()),
                Some(provider)
            );
        }
    }

    #[test]
    fn autom_aliases_resolve_to_autom() {
        for name in ["autom", "autom-dev", "autom_dev", " Autom "] {
            assert_eq!(
                WebSearchProvider::from_config_name(name),
                Some(WebSearchProvider::Autom),
                "{name}"
            );
        }
    }

    #[test]
    fn unknown_names_resolve_to_none() {
        for name in ["kenable", "google", "duckduckgo2", "brave search"] {
            assert_eq!(WebSearchProvider::from_config_name(name), None, "{name}");
        }
    }
}
