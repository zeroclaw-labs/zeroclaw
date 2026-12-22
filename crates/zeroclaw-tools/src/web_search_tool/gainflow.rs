//! Gainflow Search API backend for `web_search_tool`.
//!
//! Gainflow (<https://gainflow.ai>) is a web search and scrape API. This
//! backend calls only `POST /v1/search`.
//!
//! An explicit, opt-in provider: it is never the default and never an
//! automatic fallback. The key follows the Firecrawl rules. It is re-read
//! from `config.toml` on every call, and an active env override wins outright.

use super::{
    WebSearchTool, bounded_body_search_failure, cap_result_content, collapse_whitespace,
    http_search_failure, no_results_message, render_results, results_header, toml_error_line,
    transport_search_failure,
};
use crate::helpers::response_body;
use crate::i18n::{get_required_tool_string, get_required_tool_string_with_args};
use serde::Deserialize;
use std::path::Path;
use std::time::Duration;

/// Gainflow search endpoint.
pub(super) const URL: &str = "https://api.gainflow.ai/v1/search";
/// Dotted prop-path of the key field, in the form `Config::prop_is_env_overridden`
/// takes. Its env-var spelling is `ZEROCLAW_web_search__gainflow_api_key`.
pub(super) const API_KEY_PROP_PATH: &str = "web_search.gainflow_api_key";
/// Longest `query` the endpoint accepts, in characters. A longer one is
/// refused with a 400.
const MAX_QUERY_CHARS: usize = 500;
/// Upper bound on a response body, enforced while the body streams in and
/// before any JSON decoding. A snippet-sized result page is tens of
/// kilobytes; anything past this is rejected instead of buffered.
const RESPONSE_LIMIT_BYTES: usize = 1024 * 1024;
/// Stable code for a `config.toml` that fails to parse while the key is being
/// resolved. The parser's own message quotes the offending source line, which
/// for a broken `gainflow_api_key = "..."` line is the credential, so only
/// this code and a derived line number reach logs and tool history.
const CONFIG_PARSE_ERROR_CODE: &str = "web_search.gainflow.config_parse_error";

impl WebSearchTool {
    /// Build the "not configured" error, logging which lookup produced it
    /// (`env_override` or `config`).
    fn gainflow_api_key_not_configured(source: &'static str) -> anyhow::Error {
        ::zeroclaw_log::record!(
            ERROR,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                .with_attrs(::serde_json::json!({"search_provider": "gainflow", "source": source})),
            "web_search: Gainflow API key not configured"
        );
        anyhow::Error::msg(get_required_tool_string(
            "tool-web-search-tool-error-gainflow-api-key-not-configured",
        ))
    }

    /// Resolve the key from `[web_search] gainflow_api_key`.
    ///
    /// There is no boot-time snapshot: the config field is the single source
    /// of truth and is re-read (and decrypted) on every call, so adding,
    /// rotating, or removing the key takes effect without a restart. An active
    /// env override wins outright; a blank override means "not configured"
    /// rather than silently sending the on-disk value.
    pub(super) fn resolve_gainflow_api_key(&self) -> anyhow::Result<String> {
        if let Some(override_key) = &self.gainflow_api_key_override {
            return override_key
                .clone()
                .ok_or_else(|| Self::gainflow_api_key_not_configured("env_override"));
        }

        // `WebSearchTool::new` leaves the config path empty: there is nothing
        // to read, so no key can be configured.
        if self.config_path.as_os_str().is_empty() {
            return Err(Self::gainflow_api_key_not_configured("config"));
        }

        let contents = std::fs::read_to_string(&self.config_path).map_err(|e| {
            ::zeroclaw_log::record!(
                ERROR,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({
                        "path": self.config_path.display().to_string(),
                        "search_provider": "gainflow",
                        "error": format!("{}", e),
                    })),
                "web_search: failed to read config for Gainflow API key"
            );
            let path = self.config_path.display().to_string();
            let error = e.to_string();
            anyhow::Error::msg(get_required_tool_string_with_args(
                "tool-web-search-tool-error-gainflow-config-read",
                &[("path", &path), ("error", &error)],
            ))
        })?;

        // Read through the loader the daemon uses, so an older file layout or
        // a broken unrelated section does not stop the lookup.
        //
        // Deliberately not `format!("{e}")`: the parser's message quotes the
        // offending source line, and a malformed `gainflow_api_key` line is
        // the credential itself. Only the stable code and a line number
        // derived from the error span leave this function.
        let config =
            crate::config_file::parse_for_section(&contents, "web_search").map_err(|e| {
                let line = crate::config_file::toml_error(&e)
                    .and_then(|parse_error| toml_error_line(&contents, parse_error));
                ::zeroclaw_log::record!(
                    ERROR,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(config_parse_attrs(&self.config_path, line)),
                    "web_search: failed to parse config for Gainflow API key"
                );
                let path = self.config_path.display().to_string();
                let location = line.map_or_else(String::new, |line| {
                    let line = line.to_string();
                    get_required_tool_string_with_args(
                        "tool-web-search-tool-error-gainflow-config-parse-line",
                        &[("line", &line)],
                    )
                });
                anyhow::Error::msg(get_required_tool_string_with_args(
                    "tool-web-search-tool-error-gainflow-config-parse",
                    &[
                        ("path", &path),
                        ("error_code", CONFIG_PARSE_ERROR_CODE),
                        ("location", &location),
                    ],
                ))
            })?;

