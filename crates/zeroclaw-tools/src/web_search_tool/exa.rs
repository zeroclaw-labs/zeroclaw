use super::{
    WebSearchTool, bounded_body_search_failure, cap_result_content, http_search_failure,
    no_results_message, render_results, results_header, toml_error_line, transport_search_failure,
};
use crate::helpers::response_body;
use crate::i18n::{get_required_tool_string, get_required_tool_string_with_args};
use serde_json::{Value, json};
use std::path::Path;
use std::time::Duration;

/// Exa search endpoint.
const SEARCH_URL: &str = "https://api.exa.ai/search";
/// Upper bound on a response body, enforced while the body streams in.
const RESPONSE_LIMIT_BYTES: usize = 1024 * 1024;
/// Config path of the key. Its env-var spelling is
/// `ZEROCLAW_web_search__exa_api_key`.
const API_KEY_PROP_PATH: &str = "web_search.exa_api_key";
/// Config path of the search type. Its env-var spelling is
/// `ZEROCLAW_web_search__exa_search_type`.
const SEARCH_TYPE_PROP_PATH: &str = "web_search.exa_search_type";
/// Stable code for a `config.toml` that fails to parse while the key is
/// resolved. The parser's own message quotes the offending line, which for a
/// broken `exa_api_key = "..."` line is the credential, so only this code
/// and a line number are reported.
const CONFIG_PARSE_ERROR_CODE: &str = "web_search.exa.config_parse_error";
/// Default `[web_search] exa_search_type`: live retrieval, full parameter
/// set. `"lite"` is the cache-only tier and rejects `contents.summary`,
/// `outputSchema`, `subpages` and freshness parameters.
const DEFAULT_SEARCH_TYPE: &str = "auto";

impl WebSearchTool {
    /// Read the Exa credential override state out of a loaded `Config`.
    ///
    /// `Some(_)` when the config loader applied
    /// `ZEROCLAW_web_search__exa_api_key` to the in-memory `Config` (the
    /// inner value is the effective credential, `None` for a blank
    /// override), and `None` when no override is active, in which case the
    /// tool keeps resolving `[web_search] exa_api_key` from `config.toml`
    /// at use time.
    pub fn exa_api_key_override(
        config: &zeroclaw_config::schema::Config,
    ) -> Option<Option<String>> {
        config
            .prop_is_env_overridden(API_KEY_PROP_PATH)
            .then(|| config.web_search.exa_api_key.clone())
    }

    /// Record the schema-mirror env override state for the Exa key. The
    /// runtime factory passes `Self::exa_api_key_override(config)`; a blank
    /// override means "not configured" and never falls back to the key
    /// stored on disk.
    pub fn with_exa_api_key_override(mut self, override_key: Option<Option<String>>) -> Self {
        self.exa_api_key_override = override_key.map(|key| key.filter(|value| !value.is_empty()));
        self
    }

    /// Read the Exa search-type override state out of a loaded `Config`,
    /// with the same states as [`Self::exa_api_key_override`]: `Some(_)`
    /// only when the loader applied `ZEROCLAW_web_search__exa_search_type`,
    /// `None` when `[web_search] exa_search_type` is resolved from
    /// `config.toml` at use time.
    pub fn exa_search_type_override(
        config: &zeroclaw_config::schema::Config,
    ) -> Option<Option<String>> {
        config
            .prop_is_env_overridden(SEARCH_TYPE_PROP_PATH)
            .then(|| config.web_search.exa_search_type.clone())
    }

    /// Record the schema-mirror env override state for the Exa search type.
    /// The runtime factory passes `Self::exa_search_type_override(config)`;
    /// a blank override selects the default `"auto"` rather than the type
    /// stored on disk, as a blank Autom engine selects Google.
    pub fn with_exa_search_type_override(mut self, override_type: Option<Option<String>>) -> Self {
        self.exa_search_type_override = override_type;
        self
    }

    /// Resolve the effective search type: an active env override wins,
    /// otherwise the value in `config.toml` at use time (`None` when there
    /// is no file to read). A missing or blank value selects `"auto"`; an
    /// unknown name is an error.
    fn resolve_exa_search_type(&self, file_value: Option<&str>) -> anyhow::Result<String> {
        let raw = match &self.exa_search_type_override {
            Some(search_type) => search_type.as_deref(),
            None => file_value,
        };
        resolve_search_type(raw)
    }

