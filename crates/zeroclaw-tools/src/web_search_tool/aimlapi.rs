//! AI/ML API Toolbox backend for `web_search_tool`.
//!
//! The Toolbox runs hosted tools through one endpoint, `POST /v1/tools/run`,
//! authenticated with the same bearer key as the AI/ML API model endpoint.
//! Searches go to its web search tool; each run is billed to the key's
//! account.

use super::{
    WebSearchTool, bounded_body_search_failure, cap_provider_error, cap_result_content,
    collapse_whitespace, http_search_failure, no_results_message, render_results, response_body,
    results_header, toml_error_line, transport_search_failure,
};
use crate::i18n::{get_required_tool_string, get_required_tool_string_with_args};
use std::path::Path;
use std::time::Duration;

/// Toolbox run endpoint. Production searches only ever go to this URL, so the
/// key is only ever sent to `tools.aimlapi.com`.
pub(super) const RUN_URL: &str = "https://tools.aimlapi.com/v1/tools/run";
/// Toolbox web search tool the backend runs.
pub(super) const SEARCH_TOOL: &str = "keenable/v1-search";
/// Dotted prop-path of the key field, in the form `Config::prop_is_env_overridden`
/// takes. Its env-var spelling is `ZEROCLAW_web_search__aimlapi_api_key`.
pub(super) const API_KEY_PROP_PATH: &str = "web_search.aimlapi_api_key";
/// Upper bound on a Toolbox response body, enforced while the body streams in
/// and before any JSON decoding.
pub(super) const RESPONSE_LIMIT_BYTES: usize = 1024 * 1024;
/// Longest query forwarded to the search tool.
pub(super) const MAX_QUERY_CHARS: usize = 500;
/// Stable code for a `config.toml` that fails to parse while the AI/ML API key
/// is being resolved. The parser's own message quotes the offending source
/// line, which for a broken `aimlapi_api_key = "..."` line is the credential,
/// so only this code and a derived line number reach logs and tool history.
pub(super) const CONFIG_PARSE_ERROR_CODE: &str = "web_search.aimlapi.config_parse_error";

impl WebSearchTool {
    /// Read the AI/ML API credential override state out of a loaded `Config`.
    ///
    /// The loader applies `ZEROCLAW_web_search__aimlapi_api_key` to the
    /// in-memory `Config` only, so without this the tool would keep resolving
    /// `[web_search] aimlapi_api_key` from `config.toml`. `None` means no
    /// override is active.
    pub fn aimlapi_api_key_override(
        config: &zeroclaw_config::schema::Config,
    ) -> Option<Option<String>> {
        config
            .prop_is_env_overridden(API_KEY_PROP_PATH)
            .then(|| config.web_search.aimlapi_api_key.clone())
            .map(|key| key.filter(|k| !k.trim().is_empty()))
    }

    /// Record the schema-mirror env override state for the AI/ML API key.
    pub fn with_aimlapi_api_key_override(mut self, override_key: Option<Option<String>>) -> Self {
        self.aimlapi_api_key_override =
            override_key.map(|key| key.filter(|k| !k.trim().is_empty()));
        self
    }

    /// Build the "not configured" error for the AI/ML API key, logging which
    /// lookup produced it (`env_override` or `config`).
    fn aimlapi_api_key_not_configured(source: &'static str) -> anyhow::Error {
        ::zeroclaw_log::record!(
            ERROR,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                .with_attrs(::serde_json::json!({"search_provider": "aimlapi", "source": source})),
            "web_search: AI/ML API key not configured"
        );
        anyhow::Error::msg(get_required_tool_string(
            "tool-web-search-tool-error-aimlapi-api-key-not-configured",
        ))
    }

