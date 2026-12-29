use super::{
    WebSearchTool, bounded_body_search_failure, cap_result_content, http_search_failure,
    no_results_message, render_results, results_header, toml_error_line, transport_search_failure,
};
use crate::helpers::response_body;
use crate::i18n::{get_required_tool_string, get_required_tool_string_with_args};
use serde_json::{Value, json};
use std::path::Path;
use std::time::Duration;

/// SpecStream web search endpoint.
const SEARCH_URL: &str = "https://api.specstream.ai/v1/web-search";
/// The cheaper of the two speed tiers. A constant rather than a config key:
/// there is no operator use case for the slower tier yet.
const SPEED: &str = "fast";
/// Longest `q` the API accepts. A longer agent query would be rejected
/// outright, so it is cut instead.
const MAX_QUERY_CHARS: usize = 2000;
/// Upper bound on a response body, enforced while the body streams in.
const RESPONSE_LIMIT_BYTES: usize = 1024 * 1024;
/// Config path of the key. Its env-var spelling is
/// `ZEROCLAW_web_search__specstream_api_key`.
const API_KEY_PROP_PATH: &str = "web_search.specstream_api_key";
/// Stable code for a `config.toml` that fails to parse while the key is
/// resolved. The parser's own message quotes the offending line, which for a
/// broken `specstream_api_key = "..."` line is the credential, so only this
/// code and a line number are reported.
const CONFIG_PARSE_ERROR_CODE: &str = "web_search.specstream.config_parse_error";

impl WebSearchTool {
    /// Read the SpecStream credential override state out of a loaded `Config`.
    ///
    /// `Some(_)` when the config loader applied
    /// `ZEROCLAW_web_search__specstream_api_key` to the in-memory `Config`
    /// (the inner value is the effective credential, `None` for a blank
    /// override), and `None` when no override is active, in which case the
    /// tool keeps resolving `[web_search] specstream_api_key` from
    /// `config.toml` at use time.
    pub fn specstream_api_key_override(
        config: &zeroclaw_config::schema::Config,
    ) -> Option<Option<String>> {
        config
            .prop_is_env_overridden(API_KEY_PROP_PATH)
            .then(|| config.web_search.specstream_api_key.clone())
    }

    /// Record the schema-mirror env override state for the SpecStream key.
    /// The runtime factory passes `Self::specstream_api_key_override(config)`;
    /// a blank override means "not configured" and never falls back to the
    /// key stored on disk.
    pub fn with_specstream_api_key_override(
        mut self,
        override_key: Option<Option<String>>,
    ) -> Self {
        self.specstream_api_key_override =
            override_key.map(|key| key.filter(|value| !value.is_empty()));
        self
    }

    /// Build the "not configured" error, logging which lookup produced it
    /// (`env_override` or `config`).
    fn specstream_api_key_not_configured(source: &'static str) -> anyhow::Error {
        ::zeroclaw_log::record!(
            ERROR,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                .with_attrs(json!({"search_provider": "specstream", "source": source})),
            "web_search: SpecStream API key not configured"
        );
        anyhow::Error::msg(get_required_tool_string(
            "tool-web-search-tool-error-specstream-api-key-not-configured",
        ))
    }

