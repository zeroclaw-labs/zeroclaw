use super::{
    WebSearchTool, bounded_body_search_failure, cap_result_content, collapse_whitespace,
    http_search_failure, no_results_message, render_results, results_header, toml_error_line,
    transport_search_failure,
};
use crate::helpers::response_body;
use crate::i18n::{get_required_tool_string, get_required_tool_string_with_args};
use std::path::Path;
use std::time::Duration;

/// Sofya search endpoint.
const SEARCH_URL: &str = "https://sofya.co/v1/search";
/// Dotted prop-path of the key field, in the form `Config::prop_is_env_overridden`
/// takes. Its env-var spelling is `ZEROCLAW_web_search__sofya_api_key`.
const API_KEY_PROP_PATH: &str = "web_search.sofya_api_key";
/// Longest `query` the search endpoint accepts; a longer one is a 422.
const MAX_QUERY_CHARS: usize = 2048;
/// Search depth that returns a snippet per result and no page text. It is the
/// API default; sending it keeps results snippet-sized if that default moves.
const SEARCH_DEPTH: &str = "snippets";
/// Upper bound on a Sofya response body, enforced while the body streams in
/// and before any JSON decoding. A snippet-sized result page is tens of
/// kilobytes; anything past this is rejected instead of buffered.
const RESPONSE_LIMIT_BYTES: usize = 1024 * 1024;
/// Stable code for a `config.toml` that fails to parse while the Sofya key is
/// being resolved. The parser's own message quotes the offending source line,
/// which for a broken `sofya_api_key = "..."` line is the credential, so only
/// this code and a derived line number reach logs and tool history.
const CONFIG_PARSE_ERROR_CODE: &str = "web_search.sofya.config_parse_error";

/// Structured attributes for the Sofya config-parse failure record: the path,
/// the stable error code, and the derived line. No parser output.
fn config_parse_attrs(config_path: &Path, line: Option<usize>) -> serde_json::Value {
    serde_json::json!({
        "path": config_path.display().to_string(),
        "search_provider": "sofya",
        "error_code": CONFIG_PARSE_ERROR_CODE,
        "line": line,
    })
}

/// Build the "not configured" error for the Sofya key, logging which lookup
/// produced it (`env_override` or `config`).
fn api_key_not_configured(source: &'static str) -> anyhow::Error {
    ::zeroclaw_log::record!(
        ERROR,
        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
            .with_attrs(::serde_json::json!({"search_provider": "sofya", "source": source})),
        "web_search: Sofya API key not configured"
    );
    anyhow::Error::msg(get_required_tool_string(
        "tool-web-search-tool-error-sofya-api-key-not-configured",
    ))
}

/// Build the error for a 2xx body that is not a Sofya search response. The
/// body is provider-controlled, so none of it is logged or returned.
fn invalid_response() -> anyhow::Error {
    ::zeroclaw_log::record!(
        ERROR,
        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
            .with_attrs(::serde_json::json!({"search_provider": "sofya"})),
        "web_search: invalid Sofya response"
    );
    anyhow::Error::msg(get_required_tool_string(
        "tool-web-search-tool-error-sofya-invalid-response",
    ))
}

impl WebSearchTool {
    /// Read the Sofya credential override state out of a loaded `Config`.
    ///
    /// `Some(_)` when the config loader applied
    /// `ZEROCLAW_web_search__sofya_api_key` to the in-memory `Config` (the
    /// inner value is the effective credential, `None` for a blank override
    /// that clears it), and `None` when no override is active, in which case
    /// the tool keeps resolving `[web_search] sofya_api_key` from
    /// `config.toml` at use time.
    pub fn sofya_api_key_override(
        config: &zeroclaw_config::schema::Config,
    ) -> Option<Option<String>> {
        config
            .prop_is_env_overridden(API_KEY_PROP_PATH)
            .then(|| config.web_search.sofya_api_key.clone())
    }

    /// Record the schema-mirror env override state for the Sofya key.
    ///
    /// Pass `Some(value)` when the config loader applied
    /// `ZEROCLAW_web_search__sofya_api_key` (`value` is the in-memory
    /// credential, `None` for a blank override) and `None` when no override is
    /// active, in which case the key keeps being resolved from `config.toml`
    /// at use time.
    pub fn with_sofya_api_key_override(mut self, override_key: Option<Option<String>>) -> Self {
        self.sofya_api_key_override = override_key.map(|key| key.filter(|value| !value.is_empty()));
        self
    }

