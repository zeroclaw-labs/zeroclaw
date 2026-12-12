use super::{
    WebSearchTool, bounded_body_search_failure, cap_provider_error, cap_result_content,
    collapse_whitespace, http_search_failure, no_results_message, render_results, results_header,
    toml_error_line, transport_search_failure,
};
use crate::helpers::response_body;
use crate::i18n::{get_required_tool_string, get_required_tool_string_with_args};
use serde_json::Value;
use std::path::Path;
use std::time::Duration;

const AUTOM_API_BASE_URL: &str = "https://api.autom.dev";

const AUTOM_API_KEY_PROP_PATH: &str = "web_search.autom_api_key";

const AUTOM_ENGINE_PROP_PATH: &str = "web_search.autom_engine";

const AUTOM_CONFIG_PARSE_ERROR_CODE: &str = "web_search.autom.config_parse_error";

/// A results page is a few tens of KiB; the cap keeps a misbehaving upstream
/// from deciding how much this long-lived process buffers.
const AUTOM_RESPONSE_LIMIT_BYTES: usize = 1024 * 1024;

/// Search engine Autom queries on the caller's behalf, chosen with
/// `[web_search] autom_engine`. Every engine answers with the same
/// `organic_results` shape, so one parser serves all of them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AutomEngine {
    Google,
    GoogleNews,
    Bing,
    Brave,
    DuckDuckGo,
    Yahoo,
}

impl AutomEngine {
    /// Accepted `autom_engine` values, in the order the error message lists them.
    const NAMES: &'static str = "google, google_news, bing, brave, duckduckgo, yahoo";

    /// `None` or a blank value selects Google. Anything else must name an
    /// engine exactly (case and `-`/`_` aside); an unknown name is an error
    /// rather than a silent fallback to another engine.
    fn parse(raw: Option<&str>) -> Option<Self> {
        let normalized = raw
            .map(|value| value.trim().to_ascii_lowercase().replace('-', "_"))
            .unwrap_or_default();
        match normalized.as_str() {
            "" | "google" => Some(Self::Google),
            "google_news" => Some(Self::GoogleNews),
            "bing" => Some(Self::Bing),
            "brave" => Some(Self::Brave),
            "duckduckgo" => Some(Self::DuckDuckGo),
            "yahoo" => Some(Self::Yahoo),
            _ => None,
        }
    }

    fn path(self) -> &'static str {
        match self {
            Self::Google => "/v1/google/search",
            Self::GoogleNews => "/v1/google/news",
            Self::Bing => "/v1/bing/search",
            Self::Brave => "/v1/brave/search",
            Self::DuckDuckGo => "/v1/duckduckgo/search",
            Self::Yahoo => "/v1/yahoo/search",
        }
    }

    /// Provider label in the results header, e.g. `(via Autom/Bing)`.
    fn label(self) -> &'static str {
        match self {
            Self::Google => "Autom/Google",
            Self::GoogleNews => "Autom/Google News",
            Self::Bing => "Autom/Bing",
            Self::Brave => "Autom/Brave",
            Self::DuckDuckGo => "Autom/DuckDuckGo",
            Self::Yahoo => "Autom/Yahoo",
        }
    }
}

impl WebSearchTool {
    /// Read the Autom credential override state out of a loaded `Config`.
    ///
    /// `Some(_)` when the config loader applied
    /// `ZEROCLAW_web_search__autom_api_key` to the in-memory `Config` (the
    /// inner value is the effective credential, `None` for a blank override),
    /// and `None` when no override is active, in which case the tool keeps
    /// resolving `[web_search] autom_api_key` from `config.toml` at use time.
    pub fn autom_api_key_override(
        config: &zeroclaw_config::schema::Config,
    ) -> Option<Option<String>> {
        config
            .prop_is_env_overridden(AUTOM_API_KEY_PROP_PATH)
            .then(|| config.web_search.autom_api_key.clone())
    }

    /// Record the schema-mirror env override state for the Autom key. The
    /// runtime factory passes `Self::autom_api_key_override(config)`.
    pub fn with_autom_api_key_override(mut self, override_key: Option<Option<String>>) -> Self {
        self.autom_api_key_override = override_key.map(|key| key.filter(|value| !value.is_empty()));
        self
    }

    /// Read the Autom engine override state out of a loaded `Config`, with
    /// the same states as [`Self::autom_api_key_override`]: `Some(_)` only
    /// when the loader applied `ZEROCLAW_web_search__autom_engine`, `None`
    /// when `[web_search] autom_engine` is resolved from `config.toml` at use
    /// time.
    pub fn autom_engine_override(
        config: &zeroclaw_config::schema::Config,
    ) -> Option<Option<String>> {
        config
            .prop_is_env_overridden(AUTOM_ENGINE_PROP_PATH)
            .then(|| config.web_search.autom_engine.clone())
    }