    /// Resolve the key from `[web_search] specstream_api_key`.
    ///
    /// There is no boot-time snapshot: the config field is re-read (and
    /// decrypted) on every call, so adding, rotating or removing the key takes
    /// effect without a restart. An active env override wins outright.
    pub(super) fn resolve_specstream_api_key(&self) -> anyhow::Result<String> {
        if let Some(override_key) = &self.specstream_api_key_override {
            return override_key
                .clone()
                .ok_or_else(|| Self::specstream_api_key_not_configured("env_override"));
        }

        // `WebSearchTool::new` leaves the config path empty: there is nothing
        // to read, so no key can be configured.
        if self.config_path.as_os_str().is_empty() {
            return Err(Self::specstream_api_key_not_configured("config"));
        }

        let contents = std::fs::read_to_string(&self.config_path).map_err(|e| {
            ::zeroclaw_log::record!(
                ERROR,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(json!({
                        "path": self.config_path.display().to_string(),
                        "search_provider": "specstream",
                        "error": e.to_string(),
                    })),
                "web_search: failed to read config for SpecStream API key"
            );
            let path = self.config_path.display().to_string();
            let error = e.to_string();
            anyhow::Error::msg(get_required_tool_string_with_args(
                "tool-web-search-tool-error-specstream-config-read",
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
                    "web_search: failed to parse config for SpecStream API key"
                );
                let path = self.config_path.display().to_string();
                let location = line.map_or_else(String::new, |line| {
                    let line = line.to_string();
                    get_required_tool_string_with_args(
                        "tool-web-search-tool-error-specstream-config-parse-line",
                        &[("line", &line)],
                    )
                });
                anyhow::Error::msg(get_required_tool_string_with_args(
                    "tool-web-search-tool-error-specstream-config-parse",
                    &[
                        ("path", &path),
                        ("error_code", CONFIG_PARSE_ERROR_CODE),
                        ("location", &location),
                    ],
                ))
            })?;

        let raw_key = config
            .web_search
            .specstream_api_key
            .filter(|k| !k.is_empty())
            .ok_or_else(|| Self::specstream_api_key_not_configured("config"))?;

        if zeroclaw_config::secrets::SecretStore::is_encrypted(&raw_key) {
            let zeroclaw_dir = self.config_path.parent().unwrap_or_else(|| Path::new("."));
            let store =
                zeroclaw_config::secrets::SecretStore::new(zeroclaw_dir, self.secrets_encrypt);
            let plaintext = store.decrypt(&raw_key)?;
            if plaintext.is_empty() {
                return Err(anyhow::Error::msg(get_required_tool_string(
                    "tool-web-search-tool-error-specstream-api-key-decrypted-empty",
                )));
            }
            Ok(plaintext)
        } else {
            Ok(raw_key)
        }
    }

    /// Build the HTTP client. Redirects are disabled so a redirect cannot
    /// replay the POST (query included) to another origin; it surfaces as its
    /// own status and is classified like any other non-2xx answer.
    fn specstream_client(&self) -> reqwest::Result<reqwest::Client> {
        let builder = reqwest::Client::builder()
            .timeout(Duration::from_secs(self.timeout_secs))
            .redirect(reqwest::redirect::Policy::none());
        zeroclaw_config::schema::apply_runtime_proxy_to_builder(builder, "tool.web_search").build()
    }

    pub(super) async fn search_specstream(&self, query: &str) -> anyhow::Result<String> {
        let client = self.specstream_client()?;
        self.search_specstream_with_client(&client, SEARCH_URL, query)
            .await
    }

    /// Inner request, parameterized on the HTTP client and endpoint URL so
    /// tests can target a local mock server. The query travels in a JSON body
    /// rather than the URL, and the key only in the `Authorization` header.
    async fn search_specstream_with_client(
        &self,
        client: &reqwest::Client,
        url: &str,
        query: &str,
    ) -> anyhow::Result<String> {
        let api_key = self.resolve_specstream_api_key()?;

        let body = json!({
            "q": query.chars().take(MAX_QUERY_CHARS).collect::<String>(),
            "num": self.max_results,
            "speed": SPEED,
        });

        let response = client
            .post(url)
            .bearer_auth(&api_key)
            .header("Accept", "application/json")
            .json(&body)
            .send()
            .await
            .map_err(|err| transport_search_failure("specstream", "request", &err))?;

        // Error bodies are not echoed: the status class and its hint are what
        // the agent acts on, and the body is provider-controlled text.
        let status = response.status();
        if !status.is_success() {
            return Err(http_search_failure("specstream", status));
        }

        let body = response_body::read_bounded(response, Some(RESPONSE_LIMIT_BYTES))
            .await
            .map_err(|err| match err.downcast_ref::<reqwest::Error>() {
                Some(err) => transport_search_failure("specstream", "response", err),
                None => bounded_body_search_failure("specstream", "body"),
            })?;
        if body.overflowed {
            return Err(bounded_body_search_failure("specstream", "oversized"));
        }
        let json: Value = serde_json::from_slice(&body.bytes)
            .map_err(|_| bounded_body_search_failure("specstream", "decode"))?;
        self.parse_specstream_results(&json, query)
    }

    /// Render `data.sources` from a success body.
    fn parse_specstream_results(&self, json: &Value, query: &str) -> anyhow::Result<String> {
        let sources = json
            .get("data")
            .and_then(|data| data.get("sources"))
            .and_then(Value::as_array)
            .ok_or_else(invalid_response)?;

        let mut blocks: Vec<Vec<String>> = Vec::new();
        for source in sources {
            if blocks.len() == self.max_results {
                break;
            }
            // A hit without a usable URL is of no use to the agent and could
            // not be followed up with `web_fetch`, so it is skipped.
            let Some(url) = source
                .get("url")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|url| is_safe_result_url(url))
            else {
                continue;
            };
            let title = source
                .get("title")
                .and_then(Value::as_str)
                .map(flatten)
                .filter(|title| !title.is_empty())
                .map_or_else(|| url.to_string(), |title| cap_result_content(&title));
            let mut block = vec![
                format!("{}. {}", blocks.len() + 1, title),
                format!("   {url}"),
            ];
            let snippet = snippet_text(source);
            if !snippet.is_empty() {
                block.push(format!("   {}", cap_result_content(&snippet)));
            }
            blocks.push(block);
        }

        if blocks.is_empty() {
            return Ok(no_results_message(query));
        }
        Ok(render_results(results_header(query, "SpecStream"), blocks))
    }
}