    /// Resolve the Sofya API key from `[web_search] sofya_api_key`.
    ///
    /// Like Firecrawl, there is no boot-time snapshot: the config field is the
    /// single source of truth and is re-read (and decrypted) on every call, so
    /// adding, rotating, or removing the key takes effect without a restart.
    /// An active env override wins outright; a blank override means "not
    /// configured" rather than silently sending the on-disk value.
    pub(super) fn resolve_sofya_api_key(&self) -> anyhow::Result<String> {
        if let Some(override_key) = &self.sofya_api_key_override {
            return override_key
                .clone()
                .ok_or_else(|| api_key_not_configured("env_override"));
        }

        // `WebSearchTool::new` leaves the config path empty: there is nothing
        // to read, so no key can be configured.
        if self.config_path.as_os_str().is_empty() {
            return Err(api_key_not_configured("config"));
        }

        let contents = std::fs::read_to_string(&self.config_path).map_err(|e| {
            ::zeroclaw_log::record!(
                ERROR,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({
                        "path": self.config_path.display().to_string(),
                        "search_provider": "sofya",
                        "error": format!("{}", e),
                    })),
                "web_search: failed to read config for Sofya API key"
            );
            let path = self.config_path.display().to_string();
            let error = e.to_string();
            anyhow::Error::msg(get_required_tool_string_with_args(
                "tool-web-search-tool-error-sofya-config-read",
                &[("path", &path), ("error", &error)],
            ))
        })?;

        // Read through the loader the daemon uses, so an older file layout or
        // a broken unrelated section does not stop the lookup.
        //
        // Deliberately not `format!("{e}")`: the parser's message quotes the
        // offending source line, and a malformed `sofya_api_key` line is the
        // credential itself. Only the stable code and a line number derived
        // from the error span leave this function.
        let config =
            crate::config_file::parse_for_section(&contents, "web_search").map_err(|e| {
                let line = crate::config_file::toml_error(&e)
                    .and_then(|parse_error| toml_error_line(&contents, parse_error));
                ::zeroclaw_log::record!(
                    ERROR,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(config_parse_attrs(&self.config_path, line)),
                    "web_search: failed to parse config for Sofya API key"
                );
                let path = self.config_path.display().to_string();
                let location = line.map_or_else(String::new, |line| {
                    let line = line.to_string();
                    get_required_tool_string_with_args(
                        "tool-web-search-tool-error-sofya-config-parse-line",
                        &[("line", &line)],
                    )
                });
                anyhow::Error::msg(get_required_tool_string_with_args(
                    "tool-web-search-tool-error-sofya-config-parse",
                    &[
                        ("path", &path),
                        ("error_code", CONFIG_PARSE_ERROR_CODE),
                        ("location", &location),
                    ],
                ))
            })?;

        let raw_key = config
            .web_search
            .sofya_api_key
            .filter(|k| !k.is_empty())
            .ok_or_else(|| api_key_not_configured("config"))?;