    /// Build the "not configured" error, logging which lookup produced it
    /// (`env_override` or `config`).
    fn exa_api_key_not_configured(source: &'static str) -> anyhow::Error {
        ::zeroclaw_log::record!(
            ERROR,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                .with_attrs(json!({"search_provider": "exa", "source": source})),
            "web_search: Exa API key not configured"
        );
        anyhow::Error::msg(get_required_tool_string(
            "tool-web-search-tool-error-exa-api-key-not-configured",
        ))
    }

    /// Resolve the key and search type from `[web_search]`.
    ///
    /// There is no boot-time snapshot: both fields are re-read (and the key
    /// decrypted) on every call, so adding, rotating or removing the key,
    /// or switching `exa_search_type`, takes effect without a restart. An
    /// active env override wins outright for both the key and the search
    /// type; without one, each comes from `config.toml` when there is one
    /// to read.
    pub(super) fn resolve_exa_settings(&self) -> anyhow::Result<(String, String)> {
        // `WebSearchTool::new` leaves the config path empty: there is
        // nothing to read, so only env overrides can configure the key
        // and the search type.
        if self.config_path.as_os_str().is_empty() {
            let key = match &self.exa_api_key_override {
                Some(override_key) => override_key
                    .clone()
                    .ok_or_else(|| Self::exa_api_key_not_configured("env_override"))?,
                None => return Err(Self::exa_api_key_not_configured("config")),
            };
            return Ok((key, self.resolve_exa_search_type(None)?));
        }

        let contents = std::fs::read_to_string(&self.config_path).map_err(|e| {
            ::zeroclaw_log::record!(
                ERROR,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(json!({
                        "path": self.config_path.display().to_string(),
                        "search_provider": "exa",
                        "error": e.to_string(),
                    })),
                "web_search: failed to read config for Exa API key"
            );
            let path = self.config_path.display().to_string();
            let error = e.to_string();
            anyhow::Error::msg(get_required_tool_string_with_args(
                "tool-web-search-tool-error-exa-config-read",
                &[("path", &path), ("error", &error)],
            ))
        })?;

        // Deliberately not `format!("{e}")`: the parser's message quotes the
        // offending source line, which may be the credential itself.
        let config =
            crate::config_file::parse_for_section(&contents, "web_search").map_err(|e| {
                let line = crate::config_file::toml_error(&e)
                    .and_then(|err| toml_error_line(&contents, err));
                ::zeroclaw_log::record!(
                    ERROR,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(config_parse_attrs(&self.config_path, line)),
                    "web_search: failed to parse config for Exa API key"
                );
                let path = self.config_path.display().to_string();
                let location = line.map_or_else(String::new, |line| {
                    let line = line.to_string();
                    get_required_tool_string_with_args(
                        "tool-web-search-tool-error-exa-config-parse-line",
                        &[("line", &line)],
                    )
                });
                anyhow::Error::msg(get_required_tool_string_with_args(
                    "tool-web-search-tool-error-exa-config-parse",
                    &[
                        ("path", &path),
                        ("error_code", CONFIG_PARSE_ERROR_CODE),
                        ("location", &location),
                    ],
                ))
            })?;

        let search_type =
            self.resolve_exa_search_type(config.web_search.exa_search_type.as_deref())?;

        if let Some(override_key) = &self.exa_api_key_override {
            let key = override_key
                .clone()
                .ok_or_else(|| Self::exa_api_key_not_configured("env_override"))?;
            return Ok((key, search_type));
        }

        let raw_key = config
            .web_search
            .exa_api_key
            .filter(|k| !k.is_empty())
            .ok_or_else(|| Self::exa_api_key_not_configured("config"))?;

        let key = if zeroclaw_config::secrets::SecretStore::is_encrypted(&raw_key) {
            let zeroclaw_dir = self.config_path.parent().unwrap_or_else(|| Path::new("."));
            let store =
                zeroclaw_config::secrets::SecretStore::new(zeroclaw_dir, self.secrets_encrypt);
            let plaintext = store.decrypt(&raw_key)?;
            if plaintext.is_empty() {
                return Err(anyhow::Error::msg(get_required_tool_string(
                    "tool-web-search-tool-error-exa-api-key-decrypted-empty",
                )));
            }
            plaintext
        } else {
            raw_key
        };
        Ok((key, search_type))
    }

