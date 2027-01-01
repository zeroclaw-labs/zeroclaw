//! DuckDuckGo Lite places each title and its optional snippet in separate rows.
//! Read them in order so a missing snippet cannot shift the following results.
use super::{
    DUCKDUCKGO_BLOCK_MESSAGE, WebSearchProviderRoute, bounded_body_search_failure,
    cap_result_content, collapse_whitespace, no_results_message, render_results, results_header,
};
use html5ever::tokenizer::{
    BufferQueue, EndTag, StartTag, Tag, Token, TokenSink, TokenSinkResult, Tokenizer,
    states::RawKind,
};
use std::cell::RefCell;
use url::Url;

pub(super) const URL: &str = "https://lite.duckduckgo.com/lite/";

pub(super) fn is_challenge(response: &reqwest::Response) -> bool {
    response.status() == reqwest::StatusCode::ACCEPTED
        || (response.status().is_redirection()
            && response
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|value| value.to_str().ok())
                .is_some_and(is_challenge_url))
}

fn is_challenge_url(url: &str) -> bool {
    let path = url.trim().split(['?', '#']).next().unwrap_or_default();
    path.rsplit('/').next().is_some_and(|name| {
        name.eq_ignore_ascii_case("anomaly.js") || name.eq_ignore_ascii_case("wr.do")
    })
}

fn is_ddg(url: &Url) -> bool {
    matches!(
        url.domain().map(|domain| domain.trim_end_matches('.')),
        Some(
            "duckduckgo.com" | "lite.duckduckgo.com" | "html.duckduckgo.com" | "www.duckduckgo.com"
        )
    )
}

/// HTML entities are already decoded. Only unwrap DuckDuckGo's own links, once.
fn destination(href: &str) -> Option<Url> {
    let href = href.trim();
    let mut url = if href.starts_with("//") {
        Url::parse(&format!("https:{href}")).ok()?
    } else if href.starts_with("/l/?") || href.starts_with("/l?") {
        Url::parse(&format!("https://duckduckgo.com{href}")).ok()?
    } else {
        Url::parse(href).ok()?
    };
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    if is_ddg(&url) && matches!(url.path(), "/l/" | "/l") {
        let (_, target) = url.query_pairs().find(|(key, _)| key == "uddg")?;
        url = Url::parse(&target).ok()?;
    }
    // Drop sponsored clicks and nested redirects even when wrapped.
    if is_ddg(&url) && matches!(url.path(), "/y.js" | "/l/" | "/l") {
        return None;
    }
    (matches!(url.scheme(), "http" | "https")
        && url.has_host()
        && url.username().is_empty()
        && url.password().is_none())
    .then_some(url)
}

enum Field {
    Title(Url),
    Snippet,
}

#[derive(Default)]
struct Results {
    blocks: Vec<Vec<String>>,
    field: Option<Field>,
    text: String,
    awaiting_snippet: bool,
    sponsored_row: bool,
    in_raw_text: bool,
    no_results: bool,
    challenge: bool,
}

fn attr<'a>(tag: &'a Tag, name: &str) -> Option<&'a str> {
    tag.attrs
        .iter()
        .find(|a| &*a.name.local == name)
        .map(|a| a.value.as_ref())
}

impl Results {
    // The end tag of a table cell is optional. Finish its snippet at the next
    // cell or row boundary, but never publish an unterminated title.
    fn finish_cell(&mut self) {
        if matches!(self.field.take(), Some(Field::Snippet)) {
            let text = collapse_whitespace(&self.text);
            if !text.is_empty()
                && let Some(block) = self.blocks.last_mut()
            {
                block.push(format!("   {}", cap_result_content(&text)));
            }
        }
    }

    fn table_boundary(&mut self, name: &str) {
        if matches!(
            name,
            "td" | "th" | "tr" | "thead" | "tbody" | "tfoot" | "table"
        ) {
            self.finish_cell();
            if !matches!(name, "td" | "th") {
                self.sponsored_row = false;
            }
            if name == "table" {
                self.awaiting_snippet = false;
            }
        }
    }