    /// Resolve the AI/ML API key from `[web_search] aimlapi_api_key`.
    ///
    /// Same contract as the Firecrawl key: no boot-time snapshot, the config
    /// field is re-read (and decrypted) on every call, an active env override
    /// wins outright and a blank override means "not configured".
    pub(super) fn resolve_aimlapi_api_key(&self) -> anyhow::Result<String> {
        if let Some(override_key) = &self.aimlapi_api_key_override {
            return override_key
                .clone()
                .ok_or_else(|| Self::aimlapi_api_key_not_configured("env_override"));
        }

        if self.config_path.as_os_str().is_empty() {
            return Err(Self::aimlapi_api_key_not_configured("config"));
        }

        let contents = std::fs::read_to_string(&self.config_path).map_err(|e| {
            ::zeroclaw_log::record!(
                ERROR,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({
                        "path": self.config_path.display().to_string(),
                        "search_provider": "aimlapi",
                        "error": format!("{}", e),
                    })),
                "web_search: failed to read config for AI/ML API key"
            );
            let path = self.config_path.display().to_string();
            let error = e.to_string();
            anyhow::Error::msg(get_required_tool_string_with_args(
                "tool-web-search-tool-error-aimlapi-config-read",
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
                    "web_search: failed to parse config for AI/ML API key"
                );
                let path = self.config_path.display().to_string();
                let location = line.map_or_else(String::new, |line| {
                    let line = line.to_string();
                    get_required_tool_string_with_args(
                        "tool-web-search-tool-error-aimlapi-config-parse-line",
                        &[("line", &line)],
                    )
                });
                anyhow::Error::msg(get_required_tool_string_with_args(
                    "tool-web-search-tool-error-aimlapi-config-parse",
                    &[
                        ("path", &path),
                        ("error_code", CONFIG_PARSE_ERROR_CODE),
                        ("location", &location),
                    ],
                ))
            })?;

        let raw_key = config
            .web_search
            .aimlapi_api_key
            .filter(|k| !k.trim().is_empty())
            .ok_or_else(|| Self::aimlapi_api_key_not_configured("config"))?;

        if zeroclaw_config::secrets::SecretStore::is_encrypted(&raw_key) {
            let zeroclaw_dir = self.config_path.parent().unwrap_or_else(|| Path::new("."));
            let store =
                zeroclaw_config::secrets::SecretStore::new(zeroclaw_dir, self.secrets_encrypt);
            let plaintext = store.decrypt(&raw_key)?;
            if plaintext.is_empty() {
                return Err(anyhow::Error::msg(get_required_tool_string(
                    "tool-web-search-tool-error-aimlapi-api-key-decrypted-empty",
                )));
            }
            Ok(plaintext)
        } else {
            Ok(raw_key)
        }
    }

    /// Build the Toolbox HTTP client. Redirects are disabled so neither the
    /// bearer key nor the query is ever replayed to an origin a response
    /// names; a redirect surfaces as its own non-2xx status.
    pub(super) fn aimlapi_client(&self) -> reqwest::Result<reqwest::Client> {
        let builder = reqwest::Client::builder()
            .timeout(Duration::from_secs(self.timeout_secs))
            .redirect(reqwest::redirect::Policy::none());
        zeroclaw_config::schema::apply_runtime_proxy_to_builder(builder, "tool.web_search").build()
    }

    pub(super) async fn search_aimlapi(&self, query: &str) -> anyhow::Result<String> {
        let client = self.aimlapi_client()?;
        self.search_aimlapi_with_client(&client, RUN_URL, query)
            .await
    }