    /// Record the schema-mirror env override state for the Autom engine. The
    /// runtime factory passes `Self::autom_engine_override(config)`.
    pub fn with_autom_engine_override(mut self, override_engine: Option<Option<String>>) -> Self {
        self.autom_engine_override = override_engine;
        self
    }

    fn autom_api_key_not_configured(source: &'static str) -> anyhow::Error {
        ::zeroclaw_log::record!(
            ERROR,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                .with_attrs(::serde_json::json!({"search_provider": "autom", "source": source})),
            "web_search: Autom API key not configured"
        );
        anyhow::Error::msg(get_required_tool_string(
            "tool-web-search-tool-error-autom-api-key-not-configured",
        ))
    }

    /// Resolve the engine and key for one search from their canonical
    /// sources. Neither is snapshotted: `config.toml` is read once per call
    /// unless env overrides cover both settings, so an accepted config edit
    /// (engine switch, key rotation or removal) applies to the next search
    /// on the same tool instance. An unknown engine fails before the key is
    /// checked.
    fn resolve_autom_request(&self) -> anyhow::Result<(AutomEngine, String)> {
        let config =
            if self.autom_api_key_override.is_some() && self.autom_engine_override.is_some() {
                None
            } else {
                self.load_autom_config()?
            };
        let engine = self.resolve_autom_engine(config.as_ref())?;
        let api_key = self.resolve_autom_api_key(config.as_ref())?;
        Ok((engine, api_key))
    }

    /// Read and parse `config.toml`; `None` when the tool has no config path.
    fn load_autom_config(&self) -> anyhow::Result<Option<zeroclaw_config::schema::Config>> {
        if self.config_path.as_os_str().is_empty() {
            return Ok(None);
        }

        let contents = std::fs::read_to_string(&self.config_path).map_err(|e| {
            ::zeroclaw_log::record!(
                ERROR,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({
                        "path": self.config_path.display().to_string(),
                        "search_provider": "autom",
                        "error": format!("{}", e),
                    })),
                "web_search: failed to read config for Autom"
            );
            let path = self.config_path.display().to_string();
            let error = e.to_string();
            anyhow::Error::msg(get_required_tool_string_with_args(
                "tool-web-search-tool-error-autom-config-read",
                &[("path", &path), ("error", &error)],
            ))
        })?;

