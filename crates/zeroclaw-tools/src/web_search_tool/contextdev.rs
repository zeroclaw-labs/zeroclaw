//! Context.dev's anonymous web index. Only the query and result limit leave the tool.

use super::{
    WebSearchTool, bounded_body_search_failure, cap_result_content, collapse_whitespace,
    decode_success_json, http_search_failure, no_results_message, read_success_body,
    render_results, results_header, transport_search_failure,
};
use serde_json::{Value, json};
use std::time::Duration;

pub(super) const URL: &str = "https://api.context.dev/v1/search";
const PROVIDER: &str = "contextdev";
const MAX_QUERY_CHARS: usize = 500;

impl WebSearchTool {
    pub(super) async fn search_contextdev(&self, url: &str, query: &str) -> anyhow::Result<String> {
        // Never replay the query to a redirect target or bypass an invalid proxy.
        let builder = reqwest::Client::builder()
            .timeout(Duration::from_secs(self.timeout_secs))
            .redirect(reqwest::redirect::Policy::none());
        let client =
            zeroclaw_config::schema::try_apply_runtime_proxy_to_builder(builder, "tool.web_search")
                .map_err(|err| anyhow::Error::msg(err.to_string()))?
                .build()
                .map_err(|err| transport_search_failure(PROVIDER, "request", &err))?;

        let response = client
            .post(url)
            .json(&json!({
                "query": query.trim().chars().take(MAX_QUERY_CHARS).collect::<String>(),
                "limit": self.max_results,
            }))
            .send()
            .await
            .map_err(|err| transport_search_failure(PROVIDER, "request", &err))?;
        if !response.status().is_success() {
            return Err(http_search_failure(PROVIDER, response.status()));
        }
        let body = read_success_body(PROVIDER, response).await?;
        let payload = decode_success_json(PROVIDER, &body)?;
        let results = payload["results"]
            .as_array()
            .ok_or_else(|| bounded_body_search_failure(PROVIDER, "decode"))?;
        Ok(format_results(query, self.max_results, results))
    }
}

fn result_text(value: &Value) -> String {
    let text = value
        .as_str()
        .unwrap_or_default()
        .replace(char::is_control, " ");
    cap_result_content(&collapse_whitespace(&text))
}