    /// Inner Toolbox request, parameterized on the HTTP client and endpoint
    /// URL so request-shape tests can target a local mock server. Production
    /// calls always go through [`Self::search_aimlapi`].
    pub(super) async fn search_aimlapi_with_client(
        &self,
        client: &reqwest::Client,
        url: &str,
        query: &str,
    ) -> anyhow::Result<String> {
        let api_key = self.resolve_aimlapi_api_key()?;

        let body = serde_json::json!({
            "tool": SEARCH_TOOL,
            "input": {
                "query": query.chars().take(MAX_QUERY_CHARS).collect::<String>(),
                "max_results": self.max_results,
            },
        });

        let response = client
            .post(url)
            .bearer_auth(&api_key)
            .header("Accept", "application/json")
            .json(&body)
            .send()
            .await
            .map_err(|err| transport_search_failure("aimlapi", "request", &err))?;

        let status = response.status();
        if !status.is_success() {
            return Err(http_search_failure("aimlapi", status));
        }

        let body = response_body::read_bounded(response, Some(RESPONSE_LIMIT_BYTES))
            .await
            .map_err(|err| match err.downcast_ref::<reqwest::Error>() {
                Some(err) => transport_search_failure("aimlapi", "response", err),
                None => bounded_body_search_failure("aimlapi", "body"),
            })?;
        if body.overflowed {
            return Err(bounded_body_search_failure("aimlapi", "oversized"));
        }
        let json: serde_json::Value = serde_json::from_slice(&body.bytes)
            .map_err(|_| bounded_body_search_failure("aimlapi", "decode"))?;
        self.parse_aimlapi_results(&json, query)
    }

    fn aimlapi_invalid_response() -> anyhow::Error {
        ::zeroclaw_log::record!(
            ERROR,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                .with_attrs(::serde_json::json!({"search_provider": "aimlapi"})),
            "web_search: invalid AI/ML API response"
        );
        anyhow::Error::msg(get_required_tool_string(
            "tool-web-search-tool-error-aimlapi-invalid-response",
        ))
    }

    pub(super) fn parse_aimlapi_results(
        &self,
        json: &serde_json::Value,
        query: &str,
    ) -> anyhow::Result<String> {
        // A completed run can still carry `is_error: true` when the upstream
        // search failed. The message is provider-controlled, so it is bounded
        // before it reaches the model.
        if json.get("is_error").and_then(|v| v.as_bool()) == Some(true) {
            let message = json
                .get("error")
                .and_then(|e| e.get("message"))
                .and_then(|m| m.as_str())
                .map_or_else(
                    || get_required_tool_string("tool-web-search-tool-aimlapi-no-error-details"),
                    ToOwned::to_owned,
                );
            let message = cap_provider_error(&message);
            return Err(anyhow::Error::msg(get_required_tool_string_with_args(
                "tool-web-search-tool-error-aimlapi-api",
                &[("message", &message)],
            )));
        }

        let output = json
            .get("output")
            .ok_or_else(Self::aimlapi_invalid_response)?;
        // Only an explicit array is a valid answer: `[]` means nothing was
        // found, while a missing, null or non-array `results` is a malformed
        // response and must not be reported as an empty search.
        let results = output
            .get("results")
            .and_then(serde_json::Value::as_array)
            .ok_or_else(Self::aimlapi_invalid_response)?;

        let results_with_url = results.iter().filter_map(|result| {
            let field = |name: &str| {
                result
                    .get(name)
                    .and_then(|v| v.as_str())
                    .map(collapse_whitespace)
                    .unwrap_or_default()
            };
            let url = field("url");
            let mut text = field("description");
            if text.is_empty() {
                text = field("snippet");
            }
            (!url.is_empty()).then(|| (field("title"), url, text))
        });

        let mut blocks: Vec<Vec<String>> = Vec::new();
        for (i, (title, url, text)) in results_with_url.take(self.max_results).enumerate() {
            let title = if title.is_empty() {
                get_required_tool_string("tool-web-search-tool-aimlapi-no-title")
            } else {
                cap_result_content(&title)
            };
            let mut block = vec![format!("{}. {}", i + 1, title), format!("   {}", url)];
            if !text.is_empty() {
                block.push(format!("   {}", cap_result_content(&text)));
            }
            blocks.push(block);
        }

        if blocks.is_empty() {
            return Ok(no_results_message(query));
        }

        Ok(render_results(results_header(query, "AI/ML API"), blocks))
    }
}