        // Through the loader, as the daemon reads the file. The parser's
        // message quotes the offending line, which may be the credential
        // itself, so only a stable code and the line number leave this
        // function.
        let config =
            crate::config_file::parse_for_section(&contents, "web_search").map_err(|e| {
                let line = crate::config_file::toml_error(&e)
                    .and_then(|parse_error| toml_error_line(&contents, parse_error));
                ::zeroclaw_log::record!(
                    ERROR,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(autom_config_parse_attrs(&self.config_path, line)),
                    "web_search: failed to parse config for Autom"
                );
                let path = self.config_path.display().to_string();
                let location = line.map_or_else(String::new, |line| {
                    let line = line.to_string();
                    get_required_tool_string_with_args(
                        "tool-web-search-tool-error-autom-config-parse-line",
                        &[("line", &line)],
                    )
                });
                anyhow::Error::msg(get_required_tool_string_with_args(
                    "tool-web-search-tool-error-autom-config-parse",
                    &[
                        ("path", &path),
                        ("error_code", AUTOM_CONFIG_PARSE_ERROR_CODE),
                        ("location", &location),
                    ],
                ))
            })?;
        Ok(Some(config))
    }

    /// Resolve the Autom API key from `[web_search] autom_api_key`.
    ///
    /// Same contract as the Serply and Firecrawl keys: no boot-time snapshot,
    /// the config field is re-read (and decrypted) on every call, an active
    /// env override wins outright, and a blank override means "not
    /// configured" rather than falling back to the on-disk value.
    fn resolve_autom_api_key(
        &self,
        config: Option<&zeroclaw_config::schema::Config>,
    ) -> anyhow::Result<String> {
        if let Some(override_key) = &self.autom_api_key_override {
            return override_key
                .clone()
                .ok_or_else(|| Self::autom_api_key_not_configured("env_override"));
        }

        let raw_key = config
            .and_then(|config| config.web_search.autom_api_key.clone())
            .filter(|k| !k.is_empty())
            .ok_or_else(|| Self::autom_api_key_not_configured("config"))?;

        if zeroclaw_config::secrets::SecretStore::is_encrypted(&raw_key) {
            let zeroclaw_dir = self.config_path.parent().unwrap_or_else(|| Path::new("."));
            let store =
                zeroclaw_config::secrets::SecretStore::new(zeroclaw_dir, self.secrets_encrypt);
            let plaintext = store.decrypt(&raw_key)?;
            if plaintext.is_empty() {
                return Err(anyhow::Error::msg(get_required_tool_string(
                    "tool-web-search-tool-error-autom-api-key-decrypted-empty",
                )));
            }
            Ok(plaintext)
        } else {
            Ok(raw_key)
        }
    }

    /// Resolve `[web_search] autom_engine`: an active env override wins,
    /// otherwise the value in `config.toml` at use time. A missing or blank
    /// value selects Google; an unknown name is an error.
    fn resolve_autom_engine(
        &self,
        config: Option<&zeroclaw_config::schema::Config>,
    ) -> anyhow::Result<AutomEngine> {
        let raw = match &self.autom_engine_override {
            Some(engine) => engine.clone(),
            None => config.and_then(|config| config.web_search.autom_engine.clone()),
        };
        AutomEngine::parse(raw.as_deref()).ok_or_else(|| {
            let engine = cap_provider_error(raw.as_deref().unwrap_or_default());
            anyhow::Error::msg(get_required_tool_string_with_args(
                "tool-web-search-tool-error-autom-unknown-engine",
                &[("engine", &engine), ("engines", AutomEngine::NAMES)],
            ))
        })
    }

    /// Redirects are disabled so the keyed request is never replayed to an
    /// origin a response names; a redirect surfaces as its own status.
    fn autom_client(&self) -> reqwest::Result<reqwest::Client> {
        let builder = reqwest::Client::builder()
            .timeout(Duration::from_secs(self.timeout_secs))
            .redirect(reqwest::redirect::Policy::none());
        zeroclaw_config::schema::apply_runtime_proxy_to_builder(builder, "tool.web_search").build()
    }

    pub(super) async fn search_autom(&self, query: &str) -> anyhow::Result<String> {
        let client = self.autom_client()?;
        self.search_autom_with_client(&client, AUTOM_API_BASE_URL, query)
            .await
    }

    /// Inner Autom request, parameterized on the HTTP client and base URL so
    /// tests can point it at a mock server.
    async fn search_autom_with_client(
        &self,
        client: &reqwest::Client,
        base_url: &str,
        query: &str,
    ) -> anyhow::Result<String> {
        let (engine, api_key) = self.resolve_autom_request()?;

        // Only the query is sent. Every engine serves about ten results on its
        // first page, which covers `max_results` (clamped to 1..=10); paging
        // and locale parameters differ per engine and are left at their
        // defaults.
        let response = client
            .get(format!("{base_url}{}", engine.path()))
            .query(&[("query", query)])
            .header("x-api-key", &api_key)
            .header("Accept", "application/json")
            .send()
            .await
            .map_err(|err| transport_search_failure("autom", "request", &err))?;

        let status = response.status();
        if !status.is_success() {
            return Err(http_search_failure("autom", status));
        }

        let body = response_body::read_bounded(response, Some(AUTOM_RESPONSE_LIMIT_BYTES))
            .await
            .map_err(|err| match err.downcast_ref::<reqwest::Error>() {
                Some(err) => transport_search_failure("autom", "response", err),
                None => bounded_body_search_failure("autom", "body"),
            })?;
        if body.overflowed {
            return Err(bounded_body_search_failure("autom", "oversized"));
        }
        let json: Value = serde_json::from_slice(&body.bytes)
            .map_err(|_| bounded_body_search_failure("autom", "decode"))?;
        self.parse_autom_results(&json, query, engine)
    }

    fn parse_autom_results(
        &self,
        json: &Value,
        query: &str,
        engine: AutomEngine,
    ) -> anyhow::Result<String> {
        if !json.is_object() {
            return Err(autom_invalid_response());
        }

        // Autom reports failures as `{"error": "..."}`, normally with a
        // non-2xx status; one on a 2xx is still a failure.
        if let Some(message) = json.get("error").and_then(Value::as_str) {
            let message = cap_provider_error(&collapse_whitespace(message));
            return Err(anyhow::Error::msg(get_required_tool_string_with_args(
                "tool-web-search-tool-error-autom-api",
                &[("message", &message)],
            )));
        }

        let results = match json.get("organic_results") {
            Some(Value::Array(results)) => results,
            Some(_) => return Err(autom_invalid_response()),
            // A page with only answer boxes or a knowledge graph carries no
            // organic results: that is "no results", not a failure.
            None => return Ok(no_results_message(query)),
        };

        // Provider text can carry line breaks that would split a block or fake
        // a numbered line. Entries without a link are of no use to the agent.
        let results_with_link = results.iter().filter_map(|result| {
            let field = |name: &str| {
                result
                    .get(name)
                    .and_then(Value::as_str)
                    .map(collapse_whitespace)
                    .unwrap_or_default()
            };
            let link = field("link");
            (!link.is_empty()).then(|| (field("title"), link, field("snippet"), field("date")))
        });

        let mut blocks: Vec<Vec<String>> = Vec::new();
        for (i, (title, link, snippet, date)) in
            results_with_link.take(self.max_results).enumerate()
        {
            let title = if title.is_empty() {
                get_required_tool_string("tool-web-search-tool-autom-no-title")
            } else {
                cap_result_content(&title)
            };
            let mut block = vec![format!("{}. {}", i + 1, title), format!("   {}", link)];
            if !snippet.is_empty() {
                block.push(format!("   {}", cap_result_content(&snippet)));
            }
            // News results carry a publication date; web results usually do not.
            if !date.is_empty() {
                block.push(format!("   {}", cap_result_content(&date)));
            }
            blocks.push(block);
        }

        if blocks.is_empty() {
            return Ok(no_results_message(query));
        }

        Ok(render_results(
            results_header(query, engine.label()),
            blocks,
        ))
    }
}