    fn start(&mut self, tag: &Tag, limit: usize) -> TokenSinkResult<()> {
        let name: &str = tag.name.as_ref();
        let class = attr(tag, "class").unwrap_or_default();
        let has = |wanted| class.split_ascii_whitespace().any(|c| c == wanted);

        // Match structural markers only. The query can itself mention them.
        if class
            .split_ascii_whitespace()
            .any(|c| c == "anomaly-modal" || c.starts_with("anomaly-modal__"))
            || (name == "form" && attr(tag, "action").is_some_and(is_challenge_url))
        {
            self.challenge = true;
        }
        if has("no-results") || has("no-results__message") {
            self.no_results = true;
        }
        self.table_boundary(name);
        match name {
            "script" | "style" | "title" | "textarea" => {
                self.in_raw_text = true;
                return TokenSinkResult::RawData(match name {
                    "script" => RawKind::ScriptData,
                    "style" => RawKind::Rawtext,
                    _ => RawKind::Rcdata,
                });
            }
            "tr" => {
                self.sponsored_row = has("result-sponsored");
                if self.sponsored_row {
                    self.awaiting_snippet = false;
                }
            }
            // Neither anchor in a malformed nested pair owns the title.
            "a" if matches!(self.field, Some(Field::Title(_))) => self.field = None,
            "a" if has("result-link") => {
                // Even a skipped link starts a new result.
                self.awaiting_snippet = false;
                self.text.clear();
                self.field =
                    if self.blocks.len() < limit && !self.sponsored_row && !has("result-sponsored")
                    {
                        attr(tag, "href").and_then(destination).map(Field::Title)
                    } else {
                        None
                    };
            }
            "td" if has("result-snippet") && self.awaiting_snippet => {
                self.awaiting_snippet = false;
                self.text.clear();
                self.field = Some(Field::Snippet);
            }
            _ => {}
        }
        TokenSinkResult::Continue
    }

    fn end(&mut self, tag: &Tag) {
        self.in_raw_text = false;
        let name: &str = tag.name.as_ref();
        match (name, &self.field) {
            ("a", Some(Field::Title(url))) => {
                let title = cap_result_content(&collapse_whitespace(&self.text));
                if !title.is_empty() {
                    let number = self.blocks.len() + 1;
                    self.blocks
                        .push(vec![format!("{number}. {title}"), format!("   {url}")]);
                    self.awaiting_snippet = true;
                }
                self.field = None;
            }
            _ => self.table_boundary(name),
        }
    }
}

struct LiteSink {
    results: RefCell<Results>,
    limit: usize,
}

impl TokenSink for LiteSink {
    type Handle = ();

    fn process_token(&self, token: Token, _: u64) -> TokenSinkResult<()> {
        let mut results = self.results.borrow_mut();
        match token {
            Token::TagToken(tag) if tag.kind == StartTag => return results.start(&tag, self.limit),
            Token::TagToken(tag) if tag.kind == EndTag => results.end(&tag),
            Token::CharacterTokens(text) if results.field.is_some() && !results.in_raw_text => {
                results.text.push_str(&text);
            }
            Token::EOFToken => results.finish_cell(),
            _ => {}
        }
        TokenSinkResult::Continue
    }
}