        let raw_key = config
            .web_search
            .gainflow_api_key
            .filter(|k| !k.is_empty())
            .ok_or_else(|| Self::gainflow_api_key_not_configured("config"))?;

        if zeroclaw_config::secrets::SecretStore::is_encrypted(&raw_key) {
            let zeroclaw_dir = self.config_path.parent().unwrap_or_else(|| Path::new("."));
            let store =
                zeroclaw_config::secrets::SecretStore::new(zeroclaw_dir, self.secrets_encrypt);
            let plaintext = store.decrypt(&raw_key)?;
            if plaintext.is_empty() {
                return Err(anyhow::Error::msg(get_required_tool_string(
                    "tool-web-search-tool-error-gainflow-api-key-decrypted-empty",
                )));
            }
            Ok(plaintext)
        } else {
            Ok(raw_key)
        }
    }

    /// Build the HTTP client.
    ///
    /// Redirects are disabled: reqwest drops `Authorization` when a redirect
    /// leaves the origin, but replaying the POST (query included) to whatever
    /// origin a response named is still unwanted, so a redirect surfaces as
    /// its own status. The runtime proxy is applied with the fallible variant:
    /// an invalid proxy configuration fails the search instead of silently
    /// sending the query direct. Only the top-level proxy message is kept,
    /// because the error chain can quote a proxy URL with credentials.
    fn gainflow_client(&self) -> anyhow::Result<reqwest::Client> {
        let builder = reqwest::Client::builder()
            .timeout(Duration::from_secs(self.timeout_secs))
            .redirect(reqwest::redirect::Policy::none());
        let builder =
            zeroclaw_config::schema::try_apply_runtime_proxy_to_builder(builder, "tool.web_search")
                .map_err(|err| anyhow::Error::msg(err.to_string()))?;
        Ok(builder.build()?)
    }

    /// Send one query to `url`. Production calls pass [`URL`]; tests pass a
    /// local mock server and exercise the same client policy.
    ///
    /// Only the documented `query` and `limit` fields are sent, so the
    /// endpoint applies its own defaults for everything else. It refuses
    /// unknown fields.
    pub(super) async fn search_gainflow(&self, url: &str, query: &str) -> anyhow::Result<String> {
        let api_key = self.resolve_gainflow_api_key()?;
        let client = self.gainflow_client()?;

        // An over-long agent query would be rejected outright, so it is cut to
        // the documented maximum instead.
        let body = serde_json::json!({
            "query": truncate_to_chars(query.trim(), MAX_QUERY_CHARS),
            "limit": self.max_results,
        });

        let response = client
            .post(url)
            .bearer_auth(&api_key)
            .header("Accept", "application/json")
            .json(&body)
            .send()
            .await
            .map_err(|err| transport_search_failure("gainflow", "request", &err))?;

        // Do not include the response body in HTTP errors.
        let status = response.status();
        if !status.is_success() {
            return Err(http_search_failure("gainflow", status));
        }

        // Reject a response larger than 1 MiB before decoding it.
        let body = response_body::read_bounded(response, Some(RESPONSE_LIMIT_BYTES))
            .await
            .map_err(|err| match err.downcast_ref::<reqwest::Error>() {
                Some(err) => transport_search_failure("gainflow", "response", err),
                None => bounded_body_search_failure("gainflow", "body"),
            })?;
        if body.overflowed {
            return Err(bounded_body_search_failure("gainflow", "oversized"));
        }
        let json: serde_json::Value = serde_json::from_slice(&body.bytes)
            .map_err(|_| bounded_body_search_failure("gainflow", "decode"))?;
        let response = SearchResponse::deserialize(json).map_err(|_| {
            ::zeroclaw_log::record!(
                ERROR,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({"search_provider": "gainflow"})),
                "web_search: invalid Gainflow response"
            );
            anyhow::Error::msg(get_required_tool_string(
                "tool-web-search-tool-error-gainflow-invalid-response",
            ))
        })?;
        Ok(format_response(query, self.max_results, response))
    }
}

/// Structured attributes for the config-parse failure record: the path, the
/// stable error code, and the derived line. No parser output.
fn config_parse_attrs(config_path: &Path, line: Option<usize>) -> serde_json::Value {
    serde_json::json!({
        "path": config_path.display().to_string(),
        "search_provider": "gainflow",
        "error_code": CONFIG_PARSE_ERROR_CODE,
        "line": line,
    })
}

/// Cut `text` to at most `max` characters without splitting a character.
fn truncate_to_chars(text: &str, max: usize) -> &str {
    let end = text
        .char_indices()
        .nth(max)
        .map_or(text.len(), |(index, _)| index);
    // `end` is a char boundary, so `get` always returns the prefix.
    text.get(..end).unwrap_or_default()
}

