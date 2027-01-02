//! Link enricher: auto-detects URLs in inbound messages, fetches their content,
//! and prepends summaries so the agent has link context without explicit tool calls.

use regex::Regex;
use std::future::Future;
use std::net::SocketAddr;
use std::sync::LazyLock;
use std::time::{Duration, Instant};
use zeroclaw_config::schema::{ProxyConfig, ProxyScope};
use zeroclaw_infra::net_guard::{self, Nat64Prefix, PrivateNetworkAccess, ResolvedDestination};

const MAX_REDIRECTS: usize = 5;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const PROXY_SERVICE_KEY: &str = "channel.link_enricher";

/// Configuration for the link enricher pipeline stage.
#[derive(Debug, Clone)]
pub struct LinkEnricherConfig {
    pub enabled: bool,
    pub max_links: usize,
    pub timeout_secs: u64,
    /// The deployment's `security.nat64_prefixes`, so an address a NAT64
    /// translator maps into private space is refused like the private address.
    pub nat64_prefixes: Vec<String>,
}

impl Default for LinkEnricherConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            max_links: 3,
            timeout_secs: 10,
            nat64_prefixes: Vec::new(),
        }
    }
}

/// URL regex: matches `http://` and `https://` URLs, stopping at whitespace, angle
/// brackets, or double-quotes.
static URL_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"https?://[^\s<>"']+"#).expect("URL regex must compile"));

/// Extract URLs from message text, returning up to `max` unique URLs.
pub fn extract_urls(text: &str, max: usize) -> Vec<String> {
    let mut seen = Vec::new();
    for m in URL_RE.find_iter(text) {
        let url = m.as_str().to_string();
        if !seen.contains(&url) {
            seen.push(url);
            if seen.len() >= max {
                break;
            }
        }
    }
    seen
}

/// Returns `true` if the URL itself names a private/local address that should
/// be blocked for SSRF protection.
///
/// This only reads the URL. A public-looking name can still resolve to a
/// private address; the fetch path checks the resolved addresses and dials
/// only those.
pub fn is_ssrf_target(url: &str) -> bool {
    reqwest::Url::parse(url).map_or(true, |url| is_blocked_url(&url))
}

fn is_blocked_url(url: &reqwest::Url) -> bool {
    if !matches!(url.scheme(), "http" | "https") {
        return true;
    }

    let Some(host) = url.host_str() else {
        return true;
    };
    let canonical_host = host.trim_end_matches('.');
    canonical_host.is_empty() || net_guard::is_private_or_local_host(canonical_host)
}

/// A URL whose host was resolved and checked, with the addresses to dial.
///
/// The request goes to `destination.addresses()` only: reqwest is told to
/// use them for the host instead of resolving it again, so a DNS answer that
/// changes between the check and the connection (DNS rebinding) is never
/// dialed.
struct PinnedTarget {
    url: reqwest::Url,
    destination: ResolvedDestination,
}

impl PinnedTarget {
    /// Check `addresses`, the DNS answer for `url`'s host, and keep them.
    /// Returns `None` when the URL is not HTTP(S) or the answer is not
    /// allowed under `access` (cloud metadata is refused either way).
    fn new(
        mut url: reqwest::Url,
        addresses: impl IntoIterator<Item = SocketAddr>,
        access: PrivateNetworkAccess,
        nat64_prefixes: &[Nat64Prefix],
    ) -> Option<Self> {
        if !matches!(url.scheme(), "http" | "https") {
            return None;
        }
        let port = url.port_or_known_default()?;
        let host = match url.host()? {
            url::Host::Domain(domain) => domain.to_string(),
            url::Host::Ipv4(ip) => ip.to_string(),
            url::Host::Ipv6(ip) => ip.to_string(),
        };
        let destination =
            ResolvedDestination::new(&host, port, addresses, access, nat64_prefixes).ok()?;
        // Request the canonical host (no trailing dot, lowercase), which is
        // the name the pin is registered under.
        if matches!(url.host(), Some(url::Host::Domain(_)))
            && url.host_str() != Some(destination.host())
        {
            url.set_host(Some(destination.host())).ok()?;
        }
        Some(Self { url, destination })
    }
}