pub(super) fn parse(html: &str, query: &str, limit: usize) -> anyhow::Result<String> {
    let input = BufferQueue::default();
    input.push_back(html.into());
    let sink = LiteSink {
        results: RefCell::default(),
        limit,
    };
    let tokenizer = Tokenizer::new(sink, Default::default());
    let _ = tokenizer.feed(&input);
    tokenizer.end();
    let results = tokenizer.sink.results.into_inner();
    if results.challenge {
        anyhow::bail!(DUCKDUCKGO_BLOCK_MESSAGE.as_str());
    }
    if !results.blocks.is_empty() {
        return Ok(render_results(
            results_header(query, "DuckDuckGo Lite"),
            results.blocks,
        ));
    }
    if results.no_results {
        return Ok(no_results_message(query));
    }
    Err(bounded_body_search_failure(
        WebSearchProviderRoute::DuckDuckGoLite.canonical_name(),
        "decode",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::web_search_tool::{
        MAX_RESULT_CONTENT_CHARS, SEARCH_RESPONSE_LIMIT_BYTES, WebSearchTool,
        resolve_web_search_provider,
    };
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};
    use zeroclaw_config::schema::Config;

    const RESULTS: &str = r#"
        <table>
        <tr><td><a rel="nofollow" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Fexample.org%2Fguide%3Fx%3D1%26y%3D2&amp;rut=unused" class='result-link'>Rust &amp; <b>tools</b></a></td></tr>
        <tr><td class='result-snippet'>A <b>short</b> &#x27;guide&#39;</td></tr>
        <tr><td><a class="more result-link" href='https://example.net/no-snippet'>Second</a></td></tr>
        <tr><td><a class=result-link href='https://example.com/p?x=1&amp;y=2'>Third</a></td></tr>
        <tr><td class="result-snippet other">Final
        line</td></tr>
        </table>"#;

    #[test]
    fn keeps_titles_links_and_optional_snippets_together() {
        let output = parse(RESULTS, "rust", 5).unwrap();
        assert_eq!(
            output,
            "Search results for: rust (via DuckDuckGo Lite)\n\
            1. Rust & tools\n   https://example.org/guide?x=1&y=2\n   A short 'guide'\n\
            2. Second\n   https://example.net/no-snippet\n\
            3. Third\n   https://example.com/p?x=1&y=2\n   Final line"
        );
    }

    #[test]
    fn rejects_unusable_links_without_reassigning_their_snippets() {
        let html = r#"
            <!-- <a class="result-link" href="https://unused.example">comment</a> -->
            <script>const tag = '<a class="result-link" href="https://unused.example">script</a>';</script>
            <td class="result-snippet">orphan</td>
            <a class="not-result-link" href="https://unused.example">unrelated</a>
            <a class="result-link" href="https://example.org/?uddg=other">Keep</a>
            <a class="result-link" href="javascript:void(0)">invalid</a>
            <td class="result-snippet">wrong</td>
            <a class="result-link" href="//duckduckgo.com/y.js?ad=1">ad</a>
            <a class="result-link" href="/l/?uddg=file%3A%2F%2F%2Ftmp">local</a>
            <a class="result-link" href="/l/?uddg=https%253A%252F%252Fexample.org">double</a>
            <a class="result-link" href="//example.net/more">More<script>ignored</script></a>
            <td class="result-snippet">correct</td>"#;
        assert_eq!(
            parse(html, "q", 5).unwrap(),
            "Search results for: q (via DuckDuckGo Lite)\n1. Keep\n   https://example.org/?uddg=other\n2. More\n   https://example.net/more\n   correct"
        );
    }

    #[test]
    fn skips_sponsored_rows_and_rejects_nested_tracking_urls() {
        let html = r#"
            <tr class="result-sponsored"><td><a class='result-link' href='https://ads.example'>Sponsored</a></td></tr>
            <tr><td><a class='result-link' href='/l/?uddg=https%3A%2F%2Fduckduckgo.com%2Fy.js%3Fad%3D1'>Ad</a></td></tr>
            <tr><td><a class='result-link' href='/l/?uddg=https%3A%2F%2Fduckduckgo.com%2Fl%2F'>Nested</a></td></tr>
            <tr><td><a class='result-link' href=' /l?uddg=https%3A%2F%2Fexample.org%2Forganic '>Organic</a></td></tr>"#;
        assert_eq!(
            parse(html, "q", 1).unwrap(),
            "Search results for: q (via DuckDuckGo Lite)\n1. Organic\n   https://example.org/organic"
        );
    }

    #[test]
    fn honors_implicit_cell_ends_and_ignores_markup_in_scripts() {
        let html = r#"
            <script><!-- const s = "<script></script><a class='result-link' href='https://unused.example'>fake</a>"; //--></script>
            <tr><td><a class='result-link' href='https://unused.example'>broken</td></tr>
            <tr><td>unrelated <a href='/nav'>menu</a></td></tr>
            <tr><td><a class='result-link' href='//one.example/a'>One</a></tr>
            <tr><td class='result-snippet'>First<tr><td>one.example</td></tr>
            <tr><td><a class='result-link' href='//two.example/b'>Two</a></tr>
            <tr><td class='result-snippet'>Second</tr></table>"#;
        assert_eq!(
            parse(html, "q", 5).unwrap(),
            "Search results for: q (via DuckDuckGo Lite)\n1. One\n   https://one.example/a\n   First\n2. Two\n   https://two.example/b\n   Second"
        );
    }

    #[test]
    fn malformed_anchors_and_other_tables_cannot_claim_a_result() {
        let html = r#"
            <table><tr><td>
            <a class='result-link' href='https://example.org/outer'>Outer
            <a class='result-link' href='https://example.org/inner'>Inner</a></a></td></tr>
            <tr><td class='result-snippet'>belongs to neither</td></tr></table>
            <table><tr><td>
            <a class='result-link' href='https://example.org/broken'>unfinished <a href='/nav'>menu</a>
            <a class='result-link' href='https://example.org/good'>Good</a>
            </td></tr></table>
            <table><tr><td class='result-snippet'>unrelated</td></tr></table>"#;
        assert_eq!(
            parse(html, "q", 1).unwrap(),
            "Search results for: q (via DuckDuckGo Lite)\n1. Good\n   https://example.org/good"
        );
    }

    #[test]
    fn distinguishes_no_matches_from_a_broken_page_without_echoing_it() {
        let empty = r#"<div class='no-results__container'><span class='no-results'>
            <div class="no-results__message"><h1>No results found for <strong>rust</strong></h1>
            </div></span></div>"#;
        assert_eq!(parse(empty, "rust", 2).unwrap(), no_results_message("rust"));
        let error = parse("<html>private diagnostics</html>", "private query", 5)
            .unwrap_err()
            .to_string();
        assert!(error.contains("duckduckgo-lite") && error.contains("transport=decode"));
        assert!(!error.contains("private"));
        let blocked = format!("{RESULTS}<form action=' /anomaly.js '></form>");
        assert_eq!(
            parse(&blocked, "q", 1).unwrap_err().to_string(),
            DUCKDUCKGO_BLOCK_MESSAGE.as_str()
        );
    }

    #[test]
    fn caps_multibyte_snippets_and_result_count() {
        let long = "界".repeat(MAX_RESULT_CONTENT_CHARS + 1);
        let html = RESULTS
            .replace("A <b>short</b> &#x27;guide&#39;", &long)
            .replace("Rust &amp; <b>tools</b>", &long);
        let output = parse(&html, "q", 1).unwrap();
        assert!(output.contains(&format!("1. {}\n", cap_result_content(&long))));
        assert!(output.ends_with(&cap_result_content(&long)));
        assert!(!output.contains("Second"));
    }

    #[tokio::test]
    async fn config_selects_one_endpoint_and_records_only_the_rendered_links() {
        use crate::helpers::link_provenance::{ProvenanceMatch, check};
        use std::sync::Arc;
        use zeroclaw_api::{link_provenance::LinkProvenance, tool::Tool};

        let _proxy = crate::test_support::RuntimeProxyStateGuard::acquire().await;
        let html = r#"<a class="result__a" href="https://example.org/guide?x=1&y=2">Guide</a>
            <a class="result__a" href="https://example.net/no-snippet">Second</a>"#;
        for (provider, endpoint, label, page) in [
            (
                "duckduckgo-lite",
                "https://lite.duckduckgo.com/lite/",
                "DuckDuckGo Lite",
                RESULTS,
            ),
            (
                "duckduckgo",
                "https://html.duckduckgo.com/html/",
                "DuckDuckGo",
                html,
            ),
        ] {
            let mut config = Config::default();
            if provider == "duckduckgo-lite" {
                config.web_search =
                    toml::from_str(r#"search_provider = "duckduckgo-lite""#).unwrap();
            }
            config.web_search.max_results = 1;
            config.validate().unwrap();
            let mut tool = WebSearchTool::from_config(&config);
            let route = resolve_web_search_provider(&tool.model_provider).route;
            assert_eq!(route.canonical_name(), provider);
            assert_eq!(super::super::duckduckgo_endpoint(route), endpoint);
            let server = MockServer::start().await;
            tool.duckduckgo_test_origin = Some(server.uri());
            let query = if provider == "duckduckgo-lite" {
                "C++ & Rust #1 anomaly-modal /wr.do?"
            } else {
                "C++ & Rust #1"
            };
            Mock::given(method("GET"))
                .and(path(Url::parse(endpoint).unwrap().path()))
                .and(query_param("q", query))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_string(format!("<title>{query}</title>{page}")),
                )
                .expect(1)
                .mount(&server)
                .await;
            let store = Arc::new(LinkProvenance::new());
            let result = zeroclaw_api::TOOL_LOOP_LINK_PROVENANCE
                .scope(
                    Some(Arc::clone(&store)),
                    tool.execute(serde_json::json!({"query": query})),
                )
                .await
                .unwrap();
            let output = result.output.as_str();
            assert!(result.success && output.contains(&format!("(via {label})")));
            let first = Url::parse("https://example.org/guide?x=1&y=2").unwrap();
            let second = Url::parse("https://example.net/no-snippet").unwrap();
            assert!(output.contains(first.as_str()) && !output.contains(second.as_str()));
            assert_eq!(
                check(&first, Some(&store), &[]),
                Some(ProvenanceMatch::SeenLink)
            );
            assert_eq!(check(&second, Some(&store), &[]), None);
            assert_eq!(server.received_requests().await.unwrap().len(), 1);
        }
    }

    #[tokio::test]
    async fn invalid_lite_proxy_never_falls_back_to_a_direct_request() {
        use zeroclaw_config::schema::{ProxyConfig, ProxyScope, set_runtime_proxy_config};
        let _proxy = crate::test_support::RuntimeProxyStateGuard::acquire().await;
        let server = MockServer::start().await;
        let route = WebSearchProviderRoute::DuckDuckGoLite;
        let tool = WebSearchTool::new(route.canonical_name().into(), None, None, 5, 10);
        for proxy in [
            "http://private@proxy.invalid:bad",
            "unsupported://proxy.invalid",
        ] {
            set_runtime_proxy_config(ProxyConfig {
                enabled: true,
                scope: ProxyScope::Services,
                services: vec!["tool.web_search".into()],
                all_proxy: Some(proxy.into()),
                ..Default::default()
            });
            let message = tool
                .search_duckduckgo_at(route, &server.uri(), "private query")
                .await
                .unwrap_err()
                .to_string();
            assert!(message.contains("duckduckgo-lite") && message.contains("tool.web_search"));
            assert!(!message.contains("private") && !message.contains("proxy.invalid"));
        }
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn lite_does_not_forward_a_query_to_a_redirect_target() {
        let _proxy = crate::test_support::RuntimeProxyStateGuard::acquire().await;
        let first = MockServer::start().await;
        let other = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(302).insert_header("Location", other.uri()))
            .expect(1)
            .mount(&first)
            .await;
        let route = WebSearchProviderRoute::DuckDuckGoLite;
        let tool = WebSearchTool::new(route.canonical_name().into(), None, None, 5, 10);
        let error = tool
            .search_duckduckgo_at(route, &first.uri(), "private query")
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("http=302") && error.contains("duckduckgo-lite"));
        assert!(!error.contains("private"));
        assert!(other.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    #[ignore = "sends one public query to DuckDuckGo Lite"]
    async fn duckduckgo_lite_live() {
        use zeroclaw_api::tool::Tool;

        let mut config = Config::default();
        config.web_search.search_provider = "duckduckgo-lite".into();
        config.web_search.max_results = 3;
        config.validate().unwrap();
        let result = WebSearchTool::from_config(&config)
            .execute(serde_json::json!({"query": "Rust programming language book"}))
            .await
            .unwrap();
        assert!(result.success);
        let output = result.output.as_str();
        assert!(output.contains("(via DuckDuckGo Lite)"));
        assert!(output.contains("\n1. ") && output.contains("https://"));
    }

    #[tokio::test]
    async fn rate_limits_challenges_and_oversized_bodies_are_errors_without_replay() {
        let _proxy = crate::test_support::RuntimeProxyStateGuard::acquire().await;
        let route = WebSearchProviderRoute::DuckDuckGoLite;
        let tool = WebSearchTool::new(route.canonical_name().into(), None, None, 5, 10);
        for (response, expected) in [
            (
                ResponseTemplate::new(202),
                DUCKDUCKGO_BLOCK_MESSAGE.as_str(),
            ),
            (
                ResponseTemplate::new(403),
                DUCKDUCKGO_BLOCK_MESSAGE.as_str(),
            ),
            (
                ResponseTemplate::new(302).insert_header("Location", "/wr.do?verify=1"),
                DUCKDUCKGO_BLOCK_MESSAGE.as_str(),
            ),
            (
                ResponseTemplate::new(200).set_body_string("<form action='/anomaly.js'>"),
                DUCKDUCKGO_BLOCK_MESSAGE.as_str(),
            ),
            (
                ResponseTemplate::new(200).set_body_string("<div class='anomaly-modal'></div>"),
                DUCKDUCKGO_BLOCK_MESSAGE.as_str(),
            ),
            (
                ResponseTemplate::new(200).set_body_string("<form action='/wr.do?verify=1'>"),
                DUCKDUCKGO_BLOCK_MESSAGE.as_str(),
            ),
            (ResponseTemplate::new(429), "http=429"),
            (ResponseTemplate::new(503), "search_status=unavailable"),
            (
                ResponseTemplate::new(200)
                    .set_body_bytes(vec![b'x'; SEARCH_RESPONSE_LIMIT_BYTES + 1]),
                "transport=oversized",
            ),
        ] {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .respond_with(response)
                .expect(1)
                .mount(&server)
                .await;
            let error = tool
                .search_duckduckgo_at(route, &server.uri(), "private query")
                .await
                .unwrap_err()
                .to_string();
            assert!(error.contains(expected), "{error}");
            assert!(!error.contains("private"));
        }
    }
}
