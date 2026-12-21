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

const SEARCHAPI_SEARCH_URL: &str = "https://www.searchapi.io/api/v1/search";

const SEARCHAPI_API_KEY_PROP_PATH: &str = "web_search.searchapi_api_key";

const SEARCHAPI_CONFIG_PARSE_ERROR_CODE: &str = "web_search.searchapi.config_parse_error";

/// A Google results page is a few tens of KiB; the cap keeps a misbehaving
/// upstream from deciding how much this long-lived process buffers.
const SEARCHAPI_RESPONSE_LIMIT_BYTES: usize = 1024 * 1024;

/// SearchApi answers a query Google has no results for with HTTP 200, no
/// `organic_results`, and an `error` sentence ending in this text. Any other
/// `error` on a 2xx is a real failure.
const SEARCHAPI_NO_RESULTS_ERROR: &str = "didn't return any results";

impl WebSearchTool {
    /// Read the SearchApi credential override state out of a loaded `Config`.
    ///
    /// `Some(_)` when the config loader applied
    /// `ZEROCLAW_web_search__searchapi_api_key` to the in-memory `Config` (the
    /// inner value is the effective credential, `None` for a blank override),
    /// and `None` when no override is active, in which case the tool keeps
    /// resolving `[web_search] searchapi_api_key` from `config.toml` at use time.
    pub fn searchapi_api_key_override(
        config: &zeroclaw_config::schema::Config,
    ) -> Option<Option<String>> {
        config
            .prop_is_env_overridden(SEARCHAPI_API_KEY_PROP_PATH)
            .then(|| config.web_search.searchapi_api_key.clone())
    }

    /// Record the schema-mirror env override state for the SearchApi key. The
    /// runtime factory passes `Self::searchapi_api_key_override(config)`.
    pub fn with_searchapi_api_key_override(mut self, override_key: Option<Option<String>>) -> Self {
        self.searchapi_api_key_override =
            override_key.map(|key| key.filter(|value| !value.is_empty()));
        self
    }

    fn searchapi_api_key_not_configured(source: &'static str) -> anyhow::Error {
        ::zeroclaw_log::record!(
            ERROR,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                .with_attrs(
                    ::serde_json::json!({"search_provider": "searchapi", "source": source})
                ),
            "web_search: SearchApi API key not configured"
        );
        anyhow::Error::msg(get_required_tool_string(
            "tool-web-search-tool-error-searchapi-api-key-not-configured",
        ))
    }

    /// Resolve the SearchApi API key from `[web_search] searchapi_api_key`.
    ///
    /// Same contract as the Serply and Firecrawl keys: no boot-time snapshot,
    /// the config field is re-read (and decrypted) on every call, an active
    /// env override wins outright, and a blank override means "not
    /// configured" rather than falling back to the on-disk value.
    pub(super) fn resolve_searchapi_api_key(&self) -> anyhow::Result<String> {
        if let Some(override_key) = &self.searchapi_api_key_override {
            return override_key
                .clone()
                .ok_or_else(|| Self::searchapi_api_key_not_configured("env_override"));
        }

        if self.config_path.as_os_str().is_empty() {
            return Err(Self::searchapi_api_key_not_configured("config"));
        }

        let contents = std::fs::read_to_string(&self.config_path).map_err(|e| {
            ::zeroclaw_log::record!(
                ERROR,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({
                        "path": self.config_path.display().to_string(),
                        "search_provider": "searchapi",
                        "error": format!("{}", e),
                    })),
                "web_search: failed to read config for SearchApi API key"
            );
            let path = self.config_path.display().to_string();
            let error = e.to_string();
            anyhow::Error::msg(get_required_tool_string_with_args(
                "tool-web-search-tool-error-searchapi-config-read",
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
                        .with_attrs(searchapi_config_parse_attrs(&self.config_path, line)),
                    "web_search: failed to parse config for SearchApi API key"
                );
                let path = self.config_path.display().to_string();
                let location = line.map_or_else(String::new, |line| {
                    let line = line.to_string();
                    get_required_tool_string_with_args(
                        "tool-web-search-tool-error-searchapi-config-parse-line",
                        &[("line", &line)],
                    )
                });
                anyhow::Error::msg(get_required_tool_string_with_args(
                    "tool-web-search-tool-error-searchapi-config-parse",
                    &[
                        ("path", &path),
                        ("error_code", SEARCHAPI_CONFIG_PARSE_ERROR_CODE),
                        ("location", &location),
                    ],
                ))
            })?;

        let raw_key = config
            .web_search
            .searchapi_api_key
            .filter(|k| !k.is_empty())
            .ok_or_else(|| Self::searchapi_api_key_not_configured("config"))?;

        if zeroclaw_config::secrets::SecretStore::is_encrypted(&raw_key) {
            let zeroclaw_dir = self.config_path.parent().unwrap_or_else(|| Path::new("."));
            let store =
                zeroclaw_config::secrets::SecretStore::new(zeroclaw_dir, self.secrets_encrypt);
            let plaintext = store.decrypt(&raw_key)?;
            if plaintext.is_empty() {
                return Err(anyhow::Error::msg(get_required_tool_string(
                    "tool-web-search-tool-error-searchapi-api-key-decrypted-empty",
                )));
            }
            Ok(plaintext)
        } else {
            Ok(raw_key)
        }
    }