/// Structured attributes for the AI/ML API config-parse failure record: the
/// path, the stable error code, and the derived line. No parser output.
fn config_parse_attrs(config_path: &Path, line: Option<usize>) -> serde_json::Value {
    serde_json::json!({
        "path": config_path.display().to_string(),
        "search_provider": "aimlapi",
        "error_code": CONFIG_PARSE_ERROR_CODE,
        "line": line,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn aimlapi_tool_with_key(api_key: &str) -> (tempfile::TempDir, WebSearchTool) {
        let tmp = tempfile::tempdir().unwrap();
        let config_path = tmp.path().join("config.toml");
        std::fs::write(
            &config_path,
            format!("[web_search]\naimlapi_api_key = \"{api_key}\"\n"),
        )
        .unwrap();
        let tool = WebSearchTool::new_with_config(
            "aimlapi".to_string(),
            None,
            None,
            None,
            None,
            5,
            15,
            config_path,
            false,
        );
        (tmp, tool)
    }

    #[test]
    fn production_endpoint_is_the_exact_toolbox_host() {
        let url = reqwest::Url::parse(RUN_URL).unwrap();
        assert_eq!(url.scheme(), "https");
        assert_eq!(url.host_str(), Some("tools.aimlapi.com"));
        assert_eq!(url.port(), None);
        assert_eq!(url.path(), "/v1/tools/run");
    }

    #[test]
    fn resolve_key_without_config_path_is_not_configured() {
        let tool = WebSearchTool::new("aimlapi".to_string(), None, None, 5, 15);
        let err = tool.resolve_aimlapi_api_key().unwrap_err().to_string();
        assert!(err.contains("AI/ML API key not configured"), "{err}");
    }

    #[test]
    fn resolve_key_reads_config_and_env_override_wins() {
        let (_tmp, tool) = aimlapi_tool_with_key("stored-key");
        assert_eq!(tool.resolve_aimlapi_api_key().unwrap(), "stored-key");
        let tool = tool.with_aimlapi_api_key_override(Some(Some("env-key".to_string())));
        assert_eq!(tool.resolve_aimlapi_api_key().unwrap(), "env-key");
        let tool = tool.with_aimlapi_api_key_override(Some(Some("  ".to_string())));
        assert!(tool.resolve_aimlapi_api_key().is_err());
    }

    #[test]
    fn malformed_config_line_does_not_leak_the_key() {
        const SECRET: &str = "aimlapi-secret-value";
        let tmp = tempfile::tempdir().unwrap();
        let config_path = tmp.path().join("config.toml");
        std::fs::write(
            &config_path,
            format!("[web_search]\naimlapi_api_key = \"{SECRET}\n"),
        )
        .unwrap();
        let tool = WebSearchTool::new_with_config(
            "aimlapi".to_string(),
            None,
            None,
            None,
            None,
            5,
            15,
            config_path,
            false,
        );
        let msg = tool.resolve_aimlapi_api_key().unwrap_err().to_string();
        assert!(!msg.contains(SECRET), "{msg}");
        assert!(msg.contains(CONFIG_PARSE_ERROR_CODE), "{msg}");
    }

    #[tokio::test]
    async fn execute_routes_aimlapi_to_the_toolbox_and_fails_without_a_key() {
        let tmp = tempfile::tempdir().unwrap();
        let config_path = tmp.path().join("config.toml");
        std::fs::write(&config_path, "[web_search]\n").unwrap();
        let tool = WebSearchTool::new_with_config(
            "aimlapi".to_string(),
            None,
            None,
            None,
            None,
            5,
            15,
            config_path,
            false,
        );
        let err = zeroclaw_api::tool::Tool::execute(&tool, serde_json::json!({"query": "rust"}))
            .await
            .expect_err("a missing key must fail the search");
        assert!(
            err.to_string().contains("AI/ML API key not configured"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn search_sends_bearer_key_and_run_body() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/tools/run"))
            .and(header("authorization", "Bearer toolbox-test-key"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "status": "completed",
                "is_error": false,
                "output": {"results": [
                    {"title": "Rust", "url": "https://rust-lang.org", "description": "", "snippet": "A language\\nempowering everyone"},
                    {"title": "No url", "url": "", "snippet": "skipped"}
                ]}
            })))
            .expect(1)
            .mount(&server)
            .await;

        let (_tmp, tool) = aimlapi_tool_with_key("toolbox-test-key");
        let client = tool.aimlapi_client().unwrap();
        let out = tool
            .search_aimlapi_with_client(&client, &format!("{}/v1/tools/run", server.uri()), "rust")
            .await
            .unwrap();
        assert!(out.contains("(via AI/ML API)"), "{out}");
        assert!(out.contains("1. Rust"), "{out}");
        assert!(out.contains("https://rust-lang.org"), "{out}");
        assert!(!out.contains("skipped"), "{out}");

        let recorded = server.received_requests().await.unwrap();
        let sent: serde_json::Value = serde_json::from_slice(&recorded[0].body).unwrap();
        assert_eq!(sent["tool"], SEARCH_TOOL);
        assert_eq!(sent["input"]["query"], "rust");
        assert_eq!(sent["input"]["max_results"], 5);
    }

    #[tokio::test]
    async fn redirect_is_not_followed_so_the_key_never_reaches_another_host() {
        let foreign = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "is_error": false,
                "output": {"results": []}
            })))
            .expect(0)
            .mount(&foreign)
            .await;

        let origin = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/tools/run"))
            .respond_with(ResponseTemplate::new(307).insert_header(
                "Location",
                format!("{}/v1/tools/run", foreign.uri()).as_str(),
            ))
            .expect(1)
            .mount(&origin)
            .await;

        let (_tmp, tool) = aimlapi_tool_with_key("toolbox-test-key");
        let client = tool.aimlapi_client().unwrap();
        let err = tool
            .search_aimlapi_with_client(&client, &format!("{}/v1/tools/run", origin.uri()), "rust")
            .await
            .expect_err("a redirect must surface as a failure");
        assert!(!err.to_string().contains("toolbox-test-key"), "{err}");
        assert!(
            foreign.received_requests().await.unwrap().is_empty(),
            "the request (and key) must not be replayed to the redirect target"
        );
    }

    #[test]
    fn parse_reports_upstream_errors_and_empty_results() {
        let tool = WebSearchTool::new("aimlapi".to_string(), None, None, 5, 15);
        let err = tool
            .parse_aimlapi_results(
                &serde_json::json!({
                    "is_error": true,
                    "error": {"kind": "provider_error", "message": "The provider answered HTTP 503."}
                }),
                "rust",
            )
            .unwrap_err()
            .to_string();
        assert!(err.contains("HTTP 503"), "{err}");

        let empty = tool
            .parse_aimlapi_results(
                &serde_json::json!({"is_error": false, "output": {"results": []}}),
                "rust",
            )
            .unwrap();
        assert_eq!(empty, "No results found for: rust");

        assert!(
            tool.parse_aimlapi_results(&serde_json::json!({"is_error": false}), "rust")
                .is_err()
        );
    }

    #[test]
    fn parse_rejects_missing_null_or_non_array_results() {
        let tool = WebSearchTool::new("aimlapi".to_string(), None, None, 5, 15);
        for output in [
            serde_json::json!({}),
            serde_json::json!({"results": null}),
            serde_json::json!({"results": {"title": "Rust"}}),
            serde_json::json!({"results": "none"}),
        ] {
            let err = tool
                .parse_aimlapi_results(
                    &serde_json::json!({"is_error": false, "output": output}),
                    "rust",
                )
                .expect_err("malformed results must be a response error");
            let message = err.to_string();
            assert!(
                !message.contains("No results found"),
                "malformed results reported as empty: {message}"
            );
        }
        for json in [
            serde_json::json!({"is_error": false, "output": null}),
            serde_json::json!({"is_error": false}),
        ] {
            let err = tool
                .parse_aimlapi_results(&json, "rust")
                .expect_err("missing or null output must be a response error");
            assert!(!err.to_string().contains("No results found"));
        }
    }
}