/// Resolve `url`'s host and accept it only if every address is public.
async fn resolve_public(url: reqwest::Url, nat64_prefixes: &[Nat64Prefix]) -> Option<PinnedTarget> {
    // A literal private host is refused before any DNS query is sent for it.
    if is_blocked_url(&url) {
        return None;
    }
    let port = url.port_or_known_default()?;
    let addresses: Vec<SocketAddr> = match url.host()? {
        url::Host::Domain(domain) => tokio::net::lookup_host((domain, port))
            .await
            .ok()?
            .collect(),
        url::Host::Ipv4(ip) => vec![SocketAddr::new(ip.into(), port)],
        url::Host::Ipv6(ip) => vec![SocketAddr::new(ip.into(), port)],
    };
    PinnedTarget::new(url, addresses, PrivateNetworkAccess::Deny, nat64_prefixes)
}

/// Whether the runtime proxy would carry link-enricher requests. A proxy
/// resolves the host itself, so the checked addresses would not be the ones
/// dialed; the enricher then fetches nothing.
fn proxy_conflicts_with_dns_pinning(config: &ProxyConfig) -> bool {
    (config.enabled && config.scope == ProxyScope::Environment)
        || (config.has_any_proxy_url() && config.should_apply_to_service(PROXY_SERVICE_KEY))
}

/// A client for one request to `target`. It dials only the pinned addresses,
/// uses no proxy and follows no redirects: [`fetch_link_summary`] checks each
/// `Location` itself.
fn pinned_client(target: &PinnedTarget, timeout: Duration) -> reqwest::Result<reqwest::Client> {
    let builder = reqwest::Client::builder()
        .no_proxy()
        .timeout(timeout)
        .connect_timeout(CONNECT_TIMEOUT.min(timeout))
        .redirect(reqwest::redirect::Policy::none())
        .user_agent("ZeroClaw/0.1 (link-enricher)");
    let builder = if matches!(target.url.host(), Some(url::Host::Domain(_))) {
        builder.resolve_to_addrs(target.destination.host(), target.destination.addresses())
    } else {
        // An IP literal is dialed as written, and `PinnedTarget::new` checked it.
        builder
    };
    builder.build()
}

/// The `Location` of a redirect response, for the statuses reqwest follows.
fn redirect_location(response: &reqwest::Response) -> Option<String> {
    if !matches!(response.status().as_u16(), 301 | 302 | 303 | 307 | 308) {
        return None;
    }
    response
        .headers()
        .get(reqwest::header::LOCATION)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string)
}

/// Extract the `<title>` tag content from HTML.
pub fn extract_title(html: &str) -> Option<String> {
    // Case-insensitive search for <title>...</title>
    let lower = html.to_lowercase();
    let (_, after_tag_name) = lower.split_once("<title")?;
    // Skip attributes if any (e.g. <title lang="en">)
    let (_, after_open_tag) = after_tag_name.split_once('>')?;
    let (title, _) = after_open_tag.split_once("</title")?;
    let title = title.trim().to_string();
    if title.is_empty() {
        None
    } else {
        Some(html_entity_decode_basic(&title))
    }
}

/// Extract the first `max_chars` of visible body text from HTML.
pub fn extract_body_text(html: &str, max_chars: usize) -> String {
    let text = nanohtml2text::html2text(html);
    let trimmed = text.trim();
    if trimmed.len() <= max_chars {
        trimmed.to_string()
    } else {
        let mut result: String = trimmed.chars().take(max_chars).collect();
        result.push_str("...");
        result
    }
}

/// Basic HTML entity decoding for title content.
fn html_entity_decode_basic(s: &str) -> String {
    s.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
}

/// Summary of a fetched link.
struct LinkSummary {
    title: String,
    snippet: String,
}

/// Fetch `url` and extract a summary. Returns `None` on any failure.
///
/// `resolve` checks a URL and pins its addresses; it runs for the first URL
/// and for every redirect `Location`, so a hop to another host gets the same
/// check and its own pin. At most [`MAX_REDIRECTS`] redirects are followed,
/// and `timeout` bounds the whole chain, lookups included.
async fn fetch_link_summary<R, F>(url: &str, timeout: Duration, resolve: R) -> Option<LinkSummary>
where
    R: Fn(reqwest::Url) -> F,
    F: Future<Output = Option<PinnedTarget>>,
{
    let deadline = Instant::now() + timeout;
    let remaining = || deadline.saturating_duration_since(Instant::now());
    let first = reqwest::Url::parse(url).ok()?;
    let mut target = tokio::time::timeout(remaining(), resolve(first))
        .await
        .ok()??;
    for hop in 0..=MAX_REDIRECTS {
        let left = remaining();
        if left.is_zero() {
            return None;
        }
        let client = pinned_client(&target, left).ok()?;
        let response = client.get(target.url.clone()).send().await.ok()?;
        let Some(location) = redirect_location(&response) else {
            return summarize_response(response).await;
        };
        if hop == MAX_REDIRECTS {
            return None;
        }
        let next = target.url.join(&location).ok()?;
        target = tokio::time::timeout(remaining(), resolve(next))
            .await
            .ok()??;
    }
    None
}