    /// Redirects are disabled so the Bearer request is never replayed to an
    /// origin a response names; a redirect surfaces as its own status.
    fn searchapi_client(&self) -> reqwest::Result<reqwest::Client> {
        let builder = reqwest::Client::builder()
            .timeout(Duration::from_secs(self.timeout_secs))
            .redirect(reqwest::redirect::Policy::none());
        zeroclaw_config::schema::apply_runtime_proxy_to_builder(builder, "tool.web_search").build()
    }

    pub(super) async fn search_searchapi(&self, query: &str) -> anyhow::Result<String> {
        let client = self.searchapi_client()?;
        self.search_searchapi_with_client(&client, SEARCHAPI_SEARCH_URL, query)
            .await
    }

    async fn search_searchapi_with_client(
        &self,
        client: &reqwest::Client,
        url: &str,
        query: &str,
    ) -> anyhow::Result<String> {
        let api_key = self.resolve_searchapi_api_key()?;

        // `max_results` is already clamped to 1..=10, which is also the most
        // Google serves on one results page.
        let num = self.max_results.to_string();
        let response = client
            .get(url)
            .query(&[("engine", "google"), ("q", query), ("num", num.as_str())])
            .bearer_auth(&api_key)
            .header("Accept", "application/json")
            .send()
            .await
            .map_err(|err| transport_search_failure("searchapi", "request", &err))?;

        let status = response.status();
        if !status.is_success() {
            return Err(http_search_failure("searchapi", status));
        }

        let body = response_body::read_bounded(response, Some(SEARCHAPI_RESPONSE_LIMIT_BYTES))
            .await
            .map_err(|err| match err.downcast_ref::<reqwest::Error>() {
                Some(err) => transport_search_failure("searchapi", "response", err),
                None => bounded_body_search_failure("searchapi", "body"),
            })?;
        if body.overflowed {
            return Err(bounded_body_search_failure("searchapi", "oversized"));
        }
        let json: Value = serde_json::from_slice(&body.bytes)
            .map_err(|_| bounded_body_search_failure("searchapi", "decode"))?;
        self.parse_searchapi_results(&json, query)
    }