    /// Build the HTTP client.
    ///
    /// Redirects are disabled so a redirect cannot replay the POST (query
    /// included) to another origin; it surfaces as its own status and is
    /// classified like any other non-2xx answer. The runtime proxy is
    /// applied with the fallible variant: an invalid proxy configuration
    /// fails the search instead of silently sending the query direct. Only
    /// the top-level proxy message is kept, because the error chain can
    /// quote a proxy URL with credentials.
    fn exa_client(&self) -> anyhow::Result<reqwest::Client> {
        let builder = reqwest::Client::builder()
            .timeout(Duration::from_secs(self.timeout_secs))
            .redirect(reqwest::redirect::Policy::none());
        let builder =
            zeroclaw_config::schema::try_apply_runtime_proxy_to_builder(builder, "tool.web_search")
                .map_err(|err| anyhow::Error::msg(err.to_string()))?;
        Ok(builder.build()?)
    }

    pub(super) async fn search_exa(&self, query: &str) -> anyhow::Result<String> {
        self.search_exa_at(SEARCH_URL, query).await
    }

    /// Search `url` with a client built by [`Self::exa_client`], so tests
    /// can point the production client policy at a local mock server.
    async fn search_exa_at(&self, url: &str, query: &str) -> anyhow::Result<String> {
        let client = self.exa_client()?;
        self.search_exa_with_client(&client, url, query).await
    }

    /// Inner request, parameterized on the HTTP client and endpoint URL so
    /// tests can target a local mock server. The query travels in a JSON
    /// body rather than the URL, and the key only in the `x-api-key`
    /// header.
    async fn search_exa_with_client(
        &self,
        client: &reqwest::Client,
        url: &str,
        query: &str,
    ) -> anyhow::Result<String> {
        let (api_key, search_type) = self.resolve_exa_settings()?;

        // `contents` is what attaches page content to each result; without
        // it the response carries no highlights or text to render.
        let body = json!({
            "query": query,
            "type": search_type,
            "numResults": self.max_results,
            "contents": {
                "highlights": true,
                "text": { "maxCharacters": 2000 },
            },
        });

        let response = client
            .post(url)
            .header("x-api-key", &api_key)
            .header("Accept", "application/json")
            .json(&body)
            .send()
            .await
            .map_err(|err| transport_search_failure("exa", "request", &err))?;

        // Error bodies are not echoed: the status class and its hint are
        // what the agent acts on, and the body is provider-controlled text.
        let status = response.status();
        if !status.is_success() {
            return Err(http_search_failure("exa", status));
        }

        let body = response_body::read_bounded(response, Some(RESPONSE_LIMIT_BYTES))
            .await
            .map_err(|err| match err.downcast_ref::<reqwest::Error>() {
                Some(err) => transport_search_failure("exa", "response", err),
                None => bounded_body_search_failure("exa", "body"),
            })?;
        if body.overflowed {
            return Err(bounded_body_search_failure("exa", "oversized"));
        }
        let json: Value = serde_json::from_slice(&body.bytes)
            .map_err(|_| bounded_body_search_failure("exa", "decode"))?;
        self.parse_exa_results(&json, query)
    }

    /// Render `results` from a success body.
    fn parse_exa_results(&self, json: &Value, query: &str) -> anyhow::Result<String> {
        let results = json
            .get("results")
            .and_then(Value::as_array)
            .ok_or_else(invalid_response)?;

        let mut blocks: Vec<Vec<String>> = Vec::new();
        for result in results {
            if blocks.len() == self.max_results {
                break;
            }
            // A hit without a usable URL is of no use to the agent and
            // could not be followed up with `web_fetch`, so it is skipped.
            let Some(url) = result
                .get("url")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|url| is_safe_result_url(url))
            else {
                continue;
            };
            let title = result
                .get("title")
                .and_then(Value::as_str)
                .map(flatten)
                .filter(|title| !title.is_empty())
                .map_or_else(|| url.to_string(), |title| cap_result_content(&title));
            let mut block = vec![
                format!("{}. {}", blocks.len() + 1, title),
                format!("   {url}"),
            ];
            let snippet = snippet_text(result);
            if !snippet.is_empty() {
                block.push(format!("   {}", cap_result_content(&snippet)));
            }
            blocks.push(block);
        }