fn format_results(query: &str, limit: usize, results: &[Value]) -> String {
    let mut blocks = Vec::new();
    for hit in results {
        if blocks.len() == limit {
            break;
        }
        let Some(raw) = hit["url"].as_str() else {
            continue;
        };
        if raw.chars().any(|c| c.is_control() || c.is_whitespace()) {
            continue;
        }
        let Ok(url) = reqwest::Url::parse(raw) else {
            continue;
        };
        if !matches!(url.scheme(), "https" | "http")
            || !url.has_host()
            || !url.username().is_empty()
            || url.password().is_some()
        {
            continue;
        }

        let title = result_text(&hit["title"]);
        let title = if title.is_empty() {
            url.as_str()
        } else {
            &title
        };
        let mut block = vec![
            format!("{}. {title}", blocks.len() + 1),
            format!("   {url}"),
        ];
        let description = result_text(&hit["description"]);
        if !description.is_empty() {
            block.push(format!("   {description}"));
        }
        blocks.push(block);
    }

    if blocks.is_empty() {
        return no_results_message(query);
    }
    render_results(results_header(query, "Context.dev"), blocks)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::RuntimeProxyStateGuard;
    use crate::web_search_tool::{MAX_RESULT_CONTENT_CHARS, SEARCH_RESPONSE_LIMIT_BYTES};
    use wiremock::matchers::{body_json, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};
    use zeroclaw_api::tool::Tool;
    use zeroclaw_config::schema::{ProxyConfig, ProxyScope, set_runtime_proxy_config};

    async fn direct_connection() -> RuntimeProxyStateGuard {
        let guard = RuntimeProxyStateGuard::acquire().await;
        set_runtime_proxy_config(ProxyConfig::default());
        guard
    }

    fn tool(limit: usize) -> WebSearchTool {
        WebSearchTool::new(PROVIDER.into(), None, None, limit, 15)
    }

    #[tokio::test]
    async fn posts_only_the_bounded_query_and_limit_and_renders_web_results() {
        let _guard = direct_connection().await;
        let server = MockServer::start().await;
        let query = "検".repeat(MAX_QUERY_CHARS);
        Mock::given(method("POST"))
            .and(path("/v1/search"))
            .and(body_json(json!({"query": query, "limit": 2})))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "results": [
                    {"title": "First\nsource", "url": "https://docs.example/one",
                     "description": "Text\u{0000}with\nline breaks", "published_at": null},
                    {"url": "https://docs.example/two", "title": null},
                    {"title": "Extra", "url": "https://docs.example/extra"}
                ]
            })))
            .expect(1)
            .mount(&server)
            .await;
        let output = tool(2)
            .search_contextdev(
                &format!("{}/v1/search", server.uri()),
                &format!("  {query}more"),
            )
            .await
            .unwrap();
        let requests = server.received_requests().await.unwrap();
        assert!(!requests[0].headers.contains_key("authorization"));
        assert!(requests[0].url.query().is_none());
        assert!(output.ends_with(
            "(via Context.dev)\n1. First source\n   https://docs.example/one\n   Text with line breaks\n2. https://docs.example/two\n   https://docs.example/two"
        ), "{output}");
    }

    #[test]
    fn skips_unusable_urls_before_counting_results_and_caps_the_description() {
        let results = [
            json!({"title": "missing URL"}),
            json!({"url": "javascript:invalid"}),
            json!({"url": "https://docs.example/\nforged"}),
            json!({"url": "https://user@docs.example/"}),
            json!({"url": "https://docs.example/ok", "title": "Valid",
                   "description": "検".repeat(MAX_RESULT_CONTENT_CHARS + 5)}),
        ];
        assert_eq!(
            format_results("rust", 1, &results[..4]),
            no_results_message("rust")
        );
        let output = format_results("rust", 1, &results);
        assert!(output.contains("1. Valid\n   https://docs.example/ok"));
        assert!(output.ends_with("..."));
        assert!(output.matches('検').count() <= MAX_RESULT_CONTENT_CHARS);
    }

    #[tokio::test]
    async fn distinguishes_empty_results_from_malformed_or_oversized_bodies() {
        let _guard = direct_connection().await;
        let server = MockServer::start().await;
        for (endpoint, body) in [
            ("empty", json!({"results":[]}).to_string()),
            ("missing", json!({"error":"private diagnostic"}).to_string()),
            ("invalid", "private diagnostic".to_owned()),
            ("large", "x".repeat(SEARCH_RESPONSE_LIMIT_BYTES + 1)),
        ] {
            Mock::given(path(format!("/{endpoint}")))
                .respond_with(ResponseTemplate::new(200).set_body_string(body))
                .mount(&server)
                .await;
            let response = tool(5)
                .search_contextdev(&format!("{}/{endpoint}", server.uri()), "rust")
                .await;
            if endpoint == "empty" {
                assert_eq!(response.unwrap(), no_results_message("rust"));
            } else {
                let message = response.unwrap_err().to_string();
                let tag = if endpoint == "large" {
                    "oversized"
                } else {
                    "decode"
                };
                assert!(message.contains(tag), "{message}");
                assert!(!message.contains("private diagnostic"));
            }
        }
    }

    #[tokio::test]
    async fn reports_rate_limits_and_refuses_to_replay_redirects() {
        let _guard = direct_connection().await;
        let server = MockServer::start().await;
        Mock::given(path("/other"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&server)
            .await;
        for status in [307, 429] {
            Mock::given(path(format!("/{status}")))
                .respond_with(
                    ResponseTemplate::new(status)
                        .insert_header("Location", "/other")
                        .set_body_string("private diagnostic"),
                )
                .expect(1)
                .mount(&server)
                .await;
            let message = tool(5)
                .search_contextdev(&format!("{}/{status}", server.uri()), "private query")
                .await
                .unwrap_err()
                .to_string();
            assert!(message.contains(&format!("http={status}")), "{message}");
            assert!(!message.contains("private"));
        }
    }

    #[tokio::test]
    async fn invalid_service_proxy_does_not_send_the_query_directly() {
        let _guard = RuntimeProxyStateGuard::acquire().await;
        let server = MockServer::start().await;
        set_runtime_proxy_config(ProxyConfig {
            enabled: true,
            scope: ProxyScope::Services,
            services: vec!["tool.web_search".into()],
            all_proxy: Some("not a proxy url".into()),
            no_proxy: vec!["127.0.0.1".into(), "localhost".into()],
            ..Default::default()
        });
        let err = tool(2)
            .search_contextdev(&server.uri(), "rust")
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "Invalid runtime proxy configuration for tool.web_search"
        );
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    #[ignore = "sends a public example query to Context.dev"]
    async fn contextdev_live() {
        let result = tool(3)
            .execute(json!({"query":"Rust standard library documentation"}))
            .await
            .unwrap();
        let output = result.output.to_string();
        println!("{output}");
        assert!(output.contains("(via Context.dev)"));
        assert!(output.contains("1. "));
        assert!(output.contains("https://"));
    }
}