    fn parse_searchapi_results(&self, json: &Value, query: &str) -> anyhow::Result<String> {
        if !json.is_object() {
            return Err(searchapi_invalid_response());
        }

        let results = match json.get("organic_results") {
            Some(Value::Array(results)) => results,
            Some(_) => return Err(searchapi_invalid_response()),
            None => {
                return match json.get("error").and_then(Value::as_str) {
                    Some(message) if !message.contains(SEARCHAPI_NO_RESULTS_ERROR) => {
                        let message = cap_provider_error(message);
                        Err(anyhow::Error::msg(get_required_tool_string_with_args(
                            "tool-web-search-tool-error-searchapi-api",
                            &[("message", &message)],
                        )))
                    }
                    // A page with only answer boxes or ads carries no organic
                    // results and no error: that is still "no results".
                    _ => Ok(no_results_message(query)),
                };
            }
        };

        // Provider text can carry line breaks that would split a block or fake
        // a numbered line. Entries without a link are of no use to the agent.
        // Some links are `google.com/goto?url=...` redirects; they are valid
        // URLs and pass through unchanged.
        let results_with_link = results.iter().filter_map(|result| {
            let field = |name: &str| {
                result
                    .get(name)
                    .and_then(Value::as_str)
                    .map(collapse_whitespace)
                    .unwrap_or_default()
            };
            let link = field("link");
            (!link.is_empty()).then(|| (field("title"), link, field("snippet")))
        });

        let mut blocks: Vec<Vec<String>> = Vec::new();
        for (i, (title, link, snippet)) in results_with_link.take(self.max_results).enumerate() {
            let title = if title.is_empty() {
                get_required_tool_string("tool-web-search-tool-searchapi-no-title")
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

        Ok(render_results(results_header(query, "SearchApi"), blocks))
    }
}

fn searchapi_invalid_response() -> anyhow::Error {
    ::zeroclaw_log::record!(
        ERROR,
        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
            .with_attrs(::serde_json::json!({"search_provider": "searchapi"})),
        "web_search: invalid SearchApi response"
    );
    anyhow::Error::msg(get_required_tool_string(
        "tool-web-search-tool-error-searchapi-invalid-response",
    ))
}

fn searchapi_config_parse_attrs(config_path: &Path, line: Option<usize>) -> Value {
    serde_json::json!({
        "path": config_path.display().to_string(),
        "search_provider": "searchapi",
        "error_code": SEARCHAPI_CONFIG_PARSE_ERROR_CODE,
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

    fn searchapi_tool(config_path: PathBuf, secrets_encrypt: bool) -> WebSearchTool {
        WebSearchTool::new_with_config(
            "searchapi".to_string(),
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

    fn searchapi_tool_with_key(api_key: &str) -> (tempfile::TempDir, WebSearchTool) {
        let tmp = tempfile::tempdir().unwrap();
        let config_path = tmp.path().join("config.toml");
        std::fs::write(
            &config_path,
            format!("[web_search]\nsearchapi_api_key = \"{api_key}\"\n"),
        )
        .unwrap();
        let tool = searchapi_tool(config_path, false);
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
        tool.search_searchapi_with_client(
            &test_client(),
            &format!("{}/api/v1/search", server.uri()),
            "what is rust",
        )
        .await
    }

    async fn mock_answer(status: u16, body: Value) -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/v1/search"))
            .respond_with(ResponseTemplate::new(status).set_body_json(body))
            .mount(&server)
            .await;
        server
    }

    #[test]
    fn override_follows_the_loader_override_state() {
        let mut config = zeroclaw_config::schema::Config::default();

        config.web_search.searchapi_api_key = Some("stored-key".to_string());
        assert_eq!(WebSearchTool::searchapi_api_key_override(&config), None);

        config.web_search.searchapi_api_key = Some("env-key".to_string());
        config
            .env_overridden_paths
            .insert(SEARCHAPI_API_KEY_PROP_PATH.to_string());
        assert_eq!(
            WebSearchTool::searchapi_api_key_override(&config),
            Some(Some("env-key".to_string()))
        );

        config.web_search.searchapi_api_key = None;
        assert_eq!(
            WebSearchTool::searchapi_api_key_override(&config),
            Some(None)
        );
    }

    #[tokio::test]
    async fn execute_without_api_key_fails_before_any_request() {
        let tmp = tempfile::tempdir().unwrap();
        let config_path = tmp.path().join("config.toml");
        std::fs::write(&config_path, "[web_search]\n").unwrap();
        let tool = searchapi_tool(config_path, false);
        let err = tool
            .execute(json!({"query": "test"}))
            .await
            .expect_err("a missing key must fail the search");
        assert!(
            err.to_string().contains("SearchApi API key not configured"),
            "{err}"
        );
    }

    #[test]
    fn resolve_without_config_path_is_not_configured() {
        let tool = WebSearchTool::new("searchapi".to_string(), None, None, 5, 15);
        let err = tool.resolve_searchapi_api_key().unwrap_err().to_string();
        assert!(err.contains("SearchApi API key not configured"), "{err}");
    }

    #[test]
    fn resolve_decrypts_encrypted_key() {
        let tmp = tempfile::TempDir::new().unwrap();
        let store = zeroclaw_config::secrets::SecretStore::new(tmp.path(), true);
        let encrypted = store.encrypt("searchapi-secret-key").unwrap();
        let config_path = tmp.path().join("config.toml");
        std::fs::write(
            &config_path,
            format!("[web_search]\nsearchapi_api_key = \"{encrypted}\"\n"),
        )
        .unwrap();
        let tool = searchapi_tool(config_path, true);
        assert_eq!(
            tool.resolve_searchapi_api_key().unwrap(),
            "searchapi-secret-key"
        );
    }

    #[test]
    fn resolve_tracks_rotation_and_removal() {
        let (tmp, tool) = searchapi_tool_with_key("initial-key");
        let config_path = tmp.path().join("config.toml");
        assert_eq!(tool.resolve_searchapi_api_key().unwrap(), "initial-key");

        std::fs::write(
            &config_path,
            "[web_search]\nsearchapi_api_key = \"rotated-key\"\n",
        )
        .unwrap();
        assert_eq!(tool.resolve_searchapi_api_key().unwrap(), "rotated-key");

        std::fs::write(&config_path, "[web_search]\n").unwrap();
        let err = tool.resolve_searchapi_api_key().unwrap_err().to_string();
        assert!(err.contains("SearchApi API key not configured"), "{err}");
    }

    #[test]
    fn env_override_wins_and_blank_override_does_not_fall_back_to_disk() {
        let (tmp, tool) = searchapi_tool_with_key("stored-key");
        let config_path = tmp.path().join("config.toml");
        let tool = tool.with_searchapi_api_key_override(Some(Some("env-key".to_string())));
        assert_eq!(tool.resolve_searchapi_api_key().unwrap(), "env-key");

        for blank in [None, Some(String::new())] {
            let tool = searchapi_tool(config_path.clone(), false)
                .with_searchapi_api_key_override(Some(blank));
            let err = tool.resolve_searchapi_api_key().unwrap_err().to_string();
            assert!(err.contains("SearchApi API key not configured"), "{err}");
        }
    }

    #[tokio::test]
    async fn config_parse_failure_withholds_the_offending_line() {
        const SECRET: &str = "searchapi-7f3a9c2e-DISTINCTIVE-5b8d1e0f";

        let tmp = tempfile::tempdir().unwrap();
        let config_path = tmp.path().join("config.toml");
        let contents = format!("[web_search]\nsearchapi_api_key = \"{SECRET}\n");
        std::fs::write(&config_path, &contents).unwrap();

        let parse_err = toml::from_str::<zeroclaw_config::schema::Config>(&contents)
            .expect_err("an unterminated string must not parse");
        let line = toml_error_line(&contents, &parse_err);
        let attrs = searchapi_config_parse_attrs(&config_path, line).to_string();
        assert!(!attrs.contains(SECRET), "log attributes leak: {attrs}");

        let tool = searchapi_tool(config_path, false);
        let err = tool
            .execute(json!({"query": "what is rust"}))
            .await
            .expect_err("execute must surface the parse failure");
        let msg = format!("{err:#}");
        assert!(!msg.contains(SECRET), "tool error leaks: {msg}");
        assert!(msg.contains(SEARCHAPI_CONFIG_PARSE_ERROR_CODE), "{msg}");
        assert!(msg.contains("line=2"), "{msg}");
    }

    #[tokio::test]
    async fn request_shape_and_results() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/v1/search"))
            .and(query_param("engine", "google"))
            .and(query_param("q", "what is rust"))
            .and(query_param("num", "5"))
            .and(header("authorization", "Bearer searchapi-test-key"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "search_metadata": {"status": "Success"},
                "organic_results": [
                    {
                        "position": 1,
                        "title": "Rust Programming Language",
                        "link": "https://www.rust-lang.org/",
                        "snippet": "A language empowering everyone\nto build reliable software."
                    },
                    {
                        "position": 2,
                        "title": "Rust news",
                        "link": "https://www.google.com/goto?url=https%3A%2F%2Fblog.rust-lang.org%2F"
                    },
                    {"position": 3, "title": "Entry without a link", "snippet": "dropped"},
                    {"position": 4, "link": "https://doc.rust-lang.org/book/"}
                ]
            })))
            .mount(&server)
            .await;

        let (_tmp, tool) = searchapi_tool_with_key("searchapi-test-key");
        let result = search_mock(&server, &tool)
            .await
            .expect("request should succeed against the mock");
        assert_eq!(
            result,
            "Search results for: what is rust (via SearchApi)\n\
             1. Rust Programming Language\n   https://www.rust-lang.org/\n   \
             A language empowering everyone to build reliable software.\n\
             2. Rust news\n   https://www.google.com/goto?url=https%3A%2F%2Fblog.rust-lang.org%2F\n\
             3. No title\n   https://doc.rust-lang.org/book/"
        );

        let recorded = server.received_requests().await.unwrap();
        assert_eq!(recorded.len(), 1);
        let query = recorded[0].url.query().unwrap_or_default();
        assert!(!query.contains("searchapi-test-key"), "{query}");
    }

    #[tokio::test]
    async fn num_follows_max_results() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(query_param("num", "10"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "organic_results": []
            })))
            .expect(1)
            .mount(&server)
            .await;