        if zeroclaw_config::secrets::SecretStore::is_encrypted(&raw_key) {
            let zeroclaw_dir = self.config_path.parent().unwrap_or_else(|| Path::new("."));
            let store =
                zeroclaw_config::secrets::SecretStore::new(zeroclaw_dir, self.secrets_encrypt);
            let plaintext = store.decrypt(&raw_key)?;
            if plaintext.is_empty() {
                return Err(anyhow::Error::msg(get_required_tool_string(
                    "tool-web-search-tool-error-sofya-api-key-decrypted-empty",
                )));
            }
            Ok(plaintext)
        } else {
            Ok(raw_key)
        }
    }

    /// Build the Sofya HTTP client. Redirects are disabled: reqwest drops
    /// `Authorization` when a redirect leaves the origin, but replaying the
    /// POST (query included) to whatever origin a response named is still
    /// unwanted, so a redirect surfaces as its own status and is classified
    /// like any other non-2xx answer.
    fn sofya_client(&self) -> reqwest::Result<reqwest::Client> {
        let builder = reqwest::Client::builder()
            .timeout(Duration::from_secs(self.timeout_secs))
            .redirect(reqwest::redirect::Policy::none());
        zeroclaw_config::schema::apply_runtime_proxy_to_builder(builder, "tool.web_search").build()
    }

    pub(super) async fn search_sofya(&self, query: &str) -> anyhow::Result<String> {
        let client = self.sofya_client()?;
        self.search_sofya_with_client(&client, SEARCH_URL, query)
            .await
    }

    /// Inner Sofya request, parameterized on the HTTP client and endpoint URL
    /// so request-shape tests can target a local mock server. Production calls
    /// always go through [`Self::search_sofya`].
    async fn search_sofya_with_client(
        &self,
        client: &reqwest::Client,
        url: &str,
        query: &str,
    ) -> anyhow::Result<String> {
        let api_key = self.resolve_sofya_api_key()?;

        // An over-long agent query would be rejected outright, so it is cut to
        // the documented maximum instead.
        let body = serde_json::json!({
            "query": query.chars().take(MAX_QUERY_CHARS).collect::<String>(),
            "max_results": self.max_results,
            "search_depth": SEARCH_DEPTH,
        });

        let response = client
            .post(url)
            .bearer_auth(&api_key)
            .header("Accept", "application/json")
            .json(&body)
            .send()
            .await
            .map_err(|err| transport_search_failure("sofya", "request", &err))?;

        // Error bodies carry a provider-written `detail`; only the status
        // class reaches the model, like every other provider.
        let status = response.status();
        if !status.is_success() {
            return Err(http_search_failure("sofya", status));
        }

        // The body is provider-controlled and arrives before any of the output
        // caps apply, so it is read through the shared bounded reader, which
        // stops pulling from the socket one byte past the limit. An oversized
        // body is rejected whole: nothing is decoded and nothing is echoed.
        let body = response_body::read_bounded(response, Some(RESPONSE_LIMIT_BYTES))
            .await
            .map_err(|err| match err.downcast_ref::<reqwest::Error>() {
                Some(err) => transport_search_failure("sofya", "response", err),
                None => bounded_body_search_failure("sofya", "body"),
            })?;
        if body.overflowed {
            return Err(bounded_body_search_failure("sofya", "oversized"));
        }
        let json: serde_json::Value = serde_json::from_slice(&body.bytes)
            .map_err(|_| bounded_body_search_failure("sofya", "decode"))?;
        self.parse_sofya_results(&json, query)
    }

    fn parse_sofya_results(&self, json: &serde_json::Value, query: &str) -> anyhow::Result<String> {
        // `results` is always present, and empty when nothing matched.
        let results = json
            .get("results")
            .and_then(|results| results.as_array())
            .ok_or_else(invalid_response)?;

        // Titles, URLs and snippets are provider-controlled and can carry line
        // breaks, which would split a result block or fake a numbered line.
        // Collapse the whitespace first; a result without a URL is of no use
        // to the agent, so it is skipped.
        let results_with_url = results.iter().filter_map(|result| {
            let field = |name: &str| {
                result
                    .get(name)
                    .and_then(|v| v.as_str())
                    .map(collapse_whitespace)
                    .unwrap_or_default()
            };
            let url = field("url");
            // `description` is the snippet; `content` repeats it at this
            // search depth and stands in when `description` is null.
            let description = Some(field("description"))
                .filter(|description| !description.is_empty())
                .unwrap_or_else(|| field("content"));
            (!url.is_empty()).then(|| (field("title"), url, description))
        });

        let mut blocks: Vec<Vec<String>> = Vec::new();
        for (i, (title, url, description)) in results_with_url.take(self.max_results).enumerate() {
            let title = if title.is_empty() {
                get_required_tool_string("tool-web-search-tool-sofya-no-title")
            } else {
                cap_result_content(&title)
            };
            let mut block = vec![format!("{}. {}", i + 1, title), format!("   {}", url)];
            if !description.is_empty() {
                block.push(format!("   {}", cap_result_content(&description)));
            }
            blocks.push(block);
        }

        if blocks.is_empty() {
            return Ok(no_results_message(query));
        }

        Ok(render_results(results_header(query, "Sofya"), blocks))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::web_search_tool::MAX_RESULT_CONTENT_CHARS;
    use serde_json::json;
    use std::path::PathBuf;
    use wiremock::matchers::{body_json, header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};
    use zeroclaw_api::tool::Tool;

    const TEST_KEY: &str = "sofya_live_test";

    /// Build a Sofya-routed tool over `config_path`. There is no boot-time
    /// Sofya key parameter: the key always comes from config.
    fn sofya_tool(config_path: PathBuf, secrets_encrypt: bool) -> WebSearchTool {
        WebSearchTool::new_with_config(
            "sofya".to_string(),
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

    fn sofya_tool_with_key(api_key: &str) -> (tempfile::TempDir, WebSearchTool) {
        let tmp = tempfile::tempdir().unwrap();
        let config_path = tmp.path().join("config.toml");
        std::fs::write(
            &config_path,
            format!("[web_search]\nsofya_api_key = \"{api_key}\"\n"),
        )
        .unwrap();
        let tool = sofya_tool(config_path, false);
        (tmp, tool)
    }

    fn test_client() -> reqwest::Client {
        reqwest::Client::builder()
            .timeout(Duration::from_secs(15))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("client builder should succeed without a proxy")
    }

    async fn empty_results_server() -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/search"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"query": "rust", "answer": null, "results": []})),
            )
            .mount(&server)
            .await;
        server
    }

    #[test]
    fn api_key_override_follows_the_loader_override_state() {
        let mut config = zeroclaw_config::schema::Config::default();

        // No override: the tool keeps resolving the key from config.toml.
        config.web_search.sofya_api_key = Some("stored-key".to_string());
        assert_eq!(WebSearchTool::sofya_api_key_override(&config), None);

        // `ZEROCLAW_web_search__sofya_api_key=env-key` applied by the loader.
        config.web_search.sofya_api_key = Some("env-key".to_string());
        config
            .env_overridden_paths
            .insert(API_KEY_PROP_PATH.to_string());
        assert_eq!(
            WebSearchTool::sofya_api_key_override(&config),
            Some(Some("env-key".to_string()))
        );

        // A blank override stays overridden, so the tool must report "not
        // configured" rather than read the disk key.
        config.web_search.sofya_api_key = None;
        assert_eq!(WebSearchTool::sofya_api_key_override(&config), Some(None));
    }

    #[tokio::test]
    async fn execute_without_api_key_fails_before_any_request() {
        let tmp = tempfile::tempdir().unwrap();
        let config_path = tmp.path().join("config.toml");
        std::fs::write(&config_path, "[web_search]\n").unwrap();
        let tool = sofya_tool(config_path, false);
        let err = tool
            .execute(json!({"query": "test"}))
            .await
            .expect_err("a missing key must fail the search");
        assert!(
            err.to_string().contains("Sofya API key not configured"),
            "{err}"
        );
    }

    #[test]
    fn resolve_api_key_without_config_path_is_not_configured() {
        let tool = WebSearchTool::new("sofya".to_string(), None, None, 5, 15);
        let err = tool.resolve_sofya_api_key().unwrap_err().to_string();
        assert!(err.contains("Sofya API key not configured"), "{err}");
    }

    #[test]
    fn resolve_api_key_treats_a_blank_key_as_not_configured() {
        let (_tmp, tool) = sofya_tool_with_key("");
        let err = tool.resolve_sofya_api_key().unwrap_err().to_string();
        assert!(err.contains("Sofya API key not configured"), "{err}");
    }

    #[test]
    fn resolve_api_key_decrypts_encrypted_key() {
        let tmp = tempfile::tempdir().unwrap();
        let store = zeroclaw_config::secrets::SecretStore::new(tmp.path(), true);
        let encrypted = store.encrypt(TEST_KEY).unwrap();
        let config_path = tmp.path().join("config.toml");
        std::fs::write(
            &config_path,
            format!("[web_search]\nsofya_api_key = \"{encrypted}\"\n"),
        )
        .unwrap();
        let tool = sofya_tool(config_path, true);
        assert_eq!(tool.resolve_sofya_api_key().unwrap(), TEST_KEY);
    }

    #[test]
    fn resolve_api_key_tracks_rotation_and_removal() {
        let tmp = tempfile::tempdir().unwrap();
        let config_path = tmp.path().join("config.toml");
        std::fs::write(
            &config_path,
            "[web_search]\nsofya_api_key = \"initial-key\"\n",
        )
        .unwrap();
        let tool = sofya_tool(config_path.clone(), false);
        assert_eq!(tool.resolve_sofya_api_key().unwrap(), "initial-key");

        std::fs::write(
            &config_path,
            "[web_search]\nsofya_api_key = \"rotated-key\"\n",
        )
        .unwrap();
        assert_eq!(tool.resolve_sofya_api_key().unwrap(), "rotated-key");

        std::fs::write(&config_path, "[web_search]\n").unwrap();
        let err = tool.resolve_sofya_api_key().unwrap_err().to_string();
        assert!(err.contains("Sofya API key not configured"), "{err}");
    }

    #[test]
    fn resolve_api_key_env_override_wins_over_disk_key() {
        let tmp = tempfile::tempdir().unwrap();
        let config_path = tmp.path().join("config.toml");
        std::fs::write(&config_path, "[web_search]\n").unwrap();
        let tool = sofya_tool(config_path.clone(), false)
            .with_sofya_api_key_override(Some(Some("env-key".to_string())));
        assert_eq!(tool.resolve_sofya_api_key().unwrap(), "env-key");

        // A key written to disk afterwards does not displace the override.
        std::fs::write(
            &config_path,
            "[web_search]\nsofya_api_key = \"stored-key\"\n",
        )
        .unwrap();
        assert_eq!(tool.resolve_sofya_api_key().unwrap(), "env-key");
    }

    #[test]
    fn resolve_api_key_blank_env_override_does_not_fall_back_to_disk() {
        let tmp = tempfile::tempdir().unwrap();
        let config_path = tmp.path().join("config.toml");
        std::fs::write(
            &config_path,
            "[web_search]\nsofya_api_key = \"stored-key\"\n",
        )
        .unwrap();
        // `ZEROCLAW_web_search__sofya_api_key=` reaches the tool either as
        // `None` or as an empty string; both mean "not configured".
        for blank in [None, Some(String::new())] {
            let tool =
                sofya_tool(config_path.clone(), false).with_sofya_api_key_override(Some(blank));
            let err = tool.resolve_sofya_api_key().unwrap_err().to_string();
            assert!(err.contains("Sofya API key not configured"), "{err}");
        }
    }

    /// A malformed `sofya_api_key` line must not surface the line itself: not
    /// in the resolver error, not in the log attributes, and not in what the
    /// tool executor hands back to the model.
    #[tokio::test]
    async fn config_parse_failure_withholds_the_offending_line() {
        const SECRET: &str = "sofya_live_DISTINCTIVE-5b8d1e0f";

        let tmp = tempfile::tempdir().unwrap();
        let config_path = tmp.path().join("config.toml");
        // An unterminated string: the parser quotes this line in its message.
        let contents = format!("[web_search]\nsofya_api_key = \"{SECRET}\n");
        std::fs::write(&config_path, &contents).unwrap();

        let parse_err = toml::from_str::<zeroclaw_config::schema::Config>(&contents)
            .expect_err("an unterminated string must not parse");
        assert!(
            parse_err.to_string().contains(SECRET),
            "premise: the parser message quotes the source line"
        );
        let line = toml_error_line(&contents, &parse_err);
        assert_eq!(line, Some(2));

        let attrs = config_parse_attrs(&config_path, line).to_string();
        assert!(!attrs.contains(SECRET), "log attributes leak: {attrs}");
        assert!(attrs.contains(CONFIG_PARSE_ERROR_CODE), "{attrs}");

        let tool = sofya_tool(config_path, false);
        let err = tool
            .resolve_sofya_api_key()
            .expect_err("a broken config must not resolve a key");
        let msg = format!("{err:#}");
        assert!(!msg.contains(SECRET), "resolver error leaks: {msg}");
        assert!(msg.contains(CONFIG_PARSE_ERROR_CODE), "{msg}");
        assert!(msg.contains("line=2"), "{msg}");

        let err = tool
            .execute(json!({"query": "what is rust"}))
            .await
            .expect_err("execute must surface the parse failure");
        let msg = format!("{err:#}");
        assert!(!msg.contains(SECRET), "tool error leaks: {msg}");
        assert!(msg.contains(CONFIG_PARSE_ERROR_CODE), "{msg}");
    }

    #[tokio::test]
    async fn request_shape_and_results() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/search"))
            .and(header("authorization", "Bearer sofya_live_test"))
            .and(header("content-type", "application/json"))
            .and(body_json(json!({
                "query": "what is rust",
                "max_results": 5,
                "search_depth": "snippets",
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "query": "what is rust",
                "answer": null,
                "results": [
                    {
                        "title": "Rust Programming Language",
                        "url": "https://www.rust-lang.org/",
                        "content": "A language empowering everyone to build reliable software.",
                        "description": "A language empowering everyone to build reliable software.",
                        "fetched": false,
                        "published_date": null
                    },
                    {
                        "title": "The Rust Programming Language - Book",
                        "url": "https://doc.rust-lang.org/book/",
                        "content": "Snippet from the content field.",
                        "description": null,
                        "fetched": false,
                        "published_date": "2026-11-30"
                    },
                    {
                        "title": "Rust by Example",
                        "url": "https://doc.rust-lang.org/rust-by-example/",
                        "content": "",
                        "description": null,
                        "fetched": false,
                        "published_date": null
                    }
                ],
                "search_depth": "snippets",
                "credits_used": 1,
                "credits_remaining": 123
            })))
            .mount(&server)
            .await;

        let (_tmp, tool) = sofya_tool_with_key(TEST_KEY);
        let result = tool
            .search_sofya_with_client(
                &test_client(),
                &format!("{}/v1/search", server.uri()),
                "what is rust",
            )
            .await
            .expect("request should succeed against the mock");
        assert_eq!(
            result,
            "Search results for: what is rust (via Sofya)\n\
             1. Rust Programming Language\n   https://www.rust-lang.org/\n   \
             A language empowering everyone to build reliable software.\n\
             2. The Rust Programming Language - Book\n   https://doc.rust-lang.org/book/\n   \
             Snippet from the content field.\n\
             3. Rust by Example\n   https://doc.rust-lang.org/rust-by-example/"
        );

        let recorded = server
            .received_requests()
            .await
            .expect("wiremock should have captured the request");
        assert_eq!(recorded.len(), 1, "expected exactly one POST /v1/search");
        // The key travels only in the Authorization header, never the URL or
        // the body.
        assert!(recorded[0].url.query().is_none());
        let body = String::from_utf8_lossy(&recorded[0].body).to_string();
        assert!(!body.contains(TEST_KEY), "{body}");
    }

    #[tokio::test]
    async fn query_is_cut_to_the_documented_maximum() {
        let server = empty_results_server().await;
        let (_tmp, tool) = sofya_tool_with_key(TEST_KEY);
        // Multibyte so a byte-based cut would split a character.
        let long_query = "検".repeat(MAX_QUERY_CHARS + 50);
        let result = tool
            .search_sofya_with_client(
                &test_client(),
                &format!("{}/v1/search", server.uri()),
                &long_query,
            )
            .await
            .unwrap();
        assert!(result.starts_with("No results found for: "), "{result}");
        let recorded = server.received_requests().await.unwrap();
        let sent: serde_json::Value = serde_json::from_slice(&recorded[0].body).unwrap();
        assert_eq!(
            sent["query"].as_str().unwrap().chars().count(),
            MAX_QUERY_CHARS
        );
    }

    #[tokio::test]
    async fn request_carries_env_override_key_not_stored_key() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/search"))
            .and(header("authorization", "Bearer env-key"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"results": []})))
            .expect(1)
            .mount(&server)
            .await;

        let tmp = tempfile::tempdir().unwrap();
        let config_path = tmp.path().join("config.toml");
        std::fs::write(
            &config_path,
            "[web_search]\nsofya_api_key = \"stored-key\"\n",
        )
        .unwrap();
        let tool = sofya_tool(config_path, false)
            .with_sofya_api_key_override(Some(Some("env-key".to_string())));

        tool.search_sofya_with_client(
            &test_client(),
            &format!("{}/v1/search", server.uri()),
            "rust",
        )
        .await
        .expect("the request must authenticate with the env-override key");
        // `expect(1)` on the mock fails the test on drop if the stored key was
        // sent instead.
    }

    #[tokio::test]
    async fn max_results_follows_the_configured_limit() {
        let server = empty_results_server().await;
        let tmp = tempfile::tempdir().unwrap();
        let config_path = tmp.path().join("config.toml");
        std::fs::write(
            &config_path,
            format!("[web_search]\nsofya_api_key = \"{TEST_KEY}\"\n"),
        )
        .unwrap();
        // The tool bounds `max_results` to 1..=10 at construction, which is
        // inside the 1..=20 the endpoint accepts.
        for (max_results, expected) in [(0_usize, 1_u64), (3, 3), (500, 10)] {
            let tool = WebSearchTool::new_with_config(
                "sofya".to_string(),
                None,
                None,
                None,
                None,
                max_results,
                15,
                config_path.clone(),
                false,
            );
            tool.search_sofya_with_client(
                &test_client(),
                &format!("{}/v1/search", server.uri()),
                "rust",
            )
            .await
            .unwrap();
            let recorded = server.received_requests().await.unwrap();
            let sent: serde_json::Value =
                serde_json::from_slice(&recorded.last().unwrap().body).unwrap();
            assert_eq!(sent["max_results"], expected);
        }
    }

    #[test]
    fn parse_results_empty_is_no_results() {
        let tool = WebSearchTool::new("sofya".to_string(), None, None, 5, 15);
        let json = json!({"query": "rust", "answer": null, "results": []});
        assert_eq!(
            tool.parse_sofya_results(&json, "rust").unwrap(),
            "No results found for: rust"
        );
    }

    #[test]
    fn parse_results_invalid_response() {
        let tool = WebSearchTool::new("sofya".to_string(), None, None, 5, 15);
        for json in [
            json!({"query": "rust"}),
            json!({"results": null}),
            json!({"results": "not-an-array"}),
            json!([]),
        ] {
            let err = tool.parse_sofya_results(&json, "rust").unwrap_err();
            assert!(
                err.to_string().contains("Invalid Sofya API response"),
                "{json}: {err}"
            );
        }
    }

    #[test]
    fn parse_results_defaults_for_missing_fields() {
        let tool = WebSearchTool::new("sofya".to_string(), None, None, 5, 15);
        let json = json!({"results": [
            {"url": "https://example.com/a"},
            {"title": "", "url": "https://example.com/b", "description": "body"},
        ]});
        assert_eq!(
            tool.parse_sofya_results(&json, "rust").unwrap(),
            "Search results for: rust (via Sofya)\n\
             1. No title\n   https://example.com/a\n\
             2. No title\n   https://example.com/b\n   body"
        );
    }

    #[test]
    fn parse_results_prefers_description_over_content() {
        let tool = WebSearchTool::new("sofya".to_string(), None, None, 5, 15);
        let json = json!({"results": [
            {"title": "A", "url": "https://example.com/a", "description": "from description", "content": "from content"},
            {"title": "B", "url": "https://example.com/b", "description": "  ", "content": "from content"},
        ]});
        assert_eq!(
            tool.parse_sofya_results(&json, "rust").unwrap(),
            "Search results for: rust (via Sofya)\n\
             1. A\n   https://example.com/a\n   from description\n\
             2. B\n   https://example.com/b\n   from content"
        );
    }

    #[test]
    fn parse_results_keeps_every_field_on_one_line_and_skips_missing_urls() {
        let tool = WebSearchTool::new("sofya".to_string(), None, None, 5, 15);
        let json = json!({"results": [
            {"title": "Real\n2. Fake Result", "url": "https://example.com/a\n", "description": "# Heading\n\nFirst line\n  second\tline"},
            {"title": "No url here", "description": "dropped"},
            {"title": "Empty url", "url": "  ", "description": "dropped"},
        ]});
        assert_eq!(
            tool.parse_sofya_results(&json, "rust").unwrap(),
            "Search results for: rust (via Sofya)\n\
             1. Real 2. Fake Result\n   https://example.com/a\n   \
             # Heading First line second line"
        );

        // Only URL-less results left means no results, not an empty block.
        let json = json!({"results": [{"title": "t"}]});
        assert_eq!(
            tool.parse_sofya_results(&json, "rust").unwrap(),
            "No results found for: rust"
        );
    }

    #[test]
    fn render_format_is_stable_under_caps() {
        let tool = WebSearchTool::new("sofya".to_string(), None, None, 2, 15);
        let long = "x".repeat(MAX_RESULT_CONTENT_CHARS * 4);
        let json = json!({"results": [
            {"title": "First Title", "url": "https://example.com/one", "description": long},
            {"title": "Second Title", "url": "https://example.org/two", "description": "Second body"},
            {"title": "Third Title", "url": "https://example.net/three", "description": "Dropped by max_results"},
        ]});
        let result = tool.parse_sofya_results(&json, "rust").unwrap();
        assert!(result.starts_with("Search results for: rust (via Sofya)\n1. First Title\n"));
        assert!(result.contains("2. Second Title\n   https://example.org/two\n   Second body"));
        assert!(!result.contains("Third Title"));
        for line in result.lines() {
            assert!(
                line.chars().count() <= MAX_RESULT_CONTENT_CHARS + 8,
                "result line exceeds the content cap: {} chars",
                line.chars().count()
            );
        }
    }

    #[tokio::test]
    async fn http_failures_are_classified_and_withhold_the_body() {
        for (status, expected_status, expected_http, body) in [
            (
                401_u16,
                "client_error",
                "http=401",
                json!({"detail": "private-body-text", "error": "invalid_api_key"}),
            ),
            (
                402,
                "client_error",
                "http=402",
                json!({"detail": "private-body-text", "error": "insufficient_credits"}),
            ),
            (
                422,
                "client_error",
                "http=422",
                json!({"detail": [{"loc": ["body", "query"], "msg": "private-body-text"}]}),
            ),
            (
                429,
                "unavailable",
                "http=429",
                json!({"detail": "private-body-text", "error": "rate_limited"}),
            ),
            (
                500,
                "unavailable",
                "http=500",
                json!({"detail": "private-body-text"}),
            ),
        ] {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/v1/search"))
                .respond_with(
                    ResponseTemplate::new(status)
                        .insert_header("retry-after", "30")
                        .set_body_json(body),
                )
                .mount(&server)
                .await;

            let (_tmp, tool) = sofya_tool_with_key(TEST_KEY);
            let query = "private-query-marker";
            let err = tool
                .search_sofya_with_client(
                    &test_client(),
                    &format!("{}/v1/search", server.uri()),
                    query,
                )
                .await
                .expect_err("a non-2xx answer must surface as an error");
            let msg = err.to_string();
            assert!(msg.contains("sofya search failed"), "{msg}");
            assert!(
                msg.contains(&format!("search_status={expected_status}")),
                "{msg}"
            );
            assert!(msg.contains(expected_http), "{msg}");
            assert!(!msg.contains("private-body-text"), "{msg}");
            assert!(!msg.contains(query), "{msg}");
            assert!(!msg.contains(TEST_KEY), "{msg}");
        }
    }

    #[tokio::test]
    async fn oversized_response_is_rejected_and_query_free() {
        // A 200 whose valid-JSON body exceeds the byte cap must be rejected by
        // the bounded reader instead of being decoded.
        let padding = "x".repeat(RESPONSE_LIMIT_BYTES);
        let body = format!("{{\"results\": [], \"padding\": \"{padding}\"}}");
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/search"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "application/json")
                    .set_body_string(body),
            )
            .mount(&server)
            .await;

        let (_tmp, tool) = sofya_tool_with_key(TEST_KEY);
        let query = "private-query-marker";
        let err = tool
            .search_sofya_with_client(
                &test_client(),
                &format!("{}/v1/search", server.uri()),
                query,
            )
            .await
            .expect_err("a body over the byte cap must be rejected");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("search_status=unavailable, transport=oversized, stage=response"),
            "{msg}"
        );
        assert!(!msg.contains(query), "{msg}");
    }

    #[tokio::test]
    async fn non_json_response_is_a_decode_failure() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/search"))
            .respond_with(ResponseTemplate::new(200).set_body_string("<html>gateway</html>"))
            .mount(&server)
            .await;

        let (_tmp, tool) = sofya_tool_with_key(TEST_KEY);
        let err = tool
            .search_sofya_with_client(
                &test_client(),
                &format!("{}/v1/search", server.uri()),
                "rust",
            )
            .await
            .expect_err("a non-JSON body must fail");
        assert!(err.to_string().contains("transport=decode"), "{err}");
    }

    #[tokio::test]
    async fn connection_refused_error_is_query_free() {
        let (_tmp, tool) = sofya_tool_with_key(TEST_KEY);
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        let query = "private-query-marker";
        let endpoint = "http://127.0.0.1:1/v1/search";
        let err = tool
            .search_sofya_with_client(&client, endpoint, query)
            .await
            .expect_err("a closed port must fail");
        let msg = format!("{err:#}");
        assert!(
            msg.starts_with("sofya search failed (search_status="),
            "{msg}"
        );
        assert!(!msg.contains(query), "{msg}");
        assert!(!msg.contains(endpoint) && !msg.contains("http://"), "{msg}");
    }

    #[tokio::test]
    async fn does_not_follow_a_cross_origin_redirect() {
        let target = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&target)
            .await;

        let origin = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/search"))
            .respond_with(
                ResponseTemplate::new(307)
                    .insert_header("location", format!("{}/steal", target.uri())),
            )
            .mount(&origin)
            .await;

        let (_tmp, tool) = sofya_tool_with_key(TEST_KEY);
        let client = tool
            .sofya_client()
            .expect("the shipped client policy must build");
        let err = tool
            .search_sofya_with_client(&client, &format!("{}/v1/search", origin.uri()), "rust")
            .await
            .expect_err("a redirect must surface as a failure");
        assert!(err.to_string().contains("http=307"), "{err}");
        // `expect(0)` on the target fails the test on drop if the POST was
        // replayed there.
    }
}
