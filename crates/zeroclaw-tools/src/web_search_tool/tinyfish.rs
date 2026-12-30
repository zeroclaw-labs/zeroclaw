use super::{
    WebSearchTool, bounded_body_search_failure, cap_result_content, collapse_whitespace,
    http_search_failure, no_results_message, render_results, results_header, toml_error_line,
    transport_search_failure,
};
use crate::helpers::response_body;
use crate::i18n::{get_required_tool_string, get_required_tool_string_with_args};
use serde_json::Value;
use std::path::Path;
use std::time::Duration;

const TINYFISH_SEARCH_URL: &str = "https://api.search.tinyfish.ai";

const TINYFISH_API_KEY_PROP_PATH: &str = "web_search.tinyfish_api_key";

const TINYFISH_CONFIG_PARSE_ERROR_CODE: &str = "web_search.tinyfish.config_parse_error";

/// Keeps a misbehaving upstream from deciding how much this long-lived
/// process buffers.
const TINYFISH_RESPONSE_LIMIT_BYTES: usize = 1024 * 1024;

/// The API accepts queries up to 2,000 characters.
const TINYFISH_MAX_QUERY_CHARS: usize = 2000;

/// Identifies ZeroClaw traffic to TinyFish; carries no user data.
const TINYFISH_CLIENT_NAME: &str = "zeroclaw";

impl WebSearchTool {
    /// Read the TinyFish credential override state out of a loaded `Config`.
    ///
    /// `Some(_)` when the config loader applied
    /// `ZEROCLAW_web_search__tinyfish_api_key` to the in-memory `Config` (the
    /// inner value is the effective credential, `None` for a blank override),
    /// and `None` when no override is active, in which case the tool keeps
    /// resolving `[web_search] tinyfish_api_key` from `config.toml` at use time.
    pub fn tinyfish_api_key_override(
        config: &zeroclaw_config::schema::Config,
    ) -> Option<Option<String>> {
        config
            .prop_is_env_overridden(TINYFISH_API_KEY_PROP_PATH)
            .then(|| config.web_search.tinyfish_api_key.clone())
    }

    /// Record the schema-mirror env override state for the TinyFish key. The
    /// runtime factory passes `Self::tinyfish_api_key_override(config)`.
    pub fn with_tinyfish_api_key_override(mut self, override_key: Option<Option<String>>) -> Self {
        self.tinyfish_api_key_override =
            override_key.map(|key| key.filter(|value| !value.is_empty()));
        self
    }

    fn tinyfish_api_key_not_configured(source: &'static str) -> anyhow::Error {
        ::zeroclaw_log::record!(
            ERROR,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                .with_attrs(::serde_json::json!({"search_provider": "tinyfish", "source": source})),
            "web_search: TinyFish API key not configured"
        );
        anyhow::Error::msg(get_required_tool_string(
            "tool-web-search-tool-error-tinyfish-api-key-not-configured",
        ))
    }

    /// Resolve the TinyFish API key from `[web_search] tinyfish_api_key`.
    ///
    /// Same contract as the Serply and Firecrawl keys: no boot-time snapshot,
    /// the config field is re-read (and decrypted) on every call, an active
    /// env override wins outright, and a blank override means "not
    /// configured" rather than falling back to the on-disk value.
    pub(super) fn resolve_tinyfish_api_key(&self) -> anyhow::Result<String> {
        if let Some(override_key) = &self.tinyfish_api_key_override {
            return override_key
                .clone()
                .ok_or_else(|| Self::tinyfish_api_key_not_configured("env_override"));
        }

        if self.config_path.as_os_str().is_empty() {
            return Err(Self::tinyfish_api_key_not_configured("config"));
        }

        let contents = std::fs::read_to_string(&self.config_path).map_err(|e| {
            ::zeroclaw_log::record!(
                ERROR,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({
                        "path": self.config_path.display().to_string(),
                        "search_provider": "tinyfish",
                        "error": format!("{}", e),
                    })),
                "web_search: failed to read config for TinyFish API key"
            );
            let path = self.config_path.display().to_string();
            let error = e.to_string();
            anyhow::Error::msg(get_required_tool_string_with_args(
                "tool-web-search-tool-error-tinyfish-config-read",
                &[("path", &path), ("error", &error)],
            ))
        })?;