        let tmp = tempfile::tempdir().unwrap();
        let config_path = tmp.path().join("config.toml");
        std::fs::write(&config_path, "[web_search]\nsearchapi_api_key = \"k\"\n").unwrap();
        let tool = WebSearchTool::new_with_config(
            "searchapi".to_string(),
            None,
            None,
            None,
            None,
            25,
            15,
            config_path,
            false,
        );
        let result = search_mock(&server, &tool).await.unwrap();
        assert_eq!(result, no_results_message("what is rust"));
    }

    #[tokio::test]
    async fn no_results_answer_is_an_empty_result() {
        let server = mock_answer(
            200,
            json!({
                "search_metadata": {"status": "Success"},
                "error": "Google didn't return any results."
            }),
        )
        .await;
        let (_tmp, tool) = searchapi_tool_with_key("k");
        let result = search_mock(&server, &tool).await.unwrap();
        assert_eq!(result, no_results_message("what is rust"));
    }

    #[tokio::test]
    async fn other_error_on_success_status_is_a_capped_failure() {
        let long = "x".repeat(MAX_PROVIDER_ERROR_CHARS * 2);
        let server = mock_answer(200, json!({"error": format!("Engine failure: {long}")})).await;
        let (_tmp, tool) = searchapi_tool_with_key("k");
        let msg = search_mock(&server, &tool).await.unwrap_err().to_string();
        assert!(
            msg.contains("SearchApi returned an error: Engine failure"),
            "{msg}"
        );
        assert!(!msg.contains(&long), "{msg}");
    }

    #[tokio::test]
    async fn malformed_answers_are_invalid_responses() {
        for body in [json!({"organic_results": {"title": "x"}}), json!(["x"])] {
            let server = mock_answer(200, body).await;
            let (_tmp, tool) = searchapi_tool_with_key("k");
            let msg = search_mock(&server, &tool).await.unwrap_err().to_string();
            assert!(msg.contains("Invalid SearchApi API response"), "{msg}");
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
            let (_tmp, tool) = searchapi_tool_with_key("k");
            let msg = search_mock(&server, &tool).await.unwrap_err().to_string();
            assert!(msg.contains("searchapi search failed"), "{msg}");
            assert!(msg.contains(expected), "{msg}");
            assert!(!msg.contains("private-body-text"), "{msg}");
        }
    }

    #[tokio::test]
    async fn oversized_and_non_json_bodies_are_rejected_query_free() {
        let padding = "x".repeat(SEARCHAPI_RESPONSE_LIMIT_BYTES);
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
            let (_tmp, tool) = searchapi_tool_with_key("k");
            let msg = format!("{:#}", search_mock(&server, &tool).await.unwrap_err());
            assert!(msg.contains(expected), "{msg}");
            assert!(!msg.contains("what is rust"), "{msg}");
        }
    }

    #[tokio::test]
    async fn connection_refused_error_is_query_free() {
        let (_tmp, tool) = searchapi_tool_with_key("k");
        let endpoint = "http://127.0.0.1:1/api/v1/search";
        let err = tool
            .search_searchapi_with_client(&test_client(), endpoint, "private-query-marker")
            .await
            .expect_err("a closed port must fail");
        let msg = format!("{err:#}");
        assert!(
            msg.starts_with("searchapi search failed (search_status="),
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

        let (_tmp, tool) = searchapi_tool_with_key("k");
        let client = tool
            .searchapi_client()
            .expect("the shipped client policy must build");
        let err = tool
            .search_searchapi_with_client(
                &client,
                &format!("{}/api/v1/search", origin.uri()),
                "rust",
            )
            .await
            .expect_err("a redirect must surface as a failure");
        assert!(err.to_string().contains("http=307"), "{err}");
    }

    /// Live check against the real API. Run with
    /// `ZEROCLAW_web_search__searchapi_api_key` unset and `SEARCHAPI_API_KEY`
    /// exported: `cargo test -p zeroclaw-tools searchapi_live -- --ignored`.
    #[tokio::test]
    #[ignore = "calls the live SearchApi API"]
    async fn searchapi_live() {
        let key = std::env::var("SEARCHAPI_API_KEY").expect("SEARCHAPI_API_KEY must be set");
        let tool = WebSearchTool::new("searchapi".to_string(), None, None, 5, 15)
            .with_searchapi_api_key_override(Some(Some(key)));
        let result = tool
            .search_searchapi("rust programming language")
            .await
            .expect("live search should succeed");
        assert!(
            result.starts_with("Search results for: rust programming language (via SearchApi)")
        );
        assert!(result.contains("1. "), "{result}");
    }
}