        if blocks.is_empty() {
            return Ok(no_results_message(query));
        }
        Ok(render_results(results_header(query, "Exa"), blocks))
    }
}

/// Validate `[web_search] exa_search_type`. Only `"auto"` and `"lite"` are
/// accepted; anything else is refused by name rather than silently sent to
/// the API or downgraded to the default.
fn resolve_search_type(raw: Option<&str>) -> anyhow::Result<String> {
    match raw.map(str::trim) {
        None | Some("") => Ok(DEFAULT_SEARCH_TYPE.to_string()),
        Some(value @ ("auto" | "lite")) => Ok(value.to_string()),
        Some(other) => {
            ::zeroclaw_log::record!(
                ERROR,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(json!({"search_provider": "exa", "exa_search_type": other})),
                "web_search: invalid Exa search type"
            );
            let value = format!("{other:?}");
            Err(anyhow::Error::msg(get_required_tool_string_with_args(
                "tool-web-search-tool-error-exa-invalid-search-type",
                &[("value", &value)],
            )))
        }
    }
}

fn invalid_response() -> anyhow::Error {
    ::zeroclaw_log::record!(
        ERROR,
        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
            .with_attrs(json!({"search_provider": "exa"})),
        "web_search: invalid Exa response"
    );
    anyhow::Error::msg(get_required_tool_string(
        "tool-web-search-tool-error-exa-invalid-response",
    ))
}

/// Result URLs are rendered for the model and may be fetched next, so only
/// absolute http(s) URLs with a host and no control characters are kept.
fn is_safe_result_url(url: &str) -> bool {
    !url.chars().any(char::is_control)
        && reqwest::Url::parse(url)
            .is_ok_and(|parsed| matches!(parsed.scheme(), "https" | "http") && parsed.has_host())
}

/// Put provider-supplied text on one line. Control characters become spaces
/// and whitespace runs collapse, so a title or snippet cannot forge an
/// extra numbered result line.
fn flatten(text: &str) -> String {
    text.replace(char::is_control, " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// The joined highlights, or the page text when there are none.
fn snippet_text(result: &Value) -> String {
    let highlights = result
        .get("highlights")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(" ")
        })
        .unwrap_or_default();
    let highlights = flatten(&highlights);
    if !highlights.is_empty() {
        return highlights;
    }
    result
        .get("text")
        .and_then(Value::as_str)
        .map(flatten)
        .unwrap_or_default()
}