        // Read through the loader the daemon uses, so an older file layout or
        // a broken unrelated section does not stop the lookup.
        //
        // The parser's message quotes the offending line, which may be the
        // credential itself, so only a stable code and the line number leave
        // this function.
        let config =
            crate::config_file::parse_for_section(&contents, "web_search").map_err(|e| {
                let line = crate::config_file::toml_error(&e)
                    .and_then(|parse_error| toml_error_line(&contents, parse_error));
                ::zeroclaw_log::record!(
                    ERROR,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(tinyfish_config_parse_attrs(&self.config_path, line)),
                    "web_search: failed to parse config for TinyFish API key"
                );
                let path = self.config_path.display().to_string();
                let location = line.map_or_else(String::new, |line| {
                    let line = line.to_string();
                    get_required_tool_string_with_args(
                        "tool-web-search-tool-error-tinyfish-config-parse-line",
                        &[("line", &line)],
                    )
                });
                anyhow::Error::msg(get_required_tool_string_with_args(
                    "tool-web-search-tool-error-tinyfish-config-parse",
                    &[
                        ("path", &path),
                        ("error_code", TINYFISH_CONFIG_PARSE_ERROR_CODE),
                        ("location", &location),
                    ],
                ))
            })?;

        let raw_key = config
            .web_search
            .tinyfish_api_key
            .filter(|k| !k.is_empty())
            .ok_or_else(|| Self::tinyfish_api_key_not_configured("config"))?;

        if zeroclaw_config::secrets::SecretStore::is_encrypted(&raw_key) {
            let zeroclaw_dir = self.config_path.parent().unwrap_or_else(|| Path::new("."));
            let store =
                zeroclaw_config::secrets::SecretStore::new(zeroclaw_dir, self.secrets_encrypt);
            let plaintext = store.decrypt(&raw_key)?;
            if plaintext.is_empty() {
                return Err(anyhow::Error::msg(get_required_tool_string(
                    "tool-web-search-tool-error-tinyfish-api-key-decrypted-empty",
                )));
            }
            Ok(plaintext)
        } else {
            Ok(raw_key)
        }
    }

    /// Redirects are disabled so the keyed request is never replayed to an
    /// origin a response names; a redirect surfaces as its own status.
    /// An invalid proxy fails the search instead of sending the query direct.
    fn tinyfish_client(&self) -> anyhow::Result<reqwest::Client> {
        let builder = reqwest::Client::builder()
            .timeout(Duration::from_secs(self.timeout_secs))
            .redirect(reqwest::redirect::Policy::none());
        zeroclaw_config::schema::try_apply_runtime_proxy_to_builder(builder, "tool.web_search")
            .map_err(|err| anyhow::Error::msg(err.to_string()))?
            .build()
            .map_err(|err| transport_search_failure("tinyfish", "request", &err))
    }

    pub(super) async fn search_tinyfish(&self, query: &str) -> anyhow::Result<String> {
        let client = self.tinyfish_client()?;
        self.search_tinyfish_with_client(&client, TINYFISH_SEARCH_URL, query)
            .await
    }

    async fn search_tinyfish_with_client(
        &self,
        client: &reqwest::Client,
        url: &str,
        query: &str,
    ) -> anyhow::Result<String> {
        let api_key = self.resolve_tinyfish_api_key()?;

        // The API has no result-count parameter; results are trimmed locally.
        let query: String = query
            .trim()
            .chars()
            .take(TINYFISH_MAX_QUERY_CHARS)
            .collect();
        let response = client
            .get(url)
            .query(&[("query", query.as_str())])
            .header("X-API-Key", &api_key)
            .header("X-TF-Client-Name", TINYFISH_CLIENT_NAME)
            .header("Accept", "application/json")
            .send()
            .await
            .map_err(|err| transport_search_failure("tinyfish", "request", &err))?;

        let status = response.status();
        if !status.is_success() {
            return Err(http_search_failure("tinyfish", status));
        }

        let body = response_body::read_bounded(response, Some(TINYFISH_RESPONSE_LIMIT_BYTES))
            .await
            .map_err(|err| match err.downcast_ref::<reqwest::Error>() {
                Some(err) => transport_search_failure("tinyfish", "response", err),
                None => bounded_body_search_failure("tinyfish", "body"),
            })?;
        if body.overflowed {
            return Err(bounded_body_search_failure("tinyfish", "oversized"));
        }
        let json: Value = serde_json::from_slice(&body.bytes)
            .map_err(|_| bounded_body_search_failure("tinyfish", "decode"))?;
        self.parse_tinyfish_results(&json, &query)
    }

    fn parse_tinyfish_results(&self, json: &Value, query: &str) -> anyhow::Result<String> {
        if !json.is_object() {
            return Err(tinyfish_invalid_response());
        }

        let results = match json.get("results") {
            Some(Value::Array(results)) => results,
            Some(Value::Null) => return Ok(no_results_message(query)),
            // A 2xx body without `results` is not a search answer, so it must
            // not read as "nothing found".
            _ => return Err(tinyfish_invalid_response()),
        };

        // Provider text can carry line breaks that would split a block or fake
        // a numbered line. Entries without a URL are of no use to the agent.
        let results_with_link = results.iter().filter_map(|result| {
            let field = |name: &str| {
                result
                    .get(name)
                    .and_then(Value::as_str)
                    .map(collapse_whitespace)
                    .unwrap_or_default()
            };
            let link = field("url");
            (!link.is_empty()).then(|| (field("title"), link, field("snippet")))
        });

        let mut blocks: Vec<Vec<String>> = Vec::new();
        for (i, (title, link, snippet)) in results_with_link.take(self.max_results).enumerate() {
            let title = if title.is_empty() {
                get_required_tool_string("tool-web-search-tool-tinyfish-no-title")
            } else {
                cap_result_content(&title)
            };
            let mut block = vec![format!("{}. {}", i + 1, title), format!("   {}", link)];
            if !snippet.is_empty() {
                block.push(format!("   {}", cap_result_content(&snippet)));
            }
            blocks.push(block);
        }

        if blocks.is_empty() {
            return Ok(no_results_message(query));
        }

        Ok(render_results(results_header(query, "TinyFish"), blocks))
    }
}

