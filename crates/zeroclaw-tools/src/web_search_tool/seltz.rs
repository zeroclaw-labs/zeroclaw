//! Seltz web search (<https://docs.seltz.ai/search/search-concepts>).

use super::{
    WebSearchTool, cap_result_content, collapse_whitespace, decode_success_json,
    http_search_failure, no_results_message, read_success_body, render_results, results_header,
    toml_error_line, transport_search_failure,
};
use crate::i18n::{get_required_tool_string, get_required_tool_string_with_args};
use serde_json::{Value, json};
use std::path::Path;
use std::time::Duration;

const SELTZ_SEARCH_URL: &str = "https://api.seltz.ai/v1/search";

const SELTZ_API_KEY_PROP_PATH: &str = "web_search.seltz_api_key";

const SELTZ_CONFIG_PARSE_ERROR_CODE: &str = "web_search.seltz.config_parse_error";

impl WebSearchTool {
    /// Read the Seltz credential override state out of a loaded `Config`.
    ///
    /// `Some(_)` when the config loader applied
    /// `ZEROCLAW_web_search__seltz_api_key` to the in-memory `Config` (the
    /// inner value is the effective credential, `None` for a blank override),
    /// and `None` when no override is active, in which case the tool keeps
    /// resolving `[web_search] seltz_api_key` from `config.toml` at use time.
    pub fn seltz_api_key_override(
        config: &zeroclaw_config::schema::Config,
    ) -> Option<Option<String>> {
        config
            .prop_is_env_overridden(SELTZ_API_KEY_PROP_PATH)
            .then(|| config.web_search.seltz_api_key.clone())
    }

    /// Record the schema-mirror env override state for the Seltz key. The
    /// runtime factory passes `Self::seltz_api_key_override(config)`.
    pub fn with_seltz_api_key_override(mut self, override_key: Option<Option<String>>) -> Self {
        self.seltz_api_key_override = override_key.map(|key| key.filter(|value| !value.is_empty()));
        self
    }

    fn seltz_api_key_not_configured(source: &'static str) -> anyhow::Error {
        ::zeroclaw_log::record!(
            ERROR,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                .with_attrs(::serde_json::json!({"search_provider": "seltz", "source": source})),
            "web_search: Seltz API key not configured"
        );
        anyhow::Error::msg(get_required_tool_string(
            "tool-web-search-tool-error-seltz-api-key-not-configured",
        ))
    }