/// Structured attributes for the config-parse failure record: the path, the
/// stable error code, and the derived line. No parser output.
fn config_parse_attrs(config_path: &Path, line: Option<usize>) -> Value {
    json!({
        "path": config_path.display().to_string(),
        "search_provider": "exa",
        "error_code": CONFIG_PARSE_ERROR_CODE,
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

    const ENDPOINT_PATH: &str = "/search";

    fn tool(config_path: PathBuf, secrets_encrypt: bool) -> WebSearchTool {
        WebSearchTool::new_with_config(
            "exa".to_string(),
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

    fn tool_with_config(config_toml: &str) -> (tempfile::TempDir, WebSearchTool) {
        let tmp = tempfile::tempdir().unwrap();
        let config_path = tmp.path().join("config.toml");
        std::fs::write(&config_path, config_toml).unwrap();
        let tool = tool(config_path, false);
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

    #[tokio::test]
    async fn execute_without_a_key_fails_before_any_request() {
        // `execute` builds the production client, which reads the
        // process-wide runtime proxy state; hold the guard and reset it
        // so a parallel test's invalid proxy cannot fail this search
        // before the missing-key check.
        let _guard = RuntimeProxyStateGuard::acquire().await;
        set_runtime_proxy_config(ProxyConfig::default());
        let (_tmp, tool) = tool_with_config("[web_search]\n");
        let err = tool
            .execute(json!({"query": "test"}))
            .await
            .expect_err("a missing key must fail the search");
        assert!(
            err.to_string().contains("Exa API key not configured"),
            "{err}"
        );

        let tool = WebSearchTool::new("exa".to_string(), None, None, 5, 15);
        let err = tool.resolve_exa_settings().unwrap_err().to_string();
        assert!(err.contains("Exa API key not configured"), "{err}");
    }

    #[test]
    fn search_type_defaults_to_auto_and_rejects_unknown_values() {
        let (_tmp, tool) = tool_with_config("[web_search]\nexa_api_key = \"k\"\n");
        assert_eq!(tool.resolve_exa_settings().unwrap().1, "auto");

        let (_tmp, tool) =
            tool_with_config("[web_search]\nexa_api_key = \"k\"\nexa_search_type = \"lite\"\n");
        assert_eq!(tool.resolve_exa_settings().unwrap().1, "lite");

        let (_tmp, tool) =
            tool_with_config("[web_search]\nexa_api_key = \"k\"\nexa_search_type = \"deep\"\n");
        let err = tool.resolve_exa_settings().unwrap_err().to_string();
        assert!(err.contains("exa_search_type"), "{err}");
        assert!(err.contains("deep"), "{err}");
    }

    #[tokio::test]
    async fn request_shape_and_results_parsing() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path(ENDPOINT_PATH))
            .and(header("x-api-key", "exa-test-key"))
            .and(header("content-type", "application/json"))
            .and(header("accept", "application/json"))
            .and(body_json(json!({
                "query": "what is rust",
                "type": "auto",
                "numResults": 5,
                "contents": {
                    "highlights": true,
                    "text": { "maxCharacters": 2000 },
                },
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "requestId": "req_test",
                "results": [
                    {
                        "title": "Rust Programming Language",
                        "url": "https://www.rust-lang.org/",
                        "publishedDate": "2026-01-01T00:00:00.000Z",
                        "highlights": ["A language empowering everyone", "to build reliable software."],
                        "text": "ignored when highlights are present"
                    },
                    {
                        "title": "The Rust Book",
                        "url": "https://doc.rust-lang.org/book/",
                        "highlights": [],
                        "text": "Ownership is Rust's most unique feature."
                    },
                    {"url": "https://example.com/bare"}
                ]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let (_tmp, tool) = tool_with_config("[web_search]\nexa_api_key = \"exa-test-key\"\n");
        let result = tool
            .search_exa_with_client(
                &test_client(),
                &format!("{}{ENDPOINT_PATH}", server.uri()),
                "what is rust",
            )
            .await
            .expect("request should succeed against the mock");
        assert_eq!(
            result,
            "Search results for: what is rust (via Exa)\n\
             1. Rust Programming Language\n   https://www.rust-lang.org/\n   \
             A language empowering everyone to build reliable software.\n\
             2. The Rust Book\n   https://doc.rust-lang.org/book/\n   \
             Ownership is Rust's most unique feature.\n\
             3. https://example.com/bare\n   https://example.com/bare"
        );

        // The key travels only in the x-api-key header.
        let recorded = server.received_requests().await.unwrap();
        assert!(recorded[0].url.query().is_none());
        let body = String::from_utf8_lossy(&recorded[0].body).to_string();
        assert!(!body.contains("exa-test-key"), "{body}");
        let sent: Value = serde_json::from_slice(&recorded[0].body).unwrap();
        assert_eq!(sent["contents"]["highlights"], true);
        assert_eq!(sent["type"], "auto");
    }

    #[tokio::test]
    async fn lite_type_is_sent_when_configured() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path(ENDPOINT_PATH))
            .and(body_json(json!({
                "query": "rust",
                "type": "lite",
                "numResults": 5,
                "contents": {
                    "highlights": true,
                    "text": { "maxCharacters": 2000 },
                },
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"results": []})))
            .expect(1)
            .mount(&server)
            .await;

        let (_tmp, tool) =
            tool_with_config("[web_search]\nexa_api_key = \"k\"\nexa_search_type = \"lite\"\n");
        let result = tool
            .search_exa_with_client(
                &test_client(),
                &format!("{}{ENDPOINT_PATH}", server.uri()),
                "rust",
            )
            .await
            .expect("lite request should succeed against the mock");
        assert_eq!(result, "No results found for: rust");
    }

    #[test]
    fn empty_and_invalid_payloads() {
        let tool = WebSearchTool::new("exa".to_string(), None, None, 5, 15);
        assert_eq!(
            tool.parse_exa_results(&json!({"results": []}), "rust")
                .unwrap(),
            "No results found for: rust"
        );
        for json in [
            json!({}),
            json!({"results": "nope"}),
            json!({"results": null}),
            json!([]),
        ] {
            let err = tool.parse_exa_results(&json, "rust").unwrap_err();
            assert!(
                err.to_string().contains("Invalid Exa API response"),
                "{json}: {err}"
            );
        }
    }

    #[tokio::test]
    async fn http_failure_is_classified_without_echoing_the_body() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path(ENDPOINT_PATH))
            .respond_with(ResponseTemplate::new(401).set_body_json(json!({
                "error": "private-body-text"
            })))
            .mount(&server)
            .await;
        let (_tmp, tool) = tool_with_config("[web_search]\nexa_api_key = \"exa-test-key\"\n");
        let err = tool
            .search_exa_with_client(
                &test_client(),
                &format!("{}{ENDPOINT_PATH}", server.uri()),
                "private-query-marker",
            )
            .await
            .expect_err("a non-2xx answer must surface as an error");
        let msg = format!("{err:#}");
        assert!(msg.starts_with("exa search failed ("), "{msg}");
        assert!(
            msg.contains("search_status=client_error, http=401"),
            "{msg}"
        );
        assert!(!msg.contains("private-body-text"), "{msg}");
        assert!(!msg.contains("private-query-marker"), "{msg}");
    }

    /// An invalid proxy config must fail the search before any request.
    /// The best-effort proxy helper would send the query direct instead,
    /// exposing the user's IP and query outside their chosen route.
    #[tokio::test]
    async fn invalid_proxy_config_fails_closed() {
        let _guard = RuntimeProxyStateGuard::acquire().await;
        let destination = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"results": []})))
            .expect(0)
            .mount(&destination)
            .await;
        set_runtime_proxy_config(ProxyConfig {
            enabled: true,
            scope: ProxyScope::Services,
            services: vec!["tool.web_search".into()],
            all_proxy: Some("not a proxy url".into()),
            no_proxy: vec!["127.0.0.1".into(), "localhost".into()],
            ..Default::default()
        });
        let (_tmp, tool) = tool_with_config("[web_search]\nexa_api_key = \"exa-test-key\"\n");
        let err = tool
            .search_exa_at(&format!("{}{ENDPOINT_PATH}", destination.uri()), "rust")
            .await
            .expect_err("an invalid proxy config must fail the search");
        assert_eq!(
            err.to_string(),
            "Invalid runtime proxy configuration for tool.web_search"
        );
        assert!(destination.received_requests().await.unwrap().is_empty());
    }

    /// Encrypted keys decrypt at use time, and the same tool instance
    /// picks up rotation and removal on disk without a restart. The
    /// `x-api-key` header on the wire is what proves which key was used.
    #[tokio::test]
    async fn encrypted_key_decrypts_and_rotation_and_removal_take_effect() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path(ENDPOINT_PATH))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"results": []})))
            .mount(&server)
            .await;
        let url = format!("{}{ENDPOINT_PATH}", server.uri());

        let tmp = tempfile::tempdir().unwrap();
        let config_path = tmp.path().join("config.toml");
        let store = zeroclaw_config::secrets::SecretStore::new(tmp.path(), true);
        let encrypted = store.encrypt("exa-secret-key").unwrap();
        std::fs::write(
            &config_path,
            format!("[web_search]\nexa_api_key = \"{encrypted}\"\n"),
        )
        .unwrap();
        let tool = tool(config_path.clone(), true);
        tool.search_exa_with_client(&test_client(), &url, "rust")
            .await
            .expect("encrypted key should decrypt and search");

        // Rotation on disk is picked up by the same instance.
        std::fs::write(
            &config_path,
            "[web_search]\nexa_api_key = \"rotated-key\"\n",
        )
        .unwrap();
        tool.search_exa_with_client(&test_client(), &url, "rust")
            .await
            .expect("rotated key should search");

        let recorded = server.received_requests().await.unwrap();
        assert_eq!(recorded.len(), 2);
        assert_eq!(recorded[0].headers["x-api-key"], "exa-secret-key");
        assert_eq!(recorded[1].headers["x-api-key"], "rotated-key");

        // Removal reports "not configured" and sends nothing.
        std::fs::write(&config_path, "[web_search]\n").unwrap();
        let err = tool
            .search_exa_with_client(&test_client(), &url, "rust")
            .await
            .expect_err("a removed key must fail the search");
        assert!(
            err.to_string().contains("Exa API key not configured"),
            "{err}"
        );
        assert_eq!(server.received_requests().await.unwrap().len(), 2);
    }

    /// An env override wins over the key on disk, and a blank override
    /// suppresses the saved key instead of falling back to it.
    #[tokio::test]
    async fn env_override_wins_and_blank_override_suppresses_disk_key() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path(ENDPOINT_PATH))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"results": []})))
            .mount(&server)
            .await;
        let url = format!("{}{ENDPOINT_PATH}", server.uri());

        let tmp = tempfile::tempdir().unwrap();
        let config_path = tmp.path().join("config.toml");
        std::fs::write(&config_path, "[web_search]\nexa_api_key = \"disk-key\"\n").unwrap();

        let env_tool = tool(config_path.clone(), false)
            .with_exa_api_key_override(Some(Some("env-key".to_string())));
        env_tool
            .search_exa_with_client(&test_client(), &url, "rust")
            .await
            .expect("env override key should search");
        let recorded = server.received_requests().await.unwrap();
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].headers["x-api-key"], "env-key");

        for blank in [None, Some(String::new())] {
            let blank_tool =
                tool(config_path.clone(), false).with_exa_api_key_override(Some(blank));
            let err = blank_tool
                .search_exa_with_client(&test_client(), &url, "rust")
                .await
                .expect_err("a blank override must suppress the disk key");
            assert!(
                err.to_string().contains("Exa API key not configured"),
                "{err}"
            );
        }
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }

    /// An env search-type override wins over the file value: the outgoing
    /// JSON says `lite` even though `config.toml` says `auto`, so a
    /// cache-only deployment is never silently billed at the `auto` rate.
    /// A blank override selects the default `auto` rather than the file
    /// value, as a blank Autom engine selects Google.
    #[tokio::test]
    async fn search_type_env_override_wins_over_disk() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path(ENDPOINT_PATH))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"results": []})))
            .mount(&server)
            .await;
        let url = format!("{}{ENDPOINT_PATH}", server.uri());

        let (_tmp, tool) =
            tool_with_config("[web_search]\nexa_api_key = \"k\"\nexa_search_type = \"auto\"\n");
        let tool = tool.with_exa_search_type_override(Some(Some("lite".to_string())));
        tool.search_exa_with_client(&test_client(), &url, "rust")
            .await
            .expect("env lite override should search");
        let recorded = server.received_requests().await.unwrap();
        assert_eq!(recorded.len(), 1);
        let sent: Value = serde_json::from_slice(&recorded[0].body).unwrap();
        assert_eq!(sent["type"], "lite");

        // A blank override selects `auto` rather than the on-disk `lite`.
        let (_tmp, tool) =
            tool_with_config("[web_search]\nexa_api_key = \"k\"\nexa_search_type = \"lite\"\n");
        let tool = tool.with_exa_search_type_override(Some(None));
        assert_eq!(tool.resolve_exa_settings().unwrap().1, "auto");

        // An unknown override value is refused by name, like a file value.
        let tool = tool.with_exa_search_type_override(Some(Some("deep".to_string())));
        let err = tool.resolve_exa_settings().unwrap_err().to_string();
        assert!(err.contains("exa_search_type"), "{err}");
        assert!(err.contains("deep"), "{err}");
    }
}