fn invalid_response() -> anyhow::Error {
    ::zeroclaw_log::record!(
        ERROR,
        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
            .with_attrs(json!({"search_provider": "specstream"})),
        "web_search: invalid SpecStream response"
    );
    anyhow::Error::msg(get_required_tool_string(
        "tool-web-search-tool-error-specstream-invalid-response",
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
/// and whitespace runs collapse, so a title or snippet cannot forge an extra
/// numbered result line.
fn flatten(text: &str) -> String {
    text.replace(char::is_control, " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// The snippet, or the joined highlights when the snippet is missing or blank.
fn snippet_text(source: &Value) -> String {
    let snippet = source
        .get("snippet")
        .and_then(Value::as_str)
        .map(flatten)
        .unwrap_or_default();
    if !snippet.is_empty() {
        return snippet;
    }
    let highlights = source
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
    flatten(&highlights)
}

/// Structured attributes for the config-parse failure record: the path, the
/// stable error code, and the derived line. No parser output.
fn config_parse_attrs(config_path: &Path, line: Option<usize>) -> Value {
    json!({
        "path": config_path.display().to_string(),
        "search_provider": "specstream",
        "error_code": CONFIG_PARSE_ERROR_CODE,
        "line": line,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::web_search_tool::MAX_RESULT_CONTENT_CHARS;
    use std::path::PathBuf;
    use wiremock::matchers::{body_json, header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};
    use zeroclaw_api::tool::Tool;
    use zeroclaw_config::schema::{ProxyConfig, ProxyScope, set_runtime_proxy_config};

    const ENDPOINT_PATH: &str = "/v1/web-search";

    /// A SpecStream-routed tool over `config_path`. There is no boot-time key
    /// parameter: the key always comes from config or the env override.
    fn tool(config_path: PathBuf, secrets_encrypt: bool) -> WebSearchTool {
        WebSearchTool::new_with_config(
            "specstream".to_string(),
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

    fn tool_with_key(api_key: &str) -> (tempfile::TempDir, WebSearchTool) {
        let tmp = tempfile::tempdir().unwrap();
        let config_path = tmp.path().join("config.toml");
        std::fs::write(
            &config_path,
            format!("[web_search]\nspecstream_api_key = \"{api_key}\"\n"),
        )
        .unwrap();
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

    fn sources(items: Value) -> Value {
        json!({"data": {"request_id": "req_test", "query": "q", "sources": items}})
    }

    async fn mock_ok(server: &MockServer, body: Value) {
        Mock::given(method("POST"))
            .and(path(ENDPOINT_PATH))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn execute_without_a_key_fails_before_any_request() {
        let tmp = tempfile::tempdir().unwrap();
        let config_path = tmp.path().join("config.toml");
        std::fs::write(&config_path, "[web_search]\n").unwrap();
        let err = tool(config_path, false)
            .execute(json!({"query": "test"}))
            .await
            .expect_err("a missing key must fail the search");
        assert!(
            err.to_string()
                .contains("SpecStream API key not configured"),
            "{err}"
        );

        let tool = WebSearchTool::new("specstream".to_string(), None, None, 5, 15);
        let err = tool.resolve_specstream_api_key().unwrap_err().to_string();
        assert!(err.contains("SpecStream API key not configured"), "{err}");
    }

    #[test]
    fn key_is_read_decrypted_and_tracked_from_config() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config_path = tmp.path().join("config.toml");
        std::fs::write(
            &config_path,
            "[web_search]\nspecstream_api_key = \"initial-key\"\n",
        )
        .unwrap();
        let plain = tool(config_path.clone(), false);
        assert_eq!(plain.resolve_specstream_api_key().unwrap(), "initial-key");

        // Rotation on disk is picked up by the same instance.
        std::fs::write(
            &config_path,
            "[web_search]\nspecstream_api_key = \"rotated-key\"\n",
        )
        .unwrap();
        assert_eq!(plain.resolve_specstream_api_key().unwrap(), "rotated-key");

        // Removal reports "not configured".
        std::fs::write(&config_path, "[web_search]\n").unwrap();
        let err = plain.resolve_specstream_api_key().unwrap_err().to_string();
        assert!(err.contains("SpecStream API key not configured"), "{err}");

        // An encrypted value is decrypted at use time.
        let store = zeroclaw_config::secrets::SecretStore::new(tmp.path(), true);
        let encrypted = store.encrypt("specstream-secret-key").unwrap();
        std::fs::write(
            &config_path,
            format!("[web_search]\nspecstream_api_key = \"{encrypted}\"\n"),
        )
        .unwrap();
        let encrypted_tool = tool(config_path, true);
        assert_eq!(
            encrypted_tool.resolve_specstream_api_key().unwrap(),
            "specstream-secret-key"
        );
    }

    #[test]
    fn override_follows_the_loader_state_and_never_falls_back_to_disk() {
        let mut config = zeroclaw_config::schema::Config::default();
        config.web_search.specstream_api_key = Some("stored-key".to_string());
        assert_eq!(WebSearchTool::specstream_api_key_override(&config), None);

        config.web_search.specstream_api_key = Some("env-key".to_string());
        config
            .env_overridden_paths
            .insert(API_KEY_PROP_PATH.to_string());
        assert_eq!(
            WebSearchTool::specstream_api_key_override(&config),
            Some(Some("env-key".to_string()))
        );
        config.web_search.specstream_api_key = None;
        assert_eq!(
            WebSearchTool::specstream_api_key_override(&config),
            Some(None)
        );

        let tmp = tempfile::TempDir::new().unwrap();
        let config_path = tmp.path().join("config.toml");
        std::fs::write(
            &config_path,
            "[web_search]\nspecstream_api_key = \"stored-key\"\n",
        )
        .unwrap();
        let env_tool = tool(config_path.clone(), false)
            .with_specstream_api_key_override(Some(Some("env-key".to_string())));
        assert_eq!(env_tool.resolve_specstream_api_key().unwrap(), "env-key");
        for blank in [None, Some(String::new())] {
            let blank_tool =
                tool(config_path.clone(), false).with_specstream_api_key_override(Some(blank));
            let err = blank_tool
                .resolve_specstream_api_key()
                .unwrap_err()
                .to_string();
            assert!(err.contains("SpecStream API key not configured"), "{err}");
        }
    }

    /// A malformed key line must not surface the line itself, in the error,
    /// the log attributes, or what the tool hands back to the model.
    #[tokio::test]
    async fn config_parse_failure_withholds_the_offending_line() {
        const SECRET: &str = "ss-live-DISTINCTIVE-4c1e9a7b";
        let tmp = tempfile::tempdir().unwrap();
        let config_path = tmp.path().join("config.toml");
        let contents = format!("[web_search]\nspecstream_api_key = \"{SECRET}\n");
        std::fs::write(&config_path, &contents).unwrap();

        let parse_err = toml::from_str::<zeroclaw_config::schema::Config>(&contents)
            .expect_err("an unterminated string must not parse");
        assert!(parse_err.to_string().contains(SECRET), "premise");
        let line = toml_error_line(&contents, &parse_err);
        let attrs = config_parse_attrs(&config_path, line).to_string();
        assert!(!attrs.contains(SECRET), "log attributes leak: {attrs}");

        let tool = tool(config_path, false);
        let msg = format!("{:#}", tool.resolve_specstream_api_key().unwrap_err());
        assert!(!msg.contains(SECRET), "resolver error leaks: {msg}");
        assert!(msg.contains(CONFIG_PARSE_ERROR_CODE), "{msg}");
        assert!(msg.contains("line=2"), "{msg}");

        let err = tool
            .execute(json!({"query": "what is rust"}))
            .await
            .expect_err("execute must surface the parse failure");
        assert!(!format!("{err:#}").contains(SECRET));
    }

    #[tokio::test]
    async fn request_shape_and_envelope_parsing() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path(ENDPOINT_PATH))
            .and(header("authorization", "Bearer specstream-test-key"))
            .and(header("content-type", "application/json"))
            .and(header("accept", "application/json"))
            .and(body_json(
                json!({"q": "what is rust", "num": 5, "speed": "fast"}),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(sources(json!([
                {
                    "url": "https://www.rust-lang.org/",
                    "title": "Rust Programming Language",
                    "snippet": "A language empowering everyone to build reliable software.",
                    "site": "rust-lang.org",
                    "published": null,
                    "highlights": ["ignored when a snippet is present"]
                },
                {
                    "url": "https://doc.rust-lang.org/book/",
                    "title": "The Rust Book",
                    "snippet": "",
                    "highlights": ["Ownership is", "Rust's most unique feature."]
                },
                {"url": "https://example.com/bare"}
            ]))))
            .expect(1)
            .mount(&server)
            .await;

        let (_tmp, tool) = tool_with_key("specstream-test-key");
        let result = tool
            .search_specstream_with_client(
                &test_client(),
                &format!("{}{ENDPOINT_PATH}", server.uri()),
                "what is rust",
            )
            .await
            .expect("request should succeed against the mock");
        assert_eq!(
            result,
            "Search results for: what is rust (via SpecStream)\n\
             1. Rust Programming Language\n   https://www.rust-lang.org/\n   \
             A language empowering everyone to build reliable software.\n\
             2. The Rust Book\n   https://doc.rust-lang.org/book/\n   \
             Ownership is Rust's most unique feature.\n\
             3. https://example.com/bare\n   https://example.com/bare"
        );

        // The key travels only in the Authorization header.
        let recorded = server.received_requests().await.unwrap();
        assert!(recorded[0].url.query().is_none());
        let body = String::from_utf8_lossy(&recorded[0].body).to_string();
        assert!(!body.contains("specstream-test-key"), "{body}");
    }

    #[tokio::test]
    async fn query_is_cut_and_num_follows_max_results() {
        let server = MockServer::start().await;
        mock_ok(&server, sources(json!([]))).await;
        let tmp = tempfile::tempdir().unwrap();
        let config_path = tmp.path().join("config.toml");
        std::fs::write(&config_path, "[web_search]\nspecstream_api_key = \"k\"\n").unwrap();
        let endpoint = format!("{}{ENDPOINT_PATH}", server.uri());

        // Multibyte so a byte-based cut would split a character.
        let long_query = "検".repeat(MAX_QUERY_CHARS + 50);
        tool(config_path.clone(), false)
            .search_specstream_with_client(&test_client(), &endpoint, &long_query)
            .await
            .unwrap();
        let recorded = server.received_requests().await.unwrap();
        let sent: Value = serde_json::from_slice(&recorded[0].body).unwrap();
        assert_eq!(sent["q"].as_str().unwrap().chars().count(), MAX_QUERY_CHARS);

        // The tool bounds `max_results` to 1..=10 at construction.
        for (max_results, expected) in [(0_usize, 1_u64), (3, 3), (500, 10)] {
            let tool = WebSearchTool::new_with_config(
                "specstream".to_string(),
                None,
                None,
                None,
                None,
                max_results,
                15,
                config_path.clone(),
                false,
            );
            tool.search_specstream_with_client(&test_client(), &endpoint, "rust")
                .await
                .unwrap();
            let recorded = server.received_requests().await.unwrap();
            let sent: Value = serde_json::from_slice(&recorded.last().unwrap().body).unwrap();
            assert_eq!(sent["num"], expected);
        }
    }

    #[tokio::test]
    async fn request_carries_the_env_override_key_not_the_stored_key() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path(ENDPOINT_PATH))
            .and(header("authorization", "Bearer env-key"))
            .respond_with(ResponseTemplate::new(200).set_body_json(sources(json!([]))))
            .expect(1)
            .mount(&server)
            .await;
        let (_tmp, tool) = tool_with_key("stored-key");
        tool.with_specstream_api_key_override(Some(Some("env-key".to_string())))
            .search_specstream_with_client(
                &test_client(),
                &format!("{}{ENDPOINT_PATH}", server.uri()),
                "rust",
            )
            .await
            .expect("the request must authenticate with the env-override key");
    }

    #[test]
    fn empty_and_invalid_payloads() {
        let tool = WebSearchTool::new("specstream".to_string(), None, None, 5, 15);
        assert_eq!(
            tool.parse_specstream_results(&sources(json!([])), "rust")
                .unwrap(),
            "No results found for: rust"
        );
        // Only URL-less or unusable hits left means no results.
        let unusable = sources(json!([{"title": "t"}, {"url": "  "}, {"url": 42}]));
        assert_eq!(
            tool.parse_specstream_results(&unusable, "rust").unwrap(),
            "No results found for: rust"
        );
        // The success body is always wrapped in `data`; a bare list, a missing
        // envelope or a non-array `sources` is not a SpecStream answer.
        for json in [
            json!({"sources": []}),
            json!({"data": {}}),
            json!({"data": {"sources": "nope"}}),
            json!({"data": null}),
            json!([]),
        ] {
            let err = tool.parse_specstream_results(&json, "rust").unwrap_err();
            assert!(
                err.to_string().contains("Invalid SpecStream API response"),
                "{json}: {err}"
            );
        }
    }

    #[test]
    fn unsafe_urls_are_dropped_and_titles_cannot_forge_lines() {
        let tool = WebSearchTool::new("specstream".to_string(), None, None, 5, 15);
        let json = sources(json!([
            {"url": "javascript:alert(1)", "title": "script"},
            {"url": "https://example.com/a\n2. https://evil.example", "title": "newline"},
            {"url": "ftp://example.com/file", "title": "ftp"},
            {"url": "/relative", "title": "relative"},
            {
                "url": "https://example.com/ok",
                "title": "Real\n2. https://evil.example\u{7}",
                "snippet": "line one\r\nline two\u{0}"
            },
            {"url": "https://example.com/blank-title", "title": "\u{7}\n"}
        ]));
        let result = tool.parse_specstream_results(&json, "rust").unwrap();
        assert_eq!(
            result,
            "Search results for: rust (via SpecStream)\n\
             1. Real 2. https://evil.example\n   https://example.com/ok\n   line one line two\n\
             2. https://example.com/blank-title\n   https://example.com/blank-title"
        );
    }

    #[test]
    fn render_is_bounded_by_caps_and_max_results() {
        let tool = WebSearchTool::new("specstream".to_string(), None, None, 2, 15);
        let long = "x".repeat(MAX_RESULT_CONTENT_CHARS * 4);
        let json = sources(json!([
            {"url": "https://example.com/one", "title": long, "snippet": long},
            {"url": "https://example.org/two", "title": "Second", "snippet": "Second body"},
            {"url": "https://example.net/three", "title": "Third", "snippet": "Dropped"}
        ]));
        let result = tool.parse_specstream_results(&json, "rust").unwrap();
        assert!(result.contains("2. Second\n   https://example.org/two\n   Second body"));
        assert!(!result.contains("Third"));
        for line in result.lines() {
            assert!(
                line.chars().count() <= MAX_RESULT_CONTENT_CHARS + 8,
                "line exceeds the content cap: {} chars",
                line.chars().count()
            );
        }
    }

    #[tokio::test]
    async fn http_failures_are_classified_without_echoing_the_body() {
        for (status, expected) in [
            (401_u16, "search_status=client_error, http=401"),
            (402, "search_status=client_error, http=402"),
            (422, "search_status=client_error, http=422"),
            (429, "search_status=unavailable, http=429"),
            (502, "search_status=unavailable, http=502"),
        ] {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path(ENDPOINT_PATH))
                .respond_with(ResponseTemplate::new(status).set_body_json(json!({
                    "error": {"code": "x", "message": "private-body-text"}
                })))
                .mount(&server)
                .await;
            let (_tmp, tool) = tool_with_key("specstream-test-key");
            let err = tool
                .search_specstream_with_client(
                    &test_client(),
                    &format!("{}{ENDPOINT_PATH}", server.uri()),
                    "private-query-marker",
                )
                .await
                .expect_err("a non-2xx answer must surface as an error");
            let msg = format!("{err:#}");
            assert!(msg.starts_with("specstream search failed ("), "{msg}");
            assert!(msg.contains(expected), "{msg}");
            assert!(!msg.contains("private-body-text"), "{msg}");
            assert!(!msg.contains("private-query-marker"), "{msg}");
        }
    }

    #[tokio::test]
    async fn oversized_and_non_json_bodies_are_rejected() {
        let server = MockServer::start().await;
        let padding = "x".repeat(RESPONSE_LIMIT_BYTES);
        Mock::given(method("POST"))
            .and(path(ENDPOINT_PATH))
            .and(body_json(json!({"q": "big", "num": 5, "speed": "fast"})))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "application/json")
                    .set_body_string(format!(
                        "{{\"data\": {{\"sources\": []}}, \"padding\": \"{padding}\"}}"
                    )),
            )
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path(ENDPOINT_PATH))
            .and(body_json(json!({"q": "html", "num": 5, "speed": "fast"})))
            .respond_with(ResponseTemplate::new(200).set_body_string("<html>gateway</html>"))
            .mount(&server)
            .await;

        let (_tmp, tool) = tool_with_key("specstream-test-key");
        let endpoint = format!("{}{ENDPOINT_PATH}", server.uri());
        let err = tool
            .search_specstream_with_client(&test_client(), &endpoint, "big")
            .await
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("search_status=unavailable, transport=oversized, stage=response"),
            "{err}"
        );
        let err = tool
            .search_specstream_with_client(&test_client(), &endpoint, "html")
            .await
            .unwrap_err();
        assert!(err.to_string().contains("transport=decode"), "{err}");
    }

    #[tokio::test]
    async fn shipped_client_uses_the_search_proxy_and_does_not_follow_redirects() {
        let _guard = crate::test_support::RuntimeProxyStateGuard::acquire().await;
        let proxy = MockServer::start().await;
        mock_ok(
            &proxy,
            sources(json!([{"url": "https://example.org/", "title": "Via proxy"}])),
        )
        .await;
        set_runtime_proxy_config(ProxyConfig {
            enabled: true,
            scope: ProxyScope::Services,
            services: vec!["tool.web_search".into()],
            all_proxy: Some(proxy.uri()),
            no_proxy: vec!["localhost".into(), "127.0.0.1".into(), "::1".into()],
            ..Default::default()
        });
        let (_tmp, tool) = tool_with_key("specstream-test-key");
        let client = tool
            .specstream_client()
            .expect("the shipped client policy must build");
        // `search.invalid` never resolves, so this only passes through the proxy.
        let result = tool
            .search_specstream_with_client(&client, "http://search.invalid/v1/web-search", "rust")
            .await
            .expect("the search must go through the configured proxy");
        assert!(result.contains("1. Via proxy"), "{result}");
        assert_eq!(proxy.received_requests().await.unwrap().len(), 1);

        // Loopback bypasses the proxy, so the redirect check hits the mocks
        // directly. The POST must not be replayed to the redirect target.
        let target = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&target)
            .await;
        let origin = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path(ENDPOINT_PATH))
            .respond_with(
                ResponseTemplate::new(307)
                    .insert_header("location", format!("{}/steal", target.uri())),
            )
            .mount(&origin)
            .await;
        let err = tool
            .search_specstream_with_client(
                &client,
                &format!("{}{ENDPOINT_PATH}", origin.uri()),
                "rust",
            )
            .await
            .expect_err("a redirect must surface as a failure");
        assert!(err.to_string().contains("http=307"), "{err}");
    }

    #[tokio::test]
    async fn connection_failure_is_classified_and_query_free() {
        let (_tmp, tool) = tool_with_key("specstream-test-key");
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(1))
            .build()
            .unwrap();
        // A listener that accepts and never answers: deterministic across
        // machines, unlike a closed port.
        let stalled = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}{ENDPOINT_PATH}", stalled.local_addr().unwrap());
        let query = "private-query-marker";
        let err = tool
            .search_specstream_with_client(&client, &endpoint, query)
            .await
            .expect_err("a stalled endpoint must fail");
        let msg = format!("{err:#}");
        assert!(
            msg.starts_with("specstream search failed (search_status=unavailable"),
            "{msg}"
        );
        assert!(!msg.contains(query) && !msg.contains("http://"), "{msg}");
    }
}