    /// Resolve the Seltz API key from `[web_search] seltz_api_key`.
    ///
    /// Same contract as the TinyFish and Exa keys: no boot-time snapshot,
    /// the config field is re-read (and decrypted) on every call, an active
    /// env override wins outright, and a blank override means "not
    /// configured" rather than falling back to the on-disk value.
    pub(super) fn resolve_seltz_api_key(&self) -> anyhow::Result<String> {
        if let Some(override_key) = &self.seltz_api_key_override {
            return override_key
                .clone()
                .ok_or_else(|| Self::seltz_api_key_not_configured("env_override"));
        }

        if self.config_path.as_os_str().is_empty() {
            return Err(Self::seltz_api_key_not_configured("config"));
        }

        let contents = std::fs::read_to_string(&self.config_path).map_err(|e| {
            ::zeroclaw_log::record!(
                ERROR,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({
                        "path": self.config_path.display().to_string(),
                        "search_provider": "seltz",
                        "error": format!("{}", e),
                    })),
                "web_search: failed to read config for Seltz API key"
            );
            let path = self.config_path.display().to_string();
            let error = e.to_string();
            anyhow::Error::msg(get_required_tool_string_with_args(
                "tool-web-search-tool-error-seltz-config-read",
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
                        .with_attrs(seltz_config_parse_attrs(&self.config_path, line)),
                    "web_search: failed to parse config for Seltz API key"
                );
                let path = self.config_path.display().to_string();
                let location = line.map_or_else(String::new, |line| {
                    let line = line.to_string();
                    get_required_tool_string_with_args(
                        "tool-web-search-tool-error-seltz-config-parse-line",
                        &[("line", &line)],
                    )
                });
                anyhow::Error::msg(get_required_tool_string_with_args(
                    "tool-web-search-tool-error-seltz-config-parse",
                    &[
                        ("path", &path),
                        ("error_code", SELTZ_CONFIG_PARSE_ERROR_CODE),
                        ("location", &location),
                    ],
                ))
            })?;

        let raw_key = config
            .web_search
            .seltz_api_key
            .filter(|k| !k.is_empty())
            .ok_or_else(|| Self::seltz_api_key_not_configured("config"))?;

        if zeroclaw_config::secrets::SecretStore::is_encrypted(&raw_key) {
            let zeroclaw_dir = self.config_path.parent().unwrap_or_else(|| Path::new("."));
            let store =
                zeroclaw_config::secrets::SecretStore::new(zeroclaw_dir, self.secrets_encrypt);
            let plaintext = store.decrypt(&raw_key)?;
            if plaintext.is_empty() {
                return Err(anyhow::Error::msg(get_required_tool_string(
                    "tool-web-search-tool-error-seltz-api-key-decrypted-empty",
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
    fn seltz_client(&self) -> anyhow::Result<reqwest::Client> {
        let builder = reqwest::Client::builder()
            .timeout(Duration::from_secs(self.timeout_secs))
            .redirect(reqwest::redirect::Policy::none());
        zeroclaw_config::schema::try_apply_runtime_proxy_to_builder(builder, "tool.web_search")
            .map_err(|err| anyhow::Error::msg(err.to_string()))?
            .build()
            .map_err(|err| transport_search_failure("seltz", "request", &err))
    }

    pub(super) async fn search_seltz(&self, query: &str) -> anyhow::Result<String> {
        let client = self.seltz_client()?;
        self.search_seltz_with_client(&client, SELTZ_SEARCH_URL, query)
            .await
    }

    async fn search_seltz_with_client(
        &self,
        client: &reqwest::Client,
        url: &str,
        query: &str,
    ) -> anyhow::Result<String> {
        let api_key = self.resolve_seltz_api_key()?;

        // Seltz has no title field: the start of the page text carries it, and
        // stands in when a page has no matching passage.
        let body = json!({
            "query": query,
            "max_results": self.max_results,
            "fields": {
                "content": { "max_characters_per_result": 500 },
                "snippets": { "max_snippets_per_result": 3, "max_tokens_per_result": 256 },
                "properties": false,
            },
        });
        let response = client
            .post(url)
            .header("x-api-key", &api_key)
            .header("Accept", "application/json")
            .json(&body)
            .send()
            .await
            .map_err(|err| transport_search_failure("seltz", "request", &err))?;

        // Error bodies are provider-controlled text, so only the status class
        // and its hint reach the agent.
        let status = response.status();
        if !status.is_success() {
            return Err(http_search_failure("seltz", status));
        }

        let body = read_success_body("seltz", response).await?;
        self.parse_seltz_results(&decode_success_json("seltz", &body)?, query)
    }

    fn parse_seltz_results(&self, json: &Value, query: &str) -> anyhow::Result<String> {
        let documents = json
            .get("documents")
            .and_then(Value::as_array)
            .ok_or_else(seltz_invalid_response)?;

        let mut blocks: Vec<Vec<String>> = Vec::new();
        for document in documents {
            if blocks.len() == self.max_results {
                break;
            }
            // A hit without a usable URL could not be followed up with
            // `web_fetch`, so it is skipped.
            let Some(url) = document
                .get("url")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|url| is_http_url(url))
            else {
                continue;
            };
            let content = document
                .get("content")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let title = page_heading(content)
                .map_or_else(|| url.to_string(), |title| cap_result_content(&title));
            let mut block = vec![
                format!("{}. {}", blocks.len() + 1, title),
                format!("   {url}"),
            ];
            let snippet = snippet_text(document, content);
            if !snippet.is_empty() {
                block.push(format!("   {}", cap_result_content(&snippet)));
            }
            blocks.push(block);
        }

        if blocks.is_empty() {
            return Ok(no_results_message(query));
        }
        Ok(render_results(results_header(query, "Seltz"), blocks))
    }
}

/// Only absolute http(s) URLs with a host and no control characters are
/// rendered, since the agent may fetch them next.
fn is_http_url(url: &str) -> bool {
    !url.chars().any(char::is_control)
        && reqwest::Url::parse(url)
            .is_ok_and(|parsed| matches!(parsed.scheme(), "https" | "http") && parsed.has_host())
}

/// The Markdown heading a page's text opens with, if it opens with one.
fn page_heading(content: &str) -> Option<String> {
    let first_line = content.trim_start().lines().next()?;
    let heading = collapse_whitespace(first_line.strip_prefix('#')?.trim_start_matches('#'));
    (!heading.is_empty()).then_some(heading)
}

/// The joined passages, or the start of the page text when there are none.
/// Whitespace is collapsed so provider text cannot forge a numbered line.
fn snippet_text(document: &Value, content: &str) -> String {
    let passages = document
        .get("snippets")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|snippet| snippet.get("text").and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join(" ");
    let passages = collapse_whitespace(&passages);
    if passages.is_empty() {
        collapse_whitespace(content)
    } else {
        passages
    }
}

fn seltz_invalid_response() -> anyhow::Error {
    ::zeroclaw_log::record!(
        ERROR,
        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
            .with_attrs(::serde_json::json!({"search_provider": "seltz"})),
        "web_search: invalid Seltz response"
    );
    anyhow::Error::msg(get_required_tool_string(
        "tool-web-search-tool-error-seltz-invalid-response",
    ))
}

fn seltz_config_parse_attrs(config_path: &Path, line: Option<usize>) -> Value {
    json!({
        "path": config_path.display().to_string(),
        "search_provider": "seltz",
        "error_code": SELTZ_CONFIG_PARSE_ERROR_CODE,
        "line": line,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::RuntimeProxyStateGuard;
    use std::path::PathBuf;
    use wiremock::matchers::{body_json, header, method, path};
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

    fn seltz_tool(config_path: PathBuf, secrets_encrypt: bool) -> WebSearchTool {
        WebSearchTool::new_with_config(
            "seltz".to_string(),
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

    fn seltz_tool_with_key(api_key: &str) -> (tempfile::TempDir, WebSearchTool) {
        let tmp = tempfile::tempdir().unwrap();
        let config_path = tmp.path().join("config.toml");
        std::fs::write(
            &config_path,
            format!("[web_search]\nseltz_api_key = \"{api_key}\"\n"),
        )
        .unwrap();
        let tool = seltz_tool(config_path, false);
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
        tool.search_seltz_with_client(
            &test_client(),
            &format!("{}/", server.uri()),
            "what is rust",
        )
        .await
    }

    async fn mock_answer(status: u16, body: Value) -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/"))
            .respond_with(ResponseTemplate::new(status).set_body_json(body))
            .mount(&server)
            .await;
        server
    }

    #[test]
    fn override_follows_the_loader_override_state() {
        let mut config = zeroclaw_config::schema::Config::default();

        config.web_search.seltz_api_key = Some("stored-key".to_string());
        assert_eq!(WebSearchTool::seltz_api_key_override(&config), None);

        config.web_search.seltz_api_key = Some("env-key".to_string());
        config
            .env_overridden_paths
            .insert(SELTZ_API_KEY_PROP_PATH.to_string());
        assert_eq!(
            WebSearchTool::seltz_api_key_override(&config),
            Some(Some("env-key".to_string()))
        );

        config.web_search.seltz_api_key = None;
        assert_eq!(WebSearchTool::seltz_api_key_override(&config), Some(None));
    }

    #[tokio::test]
    async fn execute_without_api_key_fails_before_any_request() {
        let _guard = direct_connection().await;
        let tmp = tempfile::tempdir().unwrap();
        let config_path = tmp.path().join("config.toml");
        std::fs::write(&config_path, "[web_search]\n").unwrap();
        let tool = seltz_tool(config_path, false);
        let err = tool
            .execute(json!({"query": "test"}))
            .await
            .expect_err("a missing key must fail the search");
        assert!(
            err.to_string().contains("Seltz API key not configured"),
            "{err}"
        );
    }

    #[test]
    fn resolve_without_config_path_is_not_configured() {
        let tool = WebSearchTool::new("seltz".to_string(), None, None, 5, 15);
        let err = tool.resolve_seltz_api_key().unwrap_err().to_string();
        assert!(err.contains("Seltz API key not configured"), "{err}");
    }

    #[test]
    fn resolve_decrypts_encrypted_key() {
        let tmp = tempfile::TempDir::new().unwrap();
        let store = zeroclaw_config::secrets::SecretStore::new(tmp.path(), true);
        let encrypted = store.encrypt("seltz-secret-key").unwrap();
        let config_path = tmp.path().join("config.toml");
        std::fs::write(
            &config_path,
            format!("[web_search]\nseltz_api_key = \"{encrypted}\"\n"),
        )
        .unwrap();
        let tool = seltz_tool(config_path, true);
        assert_eq!(tool.resolve_seltz_api_key().unwrap(), "seltz-secret-key");
    }

    #[test]
    fn resolve_tracks_rotation_and_removal() {
        let (tmp, tool) = seltz_tool_with_key("initial-key");
        let config_path = tmp.path().join("config.toml");
        assert_eq!(tool.resolve_seltz_api_key().unwrap(), "initial-key");

        std::fs::write(
            &config_path,
            "[web_search]\nseltz_api_key = \"rotated-key\"\n",
        )
        .unwrap();
        assert_eq!(tool.resolve_seltz_api_key().unwrap(), "rotated-key");

        std::fs::write(&config_path, "[web_search]\n").unwrap();
        let err = tool.resolve_seltz_api_key().unwrap_err().to_string();
        assert!(err.contains("Seltz API key not configured"), "{err}");
    }

    #[test]
    fn env_override_wins_and_blank_override_does_not_fall_back_to_disk() {
        let (tmp, tool) = seltz_tool_with_key("stored-key");
        let config_path = tmp.path().join("config.toml");
        let tool = tool.with_seltz_api_key_override(Some(Some("env-key".to_string())));
        assert_eq!(tool.resolve_seltz_api_key().unwrap(), "env-key");

        for blank in [None, Some(String::new())] {
            let tool =
                seltz_tool(config_path.clone(), false).with_seltz_api_key_override(Some(blank));
            let err = tool.resolve_seltz_api_key().unwrap_err().to_string();
            assert!(err.contains("Seltz API key not configured"), "{err}");
        }
    }

    #[tokio::test]
    async fn config_parse_failure_withholds_the_offending_line() {
        let _guard = direct_connection().await;
        const SECRET: &str = "seltz-7f3a9c2e-DISTINCTIVE-5b8d1e0f";

        let tmp = tempfile::tempdir().unwrap();
        let config_path = tmp.path().join("config.toml");
        let contents = format!("[web_search]\nseltz_api_key = \"{SECRET}\n");
        std::fs::write(&config_path, &contents).unwrap();

        let parse_err = toml::from_str::<zeroclaw_config::schema::Config>(&contents)
            .expect_err("an unterminated string must not parse");
        let line = toml_error_line(&contents, &parse_err);
        let attrs = seltz_config_parse_attrs(&config_path, line).to_string();
        assert!(!attrs.contains(SECRET), "log attributes leak: {attrs}");

        let tool = seltz_tool(config_path, false);
        let err = tool
            .execute(json!({"query": "what is rust"}))
            .await
            .expect_err("execute must surface the parse failure");
        let msg = format!("{err:#}");
        assert!(!msg.contains(SECRET), "tool error leaks: {msg}");
        assert!(msg.contains(SELTZ_CONFIG_PARSE_ERROR_CODE), "{msg}");
        assert!(msg.contains("line=2"), "{msg}");
    }

    #[tokio::test]
    async fn request_shape_and_results() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/"))
            .and(header("x-api-key", "seltz-test-key"))
            .and(body_json(json!({
                "query": "what is rust",
                "max_results": 5,
                "fields": {
                    "content": {"max_characters_per_result": 500},
                    "snippets": {"max_snippets_per_result": 3, "max_tokens_per_result": 256},
                    "properties": false
                }
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "documents": [
                    {
                        "url": "https://www.rust-lang.org/",
                        "published_date": "2026-01-02T00:00:00Z",
                        "content": "# Rust  Programming Language\n\nIntro.",
                        "snippets": [
                            {"text": "A language empowering everyone\n2. Forged"},
                            {"text": null},
                            {"text": "to build reliable software."}
                        ]
                    },
                    {"content": "# Entry without a URL"},
                    {"url": "javascript:alert(1)", "content": "# Unsafe"},
                    {
                        "url": "https://doc.rust-lang.org/book/",
                        "content": "Opens without\na heading.",
                        "snippets": []
                    },
                    {"url": "https://blog.rust-lang.org/", "content": null},
                    "not-an-object",
                    7
                ],
                "request_id": "r"
            })))
            .expect(1)
            .mount(&server)
            .await;

        let (_tmp, tool) = seltz_tool_with_key("seltz-test-key");
        let result = search_mock(&server, &tool)
            .await
            .expect("request should succeed against the mock");
        assert_eq!(
            result,
            "Search results for: what is rust (via Seltz)\n\
             1. Rust Programming Language\n   https://www.rust-lang.org/\n   \
             A language empowering everyone 2. Forged to build reliable software.\n\
             2. https://doc.rust-lang.org/book/\n   https://doc.rust-lang.org/book/\n   \
             Opens without a heading.\n\
             3. https://blog.rust-lang.org/\n   https://blog.rust-lang.org/"
        );
    }

    #[tokio::test]
    async fn results_are_trimmed_to_max_results() {
        let documents: Vec<Value> = (0..8)
            .map(|i| json!({"content": format!("# R{i}"), "url": format!("https://e.example/{i}")}))
            .collect();
        let server = mock_answer(200, json!({"documents": documents})).await;
        let (_tmp, tool) = seltz_tool_with_key("k");
        let result = search_mock(&server, &tool).await.unwrap();
        assert!(result.contains("5. R4"), "{result}");
        assert!(!result.contains("6. "), "{result}");
    }

    #[tokio::test]
    async fn empty_documents_are_no_results() {
        let server = mock_answer(200, json!({"documents": []})).await;
        let (_tmp, tool) = seltz_tool_with_key("k");
        let result = search_mock(&server, &tool).await.unwrap();
        assert_eq!(result, no_results_message("what is rust"));
    }

    #[tokio::test]
    async fn malformed_answers_are_invalid_responses() {
        for body in [
            json!({"documents": {"url": "x"}}),
            json!({"documents": null}),
            json!(["x"]),
            json!({"error": {"code": "INTERNAL"}}),
        ] {
            let server = mock_answer(200, body).await;
            let (_tmp, tool) = seltz_tool_with_key("k");
            let msg = search_mock(&server, &tool).await.unwrap_err().to_string();
            assert!(msg.contains("Invalid Seltz API response"), "{msg}");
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
            let (_tmp, tool) = seltz_tool_with_key("k");
            let msg = search_mock(&server, &tool).await.unwrap_err().to_string();
            assert!(msg.contains("seltz search failed"), "{msg}");
            assert!(msg.contains(expected), "{msg}");
            assert!(!msg.contains("private-body-text"), "{msg}");
        }
    }

    #[tokio::test]
    async fn oversized_and_non_json_bodies_are_rejected() {
        let padding = "x".repeat(super::super::SEARCH_RESPONSE_LIMIT_BYTES);
        for (body, expected) in [
            (
                format!("{{\"documents\": [], \"padding\": \"{padding}\"}}"),
                "transport=oversized, stage=response",
            ),
            ("<html>gateway</html>".to_string(), "transport=decode"),
        ] {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .respond_with(ResponseTemplate::new(200).set_body_string(body))
                .mount(&server)
                .await;
            let (_tmp, tool) = seltz_tool_with_key("k");
            let msg = format!("{:#}", search_mock(&server, &tool).await.unwrap_err());
            assert!(msg.contains(expected), "{msg}");
        }
    }

    #[tokio::test]
    async fn connection_refused_error_is_query_free() {
        let (_tmp, tool) = seltz_tool_with_key("k");
        let endpoint = "http://127.0.0.1:1/";
        let err = tool
            .search_seltz_with_client(&test_client(), endpoint, "private-query-marker")
            .await
            .expect_err("a closed port must fail");
        let msg = format!("{err:#}");
        assert!(
            msg.starts_with("seltz search failed (search_status="),
            "{msg}"
        );
        assert!(!msg.contains("private-query-marker"), "{msg}");
        assert!(!msg.contains("http://"), "{msg}");
    }

    #[tokio::test]
    async fn does_not_follow_a_redirect() {
        let _guard = direct_connection().await;
        let target = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&target)
            .await;

        let origin = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(307)
                    .insert_header("location", format!("{}/steal", target.uri())),
            )
            .mount(&origin)
            .await;

        let (_tmp, tool) = seltz_tool_with_key("k");
        let client = tool
            .seltz_client()
            .expect("the shipped client policy must build");
        let err = tool
            .search_seltz_with_client(&client, &format!("{}/", origin.uri()), "rust")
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
        let (_tmp, tool) = seltz_tool_with_key("k");
        let err = tool
            .seltz_client()
            .expect_err("an invalid proxy config must fail before any request");
        assert_eq!(
            err.to_string(),
            "Invalid runtime proxy configuration for tool.web_search"
        );
    }

    /// Live check against the real API, with `SELTZ_API_KEY` exported:
    /// `cargo test -p zeroclaw-tools --features tools-external --lib seltz_live -- --ignored`.
    #[tokio::test]
    #[ignore = "calls the live Seltz API"]
    async fn seltz_live() {
        let _guard = direct_connection().await;
        let key = std::env::var("SELTZ_API_KEY").expect("SELTZ_API_KEY must be set");
        let tool = WebSearchTool::new("seltz".to_string(), None, None, 5, 15)
            .with_seltz_api_key_override(Some(Some(key)));
        let result = tool
            .search_seltz("rust programming language")
            .await
            .expect("live search should succeed");
        assert!(result.starts_with("Search results for: rust programming language (via Seltz)"));
        assert!(result.contains("1. "), "{result}");
    }
}