/// The documented response envelope: `{"data": {"results": [...]}, "meta": ...}`.
/// `data.results` is required, so a body without it is an invalid response.
/// A missing or `null` result field reads as `None`, so one incomplete result
/// is rendered without it, or skipped when it has no URL, instead of failing
/// the whole search. The `position`, `domain`, `published_at` and `scrape`
/// fields and the `meta` object are not rendered and are not read.
#[derive(Deserialize)]
struct SearchResponse {
    data: SearchData,
}

#[derive(Deserialize)]
struct SearchData {
    results: Vec<SearchResult>,
}

#[derive(Deserialize)]
struct SearchResult {
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    snippet: Option<String>,
}

/// Flatten one provider-supplied string onto a single bounded line.
///
/// Titles and snippets are server-controlled and are rendered inside a
/// numbered result block, so a line break inside one would let a result
/// forge extra-looking result lines. Control characters become spaces, runs
/// of whitespace collapse, and the text is capped like any other
/// provider-supplied body string.
fn flatten(text: &str) -> String {
    let flattened = text.replace(char::is_control, " ");
    cap_result_content(&collapse_whitespace(&flattened))
}

/// Accept only an absolute `http`/`https` URL with a host and no control or
/// whitespace characters. The raw string is checked before parsing, because
/// the raw string is what gets rendered. The URL is rendered whole, because a
/// truncated URL is useless for a `web_fetch` follow-up.
fn is_safe_url(raw: &str) -> bool {
    !raw.chars().any(|c| c.is_control() || c.is_whitespace())
        && reqwest::Url::parse(raw)
            .is_ok_and(|url| matches!(url.scheme(), "https" | "http") && url.has_host())
}