async fn summarize_response(response: reqwest::Response) -> Option<LinkSummary> {
    if !response.status().is_success() {
        return None;
    }

    // Only process text/html responses
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_lowercase();

    if !content_type.contains("text/html") && !content_type.is_empty() {
        return None;
    }

    // Read up to 256KB to extract title and snippet, without pulling the rest
    // of a body that the linked server controls.
    const MAX_BODY_BYTES: u64 = 256 * 1024;
    let bytes = crate::util::read_response_body_truncated(response, MAX_BODY_BYTES)
        .await
        .ok()?;
    let body = String::from_utf8_lossy(&bytes).into_owned();

    let title = extract_title(&body).unwrap_or_else(|| "Untitled".to_string());
    let snippet = extract_body_text(&body, 200);

    Some(LinkSummary { title, snippet })
}

pub async fn enrich_message(content: &str, config: &LinkEnricherConfig) -> String {
    if !config.enabled || config.max_links == 0 {
        return content.to_string();
    }

    let urls = extract_urls(content, config.max_links);
    if urls.is_empty() {
        return content.to_string();
    }

    // Filter out URLs that name a private host outright
    let safe_urls: Vec<&str> = urls
        .iter()
        .filter(|u| !is_ssrf_target(u))
        .map(|u| u.as_str())
        .collect();
    if safe_urls.is_empty() {
        return content.to_string();
    }

    if proxy_conflicts_with_dns_pinning(&zeroclaw_config::schema::runtime_proxy_config()) {
        ::zeroclaw_log::record!(
            WARN,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                .with_attrs(::serde_json::json!({"service": PROXY_SERVICE_KEY})),
            "Link enricher: skipped, a runtime proxy would resolve link hosts itself; \
             set proxy.scope = \"services\" without channel.link_enricher to enable it"
        );
        return content.to_string();
    }

    let nat64_prefixes =
        match net_guard::parse_nat64_prefixes(&config.nat64_prefixes, "security.nat64_prefixes") {
            Ok(prefixes) => prefixes,
            Err(error) => {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({"error": format!("{error}")})),
                    "Link enricher: skipped, security.nat64_prefixes is invalid"
                );
                return content.to_string();
            }
        };

    let timeout = Duration::from_secs(config.timeout_secs);
    let mut enrichments = Vec::new();
    for url in safe_urls {
        let summary =
            fetch_link_summary(url, timeout, |next| resolve_public(next, &nat64_prefixes)).await;
        match summary {
            Some(summary) => {
                enrichments.push(format!("[Link: {} — {}]", summary.title, summary.snippet));
            }
            None => {
                ::zeroclaw_log::record!(
                    DEBUG,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_attrs(::serde_json::json!({"url": url})),
                    "Link enricher: failed to fetch or extract summary"
                );
            }
        }
    }

    if enrichments.is_empty() {
        return content.to_string();
    }

    let prefix = enrichments.join("\n");
    format!("{prefix}\n{content}")
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── URL extraction ──────────────────────────────────────────────

    #[test]
    fn extract_urls_finds_http_and_https() {
        let text = "Check https://example.com and http://test.org/page for info";
        let urls = extract_urls(text, 10);
        assert_eq!(urls, vec!["https://example.com", "http://test.org/page",]);
    }

    #[test]
    fn extract_urls_respects_max() {
        let text = "https://a.com https://b.com https://c.com https://d.com";
        let urls = extract_urls(text, 2);
        assert_eq!(urls.len(), 2);
        assert_eq!(urls[0], "https://a.com");
        assert_eq!(urls[1], "https://b.com");
    }

    #[test]
    fn extract_urls_deduplicates() {
        let text = "Visit https://example.com and https://example.com again";
        let urls = extract_urls(text, 10);
        assert_eq!(urls.len(), 1);
    }

    #[test]
    fn extract_urls_handles_no_urls() {
        let text = "Just a normal message without links";
        let urls = extract_urls(text, 10);
        assert!(urls.is_empty());
    }

    #[test]
    fn extract_urls_stops_at_angle_brackets() {
        let text = "Link: <https://example.com/path> done";
        let urls = extract_urls(text, 10);
        assert_eq!(urls, vec!["https://example.com/path"]);
    }

    #[test]
    fn extract_urls_stops_at_quotes() {
        let text = r#"href="https://example.com/page" end"#;
        let urls = extract_urls(text, 10);
        assert_eq!(urls, vec!["https://example.com/page"]);
    }

    // ── SSRF protection ─────────────────────────────────────────────

    #[test]
    fn ssrf_blocks_localhost() {
        assert!(is_ssrf_target("http://localhost/admin"));
        assert!(is_ssrf_target("https://localhost:8080/api"));
        for host in [
            "localhost.",
            "localhost..",
            "foo.localhost...",
            "local.",
            "printer.local..",
            "127.0.0.1..",
        ] {
            assert!(
                is_ssrf_target(&format!("http://{host}/admin")),
                "absolute local hostname {host} must be blocked"
            );
        }
    }

    #[test]
    fn ssrf_blocks_loopback_ip() {
        assert!(is_ssrf_target("http://127.0.0.1/secret"));
        assert!(is_ssrf_target("http://127.0.0.2:9090"));
    }

    #[test]
    fn ssrf_blocks_private_10_network() {
        assert!(is_ssrf_target("http://10.0.0.1/internal"));
        assert!(is_ssrf_target("http://10.255.255.255"));
    }

    #[test]
    fn ssrf_blocks_private_172_network() {
        assert!(is_ssrf_target("http://172.16.0.1/admin"));
        assert!(is_ssrf_target("http://172.31.255.255"));
    }

    #[test]
    fn ssrf_blocks_private_192_168_network() {
        assert!(is_ssrf_target("http://192.168.1.1/router"));
        assert!(is_ssrf_target("http://192.168.0.100:3000"));
    }

    #[test]
    fn ssrf_blocks_link_local() {
        assert!(is_ssrf_target("http://169.254.0.1/metadata"));
        assert!(is_ssrf_target("http://169.254.169.254/latest"));
    }

    #[test]
    fn ssrf_blocks_ipv6_loopback() {
        assert!(is_ssrf_target("http://[::1]/admin"));
        assert!(is_ssrf_target("http://[fd00::1]/admin"));
        assert!(is_ssrf_target("http://[fe80::1]/admin"));
    }

    #[test]
    fn ssrf_blocks_dot_local() {
        assert!(is_ssrf_target("http://myhost.local/api"));
    }

    #[test]
    fn ssrf_allows_public_urls() {
        assert!(!is_ssrf_target("https://example.com/page"));
        assert!(!is_ssrf_target("https://www.google.com"));
        assert!(!is_ssrf_target("http://93.184.216.34/resource"));
        assert!(!is_ssrf_target("https://[2606:4700:4700::1111]/"));
    }

    #[test]
    fn ssrf_rejects_malformed_or_hostless_urls() {
        assert!(is_ssrf_target("not a url"));
        assert!(is_ssrf_target("file:///etc/passwd"));
        assert!(is_ssrf_target("http://"));
        assert!(is_ssrf_target("http://.../"));
    }

    // ── Resolved-address checks and pinning ─────────────────────────

    const TIMEOUT: Duration = Duration::from_secs(5);

    fn url(raw: &str) -> reqwest::Url {
        reqwest::Url::parse(raw).unwrap()
    }

    fn addr(raw: &str) -> SocketAddr {
        raw.parse().unwrap()
    }

    /// Stands in for DNS in tests. `public.test` answers with `server` and is
    /// treated as an allowed destination, so the local mock server can play a
    /// public site. A `rebind*.test` name answers with `server` too, the way
    /// an attacker's DNS points a public-looking name at a private address,
    /// and goes through the production check. Every other host takes the
    /// production path for literals and local names.
    fn fake_dns(
        server: SocketAddr,
    ) -> impl Fn(reqwest::Url) -> std::pin::Pin<Box<dyn Future<Output = Option<PinnedTarget>>>>
    {
        move |next: reqwest::Url| {
            Box::pin(async move {
                let host = next
                    .host_str()
                    .unwrap_or_default()
                    .trim_end_matches('.')
                    .to_string();
                if host == "public.test" {
                    PinnedTarget::new(next, [server], PrivateNetworkAccess::Allow, &[])
                } else if host.starts_with("rebind") {
                    PinnedTarget::new(next, [server], PrivateNetworkAccess::Deny, &[])
                } else {
                    assert!(
                        next.host_str()
                            .is_some_and(|h| h.parse::<std::net::IpAddr>().is_ok()
                                || h.trim_end_matches('.').ends_with("localhost")),
                        "test must not send a real DNS query for {next}"
                    );
                    resolve_public(next, &[]).await
                }
            })
        }
    }

    #[test]
    fn name_resolving_to_a_private_address_is_refused() {
        for answer in [
            "127.0.0.1:80",
            "10.0.0.7:80",
            "192.168.1.1:80",
            "169.254.169.254:80",
            "[::1]:80",
            "[fd00::1]:80",
            "[::ffff:127.0.0.1]:80",
        ] {
            assert!(
                PinnedTarget::new(
                    url("http://rebind.example/"),
                    [addr(answer)],
                    PrivateNetworkAccess::Deny,
                    &[]
                )
                .is_none(),
                "a public-looking name answering {answer} must be refused"
            );
        }
    }

    #[test]
    fn mixed_public_and_private_answer_is_refused() {
        assert!(
            PinnedTarget::new(
                url("http://rebind.example/"),
                [addr("93.184.216.34:80"), addr("127.0.0.1:80")],
                PrivateNetworkAccess::Deny,
                &[]
            )
            .is_none()
        );
    }

    #[test]
    fn public_answer_is_pinned_under_the_canonical_host() {
        let target = PinnedTarget::new(
            url("https://Example.COM./page"),
            [addr("93.184.216.34:443")],
            PrivateNetworkAccess::Deny,
            &[],
        )
        .expect("public answer is allowed");
        assert_eq!(target.url.as_str(), "https://example.com/page");
        assert_eq!(target.destination.host(), "example.com");
        assert_eq!(target.destination.addresses(), &[addr("93.184.216.34:443")]);
    }

    #[test]
    fn metadata_answer_is_refused_even_when_private_access_is_allowed() {
        assert!(
            PinnedTarget::new(
                url("http://public.test/"),
                [addr("169.254.169.254:80")],
                PrivateNetworkAccess::Allow,
                &[]
            )
            .is_none()
        );
    }

    #[tokio::test]
    async fn link_to_a_name_resolving_to_loopback_is_never_fetched() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(
                ResponseTemplate::new(200).set_body_raw("<title>Internal</title>", "text/html"),
            )
            .expect(0)
            .mount(&server)
            .await;

        let link = format!("http://rebind.test:{}/admin", server.address().port());
        assert!(!is_ssrf_target(&link), "the name alone looks public");
        assert!(
            fetch_link_summary(&link, TIMEOUT, fake_dns(*server.address()))
                .await
                .is_none()
        );
    }

    #[tokio::test]
    async fn redirect_to_a_name_resolving_to_loopback_is_refused() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let port = server.address().port();
        Mock::given(method("GET"))
            .and(path("/start"))
            .respond_with(
                ResponseTemplate::new(302)
                    .insert_header("Location", format!("http://rebind-hop.test:{port}/private")),
            )
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/private"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&server)
            .await;

        let url = format!("http://public.test:{port}/start");
        assert!(
            fetch_link_summary(&url, TIMEOUT, fake_dns(*server.address()))
                .await
                .is_none()
        );
    }

    #[tokio::test]
    async fn redirect_policy_rejects_public_to_private_hop() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let port = server.address().port();
        Mock::given(method("GET"))
            .and(path("/start"))
            .respond_with(
                ResponseTemplate::new(302)
                    .insert_header("Location", format!("http://127.0.0.1:{port}/private")),
            )
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/private"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&server)
            .await;

        let url = format!("http://public.test:{port}/start");
        assert!(
            fetch_link_summary(&url, TIMEOUT, fake_dns(*server.address()))
                .await
                .is_none()
        );
    }

    #[tokio::test]
    async fn redirect_policy_rejects_absolute_localhost_hop() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let port = server.address().port();
        Mock::given(method("GET"))
            .and(path("/start"))
            .respond_with(
                ResponseTemplate::new(302)
                    .insert_header("Location", format!("http://localhost..:{port}/private")),
            )
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/private"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&server)
            .await;

        let url = format!("http://public.test:{port}/start");
        assert!(
            fetch_link_summary(&url, TIMEOUT, fake_dns(*server.address()))
                .await
                .is_none()
        );
    }

    #[tokio::test]
    async fn redirect_policy_follows_public_hop() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let port = server.address().port();
        Mock::given(method("GET"))
            .and(path("/start"))
            .respond_with(ResponseTemplate::new(302).insert_header("Location", "/final"))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/final"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_raw("<title>Redirected</title><p>ok</p>", "text/html"),
            )
            .expect(1)
            .mount(&server)
            .await;

        // `public.test.` is in no DNS: reaching the server proves the request
        // dialed the pinned address instead of resolving the name again.
        let summary = fetch_link_summary(
            &format!("http://public.test.:{port}/start"),
            TIMEOUT,
            fake_dns(*server.address()),
        )
        .await
        .expect("public redirect should succeed");
        assert_eq!(summary.title, "redirected");
    }

    async fn mount_redirect_chain(server: &wiremock::MockServer, redirects: usize) {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, ResponseTemplate};

        for hop in 0..=redirects {
            let response = if hop < redirects {
                ResponseTemplate::new(302).insert_header("Location", format!("/hop/{}", hop + 1))
            } else {
                ResponseTemplate::new(200)
            };
            Mock::given(method("GET"))
                .and(path(format!("/hop/{hop}")))
                .respond_with(response)
                .mount(server)
                .await;
        }
    }

    #[tokio::test]
    async fn redirect_policy_preserves_five_redirect_limit() {
        use wiremock::MockServer;

        let server = MockServer::start().await;
        mount_redirect_chain(&server, MAX_REDIRECTS).await;
        let url = format!("http://public.test:{}/hop/0", server.address().port());
        assert!(
            fetch_link_summary(&url, TIMEOUT, fake_dns(*server.address()))
                .await
                .is_some(),
            "five redirects should remain allowed"
        );
    }

    #[tokio::test]
    async fn redirect_policy_rejects_sixth_redirect() {
        use wiremock::MockServer;

        let server = MockServer::start().await;
        mount_redirect_chain(&server, MAX_REDIRECTS + 1).await;
        let url = format!("http://public.test:{}/hop/0", server.address().port());
        assert!(
            fetch_link_summary(&url, TIMEOUT, fake_dns(*server.address()))
                .await
                .is_none(),
            "sixth redirect must fail"
        );
    }

    #[test]
    fn runtime_proxy_disables_enrichment_only_when_it_applies() {
        use zeroclaw_config::schema::ProxyScope;

        let global_proxy = ProxyConfig {
            enabled: true,
            http_proxy: Some("http://proxy.example:8080".into()),
            scope: ProxyScope::Zeroclaw,
            ..ProxyConfig::default()
        };
        assert!(proxy_conflicts_with_dns_pinning(&global_proxy));

        let environment_proxy = ProxyConfig {
            enabled: true,
            http_proxy: Some("http://proxy.example:8080".into()),
            scope: ProxyScope::Environment,
            ..ProxyConfig::default()
        };
        assert!(proxy_conflicts_with_dns_pinning(&environment_proxy));

        let other_service_proxy = ProxyConfig {
            enabled: true,
            http_proxy: Some("http://proxy.example:8080".into()),
            scope: ProxyScope::Services,
            services: vec!["provider.openai".into()],
            ..ProxyConfig::default()
        };
        assert!(!proxy_conflicts_with_dns_pinning(&other_service_proxy));
        assert!(!proxy_conflicts_with_dns_pinning(&ProxyConfig::default()));
    }

    // ── Title extraction ────────────────────────────────────────────

    #[test]
    fn extract_title_basic() {
        let html = "<html><head><title>My Page Title</title></head><body>Hello</body></html>";
        assert_eq!(extract_title(html), Some("my page title".to_string()));
    }

    #[test]
    fn extract_title_with_entities() {
        let html = "<title>Tom &amp; Jerry&#39;s Page</title>";
        assert_eq!(extract_title(html), Some("tom & jerry's page".to_string()));
    }

    #[test]
    fn extract_title_case_insensitive() {
        let html = "<HTML><HEAD><TITLE>Upper Case</TITLE></HEAD></HTML>";
        assert_eq!(extract_title(html), Some("upper case".to_string()));
    }

    #[test]
    fn extract_title_multibyte_chars_no_panic() {
        // İ (U+0130) lowercases to 2 chars, changing byte length.
        // This must not panic or produce wrong offsets.
        let html = "<title>İstanbul Guide</title>";
        let result = extract_title(html);
        assert!(result.is_some());
        let title = result.unwrap();
        assert!(title.contains("stanbul"));
    }

    #[test]
    fn extract_title_reads_multibyte_title_after_attributes() {
        let html = "<TITLE lang=\"日\">日本語のタイトル</TITLE><p>本文</p>";
        assert_eq!(extract_title(html), Some("日本語のタイトル".to_string()));
        assert_eq!(extract_title("<title>日本語</p>"), None);
        assert_eq!(extract_title("<title 日本語"), None);
    }

    #[test]
    fn extract_title_missing() {
        let html = "<html><body>No title here</body></html>";
        assert_eq!(extract_title(html), None);
    }

    #[test]
    fn extract_title_empty() {
        let html = "<title>   </title>";
        assert_eq!(extract_title(html), None);
    }

    #[test]
    fn extract_title_decodes_angle_bracket_entity() {
        let html = "<title>Tom &lt;3</title>";
        assert_eq!(extract_title(html).as_deref(), Some("tom <3"));
    }

    // ── Body text extraction ────────────────────────────────────────

    #[test]
    fn extract_body_text_strips_html() {
        let html = "<html><body><h1>Header</h1><p>Some content here</p></body></html>";
        let text = extract_body_text(html, 200);
        assert!(text.contains("Header"));
        assert!(text.contains("Some content"));
        assert!(!text.contains("<h1>"));
    }

    #[test]
    fn extract_body_text_truncates() {
        let html = "<p>A very long paragraph that should be truncated to fit within the limit.</p>";
        let text = extract_body_text(html, 20);
        assert!(text.len() <= 25); // 20 chars + "..."
        assert!(text.ends_with("..."));
    }

    // ── Config toggle ───────────────────────────────────────────────

    #[tokio::test]
    async fn enrich_message_disabled_returns_original() {
        let config = LinkEnricherConfig {
            enabled: false,
            max_links: 3,
            timeout_secs: 10,
            nat64_prefixes: Vec::new(),
        };
        let msg = "Check https://example.com for details";
        let result = enrich_message(msg, &config).await;
        assert_eq!(result, msg);
    }

    #[tokio::test]
    async fn enrich_message_no_urls_returns_original() {
        let config = LinkEnricherConfig {
            enabled: true,
            max_links: 3,
            timeout_secs: 10,
            nat64_prefixes: Vec::new(),
        };
        let msg = "No links in this message";
        let result = enrich_message(msg, &config).await;
        assert_eq!(result, msg);
    }

    #[tokio::test]
    async fn enrich_message_ssrf_urls_returns_original() {
        let config = LinkEnricherConfig {
            enabled: true,
            max_links: 3,
            timeout_secs: 10,
            nat64_prefixes: Vec::new(),
        };
        let msg = "Try http://127.0.0.1/admin and http://192.168.1.1/router";
        let result = enrich_message(msg, &config).await;
        assert_eq!(result, msg);
    }

    #[tokio::test]
    async fn fetch_link_summary_returns_at_the_cap_for_an_unterminated_body() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = zeroclaw_spawn::spawn!(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut request = [0_u8; 2048];
            let _ = sock.read(&mut request).await;
            let chunk = vec![b'a'; 512 * 1024];
            sock.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nTransfer-Encoding: chunked\r\n\r\n",
            )
            .await
            .unwrap();
            sock.write_all(format!("{:x}\r\n", chunk.len()).as_bytes())
                .await
                .unwrap();
            sock.write_all(&chunk).await.unwrap();
            sock.write_all(b"\r\n").await.unwrap();
            // No terminal chunk: the linked server keeps the body open.
            std::future::pending::<()>().await;
        });

        let summary = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            fetch_link_summary(
                &format!("http://public.test:{}/", addr.port()),
                Duration::from_secs(10),
                fake_dns(addr),
            ),
        )
        .await;
        server.abort();

        assert!(
            summary.is_ok(),
            "a body without an end must be cut at the cap instead of blocking the fetch"
        );
    }

    #[test]
    fn default_config_is_disabled() {
        let config = LinkEnricherConfig::default();
        assert!(!config.enabled);
        assert_eq!(config.max_links, 3);
        assert_eq!(config.timeout_secs, 10);
    }
}