#[cfg(test)]
impl WebSearchTool {
    /// `<engine label>:<key>` as one Autom search would resolve them, for the
    /// re-read tests the providers share in the parent module.
    pub(super) fn resolve_autom_engine_and_key(&self) -> anyhow::Result<String> {
        self.resolve_autom_request()
            .map(|(engine, key)| format!("{}:{key}", engine.label()))
    }
}

fn autom_invalid_response() -> anyhow::Error {
    ::zeroclaw_log::record!(
        ERROR,
        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
            .with_attrs(::serde_json::json!({"search_provider": "autom"})),
        "web_search: invalid Autom response"
    );
    anyhow::Error::msg(get_required_tool_string(
        "tool-web-search-tool-error-autom-invalid-response",
    ))
}

fn autom_config_parse_attrs(config_path: &Path, line: Option<usize>) -> Value {
    serde_json::json!({
        "path": config_path.display().to_string(),
        "search_provider": "autom",
        "error_code": AUTOM_CONFIG_PARSE_ERROR_CODE,
        "line": line,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::web_search_tool::MAX_PROVIDER_ERROR_CHARS;
    use serde_json::json;
    use std::path::PathBuf;
    use wiremock::matchers::{header, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};
    use zeroclaw_api::tool::Tool;

    fn autom_tool(config_path: PathBuf, secrets_encrypt: bool) -> WebSearchTool {
        WebSearchTool::new_with_config(
            "autom".to_string(),
            None,
            None,
            None,
            None,
            5,
            15,
            config_path,
            secrets_encrypt,
        )
    }

    fn autom_tool_with_key(api_key: &str) -> (tempfile::TempDir, WebSearchTool) {
        let tmp = tempfile::tempdir().unwrap();
        let config_path = tmp.path().join("config.toml");
        std::fs::write(
            &config_path,
            format!("[web_search]\nautom_api_key = \"{api_key}\"\n"),
        )
        .unwrap();
        let tool = autom_tool(config_path, false);
        (tmp, tool)
    }

    fn autom_tool_with_engine(api_key: &str, engine: &str) -> (tempfile::TempDir, WebSearchTool) {
        let tmp = tempfile::tempdir().unwrap();
        let config_path = tmp.path().join("config.toml");
        std::fs::write(
            &config_path,
            format!("[web_search]\nautom_api_key = \"{api_key}\"\nautom_engine = \"{engine}\"\n"),
        )
        .unwrap();
        let tool = autom_tool(config_path, false);
        (tmp, tool)
    }

    fn resolved_key(tool: &WebSearchTool) -> anyhow::Result<String> {
        tool.resolve_autom_request().map(|(_, key)| key)
    }

    fn test_client() -> reqwest::Client {
        reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(15))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("client builder should succeed without a proxy")
    }

    async fn search_mock(server: &MockServer, tool: &WebSearchTool) -> anyhow::Result<String> {
        tool.search_autom_with_client(&test_client(), &server.uri(), "what is rust")
            .await
    }

    async fn mock_answer(status: u16, body: Value) -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/google/search"))
            .respond_with(ResponseTemplate::new(status).set_body_json(body))
            .mount(&server)
            .await;
        server
    }

    #[test]
    fn override_follows_the_loader_override_state() {
        let mut config = zeroclaw_config::schema::Config::default();

        config.web_search.autom_api_key = Some("stored-key".to_string());
        assert_eq!(WebSearchTool::autom_api_key_override(&config), None);

        config.web_search.autom_api_key = Some("env-key".to_string());
        config
            .env_overridden_paths
            .insert(AUTOM_API_KEY_PROP_PATH.to_string());
        assert_eq!(
            WebSearchTool::autom_api_key_override(&config),
            Some(Some("env-key".to_string()))
        );

        config.web_search.autom_api_key = None;
        assert_eq!(WebSearchTool::autom_api_key_override(&config), Some(None));
    }

    #[test]
    fn engine_names_parse_and_unknown_names_are_rejected() {
        for (raw, expected) in [
            (None, AutomEngine::Google),
            (Some(""), AutomEngine::Google),
            (Some(" Google "), AutomEngine::Google),
            (Some("google_news"), AutomEngine::GoogleNews),
            (Some("google-news"), AutomEngine::GoogleNews),
            (Some("BING"), AutomEngine::Bing),
            (Some("brave"), AutomEngine::Brave),
            (Some("duckduckgo"), AutomEngine::DuckDuckGo),
            (Some("yahoo"), AutomEngine::Yahoo),
        ] {
            assert_eq!(AutomEngine::parse(raw), Some(expected), "{raw:?}");
        }
        for raw in ["baidu", "google news", "ddg"] {
            assert_eq!(AutomEngine::parse(Some(raw)), None, "{raw}");
        }
    }

    #[tokio::test]
    async fn unknown_engine_fails_before_any_request() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .expect(0)
            .mount(&server)
            .await;
        let (_tmp, tool) = autom_tool_with_engine("k", "baidu");
        let msg = search_mock(&server, &tool).await.unwrap_err().to_string();
        assert!(msg.contains("Unknown Autom engine 'baidu'"), "{msg}");
        assert!(msg.contains(AutomEngine::NAMES), "{msg}");
    }

    #[tokio::test]
    async fn execute_without_api_key_fails_before_any_request() {
        let tmp = tempfile::tempdir().unwrap();
        let config_path = tmp.path().join("config.toml");
        std::fs::write(&config_path, "[web_search]\n").unwrap();
        let tool = autom_tool(config_path, false);
        let err = tool
            .execute(json!({"query": "test"}))
            .await
            .expect_err("a missing key must fail the search");
        assert!(
            err.to_string().contains("Autom API key not configured"),
            "{err}"
        );
    }

    #[test]
    fn resolve_without_config_path_is_not_configured() {
        let tool = WebSearchTool::new("autom".to_string(), None, None, 5, 15);
        let err = resolved_key(&tool).unwrap_err().to_string();
        assert!(err.contains("Autom API key not configured"), "{err}");
    }

    #[test]
    fn resolve_decrypts_encrypted_key() {
        let tmp = tempfile::TempDir::new().unwrap();
        let store = zeroclaw_config::secrets::SecretStore::new(tmp.path(), true);
        let encrypted = store.encrypt("autom-secret-key").unwrap();
        let config_path = tmp.path().join("config.toml");
        std::fs::write(
            &config_path,
            format!("[web_search]\nautom_api_key = \"{encrypted}\"\n"),
        )
        .unwrap();
        let tool = autom_tool(config_path, true);
        assert_eq!(resolved_key(&tool).unwrap(), "autom-secret-key");
    }

    #[test]
    fn resolve_tracks_rotation_and_removal() {
        let (tmp, tool) = autom_tool_with_key("initial-key");
        let config_path = tmp.path().join("config.toml");
        assert_eq!(resolved_key(&tool).unwrap(), "initial-key");

        std::fs::write(
            &config_path,
            "[web_search]\nautom_api_key = \"rotated-key\"\n",
        )
        .unwrap();
        assert_eq!(resolved_key(&tool).unwrap(), "rotated-key");

        std::fs::write(&config_path, "[web_search]\n").unwrap();
        let err = resolved_key(&tool).unwrap_err().to_string();
        assert!(err.contains("Autom API key not configured"), "{err}");
    }

    #[test]
    fn env_override_wins_and_blank_override_does_not_fall_back_to_disk() {
        let (tmp, tool) = autom_tool_with_key("stored-key");
        let config_path = tmp.path().join("config.toml");
        let tool = tool.with_autom_api_key_override(Some(Some("env-key".to_string())));
        assert_eq!(resolved_key(&tool).unwrap(), "env-key");

        for blank in [None, Some(String::new())] {
            let tool =
                autom_tool(config_path.clone(), false).with_autom_api_key_override(Some(blank));
            let err = resolved_key(&tool).unwrap_err().to_string();
            assert!(err.contains("Autom API key not configured"), "{err}");
        }
    }

    #[test]
    fn engine_override_follows_the_loader_override_state() {
        let mut config = zeroclaw_config::schema::Config::default();

        config.web_search.autom_engine = Some("bing".to_string());
        assert_eq!(WebSearchTool::autom_engine_override(&config), None);

        config
            .env_overridden_paths
            .insert(AUTOM_ENGINE_PROP_PATH.to_string());
        assert_eq!(
            WebSearchTool::autom_engine_override(&config),
            Some(Some("bing".to_string()))
        );
    }

    /// A config edit accepted while the tool registry is retained (the
    /// incremental runtime refresh path) reaches the next search on the same
    /// tool instance: switching engines, and recovering from an invalid one.
    #[tokio::test]
    async fn engine_edit_applies_to_the_same_tool_instance() {
        let server = MockServer::start().await;
        for engine_path in ["/v1/google/search", "/v1/bing/search", "/v1/brave/search"] {
            Mock::given(method("GET"))
                .and(path(engine_path))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "organic_results": [
                        {"title": "Result", "link": "https://example.com/", "snippet": "text"}
                    ]
                })))
                .expect(1)
                .mount(&server)
                .await;
        }

        let (tmp, tool) = autom_tool_with_key("k");
        let config_path = tmp.path().join("config.toml");
        let result = search_mock(&server, &tool).await.unwrap();
        assert!(result.contains("(via Autom/Google)"), "{result}");

        std::fs::write(
            &config_path,
            "[web_search]\nautom_api_key = \"k\"\nautom_engine = \"bing\"\n",
        )
        .unwrap();
        let result = search_mock(&server, &tool).await.unwrap();
        assert!(result.contains("(via Autom/Bing)"), "{result}");

        std::fs::write(
            &config_path,
            "[web_search]\nautom_api_key = \"k\"\nautom_engine = \"baidu\"\n",
        )
        .unwrap();
        let err = search_mock(&server, &tool).await.unwrap_err().to_string();
        assert!(err.contains("Unknown Autom engine 'baidu'"), "{err}");

        std::fs::write(
            &config_path,
            "[web_search]\nautom_api_key = \"k\"\nautom_engine = \"brave\"\n",
        )
        .unwrap();
        let result = search_mock(&server, &tool).await.unwrap();
        assert!(result.contains("(via Autom/Brave)"), "{result}");
    }

    #[test]
    fn engine_env_override_wins_over_disk() {
        let (_tmp, tool) = autom_tool_with_engine("k", "bing");
        let (engine, _) = tool.resolve_autom_request().unwrap();
        assert_eq!(engine, AutomEngine::Bing);

        let tool = tool.with_autom_engine_override(Some(Some("yahoo".to_string())));
        let (engine, _) = tool.resolve_autom_request().unwrap();
        assert_eq!(engine, AutomEngine::Yahoo);

        // A blank override selects Google rather than the on-disk engine.
        let tool = tool.with_autom_engine_override(Some(None));
        let (engine, _) = tool.resolve_autom_request().unwrap();
        assert_eq!(engine, AutomEngine::Google);
    }

    #[tokio::test]
    async fn config_parse_failure_withholds_the_offending_line() {
        const SECRET: &str = "autom-7f3a9c2e-DISTINCTIVE-5b8d1e0f";

        let tmp = tempfile::tempdir().unwrap();
        let config_path = tmp.path().join("config.toml");
        let contents = format!("[web_search]\nautom_api_key = \"{SECRET}\n");
        std::fs::write(&config_path, &contents).unwrap();

        let parse_err = toml::from_str::<zeroclaw_config::schema::Config>(&contents)
            .expect_err("an unterminated string must not parse");
        let line = toml_error_line(&contents, &parse_err);
        let attrs = autom_config_parse_attrs(&config_path, line).to_string();
        assert!(!attrs.contains(SECRET), "log attributes leak: {attrs}");

        let tool = autom_tool(config_path, false);
        let err = tool
            .execute(json!({"query": "what is rust"}))
            .await
            .expect_err("execute must surface the parse failure");
        let msg = format!("{err:#}");
        assert!(!msg.contains(SECRET), "tool error leaks: {msg}");
        assert!(msg.contains(AUTOM_CONFIG_PARSE_ERROR_CODE), "{msg}");
        assert!(msg.contains("line=2"), "{msg}");
    }

    #[tokio::test]
    async fn request_shape_and_results() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/google/search"))
            .and(query_param("query", "what is rust"))
            .and(header("x-api-key", "autom-test-key"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "search_parameters": {"query": "what is rust"},
                "organic_results": [
                    {
                        "position": 1,
                        "title": "Rust Programming Language",
                        "link": "https://www.rust-lang.org/",
                        "domain": "www.rust-lang.org",
                        "snippet": "A language empowering everyone\nto build reliable software."
                    },
                    {"position": 2, "title": "Entry without a link", "snippet": "dropped"},
                    {"position": 3, "link": "https://doc.rust-lang.org/book/"}
                ]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let (_tmp, tool) = autom_tool_with_key("autom-test-key");
        let result = search_mock(&server, &tool)
            .await
            .expect("request should succeed against the mock");
        assert_eq!(
            result,
            "Search results for: what is rust (via Autom/Google)\n\
             1. Rust Programming Language\n   https://www.rust-lang.org/\n   \
             A language empowering everyone to build reliable software.\n\
             2. No title\n   https://doc.rust-lang.org/book/"
        );

        let recorded = server.received_requests().await.unwrap();
        assert_eq!(recorded.len(), 1);
        let query = recorded[0].url.query().unwrap_or_default();
        assert_eq!(query, "query=what+is+rust");
        assert!(!query.contains("autom-test-key"), "{query}");
        assert!(recorded[0].headers.get("authorization").is_none());
    }

    #[tokio::test]
    async fn each_engine_hits_its_own_path_without_paging_or_locale() {
        for (engine, expected_path, label) in [
            ("google_news", "/v1/google/news", "Autom/Google News"),
            ("bing", "/v1/bing/search", "Autom/Bing"),
            ("brave", "/v1/brave/search", "Autom/Brave"),
            ("duckduckgo", "/v1/duckduckgo/search", "Autom/DuckDuckGo"),
            ("yahoo", "/v1/yahoo/search", "Autom/Yahoo"),
        ] {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path(expected_path))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "organic_results": [
                        {"title": "Result", "link": "https://example.com/", "snippet": "text"}
                    ]
                })))
                .expect(1)
                .mount(&server)
                .await;

            let (_tmp, tool) = autom_tool_with_engine("k", engine);
            let result = search_mock(&server, &tool).await.unwrap();
            assert!(
                result.starts_with(&format!("Search results for: what is rust (via {label})")),
                "{result}"
            );

            // Bing answers HTTP 500 to `page` and reads `cc` instead of `gl`, so
            // no engine gets paging or locale parameters.
            let recorded = server.received_requests().await.unwrap();
            let query = recorded[0].url.query().unwrap_or_default();
            assert_eq!(query, "query=what+is+rust", "{engine}");
        }
    }

    #[tokio::test]
    async fn news_results_keep_their_date_and_results_are_capped_at_max_results() {
        let organic: Vec<Value> = (1..=8)
            .map(|i| {
                json!({
                    "title": format!("Headline {i}"),
                    "link": format!("https://news.example.com/{i}"),
                    "snippet": "Story",
                    "date": "2 hours ago"
                })
            })
            .collect();
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/google/news"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"organic_results": organic})),
            )
            .mount(&server)
            .await;

        let (_tmp, tool) = autom_tool_with_engine("k", "google_news");
        let result = search_mock(&server, &tool).await.unwrap();
        assert!(
            result
                .contains("1. Headline 1\n   https://news.example.com/1\n   Story\n   2 hours ago"),
            "{result}"
        );
        assert!(result.contains("5. Headline 5"), "{result}");
        assert!(!result.contains("6. Headline 6"), "{result}");
    }

    #[tokio::test]
    async fn missing_or_empty_organic_results_is_no_results() {
        for body in [
            json!({"search_parameters": {"query": "what is rust"}}),
            json!({"organic_results": []}),
            json!({"organic_results": [{"title": "no link"}]}),
        ] {
            let server = mock_answer(200, body).await;
            let (_tmp, tool) = autom_tool_with_key("k");
            let result = search_mock(&server, &tool).await.unwrap();
            assert_eq!(result, no_results_message("what is rust"));
        }
    }

    #[tokio::test]
    async fn error_on_success_status_is_a_capped_failure() {
        let long = "x".repeat(MAX_PROVIDER_ERROR_CHARS * 2);
        let server = mock_answer(200, json!({"error": format!("Engine failure: {long}")})).await;
        let (_tmp, tool) = autom_tool_with_key("k");
        let msg = search_mock(&server, &tool).await.unwrap_err().to_string();
        assert!(
            msg.contains("Autom returned an error: Engine failure"),
            "{msg}"
        );
        assert!(!msg.contains(&long), "{msg}");
    }

    #[tokio::test]
    async fn malformed_answers_are_invalid_responses() {
        for body in [json!({"organic_results": {"title": "x"}}), json!(["x"])] {
            let server = mock_answer(200, body).await;
            let (_tmp, tool) = autom_tool_with_key("k");
            let msg = search_mock(&server, &tool).await.unwrap_err().to_string();
            assert!(msg.contains("Invalid Autom API response"), "{msg}");
        }
    }

    #[tokio::test]
    async fn http_failures_are_classified_without_the_body() {
        for (status, expected) in [
            (401_u16, "search_status=client_error, http=401"),
            (402, "search_status=client_error, http=402"),
            (429, "search_status=unavailable, http=429"),
            (500, "search_status=unavailable, http=500"),
        ] {
            let server = mock_answer(status, json!({"error": "private-body-text"})).await;
            let (_tmp, tool) = autom_tool_with_key("k");
            let msg = search_mock(&server, &tool).await.unwrap_err().to_string();
            assert!(msg.contains("autom search failed"), "{msg}");
            assert!(msg.contains(expected), "{msg}");
            assert!(!msg.contains("private-body-text"), "{msg}");
        }
    }

    #[tokio::test]
    async fn oversized_and_non_json_bodies_are_rejected_query_free() {
        let padding = "x".repeat(AUTOM_RESPONSE_LIMIT_BYTES);
        for (body, expected) in [
            (
                format!("{{\"organic_results\": [], \"padding\": \"{padding}\"}}"),
                "transport=oversized, stage=response",
            ),
            ("<html>gateway</html>".to_string(), "transport=decode"),
        ] {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .respond_with(ResponseTemplate::new(200).set_body_string(body))
                .mount(&server)
                .await;
            let (_tmp, tool) = autom_tool_with_key("k");
            let msg = format!("{:#}", search_mock(&server, &tool).await.unwrap_err());
            assert!(msg.contains(expected), "{msg}");
            assert!(!msg.contains("what is rust"), "{msg}");
        }
    }

    #[tokio::test]
    async fn connection_refused_error_is_query_free() {
        let (_tmp, tool) = autom_tool_with_key("k");
        let err = tool
            .search_autom_with_client(&test_client(), "http://127.0.0.1:1", "private-query-marker")
            .await
            .expect_err("a closed port must fail");
        let msg = format!("{err:#}");
        assert!(
            msg.starts_with("autom search failed (search_status="),
            "{msg}"
        );
        assert!(!msg.contains("private-query-marker"), "{msg}");
        assert!(!msg.contains("http://"), "{msg}");
    }

    #[tokio::test]
    async fn does_not_follow_a_redirect() {
        let target = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&target)
            .await;

        let origin = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(
                ResponseTemplate::new(307)
                    .insert_header("location", format!("{}/steal", target.uri())),
            )
            .mount(&origin)
            .await;

        let (_tmp, tool) = autom_tool_with_key("k");
        let client = tool
            .autom_client()
            .expect("the shipped client policy must build");
        let err = tool
            .search_autom_with_client(&client, &origin.uri(), "rust")
            .await
            .expect_err("a redirect must surface as a failure");
        assert!(err.to_string().contains("http=307"), "{err}");
    }

    /// Live check against the real API, one search per engine named in
    /// `AUTOM_LIVE_ENGINE` (default `google`). Run with `AUTOM_API_KEY`
    /// exported: `cargo test -p zeroclaw-tools --features tools-external --lib
    /// autom_live -- --ignored --nocapture`.
    #[tokio::test]
    #[ignore = "calls the live Autom API"]
    async fn autom_live() {
        let key = std::env::var("AUTOM_API_KEY").expect("AUTOM_API_KEY must be set");
        let engine = std::env::var("AUTOM_LIVE_ENGINE").unwrap_or_else(|_| "google".to_string());
        let label = AutomEngine::parse(Some(&engine))
            .expect("AUTOM_LIVE_ENGINE must name an Autom engine")
            .label();
        let tool = WebSearchTool::new("autom".to_string(), None, None, 5, 15)
            .with_autom_api_key_override(Some(Some(key)))
            .with_autom_engine_override(Some(Some(engine)));
        let result = tool
            .execute(json!({"query": "rust programming language"}))
            .await
            .expect("live search should succeed");
        let output = result.output.to_string();
        println!("{output}");
        assert!(
            output.starts_with(&format!(
                "Search results for: rust programming language (via {label})"
            )),
            "{output}"
        );
        assert!(output.contains("1. "), "{output}");
        assert!(output.contains("https://"), "{output}");
    }
}