fn format_response(query: &str, max_results: usize, response: SearchResponse) -> String {
    let mut blocks = Vec::new();
    // A result whose URL fails the guard is skipped rather than failing the
    // search, so one bad page in the index cannot hide the others.
    let safe = response.data.results.into_iter().filter_map(|hit| {
        let url = hit.url.filter(|url| is_safe_url(url))?;
        Some((
            url,
            hit.title.unwrap_or_default(),
            hit.snippet.unwrap_or_default(),
        ))
    });
    for (index, (url, title, snippet)) in safe.take(max_results).enumerate() {
        let title = flatten(&title);
        let title = if title.is_empty() {
            get_required_tool_string("tool-web-search-tool-gainflow-no-title")
        } else {
            title
        };
        let mut block = vec![format!("{}. {}", index + 1, title), format!("   {url}")];
        let snippet = flatten(&snippet);
        if !snippet.is_empty() {
            block.push(format!("   {snippet}"));
        }
        blocks.push(block);
    }
    if blocks.is_empty() {
        return no_results_message(query);
    }
    render_results(results_header(query, "Gainflow"), blocks)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::RuntimeProxyStateGuard;
    use crate::web_search_tool::MAX_RESULT_CONTENT_CHARS;
    use serde_json::json;
    use std::path::PathBuf;
    use wiremock::matchers::{body_json, header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};
    use zeroclaw_api::tool::Tool;
    use zeroclaw_config::schema::{ProxyConfig, ProxyScope, set_runtime_proxy_config};

    const NOT_CONFIGURED: &str = "Gainflow API key not configured";

    /// Every Fluent key this provider reads. Each must exist, with the same
    /// English text, in the tools catalog and in the zeroclaw-i18n catalog.
    const FLUENT_KEYS: &[&str] = &[
        "tool-web-search-tool-error-gainflow-api-key-not-configured",
        "tool-web-search-tool-error-gainflow-api-key-decrypted-empty",
        "tool-web-search-tool-error-gainflow-config-read",
        "tool-web-search-tool-error-gainflow-config-parse",
        "tool-web-search-tool-error-gainflow-config-parse-line",
        "tool-web-search-tool-error-gainflow-invalid-response",
        "tool-web-search-tool-gainflow-no-title",
    ];

    /// The shipped client reads the process-wide runtime proxy state, so each
    /// test holds the shared lock and starts from a direct connection.
    async fn direct_connection() -> RuntimeProxyStateGuard {
        let guard = RuntimeProxyStateGuard::acquire().await;
        set_runtime_proxy_config(ProxyConfig::default());
        guard
    }

    fn tool(config_path: PathBuf, secrets_encrypt: bool, max_results: usize) -> WebSearchTool {
        WebSearchTool::new_with_config(
            "gainflow".to_string(),
            None,
            None,
            None,
            None,
            max_results,
            5,
            config_path,
            secrets_encrypt,
        )
    }

    fn tool_with_key(api_key: &str) -> (tempfile::TempDir, WebSearchTool) {
        let tmp = tempfile::tempdir().unwrap();
        let config_path = tmp.path().join("config.toml");
        std::fs::write(
            &config_path,
            format!("[web_search]\ngainflow_api_key = \"{api_key}\"\n"),
        )
        .unwrap();
        (tmp, tool(config_path, false, 5))
    }

    /// The documented response envelope around a `results` array.
    fn envelope(results: serde_json::Value) -> serde_json::Value {
        json!({
            "data": {"query": "q", "results": results},
            "meta": {"request_id": "req_test", "credits_used": 2, "cached": false}
        })
    }

    async fn serve_json(body: serde_json::Value) -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/search"))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(&server)
            .await;
        server
    }

    #[tokio::test]
    async fn request_shape_and_results() {
        let _guard = direct_connection().await;
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/search"))
            .and(header("authorization", "Bearer gainflow-test-key"))
            .and(header("content-type", "application/json"))
            .and(body_json(json!({"query": "what is rust", "limit": 5})))
            .respond_with(ResponseTemplate::new(200).set_body_json(envelope(json!([
                {
                    "position": 1,
                    "title": "Rust Programming Language",
                    "url": "https://www.rust-lang.org/",
                    "snippet": "A language empowering everyone\nto build reliable software.",
                    "published_at": "2026-06-10",
                    "domain": "www.rust-lang.org"
                },
                {
                    "position": 2,
                    "title": "The Rust Book",
                    "url": "https://doc.rust-lang.org/book/",
                    "snippet": ""
                }
            ]))))
            .expect(1)
            .mount(&server)
            .await;

        let (_tmp, tool) = tool_with_key("gainflow-test-key");
        let result = tool
            .search_gainflow(&format!("{}/search", server.uri()), "what is rust")
            .await
            .expect("request should succeed against the mock");
        assert_eq!(
            result,
            "Search results for: what is rust (via Gainflow)\n\
             1. Rust Programming Language\n   https://www.rust-lang.org/\n   \
             A language empowering everyone to build reliable software.\n\
             2. The Rust Book\n   https://doc.rust-lang.org/book/"
        );

        // The key travels only in the Authorization header, never the URL or
        // the body.
        let recorded = server.received_requests().await.unwrap();
        assert!(recorded[0].url.query().is_none());
        let body = String::from_utf8_lossy(&recorded[0].body).to_string();
        assert!(!body.contains("gainflow-test-key"), "{body}");
    }

    #[test]
    fn newlines_in_ignored_fields_do_not_change_rendered_results() {
        let render = |published_at: serde_json::Value, domain: serde_json::Value| {
            let response = serde_json::from_value(envelope(json!([{
                "title": "Title", "url": "https://example.com/", "snippet": "Snippet",
                "published_at": published_at, "domain": domain
            }])))
            .unwrap();
            format_response("rust", 1, response)
        };
        let expected = "Search results for: rust (via Gainflow)\n1. Title\n   https://example.com/\n   Snippet";
        assert_eq!(render(json!("2026-06-10"), json!("example.com")), expected);
        assert_eq!(
            render(json!("2026-06-10\n2. Fake"), json!("example.com\n3. Fake")),
            expected
        );
        assert_eq!(
            render(json!(null), json!({"unexpected": "value"})),
            expected
        );
    }

    #[tokio::test]
    async fn max_results_is_sent_and_enforced() {
        let _guard = direct_connection().await;
        let hits: Vec<_> = (1..=5)
            .map(|i| json!({"title": format!("T{i}"), "url": format!("https://example.com/{i}"), "snippet": "s"}))
            .collect();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/search"))
            .and(body_json(json!({"query": "rust", "limit": 3})))
            .respond_with(ResponseTemplate::new(200).set_body_json(envelope(json!(hits))))
            .expect(1)
            .mount(&server)
            .await;
        let tmp = tempfile::tempdir().unwrap();
        let config_path = tmp.path().join("config.toml");
        std::fs::write(&config_path, "[web_search]\ngainflow_api_key = \"k\"\n").unwrap();
        let tool = tool(config_path, false, 3);
        let result = tool
            .search_gainflow(&format!("{}/search", server.uri()), "rust")
            .await
            .unwrap();
        assert!(result.contains("3. T3"), "{result}");
        assert!(!result.contains("T4"), "{result}");
    }

    #[tokio::test]
    async fn query_is_trimmed_and_cut_to_the_documented_character_maximum() {
        let _guard = direct_connection().await;
        let server = serve_json(envelope(json!([]))).await;
        let (_tmp, tool) = tool_with_key("k");
        // Multi-byte characters are counted as characters, and the cut never
        // splits one.
        let query = format!("  a{}  ", "é".repeat(600));
        let result = tool
            .search_gainflow(&format!("{}/search", server.uri()), &query)
            .await
            .unwrap();
        assert!(result.starts_with("No results found for: "), "{result}");
        let recorded = server.received_requests().await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&recorded[0].body).unwrap();
        let sent = body["query"].as_str().unwrap();
        assert_eq!(sent.chars().count(), MAX_QUERY_CHARS);
        assert!(query.trim().starts_with(sent));
    }

    #[tokio::test]
    async fn execute_without_api_key_fails_before_any_request() {
        let tmp = tempfile::tempdir().unwrap();
        let config_path = tmp.path().join("config.toml");
        std::fs::write(&config_path, "[web_search]\n").unwrap();
        let err = tool(config_path, false, 5)
            .execute(json!({"query": "test"}))
            .await
            .expect_err("a missing key must fail the search");
        assert!(err.to_string().contains(NOT_CONFIGURED), "{err}");
    }

    #[test]
    fn without_config_path_is_not_configured() {
        let tool = WebSearchTool::new("gainflow".to_string(), None, None, 5, 15);
        let err = tool.resolve_gainflow_api_key().unwrap_err().to_string();
        assert!(err.contains(NOT_CONFIGURED), "{err}");
    }

    #[test]
    fn decrypts_an_encrypted_key() {
        let tmp = tempfile::TempDir::new().unwrap();
        let store = zeroclaw_config::secrets::SecretStore::new(tmp.path(), true);
        let encrypted = store.encrypt("gainflow-secret-key").unwrap();
        let config_path = tmp.path().join("config.toml");
        std::fs::write(
            &config_path,
            format!("[web_search]\ngainflow_api_key = \"{encrypted}\"\n"),
        )
        .unwrap();
        let tool = tool(config_path, true, 5);
        assert_eq!(
            tool.resolve_gainflow_api_key().unwrap(),
            "gainflow-secret-key"
        );
    }

    #[test]
    fn tracks_rotation_and_removal_on_disk() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config_path = tmp.path().join("config.toml");
        std::fs::write(
            &config_path,
            "[web_search]\ngainflow_api_key = \"initial-key\"\n",
        )
        .unwrap();
        let tool = tool(config_path.clone(), false, 5);
        assert_eq!(tool.resolve_gainflow_api_key().unwrap(), "initial-key");

        std::fs::write(
            &config_path,
            "[web_search]\ngainflow_api_key = \"rotated-key\"\n",
        )
        .unwrap();
        assert_eq!(tool.resolve_gainflow_api_key().unwrap(), "rotated-key");

        std::fs::write(&config_path, "[web_search]\n").unwrap();
        let err = tool.resolve_gainflow_api_key().unwrap_err().to_string();
        assert!(err.contains(NOT_CONFIGURED), "{err}");
    }

    #[test]
    fn env_override_without_disk_key() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config_path = tmp.path().join("config.toml");
        std::fs::write(&config_path, "[web_search]\n").unwrap();
        let tool = tool(config_path, false, 5)
            .with_gainflow_api_key_override(Some(Some("env-only-key".to_string())));
        assert_eq!(tool.resolve_gainflow_api_key().unwrap(), "env-only-key");
    }

    #[test]
    fn env_override_wins_over_disk_key_and_rotation() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config_path = tmp.path().join("config.toml");
        std::fs::write(
            &config_path,
            "[web_search]\ngainflow_api_key = \"stored-key\"\n",
        )
        .unwrap();
        let tool = tool(config_path.clone(), false, 5)
            .with_gainflow_api_key_override(Some(Some("env-key".to_string())));
        assert_eq!(tool.resolve_gainflow_api_key().unwrap(), "env-key");
        std::fs::write(
            &config_path,
            "[web_search]\ngainflow_api_key = \"rotated-key\"\n",
        )
        .unwrap();
        assert_eq!(tool.resolve_gainflow_api_key().unwrap(), "env-key");
    }

    #[test]
    fn blank_env_override_does_not_fall_back_to_disk() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config_path = tmp.path().join("config.toml");
        std::fs::write(
            &config_path,
            "[web_search]\ngainflow_api_key = \"stored-key\"\n",
        )
        .unwrap();
        // A blank `ZEROCLAW_web_search__gainflow_api_key=` reaches the tool
        // either as an explicit `None` or as an empty string.
        for blank in [None, Some(String::new())] {
            let tool =
                tool(config_path.clone(), false, 5).with_gainflow_api_key_override(Some(blank));
            let err = tool.resolve_gainflow_api_key().unwrap_err().to_string();
            assert!(err.contains(NOT_CONFIGURED), "{err}");
        }
    }

    #[test]
    fn override_helper_follows_the_loader_override_state() {
        let mut config = zeroclaw_config::schema::Config::default();

        config.web_search.gainflow_api_key = Some("stored-key".to_string());
        assert_eq!(WebSearchTool::gainflow_api_key_override(&config), None);

        config.web_search.gainflow_api_key = Some("env-key".to_string());
        // An independent literal, so a wrong `API_KEY_PROP_PATH` fails here.
        config
            .env_overridden_paths
            .insert("web_search.gainflow_api_key".to_string());
        assert_eq!(
            WebSearchTool::gainflow_api_key_override(&config),
            Some(Some("env-key".to_string()))
        );

        config.web_search.gainflow_api_key = None;
        assert_eq!(
            WebSearchTool::gainflow_api_key_override(&config),
            Some(None)
        );
    }

    /// A malformed `gainflow_api_key` line must not surface the line
    /// itself: not in the resolver error, not in the log attributes, and not
    /// in what the tool executor hands back to the model.
    #[tokio::test]
    async fn config_parse_failure_withholds_the_offending_line() {
        const SECRET: &str = "gf-7f3a9c2e-DISTINCTIVE-5b8d1e0f";

        let tmp = tempfile::tempdir().unwrap();
        let config_path = tmp.path().join("config.toml");
        let contents = format!("[web_search]\ngainflow_api_key = \"{SECRET}\n");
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

        let tool = tool(config_path, false, 5);
        let msg = format!("{:#}", tool.resolve_gainflow_api_key().unwrap_err());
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

    /// A non-2xx answer is classified by status alone. Its body, including
    /// a long provider message, never reaches the model.
    #[tokio::test]
    async fn http_failures_are_classified_and_never_echo_the_body() {
        let _guard = direct_connection().await;
        let private = format!("private-body-text {}", "x".repeat(10_000));
        for (status, expected_status) in [
            (429_u16, "unavailable"),
            (500, "unavailable"),
            (401, "client_error"),
            (400, "client_error"),
        ] {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/search"))
                .respond_with(ResponseTemplate::new(status).set_body_json(json!({
                    "error": {"message": private, "type": "invalid_request", "code": status}
                })))
                .mount(&server)
                .await;
            let (_tmp, tool) = tool_with_key("gainflow-test-key");
            let msg = tool
                .search_gainflow(&format!("{}/search", server.uri()), "what is rust")
                .await
                .expect_err("a non-2xx answer must surface as an error")
                .to_string();
            assert!(msg.starts_with("gainflow search failed ("), "{msg}");
            assert!(
                msg.contains(&format!("search_status={expected_status}, http={status}")),
                "{msg}"
            );
            assert!(!msg.contains("private-body-text"), "{msg}");
        }
    }

    #[tokio::test]
    async fn oversized_response_is_rejected_and_query_free() {
        let _guard = direct_connection().await;
        let padding = "x".repeat(RESPONSE_LIMIT_BYTES);
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/search"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "application/json")
                    .set_body_string(format!(
                        "{{\"data\":{{\"results\":[]}},\"pad\":\"{padding}\"}}"
                    )),
            )
            .mount(&server)
            .await;
        let (_tmp, tool) = tool_with_key("gainflow-test-key");
        let query = "private-query-marker";
        let msg = format!(
            "{:#}",
            tool.search_gainflow(&format!("{}/search", server.uri()), query)
                .await
                .expect_err("a body over the byte cap must be rejected")
        );
        assert!(
            msg.contains("search_status=unavailable, transport=oversized, stage=response"),
            "{msg}"
        );
        assert!(!msg.contains(query), "{msg}");
    }

    /// An unterminated chunked body must be rejected at the cap without
    /// waiting for EOF, and the connection must then be closed. The server
    /// sends cap + 1 body bytes in one chunk with no terminal chunk, then
    /// keeps the socket open and waits for the client to close it.
    #[tokio::test]
    async fn oversized_chunked_stream_is_rejected_without_waiting_for_eof() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let _guard = direct_connection().await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = zeroclaw_spawn::spawn!(async move {
            let (mut stream, _) = listener.accept().await.expect("accept");
            let mut head = Vec::new();
            let mut buf = [0_u8; 4096];
            while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                let read = stream.read(&mut buf).await.expect("read request");
                assert!(read > 0, "client closed before finishing the request");
                head.extend_from_slice(&buf[..read]);
            }
            stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                      Transfer-Encoding: chunked\r\n\r\n",
                )
                .await
                .expect("write response head");
            let body_bytes = RESPONSE_LIMIT_BYTES + 1;
            let prefix = b"{\"data\":{\"results\":[{\"snippet\":\"";
            stream
                .write_all(format!("{body_bytes:x}\r\n").as_bytes())
                .await
                .expect("write chunk header");
            stream.write_all(prefix).await.expect("write prefix");
            let filler = vec![b'a'; body_bytes - prefix.len()];
            // The client may close as soon as it has read past the cap.
            let _ = stream.write_all(&filler).await;
            // No terminal chunk: wait for the client to close the socket.
            loop {
                match stream.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
            }
        });

        let (_tmp, tool) = tool_with_key("gainflow-test-key");
        let msg = tokio::time::timeout(
            Duration::from_secs(4),
            tool.search_gainflow(&format!("http://{addr}/search"), "what is rust"),
        )
        .await
        .expect("the reader must stop at the cap, not wait for EOF or the 5 s timeout")
        .expect_err("a body past the cap must be rejected")
        .to_string();
        assert!(
            msg.contains("search_status=unavailable, transport=oversized, stage=response"),
            "{msg}"
        );
        assert!(!msg.contains("aaaa"), "error echoes the body: {msg}");
        tokio::time::timeout(Duration::from_secs(20), server)
            .await
            .expect("the client must close the connection instead of stalling the server")
            .expect("server task");
    }

    #[tokio::test]
    async fn non_json_response_is_a_decode_failure() {
        let _guard = direct_connection().await;
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/search"))
            .respond_with(ResponseTemplate::new(200).set_body_string("<html>gateway</html>"))
            .mount(&server)
            .await;
        let (_tmp, tool) = tool_with_key("gainflow-test-key");
        let err = tool
            .search_gainflow(&format!("{}/search", server.uri()), "rust")
            .await
            .expect_err("a non-JSON body must fail");
        assert!(err.to_string().contains("transport=decode"), "{err}");
    }

    #[tokio::test]
    async fn connection_refused_error_is_query_free() {
        let _guard = direct_connection().await;
        let (_tmp, tool) = tool_with_key("gainflow-test-key");
        let query = "private-query-marker";
        let endpoint = "http://127.0.0.1:1/search";
        let msg = format!(
            "{:#}",
            tool.search_gainflow(endpoint, query)
                .await
                .expect_err("a closed port must fail")
        );
        assert!(
            msg.starts_with("gainflow search failed (search_status="),
            "{msg}"
        );
        assert!(!msg.contains(query), "{msg}");
        assert!(!msg.contains(endpoint) && !msg.contains("http://"), "{msg}");
    }

    #[tokio::test]
    async fn does_not_follow_a_cross_origin_redirect() {
        let _guard = direct_connection().await;
        let target = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&target)
            .await;
        let origin = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/search"))
            .respond_with(
                ResponseTemplate::new(307)
                    .insert_header("location", format!("{}/steal", target.uri())),
            )
            .mount(&origin)
            .await;
        let (_tmp, tool) = tool_with_key("gainflow-test-key");
        let err = tool
            .search_gainflow(&format!("{}/search", origin.uri()), "rust")
            .await
            .expect_err("a redirect must surface as a failure");
        assert!(err.to_string().contains("http=307"), "{err}");
        assert!(target.received_requests().await.unwrap().is_empty());
        // `expect(0)` also fails the test on drop if the POST was replayed.
    }

    /// An invalid proxy config must fail the search before any request.
    /// The best-effort proxy helper would send the query direct instead.
    #[tokio::test]
    async fn invalid_proxy_config_fails_closed() {
        let _guard = RuntimeProxyStateGuard::acquire().await;
        let destination = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(envelope(json!([]))))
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
        let (_tmp, tool) = tool_with_key("gainflow-test-key");
        let err = tool
            .search_gainflow(&format!("{}/search", destination.uri()), "rust")
            .await
            .expect_err("an invalid proxy config must fail the search");
        assert_eq!(
            err.to_string(),
            "Invalid runtime proxy configuration for tool.web_search"
        );
        assert!(destination.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn search_uses_the_web_search_service_proxy() {
        let _guard = RuntimeProxyStateGuard::acquire().await;
        let proxy = MockServer::start().await;
        Mock::given(method("POST"))
            .and(header("authorization", "Bearer gainflow-test-key"))
            .respond_with(ResponseTemplate::new(200).set_body_json(envelope(json!([
                {"title": "Via proxy", "url": "https://example.org/", "snippet": "passage"}
            ]))))
            .expect(1)
            .mount(&proxy)
            .await;
        set_runtime_proxy_config(ProxyConfig {
            enabled: true,
            scope: ProxyScope::Services,
            services: vec!["tool.web_search".into()],
            all_proxy: Some(proxy.uri()),
            // Other web search tests share this service key without the
            // guard; keep their loopback mocks off this proxy.
            no_proxy: vec!["127.0.0.1".into(), "localhost".into()],
            ..Default::default()
        });
        let (_tmp, tool) = tool_with_key("gainflow-test-key");
        // `.invalid` never resolves, so only the proxy can answer.
        let result = tool
            .search_gainflow("http://search.invalid/search", "rust")
            .await
            .expect("the proxy must carry the request");
        assert!(result.contains("1. Via proxy"), "{result}");
        let recorded = proxy.received_requests().await.unwrap();
        assert_eq!(recorded[0].url.host_str(), Some("search.invalid"));
    }

    #[tokio::test]
    async fn url_guard_skips_unsafe_results() {
        let _guard = direct_connection().await;
        let server = serve_json(envelope(json!([
            {"title": "Script", "url": "javascript:alert(1)", "snippet": "a"},
            {"title": "Newline", "url": "https://ok.example/\n2. Forged", "snippet": "b"},
            {"title": "Ftp", "url": "ftp://files.example/", "snippet": "c"},
            {"title": "Relative", "url": "/relative/path", "snippet": "d"},
            {"title": "Empty", "url": "", "snippet": "e"},
            {"title": "Good", "url": "https://good.example/page", "snippet": "f"}
        ])))
        .await;
        let (_tmp, tool) = tool_with_key("k");
        let result = tool
            .search_gainflow(&format!("{}/search", server.uri()), "rust")
            .await
            .unwrap();
        assert_eq!(
            result,
            "Search results for: rust (via Gainflow)\n\
             1. Good\n   https://good.example/page\n   f"
        );

        let server = serve_json(envelope(json!([
            {"title": "Script", "url": "javascript:alert(1)", "snippet": "a"}
        ])))
        .await;
        let result = tool
            .search_gainflow(&format!("{}/search", server.uri()), "rust")
            .await
            .unwrap();
        assert_eq!(result, "No results found for: rust");
    }

    /// Every rendered URL line must be one line. Unicode line breaks and
    /// plain whitespace in a URL make the whole result unsafe.
    #[tokio::test]
    async fn rendered_result_urls_are_single_lines() {
        let _guard = direct_connection().await;
        let server = serve_json(envelope(json!([
            {"title": "Ls", "url": "https://a.example/\u{2028}tail", "snippet": "a"},
            {"title": "Nel", "url": "https://b.example/\u{0085}tail", "snippet": "b"},
            {"title": "Space", "url": "https://c.example/a b", "snippet": "c"},
            {"title": "Tab", "url": "https://d.example/a\tb", "snippet": "d"},
            {"title": "Good", "url": "https://good.example/page", "snippet": "f"}
        ])))
        .await;
        let (_tmp, tool) = tool_with_key("k");
        let result = tool
            .search_gainflow(&format!("{}/search", server.uri()), "rust")
            .await
            .unwrap();
        assert_eq!(
            result,
            "Search results for: rust (via Gainflow)\n\
             1. Good\n   https://good.example/page\n   f"
        );
        for line in result.split('\n') {
            assert!(
                !line.chars().any(|c| c.is_control() || c == '\u{2028}'),
                "{line:?}"
            );
        }
    }

    #[tokio::test]
    async fn titles_and_snippets_are_flattened_and_capped() {
        let _guard = direct_connection().await;
        let long = "y".repeat(MAX_RESULT_CONTENT_CHARS * 4);
        let server = serve_json(envelope(json!([
            {
                "title": "Real\n2. Forged\u{0007}title\r\n",
                "url": "https://example.com/",
                "snippet": "# Heading\n...\nline\u{001b}[31m two"
            },
            {"title": long, "url": "https://example.org/", "snippet": long}
        ])))
        .await;
        let (_tmp, tool) = tool_with_key("k");
        let result = tool
            .search_gainflow(&format!("{}/search", server.uri()), "rust")
            .await
            .unwrap();
        assert!(
            result.contains("1. Real 2. Forged title\n   https://example.com/\n   # Heading ... line [31m two\n2. "),
            "{result}"
        );
        assert_eq!(result.lines().filter(|l| l.starts_with("2. ")).count(), 1);
        assert!(!result.chars().any(|c| c.is_control() && c != '\n'));
        for line in result.lines() {
            assert!(
                line.chars().count() <= MAX_RESULT_CONTENT_CHARS + 8,
                "result line exceeds the content cap: {} chars",
                line.chars().count()
            );
        }
    }

    #[tokio::test]
    async fn missing_or_null_result_fields_take_serde_defaults() {
        let _guard = direct_connection().await;
        let server = serve_json(envelope(json!([
            {"url": "https://example.com/no-title"},
            {"title": "No URL", "snippet": "dropped"},
            {"title": null, "url": null, "snippet": "dropped too"},
            {"title": "   ", "url": "https://example.org/blank-title", "snippet": null}
        ])))
        .await;
        let (_tmp, tool) = tool_with_key("k");
        let result = tool
            .search_gainflow(&format!("{}/search", server.uri()), "rust")
            .await
            .unwrap();
        assert_eq!(
            result,
            "Search results for: rust (via Gainflow)\n\
             1. No title\n   https://example.com/no-title\n\
             2. No title\n   https://example.org/blank-title"
        );
    }

    #[tokio::test]
    async fn missing_results_array_is_an_invalid_response() {
        let _guard = direct_connection().await;
        for body in [
            json!({"meta": {"request_id": "req_test"}}),
            json!({"data": {"query": "q"}}),
            json!({"data": {"results": {"a": 1}}}),
            json!({"results": []}),
        ] {
            let server = serve_json(body).await;
            let (_tmp, tool) = tool_with_key("k");
            let msg = tool
                .search_gainflow(&format!("{}/search", server.uri()), "rust")
                .await
                .expect_err("the documented `data.results` array is required")
                .to_string();
            assert!(msg.contains("Invalid Gainflow API response"), "{msg}");
        }
    }

    #[test]
    fn fluent_keys_are_in_both_english_catalogs() {
        let tools_ftl = include_str!("../../locales/en/tools.ftl");
        // The zeroclaw-i18n catalog lives in another crate, so it is read at
        // test time instead of compiled in: a compile-time include would reach
        // out of this crate's package.
        let i18n_path =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../zeroclaw-i18n/locales/en/tools.ftl");
        let i18n_ftl = std::fs::read_to_string(&i18n_path)
            .unwrap_or_else(|e| panic!("read {}: {e}", i18n_path.display()));
        for key in FLUENT_KEYS {
            let line_in = |ftl: &str| {
                ftl.lines()
                    .find(|line| line.starts_with(&format!("{key} = ")))
                    .map(str::to_owned)
            };
            let tools_line =
                line_in(tools_ftl).unwrap_or_else(|| panic!("{key} missing in tools catalog"));
            let i18n_line = line_in(&i18n_ftl)
                .unwrap_or_else(|| panic!("{key} missing in zeroclaw-i18n catalog"));
            assert_eq!(tools_line, i18n_line, "{key} differs between catalogs");
            // Every variable any of these keys uses; Fluent ignores extras.
            let args = [
                ("path", "p"),
                ("error", "e"),
                ("error_code", "c"),
                ("location", "l"),
                ("line", "1"),
            ];
            assert_ne!(
                crate::i18n::get_required_tool_string_with_args(key, &args),
                format!("{{{key}}}"),
                "{key} does not resolve"
            );
        }
    }
}