fn tinyfish_invalid_response() -> anyhow::Error {
    ::zeroclaw_log::record!(
        ERROR,
        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
            .with_attrs(::serde_json::json!({"search_provider": "tinyfish"})),
        "web_search: invalid TinyFish response"
    );
    anyhow::Error::msg(get_required_tool_string(
        "tool-web-search-tool-error-tinyfish-invalid-response",
    ))
}

fn tinyfish_config_parse_attrs(config_path: &Path, line: Option<usize>) -> Value {
    serde_json::json!({
        "path": config_path.display().to_string(),
        "search_provider": "tinyfish",
        "error_code": TINYFISH_CONFIG_PARSE_ERROR_CODE,
        "line": line,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::RuntimeProxyStateGuard;
    use serde_json::json;
    use std::path::PathBuf;
    use wiremock::matchers::{header, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};
    use zeroclaw_api::tool::Tool;
    use zeroclaw_config::schema::{ProxyConfig, ProxyScope, set_runtime_proxy_config};

    /// The shipped client reads the process-wide runtime proxy state, so each
    /// test holds the shared lock and starts from a direct connection.
    async fn direct_connection() -> RuntimeProxyStateGuard {
        let guard = RuntimeProxyStateGuard::acquire().await;
        set_runtime_proxy_config(ProxyConfig::default());
        guard
    }

    fn tinyfish_tool(config_path: PathBuf, secrets_encrypt: bool) -> WebSearchTool {
        WebSearchTool::new_with_config(
            "tinyfish".to_string(),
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

    fn tinyfish_tool_with_key(api_key: &str) -> (tempfile::TempDir, WebSearchTool) {
        let tmp = tempfile::tempdir().unwrap();
        let config_path = tmp.path().join("config.toml");
        std::fs::write(
            &config_path,
            format!("[web_search]\ntinyfish_api_key = \"{api_key}\"\n"),
        )
        .unwrap();
        let tool = tinyfish_tool(config_path, false);
        (tmp, tool)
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
        tool.search_tinyfish_with_client(
            &test_client(),
            &format!("{}/", server.uri()),
            "what is rust",
        )
        .await
    }

    async fn mock_answer(status: u16, body: Value) -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/"))
            .respond_with(ResponseTemplate::new(status).set_body_json(body))
            .mount(&server)
            .await;
        server
    }

    #[test]
    fn override_follows_the_loader_override_state() {
        let mut config = zeroclaw_config::schema::Config::default();

        config.web_search.tinyfish_api_key = Some("stored-key".to_string());
        assert_eq!(WebSearchTool::tinyfish_api_key_override(&config), None);

        config.web_search.tinyfish_api_key = Some("env-key".to_string());
        config
            .env_overridden_paths
            .insert(TINYFISH_API_KEY_PROP_PATH.to_string());
        assert_eq!(
            WebSearchTool::tinyfish_api_key_override(&config),
            Some(Some("env-key".to_string()))
        );

        config.web_search.tinyfish_api_key = None;
        assert_eq!(
            WebSearchTool::tinyfish_api_key_override(&config),
            Some(None)
        );
    }

    #[tokio::test]
    async fn execute_without_api_key_fails_before_any_request() {
        let _guard = direct_connection().await;
        let tmp = tempfile::tempdir().unwrap();
        let config_path = tmp.path().join("config.toml");
        std::fs::write(&config_path, "[web_search]\n").unwrap();
        let tool = tinyfish_tool(config_path, false);
        let err = tool
            .execute(json!({"query": "test"}))
            .await
            .expect_err("a missing key must fail the search");
        assert!(
            err.to_string().contains("TinyFish API key not configured"),
            "{err}"
        );
    }

    #[test]
    fn resolve_without_config_path_is_not_configured() {
        let tool = WebSearchTool::new("tinyfish".to_string(), None, None, 5, 15);
        let err = tool.resolve_tinyfish_api_key().unwrap_err().to_string();
        assert!(err.contains("TinyFish API key not configured"), "{err}");
    }

    #[test]
    fn resolve_decrypts_encrypted_key() {
        let tmp = tempfile::TempDir::new().unwrap();
        let store = zeroclaw_config::secrets::SecretStore::new(tmp.path(), true);
        let encrypted = store.encrypt("tinyfish-secret-key").unwrap();
        let config_path = tmp.path().join("config.toml");
        std::fs::write(
            &config_path,
            format!("[web_search]\ntinyfish_api_key = \"{encrypted}\"\n"),
        )
        .unwrap();
        let tool = tinyfish_tool(config_path, true);
        assert_eq!(
            tool.resolve_tinyfish_api_key().unwrap(),
            "tinyfish-secret-key"
        );
    }

    #[test]
    fn resolve_tracks_rotation_and_removal() {
        let (tmp, tool) = tinyfish_tool_with_key("initial-key");
        let config_path = tmp.path().join("config.toml");
        assert_eq!(tool.resolve_tinyfish_api_key().unwrap(), "initial-key");

        std::fs::write(
            &config_path,
            "[web_search]\ntinyfish_api_key = \"rotated-key\"\n",
        )
        .unwrap();
        assert_eq!(tool.resolve_tinyfish_api_key().unwrap(), "rotated-key");

        std::fs::write(&config_path, "[web_search]\n").unwrap();
        let err = tool.resolve_tinyfish_api_key().unwrap_err().to_string();
        assert!(err.contains("TinyFish API key not configured"), "{err}");
    }

    #[test]
    fn env_override_wins_and_blank_override_does_not_fall_back_to_disk() {
        let (tmp, tool) = tinyfish_tool_with_key("stored-key");
        let config_path = tmp.path().join("config.toml");
        let tool = tool.with_tinyfish_api_key_override(Some(Some("env-key".to_string())));
        assert_eq!(tool.resolve_tinyfish_api_key().unwrap(), "env-key");

        for blank in [None, Some(String::new())] {
            let tool = tinyfish_tool(config_path.clone(), false)
                .with_tinyfish_api_key_override(Some(blank));
            let err = tool.resolve_tinyfish_api_key().unwrap_err().to_string();
            assert!(err.contains("TinyFish API key not configured"), "{err}");
        }
    }

    #[tokio::test]
    async fn config_parse_failure_withholds_the_offending_line() {
        let _guard = direct_connection().await;
        const SECRET: &str = "tinyfish-7f3a9c2e-DISTINCTIVE-5b8d1e0f";

        let tmp = tempfile::tempdir().unwrap();
        let config_path = tmp.path().join("config.toml");
        let contents = format!("[web_search]\ntinyfish_api_key = \"{SECRET}\n");
        std::fs::write(&config_path, &contents).unwrap();

        let parse_err = toml::from_str::<zeroclaw_config::schema::Config>(&contents)
            .expect_err("an unterminated string must not parse");
        let line = toml_error_line(&contents, &parse_err);
        let attrs = tinyfish_config_parse_attrs(&config_path, line).to_string();
        assert!(!attrs.contains(SECRET), "log attributes leak: {attrs}");

        let tool = tinyfish_tool(config_path, false);
        let err = tool
            .execute(json!({"query": "what is rust"}))
            .await
            .expect_err("execute must surface the parse failure");
        let msg = format!("{err:#}");
        assert!(!msg.contains(SECRET), "tool error leaks: {msg}");
        assert!(msg.contains(TINYFISH_CONFIG_PARSE_ERROR_CODE), "{msg}");
        assert!(msg.contains("line=2"), "{msg}");
    }

    #[tokio::test]
    async fn request_shape_and_results() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/"))
            .and(query_param("query", "what is rust"))
            .and(header("x-api-key", "tinyfish-test-key"))
            .and(header("x-tf-client-name", "zeroclaw"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "query": "what is rust",
                "results": [
                    {
                        "position": 1,
                        "site_name": "rust-lang.org",
                        "title": "Rust Programming Language",
                        "url": "https://www.rust-lang.org/",
                        "snippet": "A language empowering everyone\nto build reliable software.",
                        "date": null
                    },
                    {"position": 2, "title": "Rust blog", "url": "https://blog.rust-lang.org/"},
                    {"position": 3, "title": "Entry without a URL", "snippet": "dropped"},
                    {"position": 4, "url": "https://doc.rust-lang.org/book/"},
                    "not-an-object",
                    7
                ],
                "total_results": 4,
                "page": 0
            })))
            .mount(&server)
            .await;

        let (_tmp, tool) = tinyfish_tool_with_key("tinyfish-test-key");
        let result = search_mock(&server, &tool)
            .await
            .expect("request should succeed against the mock");
        assert_eq!(
            result,
            "Search results for: what is rust (via TinyFish)\n\
             1. Rust Programming Language\n   https://www.rust-lang.org/\n   \
             A language empowering everyone to build reliable software.\n\
             2. Rust blog\n   https://blog.rust-lang.org/\n\
             3. No title\n   https://doc.rust-lang.org/book/"
        );

        let recorded = server.received_requests().await.unwrap();
        assert_eq!(recorded.len(), 1);
        let query = recorded[0].url.query().unwrap_or_default();
        assert!(!query.contains("tinyfish-test-key"), "{query}");
        assert!(!recorded[0].headers.contains_key("authorization"));
    }

    #[tokio::test]
    async fn results_are_trimmed_to_max_results_and_long_queries_are_capped() {
        let server = MockServer::start().await;
        let long_query = format!("  {} ", "検".repeat(TINYFISH_MAX_QUERY_CHARS + 50));
        let capped = "検".repeat(TINYFISH_MAX_QUERY_CHARS);
        let results: Vec<Value> = (0..8)
            .map(|i| json!({"title": format!("R{i}"), "url": format!("https://e.example/{i}")}))
            .collect();
        Mock::given(method("GET"))
            .and(query_param("query", capped.as_str()))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"results": results})))
            .expect(1)
            .mount(&server)
            .await;

        let tmp = tempfile::tempdir().unwrap();
        let config_path = tmp.path().join("config.toml");
        std::fs::write(&config_path, "[web_search]\ntinyfish_api_key = \"k\"\n").unwrap();
        let tool = WebSearchTool::new_with_config(
            "tinyfish".to_string(),
            None,
            None,
            None,
            None,
            3,
            15,
            config_path,
            false,
        );
        let result = tool
            .search_tinyfish_with_client(&test_client(), &format!("{}/", server.uri()), &long_query)
            .await
            .unwrap();
        assert!(result.contains("3. R2"), "{result}");
        assert!(result.contains("(via TinyFish)"), "{result}");
        assert!(!result.contains("4. "), "{result}");
    }

    #[tokio::test]
    async fn empty_or_null_results_are_no_results() {
        for body in [json!({"results": []}), json!({"results": null})] {
            let server = mock_answer(200, body).await;
            let (_tmp, tool) = tinyfish_tool_with_key("k");
            let result = search_mock(&server, &tool).await.unwrap();
            assert_eq!(result, no_results_message("what is rust"));
        }
    }

    #[tokio::test]
    async fn malformed_answers_are_invalid_responses() {
        for body in [
            json!({"results": {"title": "x"}}),
            json!(["x"]),
            json!({"error": "quota exceeded"}),
        ] {
            let server = mock_answer(200, body).await;
            let (_tmp, tool) = tinyfish_tool_with_key("k");
            let msg = search_mock(&server, &tool).await.unwrap_err().to_string();
            assert!(msg.contains("Invalid TinyFish API response"), "{msg}");
        }
    }

    #[tokio::test]
    async fn http_failures_are_classified_without_the_body() {
        for (status, expected) in [
            (401_u16, "search_status=client_error, http=401"),
            (429, "search_status=unavailable, http=429"),
            (500, "search_status=unavailable, http=500"),
        ] {
            let server = mock_answer(status, json!({"error": "private-body-text"})).await;
            let (_tmp, tool) = tinyfish_tool_with_key("k");
            let msg = search_mock(&server, &tool).await.unwrap_err().to_string();
            assert!(msg.contains("tinyfish search failed"), "{msg}");
            assert!(msg.contains(expected), "{msg}");
            assert!(!msg.contains("private-body-text"), "{msg}");
        }
    }

    #[tokio::test]
    async fn oversized_and_non_json_bodies_are_rejected() {
        let padding = "x".repeat(TINYFISH_RESPONSE_LIMIT_BYTES);
        for (body, expected) in [
            (
                format!("{{\"results\": [], \"padding\": \"{padding}\"}}"),
                "transport=oversized, stage=response",
            ),
            ("<html>gateway</html>".to_string(), "transport=decode"),
        ] {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .respond_with(ResponseTemplate::new(200).set_body_string(body))
                .mount(&server)
                .await;
            let (_tmp, tool) = tinyfish_tool_with_key("k");
            let msg = format!("{:#}", search_mock(&server, &tool).await.unwrap_err());
            assert!(msg.contains(expected), "{msg}");
        }
    }

    #[tokio::test]
    async fn connection_refused_error_is_query_free() {
        let (_tmp, tool) = tinyfish_tool_with_key("k");
        let endpoint = "http://127.0.0.1:1/";
        let err = tool
            .search_tinyfish_with_client(&test_client(), endpoint, "private-query-marker")
            .await
            .expect_err("a closed port must fail");
        let msg = format!("{err:#}");
        assert!(
            msg.starts_with("tinyfish search failed (search_status="),
            "{msg}"
        );
        assert!(!msg.contains("private-query-marker"), "{msg}");
        assert!(!msg.contains("http://"), "{msg}");
    }

    #[tokio::test]
    async fn does_not_follow_a_redirect() {
        let _guard = direct_connection().await;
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

        let (_tmp, tool) = tinyfish_tool_with_key("k");
        let client = tool
            .tinyfish_client()
            .expect("the shipped client policy must build");
        let err = tool
            .search_tinyfish_with_client(&client, &format!("{}/", origin.uri()), "rust")
            .await
            .expect_err("a redirect must surface as a failure");
        assert!(err.to_string().contains("http=307"), "{err}");
    }

    /// An invalid proxy must fail; the best-effort helper would go direct.
    #[tokio::test]
    async fn invalid_proxy_config_fails_closed() {
        let _guard = RuntimeProxyStateGuard::acquire().await;
        set_runtime_proxy_config(ProxyConfig {
            enabled: true,
            scope: ProxyScope::Services,
            services: vec!["tool.web_search".into()],
            all_proxy: Some("not a proxy url".into()),
            ..Default::default()
        });
        let (_tmp, tool) = tinyfish_tool_with_key("k");
        let err = tool
            .tinyfish_client()
            .expect_err("an invalid proxy config must fail before any request");
        assert_eq!(
            err.to_string(),
            "Invalid runtime proxy configuration for tool.web_search"
        );
    }

    /// Live check against the real API, with `TINYFISH_API_KEY` exported:
    /// `cargo test -p zeroclaw-tools --features tools-external --lib tinyfish_live -- --ignored`.
    #[tokio::test]
    #[ignore = "calls the live TinyFish API"]
    async fn tinyfish_live() {
        let _guard = direct_connection().await;
        let key = std::env::var("TINYFISH_API_KEY").expect("TINYFISH_API_KEY must be set");
        let tool = WebSearchTool::new("tinyfish".to_string(), None, None, 5, 15)
            .with_tinyfish_api_key_override(Some(Some(key)));
        let result = tool
            .search_tinyfish("rust programming language")
            .await
            .expect("live search should succeed");
        assert!(result.starts_with("Search results for: rust programming language (via TinyFish)"));
        assert!(result.contains("1. "), "{result}");
    }
}
