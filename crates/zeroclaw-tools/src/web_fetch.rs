use crate::helpers::domain_guard;
use crate::helpers::link_provenance;
use async_trait::async_trait;
use reqwest::header::HeaderValue;
use serde_json::json;
use std::sync::Arc;
use std::time::Duration;
use zeroclaw_api::link_provenance::LinkProvenance;
use zeroclaw_api::tool::{Tool, ToolOutput, ToolResult};
use zeroclaw_config::live::LiveConfigHandle;
use zeroclaw_config::policy::SecurityPolicy;
use zeroclaw_config::schema::{
    FirecrawlConfig, ProxyConfig, ProxyScope, WebFetchConfig, WebFetchProvenanceMode,
};

/// Minimum body length to consider a standard fetch successful.
/// Bodies shorter than this are treated as JS-only pages that need Firecrawl.
const FIRECRAWL_MIN_BODY_LEN: usize = 100;

/// Appended once when a response was cut short, whether by the display cap or by
/// a decode budget that stopped the decompressor.
const TRUNCATION_MARKER: &str = "\n\n... [Response truncated due to size limit] ...";

/// Most redirects one fetch follows. Each hop is validated and pinned on its
/// own, so this only bounds the work a redirect chain can cause.
const MAX_REDIRECTS: usize = 10;

const WEB_FETCH_PROXY_PINNING_ERROR: &str = "web_fetch requires direct transport so validated DNS answers remain pinned; set \
     proxy.scope = \"services\" and omit tool.* from proxy.services, or disable the proxy; \
     proxy.scope = \"environment\" is incompatible with the pinned standard fetch";

enum UserAgent {
    Fixed(HeaderValue),
    Live(LiveConfigHandle),
}

impl UserAgent {
    fn resolve(&self) -> anyhow::Result<HeaderValue> {
        match self {
            Self::Fixed(header) => Ok(header.clone()),
            Self::Live(live) => live.read().web_fetch.user_agent_header(),
        }
    }
}

pub struct WebFetchTool {
    security: Arc<SecurityPolicy>,
    allowed_domains: Vec<String>,
    blocked_domains: Vec<String>,
    allowed_private_hosts: Vec<String>,
    /// Network-specific NAT64 prefixes this deployment's translator serves.
    /// Snapshotted at construction like `allowed_domains`; an IPv6 answer
    /// inside one of them is classified by the IPv4 address it embeds.
    nat64_prefixes: Vec<domain_guard::Nat64Prefix>,
    max_response_size: usize,
    timeout_secs: u64,
    user_agent: UserAgent,
    firecrawl: FirecrawlConfig,
    provenance: WebFetchProvenanceMode,
    known_hosts_file: Option<std::path::PathBuf>,
}

impl WebFetchTool {
    pub fn new(
        security: Arc<SecurityPolicy>,
        allowed_domains: Vec<String>,
        blocked_domains: Vec<String>,
        max_response_size: usize,
        timeout_secs: u64,
        firecrawl: FirecrawlConfig,
        allowed_private_hosts: Vec<String>,
        nat64_prefixes: Vec<String>,
    ) -> anyhow::Result<Self> {
        Ok(Self {
            security,
            allowed_domains: domain_guard::normalize_allowed_domains(
                allowed_domains,
                "web_fetch.allowed_domains",
            )?,
            blocked_domains: domain_guard::normalize_allowed_domains(
                blocked_domains,
                "web_fetch.blocked_domains",
            )?,
            allowed_private_hosts: domain_guard::normalize_allowed_domains(
                allowed_private_hosts,
                "web_fetch.allowed_private_hosts",
            )?,
            nat64_prefixes: domain_guard::parse_nat64_prefixes(
                &nat64_prefixes,
                "security.nat64_prefixes",
            )?,
            max_response_size,
            timeout_secs,
            user_agent: UserAgent::Fixed(WebFetchConfig::default_user_agent()),
            firecrawl,
            provenance: WebFetchProvenanceMode::Off,
            known_hosts_file: None,
        })
    }

    /// Use the current operator setting whenever the registry has a live handle.
    pub fn with_user_agent_config(
        mut self,
        config: &WebFetchConfig,
        live: Option<LiveConfigHandle>,
    ) -> anyhow::Result<Self> {
        self.user_agent = match live {
            Some(handle) => UserAgent::Live(handle),
            None => UserAgent::Fixed(config.user_agent_header()?),
        };
        Ok(self)
    }

    /// Apply the provenance rule (`web_fetch.provenance`) with the operator's
    /// known-hosts list.
    #[must_use]
    pub fn with_provenance(
        mut self,
        mode: WebFetchProvenanceMode,
        known_hosts_file: Option<String>,
    ) -> Self {
        self.provenance = mode;
        self.known_hosts_file = known_hosts_file
            .filter(|path| !path.trim().is_empty())
            .map(std::path::PathBuf::from);
        self
    }

    fn known_hosts(&self) -> Vec<String> {
        let Some(path) = &self.known_hosts_file else {
            return Vec::new();
        };
        match link_provenance::load_known_hosts(path) {
            Ok(hosts) => hosts,
            Err(e) => {
                // Unreadable list: no host passes rule 3 until it is fixed.
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({
                            "path": path.display().to_string(),
                            "error": e.to_string(),
                        })),
                    "web_fetch: known_hosts_file unreadable; treating it as empty"
                );
                Vec::new()
            }
        }
    }

    /// [`Self::provenance_refusal`] for an address that has not been looked up
    /// yet. A DNS lookup already sends the host name out, so the rule has to
    /// decide first. An address the static checks refuse gets no answer here:
    /// `resolve_target` refuses it with its own error, before any lookup.
    fn provenance_refusal_before_lookup(&self, raw_url: &str) -> Option<String> {
        if self.provenance == WebFetchProvenanceMode::Off {
            return None;
        }
        let mut host = None;
        let url = validate_target_url_with_dns_check(
            raw_url,
            &self.allowed_domains,
            &self.blocked_domains,
            &self.allowed_private_hosts,
            "web_fetch",
            |validated, _| {
                host = Some(validated.to_string());
                Ok(())
            },
        )
        .ok()?;
        self.provenance_refusal(&canonical_url(&url, &host?).ok()?)
    }

    /// The refusal message when the provenance rule refuses `url` in
    /// `enforce` mode; `None` when the fetch may go ahead.
    fn provenance_refusal(&self, url: &str) -> Option<String> {
        if self.provenance == WebFetchProvenanceMode::Off {
            return None;
        }
        let Ok(target) = reqwest::Url::parse(url) else {
            return (self.provenance == WebFetchProvenanceMode::Enforce).then(|| {
                crate::i18n::get_required_tool_string("tool-web-fetch-error-provenance-url")
            });
        };
        let host = target.host_str().unwrap_or_default().to_string();
        let store = LinkProvenance::current();
        let decision = link_provenance::check(&target, store.as_deref(), &self.known_hosts());
        let enforce = self.provenance == WebFetchProvenanceMode::Enforce;
        match decision {
            Some(rule) => {
                ::zeroclaw_log::record!(
                    DEBUG,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Success)
                        .with_attrs(::serde_json::json!({
                            "host": host,
                            "rule": rule.as_str(),
                        })),
                    "web_fetch: provenance allowed"
                );
                None
            }
            None => {
                // The host only: the path and query are what may carry data.
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                        .with_outcome(if enforce {
                            ::zeroclaw_log::EventOutcome::Failure
                        } else {
                            ::zeroclaw_log::EventOutcome::Unknown
                        })
                        .with_attrs(::serde_json::json!({
                            "host": host,
                            "mode": if enforce { "enforce" } else { "record" },
                            "conversation_store": store.is_some(),
                        })),
                    if enforce {
                        "web_fetch: provenance refused"
                    } else {
                        "web_fetch: provenance would refuse (record mode)"
                    }
                );
                enforce.then(|| {
                    crate::i18n::get_required_tool_string_with_args(
                        "tool-web-fetch-error-provenance",
                        &[("host", &host)],
                    )
                })
            }
        }
    }

    /// Record the links on a fetched page as seen, when provenance is on.
    /// `page_url` is the address that served it, after any redirects.
    fn record_page_links(&self, requested_url: &str, page_url: &str, result: &ToolResult) {
        if self.provenance == WebFetchProvenanceMode::Off || !result.success {
            return;
        }
        if let (Some(store), Ok(request), Ok(page)) = (
            LinkProvenance::current(),
            reqwest::Url::parse(requested_url),
            reqwest::Url::parse(page_url),
        ) {
            link_provenance::record_fetched_page(&store, &request, &page, result.output.as_str());
        }
    }

    #[cfg(test)]
    fn validate_url(&self, raw_url: &str) -> anyhow::Result<String> {
        validate_target_url(
            raw_url,
            &self.allowed_domains,
            &self.blocked_domains,
            &self.allowed_private_hosts,
            "web_fetch",
        )
    }

    async fn resolve_target(&self, raw_url: &str) -> anyhow::Result<ResolvedWebFetchTarget> {
        let raw_url = raw_url.to_string();
        let allowed_domains = self.allowed_domains.clone();
        let blocked_domains = self.blocked_domains.clone();
        let allowed_private_hosts = self.allowed_private_hosts.clone();
        let nat64_prefixes = self.nat64_prefixes.clone();

        tokio::task::spawn_blocking(move || {
            resolve_target_url(
                &raw_url,
                &allowed_domains,
                &blocked_domains,
                &allowed_private_hosts,
                &nat64_prefixes,
                "web_fetch",
            )
        })
        .await
        .map_err(|e| anyhow::Error::msg(format!("web_fetch DNS validation task failed: {e}")))?
    }

    fn truncate_response(&self, text: &str) -> String {
        if self.max_response_size == 0 {
            return text.to_string();
        }
        if text.len() > self.max_response_size {
            // The limit is in bytes; cut at the last character boundary that
            // fits instead of counting characters, which lets multi-byte text
            // run past the limit (or come back whole with a truncation marker).
            let end = text.floor_char_boundary(self.max_response_size);
            let mut truncated = text.get(..end).unwrap_or_default().to_string();
            truncated.push_str(TRUNCATION_MARKER);
            truncated
        } else {
            text.to_string()
        }
    }

    /// Read the body, decoding a compressed `Content-Encoding`, and report
    /// whether a budget cut it short. The caller marks truncation after any
    /// HTML-to-text conversion, so the marker never runs through the converter
    /// and a body the decoder stopped early is still marked even when the
    /// converted text ends up under the cap. This tool only ever sends `GET`,
    /// so no request-method bypass applies; the shared status-based bodyless
    /// handling (e.g. `204 No Content`) still does.
    async fn read_response_text_limited(
        &self,
        response: reqwest::Response,
    ) -> anyhow::Result<(String, bool)> {
        let limit = (self.max_response_size != 0).then_some(self.max_response_size);
        crate::http_decode::read_decoded_text(response, limit, None).await
    }

    /// Build the client for one hop of the standard fetch, pinned to the
    /// addresses `resolve_target` validated for that hop.
    ///
    /// Redirects are never followed by the client itself:
    /// `fetch_following_redirects` reads each `Location`, sends it through the
    /// same validation as the first URL, and builds a new pinned client for the
    /// next hop. A redirect to another host is therefore checked against the
    /// domain lists and the SSRF rules, and its DNS answer is pinned like the
    /// first one.
    fn build_pinned_client(
        &self,
        target: &ResolvedWebFetchTarget,
        timeout: Duration,
        user_agent: &HeaderValue,
    ) -> reqwest::Result<reqwest::Client> {
        // Negotiate the encodings `http_decode` can decode. reqwest's own
        // compression features are intentionally disabled (they'd unify across
        // the whole workspace), so this header is set explicitly here.
        let mut default_headers = reqwest::header::HeaderMap::new();
        default_headers.insert(
            reqwest::header::ACCEPT_ENCODING,
            reqwest::header::HeaderValue::from_static("gzip, deflate, br"),
        );
        let builder = reqwest::Client::builder()
            .no_proxy()
            .timeout(timeout)
            .connect_timeout(Duration::from_secs(10))
            .redirect(reqwest::redirect::Policy::none())
            .user_agent(user_agent.clone())
            .default_headers(default_headers);
        pin_resolved_host(builder, target).build()
    }

    /// Fetch `first`, following up to `MAX_REDIRECTS` redirects. `timeout_secs`
    /// bounds the whole chain, as it did when reqwest followed redirects: each
    /// hop gets only the time left.
    ///
    /// Every `Location` goes through `resolve_target`, the same check the
    /// first URL passed: scheme, allowed and blocked domains, private hosts,
    /// then a DNS lookup whose answers must be public and are pinned for that
    /// hop. A `Location` on another host first has to pass the provenance rule
    /// too: otherwise an open redirect on a known host would forward an
    /// address the model wrote to a host nobody named. A hop that fails a
    /// check, a `Location` that is not a valid URL,
    /// or a chain longer than the cap ends the fetch with `redirect_refused`
    /// set, which `should_fallback_to_firecrawl` reads so a refused redirect is
    /// never retried through Firecrawl: that would hand the URL to a third
    /// party and undo the refusal.
    async fn fetch_following_redirects(
        &self,
        first: ResolvedWebFetchTarget,
        timeout_secs: u64,
        user_agent: HeaderValue,
    ) -> RedirectedFetch {
        self.fetch_following_redirects_with(first, timeout_secs, user_agent, |url| async move {
            self.resolve_target(&url).await
        })
        .await
    }

    /// `fetch_following_redirects` with the per-hop check passed in, so tests
    /// can stand in a slow resolver. The check of each `Location` gets only
    /// the time left on the chain. When that runs out the fetch ends as a
    /// timeout and the next hop is never contacted. A blocking lookup cannot
    /// be cancelled, so its thread finishes on its own and the answer is
    /// dropped.
    async fn fetch_following_redirects_with<R, F>(
        &self,
        first: ResolvedWebFetchTarget,
        timeout_secs: u64,
        user_agent: HeaderValue,
        resolve: R,
    ) -> RedirectedFetch
    where
        R: Fn(String) -> F,
        F: std::future::Future<Output = anyhow::Result<ResolvedWebFetchTarget>>,
    {
        let timed_out = || {
            RedirectedFetch::failed(format!(
                "HTTP request failed: timed out after {timeout_secs}s while following redirects"
            ))
        };
        let deadline = std::time::Instant::now() + Duration::from_secs(timeout_secs);
        let mut target = first;
        for hop in 0..=MAX_REDIRECTS {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                return timed_out();
            }
            let client = match self.build_pinned_client(&target, remaining, &user_agent) {
                Ok(client) => client,
                Err(e) => {
                    return RedirectedFetch::failed(format!("Failed to build HTTP client: {e}"));
                }
            };
            let response = match client.get(&target.url).send().await {
                Ok(response) => response,
                Err(e) => return RedirectedFetch::failed(format!("HTTP request failed: {e}")),
            };

            let location = redirect_location(&response);
            let Some(location) = location else {
                return RedirectedFetch {
                    result: self.read_fetch_response(response).await,
                    page_url: Some(target.url),
                    redirect_refused: false,
                };
            };

            if hop == MAX_REDIRECTS {
                return RedirectedFetch::refused(format!(
                    "Too many redirects (max {MAX_REDIRECTS})"
                ));
            }

            let (next, leaves_host) = match reqwest::Url::parse(&target.url)
                .and_then(|current| Ok((current.join(&location)?, current)))
            {
                Ok((next, current)) => {
                    let leaves_host = !link_provenance::same_host(&current, &next);
                    (next, leaves_host)
                }
                Err(e) => {
                    return RedirectedFetch::refused(format!(
                        "Blocked redirect target: invalid Location: {e}"
                    ));
                }
            };
            if leaves_host
                && let Some(refusal) = self.provenance_refusal_before_lookup(next.as_str())
            {
                return RedirectedFetch::refused(format!("Blocked redirect target: {refusal}"));
            }
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            let checked = tokio::time::timeout(remaining, resolve(next.to_string())).await;
            target = match checked {
                Err(_elapsed) => return timed_out(),
                Ok(Ok(next_target)) => next_target,
                Ok(Err(e)) => {
                    ::zeroclaw_log::record!(
                        WARN,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                            .with_attrs(::serde_json::json!({
                                "hop": hop + 1,
                                "error": format!("{e}"),
                            })),
                        "web_fetch: redirect target refused"
                    );
                    return RedirectedFetch::refused(format!("Blocked redirect target: {e}"));
                }
            };
        }
        // The loop returns on every path: the last iteration either reads a
        // non-redirect response or refuses at the cap.
        RedirectedFetch::refused(format!("Too many redirects (max {MAX_REDIRECTS})"))
    }

    /// Whether the standard fetch result should trigger a Firecrawl fallback.
    fn should_fallback_to_firecrawl(&self, result: &ToolResult, redirect_refused: bool) -> bool {
        if !self.firecrawl.enabled || redirect_refused {
            return false;
        }
        // Fallback on failure (HTTP error, network error, etc.)
        if !result.success {
            return true;
        }
        // Fallback on empty or very short body (JS-only pages)
        if result.output.trim().len() < FIRECRAWL_MIN_BODY_LEN {
            return true;
        }
        false
    }

    /// Fetch content via the Firecrawl API.
    async fn fetch_via_firecrawl(&self, url: &str) -> anyhow::Result<ToolResult> {
        let api_key = std::env::var(&self.firecrawl.api_key_env).map_err(|_| {
            ::zeroclaw_log::record!(
                ERROR,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({
                        "env_var": &self.firecrawl.api_key_env,
                    })),
                "web_fetch: Firecrawl API key missing from env"
            );
            anyhow::Error::msg(format!(
                "Firecrawl API key not found in environment variable '{}'",
                self.firecrawl.api_key_env
            ))
        })?;

        let endpoint = format!("{}/scrape", self.firecrawl.api_url.trim_end_matches('/'));

        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(60))
            .build()
            .map_err(|e| {
                ::zeroclaw_log::record!(
                    ERROR,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({"error": format!("{}", e)})),
                    "web_fetch: failed to build Firecrawl HTTP client"
                );
                anyhow::Error::msg(format!("Failed to build Firecrawl HTTP client: {e}"))
            })?;

        let body = json!({
            "url": url,
            "formats": ["markdown"]
        });

        let response = client
            .post(&endpoint)
            .header("Authorization", format!("Bearer {api_key}"))
            .header("Content-Type", "application/json")
            .json(&body)
            .send()
            .await
            .map_err(|e| {
                ::zeroclaw_log::record!(
                    ERROR,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({
                            "phase": "firecrawl_request",
                            "error": format!("{}", e),
                        })),
                    "web_fetch: Firecrawl request failed"
                );
                anyhow::Error::msg(format!("Firecrawl request failed: {e}"))
            })?;

        let status = response.status();
        if !status.is_success() {
            let error_body = response.text().await.unwrap_or_default();
            return Ok(ToolResult {
                success: false,
                output: ToolOutput::default(),
                error: Some(format!(
                    "Firecrawl API error: HTTP {} - {}",
                    status.as_u16(),
                    error_body
                )),
            });
        }

        let resp_json: serde_json::Value = response.json().await.map_err(|e| {
            ::zeroclaw_log::record!(
                ERROR,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({
                        "phase": "firecrawl_response_parse",
                        "error": format!("{}", e),
                    })),
                "web_fetch: failed to parse Firecrawl response"
            );
            anyhow::Error::msg(format!("Failed to parse Firecrawl response: {e}"))
        })?;

        let markdown = resp_json
            .get("data")
            .and_then(|d| d.get("markdown"))
            .and_then(|m| m.as_str())
            .unwrap_or("");

        if markdown.is_empty() {
            return Ok(ToolResult {
                success: false,
                output: ToolOutput::default(),
                error: Some("Firecrawl returned empty markdown content".into()),
            });
        }

        let output = self.truncate_response(markdown);

        Ok(ToolResult {
            success: true,
            output: output.into(),
            error: None,
        })
    }

    /// Perform one HTTP GET with `client` and convert the response to text.
    /// Tests use it with a client they built; `execute` goes through
    /// `fetch_following_redirects`.
    #[cfg(test)]
    async fn standard_fetch(&self, client: &reqwest::Client, url: &str) -> ToolResult {
        match client.get(url).send().await {
            Ok(response) => self.read_fetch_response(response).await,
            Err(e) => ToolResult {
                success: false,
                output: ToolOutput::default(),
                error: Some(format!("HTTP request failed: {e}")),
            },
        }
    }

    /// Turn a final (non-redirect) response into the tool result.
    async fn read_fetch_response(&self, response: reqwest::Response) -> ToolResult {
        let status = response.status();
        if !status.is_success() {
            return ToolResult {
                success: false,
                output: ToolOutput::default(),
                error: Some(format!(
                    "HTTP {} {}",
                    status.as_u16(),
                    status.canonical_reason().unwrap_or("Unknown")
                )),
            };
        }

        // Determine content type for processing strategy
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_lowercase();

        let body_mode = if content_type.contains("text/html") || content_type.is_empty() {
            "html"
        } else if content_type.contains("text/plain")
            || content_type.contains("text/markdown")
            || content_type.contains("application/json")
        {
            "plain"
        } else {
            return ToolResult {
                success: false,
                output: ToolOutput::default(),
                error: Some(format!(
                    "Unsupported content type: {content_type}. \
                     web_fetch supports text/html, text/plain, text/markdown, and application/json."
                )),
            };
        };

        let (body, body_truncated) = match self.read_response_text_limited(response).await {
            Ok(read) => read,
            Err(e) => {
                return ToolResult {
                    success: false,
                    output: ToolOutput::default(),
                    error: Some(format!("Failed to read response body: {e}")),
                };
            }
        };

        let text = if body_mode == "html" {
            nanohtml2text::html2text(&body)
        } else {
            body
        };

        let mut output = self.truncate_response(&text);
        if body_truncated && !output.ends_with(TRUNCATION_MARKER) {
            output.push_str(TRUNCATION_MARKER);
        }

        ToolResult {
            success: true,
            output: output.into(),
            error: None,
        }
    }
}

#[async_trait]
impl Tool for WebFetchTool {
    fn name(&self) -> &str {
        "web_fetch"
    }

    fn description(&self) -> &str {
        "Fetch a web page and return its content as clean plain text. \
         HTML pages are automatically converted to readable text. \
         JSON and plain text responses are returned as-is. \
         Only GET requests; follows up to 10 redirects, checking each hop like the first URL. \
         Falls back to Firecrawl for JS-heavy/bot-blocked sites (if enabled). \
         Security: allowlist-only domains, no local/private hosts."
    }

    fn parameters_schema(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "url": {
                    "type": "string",
                    "description": "The HTTP or HTTPS URL to fetch"
                }
            },
            "required": ["url"]
        })
    }

    async fn execute(&self, args: serde_json::Value) -> anyhow::Result<ToolResult> {
        let url = args.get("url").and_then(|v| v.as_str()).ok_or_else(|| {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({"param": "url"})),
                "web_fetch: missing url parameter"
            );
            anyhow::Error::msg("Missing 'url' parameter")
        })?;

        if !self.security.can_act() {
            return Ok(ToolResult {
                success: false,
                output: ToolOutput::default(),
                error: Some("Action blocked: autonomy is read-only".into()),
            });
        }

        // Rate limiting is applied by the RateLimitedTool wrapper at
        // registration time (see zeroclaw-runtime::tools::mod).

        let proxy_config = zeroclaw_config::schema::runtime_proxy_config();
        if proxy_conflicts_with_dns_pinning(&proxy_config) {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({"service": "tool.web_fetch"})),
                "web_fetch: configured runtime proxy rejected to preserve validated DNS pin"
            );
            return Ok(ToolResult {
                success: false,
                output: ToolOutput::default(),
                error: Some(WEB_FETCH_PROXY_PINNING_ERROR.into()),
            });
        }

        let ignored_environment_proxy = zeroclaw_config::schema::environment_proxy_for_url(url);
        if let Some(variable) = ignored_environment_proxy {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                    .with_attrs(::serde_json::json!({"proxy_variable": variable})),
                "web_fetch: standard fetch ignores environment proxy to preserve validated DNS pin"
            );
        }

        // Provenance runs after the static checks and before the DNS lookup,
        // so nothing about a refused address leaves the host.
        if let Some(refusal) = self.provenance_refusal_before_lookup(url) {
            return Ok(ToolResult {
                success: false,
                output: ToolOutput::default(),
                error: Some(refusal),
            });
        }

        // Resolve once before DNS. A bad live update must not contact the site
        // or trigger Firecrawl, and redirects must keep the same identity.
        let user_agent = match self.user_agent.resolve() {
            Ok(header) => header,
            Err(error) => return Ok(ToolResult::err(error.to_string())),
        };
        let target = match self.resolve_target(url).await {
            Ok(v) => v,
            Err(e) => {
                return Ok(ToolResult {
                    success: false,
                    output: ToolOutput::default(),
                    error: Some(e.to_string()),
                });
            }
        };
        let url = target.url.clone();

        // Each hop builds its own pinned client with this timeout.
        let timeout_secs = if self.timeout_secs == 0 {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
                "web_fetch: timeout_secs is 0, using safe default of 30s"
            );
            30
        } else {
            self.timeout_secs
        };

        let RedirectedFetch {
            result: mut standard_result,
            page_url,
            redirect_refused,
        } = self
            .fetch_following_redirects(target, timeout_secs, user_agent)
            .await;
        if let Some(variable) = ignored_environment_proxy
            && !standard_result.success
        {
            let note =
                format!("{variable} was intentionally ignored by the DNS-pinned standard fetch");
            standard_result.error = Some(match standard_result.error.take() {
                Some(error) => format!("{error}; {note}"),
                None => note,
            });
        }

        // If standard fetch succeeded well enough, return it directly.
        // Otherwise, try Firecrawl fallback if enabled.
        if self.should_fallback_to_firecrawl(&standard_result, redirect_refused) {
            ::zeroclaw_log::record!(
                INFO,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_attrs(::serde_json::json!({"url": url})),
                "web_fetch: standard fetch insufficient for , attempting Firecrawl fallback"
            );
            match Box::pin(self.fetch_via_firecrawl(&url)).await {
                Ok(firecrawl_result) if firecrawl_result.success => {
                    // Firecrawl does not say which address served the page.
                    self.record_page_links(&url, &url, &firecrawl_result);
                    return Ok(firecrawl_result);
                }
                Ok(firecrawl_result) => {
                    ::zeroclaw_log::record!(
                        WARN,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                            .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
                        &format!(
                            "web_fetch: Firecrawl fallback also failed: {:?}",
                            firecrawl_result.error
                        )
                    );
                    // Return original standard result if Firecrawl also failed
                }
                Err(e) => {
                    ::zeroclaw_log::record!(
                        WARN,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                            .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                            .with_attrs(::serde_json::json!({"error": format!("{}", e)})),
                        "web_fetch: Firecrawl fallback error"
                    );
                }
            }
        }

        self.record_page_links(&url, page_url.as_deref().unwrap_or(&url), &standard_result);
        Ok(standard_result)
    }
}

// ── Helper functions (independent from http_request.rs per DRY rule-of-three) ──

#[cfg(test)]
fn validate_target_url(
    raw_url: &str,
    allowed_domains: &[String],
    blocked_domains: &[String],
    allowed_private_hosts: &[String],
    tool_name: &str,
) -> anyhow::Result<String> {
    validate_target_url_with_dns_check(
        raw_url,
        allowed_domains,
        blocked_domains,
        allowed_private_hosts,
        tool_name,
        validate_resolved_host,
    )
}

#[derive(Debug, Clone)]
struct ResolvedWebFetchTarget {
    url: String,
    host: String,
    resolved_addrs: Vec<std::net::SocketAddr>,
}

/// The result of the standard fetch, and whether it ended because a redirect
/// was refused. A refused redirect must never be retried through Firecrawl.
struct RedirectedFetch {
    result: ToolResult,
    /// The address of the hop that answered; `None` when none did.
    page_url: Option<String>,
    redirect_refused: bool,
}

impl RedirectedFetch {
    fn failed(error: String) -> Self {
        Self {
            result: ToolResult {
                success: false,
                output: ToolOutput::default(),
                error: Some(error),
            },
            page_url: None,
            redirect_refused: false,
        }
    }

    fn refused(error: String) -> Self {
        Self {
            redirect_refused: true,
            ..Self::failed(error)
        }
    }
}

/// The `Location` of a redirect `execute` follows, or `None` when the response
/// is final. Only the statuses reqwest itself follows count; a 3xx without a
/// usable `Location` is returned to the caller as an HTTP error.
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

fn pin_resolved_host(
    builder: reqwest::ClientBuilder,
    target: &ResolvedWebFetchTarget,
) -> reqwest::ClientBuilder {
    if target.host.parse::<std::net::IpAddr>().is_ok() {
        builder
    } else {
        builder.resolve_to_addrs(&target.host, &target.resolved_addrs)
    }
}

fn proxy_conflicts_with_dns_pinning(config: &ProxyConfig) -> bool {
    (config.enabled && config.scope == ProxyScope::Environment)
        || (config.has_any_proxy_url() && config.should_apply_to_service("tool.web_fetch"))
}

fn resolve_target_url(
    raw_url: &str,
    allowed_domains: &[String],
    blocked_domains: &[String],
    allowed_private_hosts: &[String],
    nat64_prefixes: &[domain_guard::Nat64Prefix],
    tool_name: &str,
) -> anyhow::Result<ResolvedWebFetchTarget> {
    let mut resolved_host = None;
    let mut resolved_addrs = None;
    let url = validate_target_url_with_dns_check(
        raw_url,
        allowed_domains,
        blocked_domains,
        allowed_private_hosts,
        tool_name,
        |host, allow_private| {
            resolved_host = Some(host.to_string());
            resolved_addrs = Some(resolve_validated_host(host, allow_private, nat64_prefixes)?);
            Ok(())
        },
    )?;
    let host = resolved_host.ok_or_else(|| anyhow::Error::msg("URL must include a valid host"))?;
    Ok(ResolvedWebFetchTarget {
        url: canonical_url(&url, &host)?,
        host,
        resolved_addrs: resolved_addrs.unwrap_or_default(),
    })
}

/// `url` with the host the checks validated, which is the address fetched.
fn canonical_url(url: &str, host: &str) -> anyhow::Result<String> {
    let mut canonical = reqwest::Url::parse(url)
        .map_err(|e| anyhow::Error::msg(format!("Invalid URL format: {e}")))?;
    canonical
        .set_host(Some(host))
        .map_err(|_| anyhow::Error::msg("URL must include a valid host"))?;
    Ok(canonical.to_string())
}

fn validate_target_url_with_dns_check(
    raw_url: &str,
    allowed_domains: &[String],
    blocked_domains: &[String],
    allowed_private_hosts: &[String],
    tool_name: &str,
    validate_dns: impl FnOnce(&str, bool) -> anyhow::Result<()>,
) -> anyhow::Result<String> {
    let url = raw_url.trim();

    if url.is_empty() {
        anyhow::bail!("URL cannot be empty");
    }

    if url.chars().any(char::is_whitespace) {
        anyhow::bail!("URL cannot contain whitespace");
    }

    if !url.starts_with("http://") && !url.starts_with("https://") {
        anyhow::bail!("Only http:// and https:// URLs are allowed");
    }

    if allowed_domains.is_empty() {
        anyhow::bail!(
            "{tool_name} tool is enabled but no allowed_domains are configured. \
             Add [{tool_name}].allowed_domains in config.toml"
        );
    }

    let host = extract_host(url)?;

    // blocked_domains always takes precedence
    if domain_guard::host_matches_allowlist(&host, blocked_domains) {
        anyhow::bail!("Host '{host}' is in {tool_name}.blocked_domains");
    }

    let host_is_private_or_local = domain_guard::is_private_or_local_host(&host);
    let private_match = private_allowlist_match(&host, allowed_private_hosts);
    // An explicit entry (a specific host/IP or suffix) is a deliberate per-host
    // carve-out; the "*" wildcard blanket-tolerates a private/internal
    // resolution for any host. The distinction only affects the WARN below.
    let private_explicit = matches!(private_match, PrivateAllow::Explicit);
    // Either an explicit entry or "*" tolerates a private/internal host: it lifts
    // the literal private-host block and skips the resolved-IP public check.
    let private_tolerated = !matches!(private_match, PrivateAllow::None);

    if host_is_private_or_local && !private_tolerated {
        anyhow::bail!(
            "Blocked local/private host: {host}. \
             To allow this host, add it (or \"*\") to \
             {tool_name}.allowed_private_hosts in config.toml"
        );
    }

    if private_explicit || (private_tolerated && host_is_private_or_local) {
        ::zeroclaw_log::record!(
            WARN,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                .with_attrs(::serde_json::json!({"tool_name": tool_name, "host": host})),
            "web_fetch: allowing host via allowed_private_hosts"
        );
    }

    let skip_allowed_domains = host_is_private_or_local && private_tolerated;

    if !skip_allowed_domains && !domain_guard::host_matches_allowlist(&host, allowed_domains) {
        anyhow::bail!("Host '{host}' is not in {tool_name}.allowed_domains");
    }

    // Private opt-in relaxes only the public-address requirement. DNS still
    // resolves and the metadata exclusion remains unconditional.
    validate_dns(&host, private_tolerated)?;

    Ok(url.to_string())
}

fn extract_host(url: &str) -> anyhow::Result<String> {
    let parsed = reqwest::Url::parse(url).map_err(|e| {
        ::zeroclaw_log::record!(
            WARN,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                .with_attrs(::serde_json::json!({"url": url, "error": format!("{e}")})),
            "web_fetch: invalid URL"
        );
        anyhow::Error::msg(format!("Invalid URL format: {e}"))
    })?;

    if !matches!(parsed.scheme(), "http" | "https") {
        ::zeroclaw_log::record!(
            WARN,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                .with_attrs(::serde_json::json!({"url": url})),
            "web_fetch: non-http(s) URL rejected"
        );
        anyhow::bail!("Only http:// and https:// URLs are allowed");
    }

    if !parsed.username().is_empty() || parsed.password().is_some() {
        anyhow::bail!("URL userinfo is not allowed");
    }

    let host = parsed
        .host_str()
        .ok_or_else(|| anyhow::Error::msg("URL must include a host"))?;
    // `Url::host_str()` serializes IPv6 literals with brackets, so parsing the
    // returned string directly would never recognize them.
    if host.starts_with('[') {
        anyhow::bail!("IPv6 hosts are not supported in web_fetch");
    }

    let host = host.trim_end_matches('.').to_ascii_lowercase();

    if host.is_empty() {
        anyhow::bail!("URL must include a valid host");
    }

    Ok(host)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PrivateAllow {
    /// Not covered by the private allowlist.
    None,
    /// Covered only by a `*` wildcard entry.
    Wildcard,
    /// Covered by a specific host/IP or suffix entry.
    Explicit,
}

fn private_allowlist_match(host: &str, allowed_private_hosts: &[String]) -> PrivateAllow {
    let mut wildcard = false;
    for entry in allowed_private_hosts {
        if entry == "*" {
            // Record the wildcard but keep scanning: a later explicit entry
            // should still win, since it is a deliberate per-host carve-out.
            wildcard = true;
        } else if domain_guard::host_matches_allowlist(host, std::slice::from_ref(entry)) {
            return PrivateAllow::Explicit;
        }
    }
    if wildcard {
        PrivateAllow::Wildcard
    } else {
        PrivateAllow::None
    }
}

#[cfg(not(test))]
fn resolve_validated_host(
    host: &str,
    allow_private: bool,
    nat64_prefixes: &[domain_guard::Nat64Prefix],
) -> anyhow::Result<Vec<std::net::SocketAddr>> {
    use std::net::ToSocketAddrs;

    let addrs = (host, 0)
        .to_socket_addrs()
        .map_err(|e| {
            ::zeroclaw_log::record!(
                ERROR,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({
                        "host": host,
                        "error": format!("{}", e),
                    })),
                "web_fetch: failed to resolve host"
            );
            anyhow::Error::msg(format!("Failed to resolve host '{host}': {e}"))
        })?
        .collect::<Vec<_>>();
    let ips = addrs
        .iter()
        .map(std::net::SocketAddr::ip)
        .collect::<Vec<_>>();

    validate_resolved_ips_for_ssrf(host, allow_private, &ips, nat64_prefixes)?;
    Ok(addrs)
}

#[cfg(test)]
fn resolve_validated_host(
    _host: &str,
    _allow_private: bool,
    _nat64_prefixes: &[domain_guard::Nat64Prefix],
) -> anyhow::Result<Vec<std::net::SocketAddr>> {
    // Resolver behavior is injected by unit tests that exercise the policy.
    Ok(Vec::new())
}

#[cfg(test)]
fn validate_resolved_host(host: &str, allow_private: bool) -> anyhow::Result<()> {
    resolve_validated_host(host, allow_private, &[]).map(|_| ())
}

fn validate_resolved_ips_for_ssrf(
    host: &str,
    allow_private: bool,
    ips: &[std::net::IpAddr],
    nat64_prefixes: &[domain_guard::Nat64Prefix],
) -> anyhow::Result<()> {
    if allow_private {
        domain_guard::validate_resolved_ips_exclude_metadata(host, ips, nat64_prefixes)
    } else {
        domain_guard::validate_resolved_ips_are_public(host, ips, nat64_prefixes).map_err(|err| {
            if ips.is_empty() || ips.iter().any(|ip| domain_guard::is_cloud_metadata_ip(*ip)) {
                err
            } else {
                anyhow::Error::msg(format!(
                    "{err}. To allow hosts that resolve to private/internal IPs, add '{host}' \
                     (or \"*\") to web_fetch.allowed_private_hosts in config.toml"
                ))
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zeroclaw_config::autonomy::AutonomyLevel;
    use zeroclaw_config::policy::SecurityPolicy;
    use zeroclaw_config::schema::FirecrawlConfig;

    fn test_tool(allowed_domains: Vec<&str>) -> WebFetchTool {
        test_tool_with_blocklist(allowed_domains, vec![])
    }

    fn test_tool_with_blocklist(
        allowed_domains: Vec<&str>,
        blocked_domains: Vec<&str>,
    ) -> WebFetchTool {
        let security = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Supervised,
            ..SecurityPolicy::default()
        });
        WebFetchTool::new(
            security,
            allowed_domains.into_iter().map(String::from).collect(),
            blocked_domains.into_iter().map(String::from).collect(),
            500_000,
            30,
            FirecrawlConfig::default(),
            vec![],
            vec![],
        )
        .unwrap()
    }

    fn test_tool_with_private_hosts(
        allowed_domains: Vec<&str>,
        blocked_domains: Vec<&str>,
        allowed_private_hosts: Vec<&str>,
    ) -> WebFetchTool {
        let security = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Supervised,
            ..SecurityPolicy::default()
        });
        WebFetchTool::new(
            security,
            allowed_domains.into_iter().map(String::from).collect(),
            blocked_domains.into_iter().map(String::from).collect(),
            500_000,
            30,
            FirecrawlConfig::default(),
            allowed_private_hosts
                .into_iter()
                .map(String::from)
                .collect(),
            vec![],
        )
        .unwrap()
    }

    fn test_tool_with_firecrawl(firecrawl: FirecrawlConfig) -> WebFetchTool {
        let security = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Supervised,
            ..SecurityPolicy::default()
        });
        WebFetchTool::new(
            security,
            vec!["*".into()],
            vec![],
            500_000,
            30,
            firecrawl,
            vec![],
            vec![],
        )
        .unwrap()
    }

    // ── Name and schema ──────────────────────────────────────────

    #[test]
    fn name_is_web_fetch() {
        let tool = test_tool(vec!["example.com"]);
        assert_eq!(tool.name(), "web_fetch");
    }

    #[test]
    fn parameters_schema_requires_url() {
        let tool = test_tool(vec!["example.com"]);
        let schema = tool.parameters_schema();
        assert!(schema["properties"]["url"].is_object());
        let required = schema["required"].as_array().unwrap();
        assert!(required.iter().any(|v| v.as_str() == Some("url")));
    }

    // ── HTML to text conversion ──────────────────────────────────

    #[test]
    fn html_to_text_conversion() {
        let html = "<html><body><h1>Title</h1><p>Hello <b>world</b></p></body></html>";
        let text = nanohtml2text::html2text(html);
        assert!(text.contains("Title"));
        assert!(text.contains("Hello"));
        assert!(text.contains("world"));
        assert!(!text.contains("<h1>"));
        assert!(!text.contains("<p>"));
    }

    // ── URL validation ───────────────────────────────────────────

    #[test]
    fn validate_accepts_exact_domain() {
        let tool = test_tool(vec!["example.com"]);
        let got = tool.validate_url("https://example.com/page").unwrap();
        assert_eq!(got, "https://example.com/page");
    }

    #[test]
    fn validate_accepts_subdomain() {
        let tool = test_tool(vec!["example.com"]);
        assert!(tool.validate_url("https://docs.example.com/guide").is_ok());
    }

    #[test]
    fn validate_accepts_wildcard() {
        let tool = test_tool(vec!["*"]);
        assert!(tool.validate_url("https://news.ycombinator.com").is_ok());
    }

    #[test]
    fn validate_rejects_empty_url() {
        let tool = test_tool(vec!["example.com"]);
        let err = tool.validate_url("").unwrap_err().to_string();
        assert!(err.contains("empty"));
    }

    #[test]
    fn validate_rejects_missing_url() {
        let tool = test_tool(vec!["example.com"]);
        let err = tool.validate_url("  ").unwrap_err().to_string();
        assert!(err.contains("empty"));
    }

    #[test]
    fn validate_rejects_ftp_scheme() {
        let tool = test_tool(vec!["example.com"]);
        let err = tool
            .validate_url("ftp://example.com")
            .unwrap_err()
            .to_string();
        assert!(err.contains("http://") || err.contains("https://"));
    }

    #[test]
    fn validate_rejects_allowlist_miss() {
        let tool = test_tool(vec!["example.com"]);
        let err = tool
            .validate_url("https://google.com")
            .unwrap_err()
            .to_string();
        assert!(err.contains("allowed_domains"));
    }

    #[test]
    fn validate_requires_allowlist() {
        let security = Arc::new(SecurityPolicy::default());
        let tool = WebFetchTool::new(
            security,
            vec![],
            vec![],
            500_000,
            30,
            FirecrawlConfig::default(),
            vec![],
            vec![],
        )
        .unwrap();
        let err = tool
            .validate_url("https://example.com")
            .unwrap_err()
            .to_string();
        assert!(err.contains("allowed_domains"));
    }

    // ── SSRF protection ──────────────────────────────────────────

    #[test]
    fn ssrf_blocks_localhost() {
        let tool = test_tool(vec!["localhost"]);
        let err = tool
            .validate_url("https://localhost:8080")
            .unwrap_err()
            .to_string();
        assert!(err.contains("local/private"));
    }

    #[test]
    fn ssrf_blocks_private_ipv4() {
        let tool = test_tool(vec!["192.168.1.5"]);
        let err = tool
            .validate_url("https://192.168.1.5")
            .unwrap_err()
            .to_string();
        assert!(err.contains("local/private"));
    }

    #[test]
    fn ssrf_wildcard_still_blocks_private() {
        let tool = test_tool(vec!["*"]);
        let err = tool
            .validate_url("https://localhost:8080")
            .unwrap_err()
            .to_string();
        assert!(err.contains("local/private"));
    }

    #[test]
    fn redirect_target_validation_allows_permitted_host() {
        let allowed = vec!["example.com".to_string()];
        let blocked = vec![];
        assert!(
            validate_target_url(
                "https://docs.example.com/page",
                &allowed,
                &blocked,
                &[],
                "web_fetch"
            )
            .is_ok()
        );
    }

    #[test]
    fn redirect_target_validation_blocks_private_host() {
        let allowed = vec!["example.com".to_string()];
        let blocked = vec![];
        let err = validate_target_url(
            "https://127.0.0.1/admin",
            &allowed,
            &blocked,
            &[],
            "web_fetch",
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("local/private"));
    }

    #[test]
    fn redirect_target_validation_blocks_blocklisted_host() {
        let allowed = vec!["*".to_string()];
        let blocked = vec!["evil.com".to_string()];
        let err = validate_target_url(
            "https://evil.com/phish",
            &allowed,
            &blocked,
            &[],
            "web_fetch",
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("blocked_domains"));
    }

    #[test]
    fn resolved_target_canonicalizes_trailing_dot_before_dns_pinning() {
        let target = resolve_target_url(
            "http://dns-rebinding.invalid.:8080/path?x=1",
            &["*".to_string()],
            &[],
            &[],
            &[],
            "web_fetch",
        )
        .unwrap();
        let parsed = reqwest::Url::parse(&target.url).unwrap();

        assert_eq!(target.host, "dns-rebinding.invalid");
        assert_eq!(parsed.host_str(), Some(target.host.as_str()));
        assert_eq!(parsed.port(), Some(8080));
        assert_eq!(parsed.path(), "/path");
        assert_eq!(parsed.query(), Some("x=1"));
    }

    #[test]
    fn resolved_target_uses_canonical_idn_host_for_validation_and_pinning() {
        let target = resolve_target_url(
            "https://exämple.com/path",
            &["*".to_string()],
            &[],
            &[],
            &[],
            "web_fetch",
        )
        .unwrap();
        let parsed = reqwest::Url::parse(&target.url).unwrap();

        assert_eq!(target.host, "xn--exmple-cua.com");
        assert_eq!(parsed.host_str(), Some(target.host.as_str()));
    }

    #[test]
    fn extract_host_rejects_bracketed_ipv6_with_policy_error() {
        let err = extract_host("http://[::1]/").unwrap_err().to_string();
        assert_eq!(err, "IPv6 hosts are not supported in web_fetch");
    }

    #[test]
    fn runtime_proxy_conflicts_with_dns_pinning_only_when_it_applies() {
        let global_proxy = ProxyConfig {
            enabled: true,
            http_proxy: Some("http://proxy.example:8080".into()),
            scope: zeroclaw_config::schema::ProxyScope::Zeroclaw,
            ..ProxyConfig::default()
        };
        assert!(proxy_conflicts_with_dns_pinning(&global_proxy));
        assert!(WEB_FETCH_PROXY_PINNING_ERROR.contains("proxy.scope = \"services\""));
        assert!(WEB_FETCH_PROXY_PINNING_ERROR.contains("omit tool.*"));

        let environment_proxy = ProxyConfig {
            enabled: true,
            http_proxy: Some("http://proxy.example:8080".into()),
            scope: zeroclaw_config::schema::ProxyScope::Environment,
            ..ProxyConfig::default()
        };
        assert!(proxy_conflicts_with_dns_pinning(&environment_proxy));
        assert!(WEB_FETCH_PROXY_PINNING_ERROR.contains("environment"));

        let other_service_proxy = ProxyConfig {
            enabled: true,
            http_proxy: Some("http://proxy.example:8080".into()),
            scope: zeroclaw_config::schema::ProxyScope::Services,
            services: vec!["provider.openai".into()],
            ..ProxyConfig::default()
        };
        assert!(!proxy_conflicts_with_dns_pinning(&other_service_proxy));
        assert!(!proxy_conflicts_with_dns_pinning(&ProxyConfig::default()));
    }

    // ── Security policy ──────────────────────────────────────────

    #[tokio::test]
    async fn blocks_readonly_mode() {
        let security = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::ReadOnly,
            ..SecurityPolicy::default()
        });
        let tool = WebFetchTool::new(
            security,
            vec!["example.com".into()],
            vec![],
            500_000,
            30,
            FirecrawlConfig::default(),
            vec![],
            vec![],
        )
        .unwrap();
        let result = tool
            .execute(json!({"url": "https://example.com"}))
            .await
            .unwrap();
        assert!(!result.success);
        assert!(result.error.unwrap().contains("read-only"));
    }

    // ── Response truncation ──────────────────────────────────────

    #[test]
    fn truncate_within_limit() {
        let tool = test_tool(vec!["example.com"]);
        let text = "hello world";
        assert_eq!(tool.truncate_response(text), "hello world");
    }

    #[test]
    fn truncate_response_zero_means_unlimited() {
        // max_response_size == 0 must be treated as unlimited — no truncation
        // marker, full text returned regardless of length.
        let tool = WebFetchTool::new(
            Arc::new(SecurityPolicy::default()),
            vec!["example.com".into()],
            vec![],
            0, // unlimited
            30,
            FirecrawlConfig::default(),
            vec![],
            vec![],
        )
        .unwrap();
        let long_text = "x".repeat(10_000);
        let result = tool.truncate_response(&long_text);
        assert_eq!(result.len(), 10_000, "zero limit must not truncate");
        assert!(
            !result.contains("[Response truncated"),
            "must not append truncation marker"
        );
    }

    #[tokio::test]
    async fn standard_fetch_with_zero_limit_returns_full_body_and_skips_firecrawl_fallback() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let addr = server.address();

        // Body must exceed FIRECRAWL_MIN_BODY_LEN (100 bytes) so any
        // truncation to <100 bytes would (incorrectly) trigger fallback.
        let body = "a".repeat(500);
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_string(body.clone()))
            .mount(&server)
            .await;

        let tool = WebFetchTool::new(
            Arc::new(SecurityPolicy {
                autonomy: AutonomyLevel::Supervised,
                ..SecurityPolicy::default()
            }),
            vec!["*".into()],
            vec![],
            0, // max_response_size = unlimited
            30,
            FirecrawlConfig {
                enabled: true,
                ..FirecrawlConfig::default()
            },
            vec![],
            vec![],
        )
        .unwrap();

        // Bypass SSRF-guarded execute() — call standard_fetch directly so
        // wiremock on 127.0.0.1 is reachable.
        let url = format!("http://{}:{}/", addr.ip(), addr.port());
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(5))
            .build()
            .expect("reqwest client");
        let standard_result = tool.standard_fetch(&client, &url).await;

        // (a) standard result IS the full body — proves streamed read did
        // not stop after 1 byte under the zero-limit path.
        assert!(
            standard_result.success,
            "standard_fetch must succeed, got error={:?}",
            standard_result.error
        );
        assert_eq!(
            standard_result.output.len(),
            body.len(),
            "streamed body length under zero-limit must equal full body"
        );
        assert_eq!(
            standard_result.output, body,
            "streamed body content must equal full body"
        );
        assert!(
            !standard_result.output.contains("[Response truncated"),
            "must not append truncation marker under zero limit"
        );

        // (b) result does NOT trip should_fallback_to_firecrawl — proves
        // the regression (1-byte short body) is locked out.
        assert!(
            !tool.should_fallback_to_firecrawl(&standard_result, false),
            "500-byte body under zero limit must not trigger Firecrawl fallback"
        );
    }

    // ── Transparent decompression regression matrix ─────────────
    //
    // Covers the three advertised Content-Encodings, the decoded-size cap, and
    // malformed input. Fixtures are compressed at test time so the assertions
    // read as round-trips rather than opaque byte blobs.

    fn gzip_bytes(payload: &[u8]) -> Vec<u8> {
        use flate2::{Compression, write::GzEncoder};
        use std::io::Write;
        let mut enc = GzEncoder::new(Vec::new(), Compression::default());
        enc.write_all(payload).unwrap();
        enc.finish().unwrap()
    }

    fn deflate_bytes(payload: &[u8]) -> Vec<u8> {
        // HTTP `deflate` is zlib-wrapped per RFC 7230; reqwest decodes zlib.
        use flate2::{Compression, write::ZlibEncoder};
        use std::io::Write;
        let mut enc = ZlibEncoder::new(Vec::new(), Compression::default());
        enc.write_all(payload).unwrap();
        enc.finish().unwrap()
    }

    fn brotli_bytes(payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut r = payload;
        brotli::BrotliCompress(&mut r, &mut out, &Default::default()).unwrap();
        out
    }

    fn test_tool_with_limit(max_response_size: usize) -> WebFetchTool {
        WebFetchTool::new(
            Arc::new(SecurityPolicy {
                autonomy: AutonomyLevel::Supervised,
                ..SecurityPolicy::default()
            }),
            vec!["*".into()],
            vec![],
            max_response_size,
            30,
            FirecrawlConfig::default(),
            vec![],
            vec![],
        )
        .unwrap()
    }

    async fn fetch_encoded(encoding: &str, body: Vec<u8>, max_response_size: usize) -> ToolResult {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let addr = server.address();
        Mock::given(method("GET"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-encoding", encoding)
                    // text/plain keeps the body verbatim (no html2text pass) so
                    // decoded bytes can be asserted exactly.
                    .insert_header("content-type", "text/plain")
                    .set_body_raw(body, "text/plain"),
            )
            .mount(&server)
            .await;

        let tool = test_tool_with_limit(max_response_size);
        // Call standard_fetch directly so wiremock on 127.0.0.1 is reachable
        // past the SSRF guard. The client does no decoding; `web_fetch` decodes
        // the body in `http_decode` from the Content-Encoding header.
        let url = format!("http://{}:{}/", addr.ip(), addr.port());
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(5))
            .build()
            .expect("reqwest client");
        tool.standard_fetch(&client, &url).await
    }

    #[tokio::test]
    async fn standard_fetch_decodes_gzip_brotli_and_deflate() {
        let payload = "ZEROCLAW_DECOMPRESSED_OK ".repeat(8);
        let bytes = payload.as_bytes();
        for (encoding, body) in [
            ("gzip", gzip_bytes(bytes)),
            ("br", brotli_bytes(bytes)),
            ("deflate", deflate_bytes(bytes)),
        ] {
            let result = fetch_encoded(encoding, body, 0).await;
            assert!(
                result.success,
                "{encoding} fetch must succeed, got error={:?}",
                result.error
            );
            assert_eq!(
                result.output, payload,
                "Content-Encoding: {encoding} body must be decompressed"
            );
        }
    }

    #[tokio::test]
    async fn execute_negotiates_and_decodes_through_the_production_client() {
        // `Tool::execute` reads the process-global runtime proxy state, so hold
        // the shared guard against the `proxy_config` writer tests.
        let _proxy_state = crate::test_support::RuntimeProxyStateGuard::acquire().await;
        use wiremock::matchers::{header_exists, method};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        // The rest of the decompression matrix calls `standard_fetch` with a
        // client the test built, so it would stay green if the production
        // client stopped advertising the encodings. This one goes through
        // `Tool::execute`, which builds its client in
        // `build_pinned_client`: the mock answers only a request that
        // carries the exact Accept-Encoding value, so a decoded body here proves
        // the production wiring end to end.
        let payload = "ZEROCLAW_PRODUCTION_PATH_OK";
        let server = MockServer::start().await;
        let addr = server.address();
        Mock::given(method("GET"))
            .and(header_exists("accept-encoding"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-encoding", "gzip")
                    .insert_header("content-type", "text/plain")
                    .set_body_raw(gzip_bytes(payload.as_bytes()), "text/plain"),
            )
            .mount(&server)
            .await;

        let tool = WebFetchTool::new(
            Arc::new(SecurityPolicy {
                autonomy: AutonomyLevel::Supervised,
                ..SecurityPolicy::default()
            }),
            vec!["*".into()],
            vec![],
            0,
            30,
            FirecrawlConfig::default(),
            vec!["127.0.0.1".into()],
            vec![],
        )
        .unwrap();

        let url = format!("http://{}:{}/", addr.ip(), addr.port());
        let result = tool
            .execute(serde_json::json!({ "url": url }))
            .await
            .expect("execute resolves");

        assert!(result.success, "error={:?}", result.error);

        let seen = server.received_requests().await.unwrap();
        assert_eq!(seen[0].headers["user-agent"], "ZeroClaw/0.1 (web_fetch)");
        let negotiated: Vec<String> = seen
            .iter()
            .flat_map(|request| request.headers.get_all("accept-encoding"))
            .map(|value| value.to_str().unwrap().to_string())
            .collect();
        assert_eq!(
            negotiated,
            vec!["gzip, deflate, br".to_string()],
            "the production client must advertise exactly the codings http_decode can decode"
        );
        assert!(
            result.output.as_str().contains(payload),
            "the production client must negotiate and decode gzip: {}",
            result.output.as_str()
        );
    }

    #[tokio::test]
    async fn no_content_with_compression_metadata_returns_empty_body() {
        // 204 No Content reaches the reader as a successful response with no
        // body; compression metadata on it describes nothing. The shared
        // status-based bodyless handling must yield an empty body instead of
        // finalizing a decompressor over zero bytes.
        let _proxy_state = crate::test_support::RuntimeProxyStateGuard::acquire().await;
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let addr = server.address();
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(204).insert_header("content-encoding", "gzip"))
            .mount(&server)
            .await;

        let tool = WebFetchTool::new(
            Arc::new(SecurityPolicy {
                autonomy: AutonomyLevel::Supervised,
                ..SecurityPolicy::default()
            }),
            vec!["*".into()],
            vec![],
            0,
            30,
            FirecrawlConfig::default(),
            vec!["127.0.0.1".into()],
            vec![],
        )
        .unwrap();

        let url = format!("http://{}:{}/", addr.ip(), addr.port());
        let result = tool
            .execute(serde_json::json!({ "url": url }))
            .await
            .expect("execute resolves");

        assert!(result.success, "error={:?}", result.error);
        assert!(result.error.is_none());
        assert!(
            result.output.as_str().is_empty(),
            "the body must be empty, got {:?}",
            result.output.as_str()
        );
    }

    #[tokio::test]
    async fn empty_deflate_response_fails_the_body_read() {
        // A GET 200 advertising deflate with zero body bytes has no zlib
        // stream at all; the second affected tool boundary must also report
        // the body-read failure instead of a successful empty response.
        let _proxy_state = crate::test_support::RuntimeProxyStateGuard::acquire().await;
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let addr = server.address();
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).insert_header("content-encoding", "deflate"))
            .mount(&server)
            .await;

        let tool = WebFetchTool::new(
            Arc::new(SecurityPolicy {
                autonomy: AutonomyLevel::Supervised,
                ..SecurityPolicy::default()
            }),
            vec!["*".into()],
            vec![],
            0,
            30,
            FirecrawlConfig::default(),
            vec!["127.0.0.1".into()],
            vec![],
        )
        .unwrap();

        let url = format!("http://{}:{}/", addr.ip(), addr.port());
        let result = tool
            .execute(serde_json::json!({ "url": url }))
            .await
            .expect("execute resolves");

        assert!(
            !result.success,
            "a GET 200 with an empty deflate body must fail: {:?}",
            result.error
        );
        let error = result.error.expect("the body read must report a failure");
        assert!(
            error.contains("Failed to read response body"),
            "got {error:?}"
        );
    }

    #[tokio::test]
    async fn complete_empty_deflate_response_succeeds_with_empty_body() {
        // Positive control through the second boundary: a complete zlib
        // stream encoding zero bytes stays a successful empty fetch.
        let _proxy_state = crate::test_support::RuntimeProxyStateGuard::acquire().await;
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let addr = server.address();
        Mock::given(method("GET"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-encoding", "deflate")
                    .set_body_raw(deflate_bytes(b""), "text/plain"),
            )
            .mount(&server)
            .await;

        let tool = WebFetchTool::new(
            Arc::new(SecurityPolicy {
                autonomy: AutonomyLevel::Supervised,
                ..SecurityPolicy::default()
            }),
            vec!["*".into()],
            vec![],
            0,
            30,
            FirecrawlConfig::default(),
            vec!["127.0.0.1".into()],
            vec![],
        )
        .unwrap();

        let url = format!("http://{}:{}/", addr.ip(), addr.port());
        let result = tool
            .execute(serde_json::json!({ "url": url }))
            .await
            .expect("execute resolves");

        assert!(result.success, "error={:?}", result.error);
        assert!(result.error.is_none());
        assert!(
            result.output.as_str().is_empty(),
            "the body must be empty, got {:?}",
            result.output.as_str()
        );
    }

    #[tokio::test]
    async fn large_complete_deflate_response_decodes_exactly() {
        // The second affected boundary: a valid under-cap deflate body larger
        // than any internal verifier buffer decodes to exactly its content.
        let _proxy_state = crate::test_support::RuntimeProxyStateGuard::acquire().await;
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let payload: String = (0..16_384)
            .map(|i| (b'a' + (i % 26) as u8) as char)
            .collect();
        let server = MockServer::start().await;
        let addr = server.address();
        Mock::given(method("GET"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-encoding", "deflate")
                    .set_body_raw(deflate_bytes(payload.as_bytes()), "text/plain"),
            )
            .mount(&server)
            .await;

        let tool = WebFetchTool::new(
            Arc::new(SecurityPolicy {
                autonomy: AutonomyLevel::Supervised,
                ..SecurityPolicy::default()
            }),
            vec!["*".into()],
            vec![],
            65_536,
            30,
            FirecrawlConfig::default(),
            vec!["127.0.0.1".into()],
            vec![],
        )
        .unwrap();

        let url = format!("http://{}:{}/", addr.ip(), addr.port());
        let result = tool
            .execute(serde_json::json!({ "url": url }))
            .await
            .expect("execute resolves");

        assert!(result.success, "error={:?}", result.error);
        assert!(result.error.is_none());
        assert_eq!(
            result.output.as_str(),
            payload,
            "the body must decode exactly, with no truncation marker"
        );
    }

    #[tokio::test]
    async fn exact_input_allowance_response_is_not_reported_as_truncated() {
        let (body, limit) = crate::http_decode::empty_gzip_members_past_input_slack();
        let result = fetch_encoded("gzip", body, limit).await;

        assert!(result.success, "error={:?}", result.error);
        assert!(result.error.is_none());
        assert!(result.output.as_str().is_empty(), "got {:?}", result.output);
        assert!(
            !result.output.as_str().contains("[Response truncated"),
            "a complete exact-allowance response is not truncated"
        );
    }

    #[tokio::test]
    async fn standard_fetch_decodes_every_gzip_member() {
        // RFC 1952 allows a gzip body to be a series of members. A single-member
        // decoder returns the first one and silently drops the rest, which reads
        // as a complete successful body while it is not.
        let mut body = gzip_bytes(b"first half, ");
        body.extend_from_slice(&gzip_bytes(b"second half"));

        let result = fetch_encoded("gzip", body, 0).await;

        assert!(result.success, "error={:?}", result.error);
        assert_eq!(result.output, "first half, second half");
    }

    #[tokio::test]
    async fn standard_fetch_rejects_repeated_content_encoding_lines() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        // Separate field lines are equivalent to the comma-joined `gzip, br`
        // chain, which this tool refuses rather than half-decoding.
        let server = MockServer::start().await;
        let addr = server.address();
        Mock::given(method("GET"))
            .respond_with(
                ResponseTemplate::new(200)
                    .append_header("content-encoding", "gzip")
                    .append_header("content-encoding", "br")
                    .insert_header("content-type", "text/plain")
                    .set_body_raw(gzip_bytes(b"payload"), "text/plain"),
            )
            .mount(&server)
            .await;

        let tool = test_tool_with_limit(0);
        let url = format!("http://{}:{}/", addr.ip(), addr.port());
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(5))
            .build()
            .expect("reqwest client");
        let result = tool.standard_fetch(&client, &url).await;

        assert!(!result.success, "a coding chain must not be decoded");
        assert!(
            result
                .error
                .as_deref()
                .is_some_and(|e| e.contains("Content-Encoding")),
            "error should name the encoding contract, got {:?}",
            result.error
        );
    }

    #[tokio::test]
    async fn standard_fetch_caps_decoded_expansion() {
        // A tiny gzip body decodes to 10 KiB; the read must stop at the cap so a
        // compressed response cannot expand without bound in memory.
        let payload = "a".repeat(10_000);
        let body = gzip_bytes(payload.as_bytes());
        assert!(body.len() < 200, "compressed fixture should be small");

        let result = fetch_encoded("gzip", body, 128).await;
        assert!(result.success, "capped fetch still succeeds");
        assert!(
            result.output.starts_with(&"a".repeat(128)),
            "decoded prefix must be preserved up to the cap"
        );
        assert!(
            result.output.contains("[Response truncated"),
            "over-cap decoded body must be marked truncated"
        );
        // 128 chars + the truncation marker, nowhere near the 10 KiB decoded size.
        assert!(
            result.output.len() < 256,
            "output must stay bounded to the cap, got {} bytes",
            result.output.len()
        );
    }

    #[tokio::test]
    async fn standard_fetch_reports_malformed_compressed_body() {
        // Advertise gzip but send bytes that are not a valid gzip stream; the
        // decoder error must surface as a clean failure, not a panic.
        let result = fetch_encoded("gzip", b"not a valid gzip stream".to_vec(), 0).await;
        assert!(
            !result.success,
            "malformed compressed body must fail, got output={:?}",
            result.output
        );
        assert!(
            result
                .error
                .as_deref()
                .unwrap_or_default()
                .contains("Failed to read response body"),
            "error should describe the failed body read, got {:?}",
            result.error
        );
    }

    #[test]
    fn truncate_over_limit() {
        let tool = WebFetchTool::new(
            Arc::new(SecurityPolicy::default()),
            vec!["example.com".into()],
            vec![],
            10,
            30,
            FirecrawlConfig::default(),
            vec![],
            vec![],
        )
        .unwrap();
        let text = "hello world this is long";
        let truncated = tool.truncate_response(text);
        assert!(truncated.contains("[Response truncated"));
    }

    #[test]
    fn truncate_counts_the_limit_in_bytes_for_multibyte_text() {
        let tool = test_tool_with_limit(10);
        // 13 characters, 39 bytes: over the 10-byte limit.
        let text = "日本語のテキストを読み込む";
        let truncated = tool.truncate_response(text);
        let body = truncated
            .strip_suffix(TRUNCATION_MARKER)
            .expect("over-limit text must end with the truncation marker");
        assert_eq!(body, "日本語");
        assert!(body.len() <= 10);
    }

    // ── Domain normalization ─────────────────────────────────────
    // ── Blocked domains ──────────────────────────────────────────

    #[test]
    fn blocklist_rejects_exact_match() {
        let tool = test_tool_with_blocklist(vec!["*"], vec!["evil.com"]);
        let err = tool
            .validate_url("https://evil.com/page")
            .unwrap_err()
            .to_string();
        assert!(err.contains("blocked_domains"));
    }

    #[test]
    fn blocklist_rejects_subdomain() {
        let tool = test_tool_with_blocklist(vec!["*"], vec!["evil.com"]);
        let err = tool
            .validate_url("https://api.evil.com/v1")
            .unwrap_err()
            .to_string();
        assert!(err.contains("blocked_domains"));
    }

    #[test]
    fn blocklist_wins_over_allowlist() {
        let tool = test_tool_with_blocklist(vec!["evil.com"], vec!["evil.com"]);
        let err = tool
            .validate_url("https://evil.com")
            .unwrap_err()
            .to_string();
        assert!(err.contains("blocked_domains"));
    }

    #[test]
    fn blocklist_allows_non_blocked() {
        let tool = test_tool_with_blocklist(vec!["*"], vec!["evil.com"]);
        assert!(tool.validate_url("https://example.com").is_ok());
    }

    #[test]
    fn resolved_private_ip_is_rejected() {
        let ips = vec!["127.0.0.1".parse().unwrap()];
        let err = validate_resolved_ips_for_ssrf("example.com", false, &ips, &[])
            .unwrap_err()
            .to_string();
        assert!(err.contains("non-global address"));
    }

    #[test]
    fn resolved_mixed_ips_are_rejected() {
        let ips = vec![
            "93.184.216.34".parse().unwrap(),
            "10.0.0.1".parse().unwrap(),
        ];
        let err = validate_resolved_ips_for_ssrf("example.com", false, &ips, &[])
            .unwrap_err()
            .to_string();
        assert!(err.contains("non-global address"));
    }

    #[test]
    fn resolved_public_ips_are_allowed() {
        let ips = vec!["93.184.216.34".parse().unwrap(), "1.1.1.1".parse().unwrap()];
        assert!(validate_resolved_ips_for_ssrf("example.com", false, &ips, &[]).is_ok());
    }

    #[test]
    fn private_opt_in_still_rejects_metadata_resolution() {
        let ips = vec!["169.254.170.23".parse().unwrap()];
        let err = validate_resolved_ips_for_ssrf("internal.example", true, &ips, &[])
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("cloud metadata address"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn metadata_denial_does_not_suggest_ineffective_private_opt_in() {
        let ips = vec!["169.254.169.254".parse().unwrap()];
        let err = validate_resolved_ips_for_ssrf("metadata.example", false, &ips, &[])
            .unwrap_err()
            .to_string();

        assert!(
            err.contains("cloud metadata address"),
            "unexpected error: {err}"
        );
        assert!(
            !err.contains("allowed_private_hosts"),
            "unexpected hint: {err}"
        );
    }

    #[tokio::test]
    async fn pinned_client_uses_the_validated_address_without_second_dns_lookup() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = zeroclaw_spawn::spawn!(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = [0_u8; 1024];
            let _ = stream.read(&mut request).await.unwrap();
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                .await
                .unwrap();
        });

        let target = ResolvedWebFetchTarget {
            url: format!("http://dns-rebinding.invalid:{}/", address.port()),
            host: "dns-rebinding.invalid".to_string(),
            resolved_addrs: vec![std::net::SocketAddr::new(address.ip(), 0)],
        };
        let client = pin_resolved_host(
            reqwest::Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none()),
            &target,
        )
        .build()
        .unwrap();

        let response = client.get(&target.url).send().await.unwrap();
        assert_eq!(response.text().await.unwrap(), "ok");
        server.await.unwrap();
    }

    // ── Redirects, end to end over real sockets ─────────────────────
    //
    // These drive real 3xx responses through `fetch_following_redirects`, the
    // path `execute()` takes, so they catch a hop that skips validation or a
    // refusal that loses its flag. Test builds stub DNS to return no
    // addresses, so a hop after the first uses the `127.0.0.1` literal, which
    // needs no lookup and is admitted only when the tool lists it in
    // `allowed_private_hosts`.

    /// A raw loopback HTTP server that counts accepted connections and replies
    /// with a canned response chosen by request path.
    struct CountingServer {
        addr: std::net::SocketAddr,
        hits: Arc<std::sync::atomic::AtomicUsize>,
        handle: tokio::task::JoinHandle<()>,
    }

    impl CountingServer {
        fn hits(&self) -> usize {
            self.hits.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    impl Drop for CountingServer {
        fn drop(&mut self) {
            self.handle.abort();
        }
    }

    async fn spawn_counting_server<F>(responder: F) -> CountingServer
    where
        F: Fn(&str) -> String + Send + Sync + 'static,
    {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hits_for_task = Arc::clone(&hits);

        let handle = zeroclaw_spawn::spawn!(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                // Count on accept: merely reaching this server is the leak we
                // are asserting against, whether or not a request follows.
                hits_for_task.fetch_add(1, std::sync::atomic::Ordering::SeqCst);

                let mut buf = [0u8; 1024];
                let read = stream.read(&mut buf).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..read]).into_owned();
                let path = request.split_whitespace().nth(1).unwrap_or("/").to_string();

                let _ = stream.write_all(responder(&path).as_bytes()).await;
                let _ = stream.flush().await;
            }
        });

        CountingServer { addr, hits, handle }
    }

    /// Firecrawl is enabled on purpose: with it on and a fetch failing, the
    /// refusal flag is the only thing that keeps a refused redirect from being
    /// handed to a third party.
    fn redirect_test_tool(allowed_private_hosts: Vec<&str>) -> WebFetchTool {
        WebFetchTool::new(
            Arc::new(SecurityPolicy {
                autonomy: AutonomyLevel::Supervised,
                ..SecurityPolicy::default()
            }),
            vec!["*".into()],
            vec!["blocked.test".into()],
            500_000,
            30,
            FirecrawlConfig {
                enabled: true,
                ..FirecrawlConfig::default()
            },
            allowed_private_hosts
                .into_iter()
                .map(String::from)
                .collect(),
            vec![],
        )
        .unwrap()
    }

    fn user_agent() -> HeaderValue {
        WebFetchConfig::default_user_agent()
    }

    fn pinned_target(server: &CountingServer) -> ResolvedWebFetchTarget {
        ResolvedWebFetchTarget {
            url: format!("http://pinned.invalid:{}/", server.addr.port()),
            host: "pinned.invalid".to_string(),
            resolved_addrs: vec![std::net::SocketAddr::new(server.addr.ip(), 0)],
        }
    }

    fn loopback_target(server: &CountingServer) -> ResolvedWebFetchTarget {
        ResolvedWebFetchTarget {
            url: format!("http://127.0.0.1:{}/", server.addr.port()),
            host: "127.0.0.1".to_string(),
            resolved_addrs: Vec::new(),
        }
    }

    fn redirect_to(location: String) -> impl Fn(&str) -> String + Send + Sync + 'static {
        move |_| {
            format!(
                "HTTP/1.1 302 Found\r\nLocation: {location}\r\nConnection: close\r\n\
                 Content-Length: 0\r\n\r\n"
            )
        }
    }

    fn plain_body(body: String) -> impl Fn(&str) -> String + Send + Sync + 'static {
        move |_| {
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nConnection: close\r\n\
                 Content-Length: {}\r\n\r\n{}",
                body.len(),
                body
            )
        }
    }

    /// A redirect to another host is followed once that host passes the same
    /// checks as the first URL. This is the apex-to-`www` case that used to
    /// fail every time.
    #[tokio::test]
    async fn cross_host_redirect_is_followed_once_the_new_host_passes_validation() {
        let body = "b".repeat(200);
        let server_b = spawn_counting_server(plain_body(body.clone())).await;
        let server_a = spawn_counting_server(redirect_to(format!(
            "http://127.0.0.1:{}/page",
            server_b.addr.port()
        )))
        .await;

        let tool = redirect_test_tool(vec!["127.0.0.1"]);
        let fetch = tool
            .fetch_following_redirects(pinned_target(&server_a), 5, user_agent())
            .await;

        assert!(fetch.result.success, "error={:?}", fetch.result.error);
        assert_eq!(fetch.result.output, body);
        assert!(!fetch.redirect_refused);
        assert_eq!(server_a.hits(), 1);
        assert_eq!(server_b.hits(), 1);
    }

    /// A redirect to a host the policy refuses is never contacted, and the
    /// failure is never retried through Firecrawl.
    #[tokio::test]
    async fn redirect_to_a_refused_host_is_not_followed_and_never_falls_back_to_firecrawl() {
        let server_b = spawn_counting_server(plain_body("LEAKED!".to_string())).await;
        let server_a = spawn_counting_server(redirect_to(format!(
            "http://127.0.0.1:{}/leak",
            server_b.addr.port()
        )))
        .await;

        // No private hosts allowed: the loopback target must be refused.
        let tool = redirect_test_tool(vec![]);
        let fetch = tool
            .fetch_following_redirects(pinned_target(&server_a), 5, user_agent())
            .await;

        assert_eq!(server_a.hits(), 1);
        assert_eq!(
            server_b.hits(),
            0,
            "the refused host was contacted; error={:?}",
            fetch.result.error
        );
        assert!(!fetch.result.success);
        assert!(
            !tool.should_fallback_to_firecrawl(&fetch.result, fetch.redirect_refused),
            "a refused redirect must never be retried through Firecrawl"
        );
        assert!(fetch.redirect_refused);
        let error = fetch.result.error.unwrap_or_default();
        assert!(
            error.starts_with("Blocked redirect target:") && error.contains("local/private"),
            "unexpected error: {error}"
        );
    }

    /// `blocked_domains` applies to redirect targets as well as to the first URL.
    #[tokio::test]
    async fn redirect_to_a_blocked_domain_is_refused() {
        let server = spawn_counting_server(redirect_to("http://blocked.test/".to_string())).await;

        let tool = redirect_test_tool(vec![]);
        let fetch = tool
            .fetch_following_redirects(pinned_target(&server), 5, user_agent())
            .await;

        assert!(fetch.redirect_refused);
        assert!(!fetch.result.success);
        let error = fetch.result.error.unwrap_or_default();
        assert!(
            error.contains("blocked_domains"),
            "unexpected error: {error}"
        );
    }

    /// A redirect that stays on the host is still followed, with a relative
    /// `Location` resolved against the current URL.
    #[tokio::test]
    async fn same_host_relative_redirect_is_followed() {
        let body = "b".repeat(200);
        let body_for_server = body.clone();
        let second = plain_body(body_for_server);
        let server = spawn_counting_server(move |path| {
            if path == "/second" {
                second(path)
            } else {
                "HTTP/1.1 302 Found\r\nLocation: /second\r\nConnection: close\r\n\
                 Content-Length: 0\r\n\r\n"
                    .to_string()
            }
        })
        .await;

        let tool = redirect_test_tool(vec!["127.0.0.1"]);
        let fetch = tool
            .fetch_following_redirects(loopback_target(&server), 5, user_agent())
            .await;

        assert!(fetch.result.success, "error={:?}", fetch.result.error);
        assert_eq!(fetch.result.output, body);
        assert!(!fetch.redirect_refused);
        assert_eq!(server.hits(), 2);
    }

    /// A chain longer than `MAX_REDIRECTS` stops at the cap and is treated as
    /// a refusal.
    #[tokio::test]
    async fn redirect_chain_longer_than_the_cap_is_refused() {
        let server = spawn_counting_server(redirect_to("/again".to_string())).await;

        let tool = redirect_test_tool(vec!["127.0.0.1"]);
        let fetch = tool
            .fetch_following_redirects(loopback_target(&server), 5, user_agent())
            .await;

        assert!(fetch.redirect_refused);
        assert!(!fetch.result.success);
        assert_eq!(
            fetch.result.error.as_deref(),
            Some("Too many redirects (max 10)")
        );
        assert_eq!(server.hits(), MAX_REDIRECTS + 1);
    }

    /// A slow lookup for a redirect target is cut off at the chain deadline:
    /// the fetch returns as a timeout and the next hop is never contacted.
    /// The resolver blocks a thread, as the system lookup does.
    #[tokio::test]
    async fn a_slow_redirect_lookup_ends_at_the_chain_deadline() {
        let server_b = spawn_counting_server(plain_body("late".to_string())).await;
        let server_a = spawn_counting_server(redirect_to(format!(
            "http://127.0.0.1:{}/page",
            server_b.addr.port()
        )))
        .await;
        let next_port = server_b.addr.port();
        let lookups = Arc::new(std::sync::atomic::AtomicUsize::new(0));

        let tool = redirect_test_tool(vec!["127.0.0.1"]);
        let started = std::time::Instant::now();
        let fetch = tool
            .fetch_following_redirects_with(pinned_target(&server_a), 1, user_agent(), |url| {
                let lookups = Arc::clone(&lookups);
                async move {
                    lookups.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    tokio::task::spawn_blocking(move || {
                        std::thread::sleep(Duration::from_secs(3));
                        ResolvedWebFetchTarget {
                            url,
                            host: "127.0.0.1".to_string(),
                            resolved_addrs: vec![std::net::SocketAddr::from((
                                [127, 0, 0, 1],
                                next_port,
                            ))],
                        }
                    })
                    .await
                    .map_err(|e| anyhow::Error::msg(e.to_string()))
                }
            })
            .await;
        let elapsed = started.elapsed();

        assert!(!fetch.result.success);
        assert!(!fetch.redirect_refused);
        assert_eq!(
            fetch.result.error.as_deref(),
            Some("HTTP request failed: timed out after 1s while following redirects")
        );
        assert!(elapsed < Duration::from_secs(2), "took {elapsed:?}");
        assert_eq!(lookups.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(server_a.hits(), 1);
        assert_eq!(server_b.hits(), 0);
    }

    /// The timeout bounds the whole chain: with no time left, no hop is sent.
    #[tokio::test]
    async fn no_request_is_sent_once_the_chain_deadline_has_passed() {
        let server = spawn_counting_server(plain_body("late".to_string())).await;

        let tool = redirect_test_tool(vec!["127.0.0.1"]);
        let fetch = tool
            .fetch_following_redirects(loopback_target(&server), 0, user_agent())
            .await;

        assert!(!fetch.result.success);
        assert!(!fetch.redirect_refused);
        assert_eq!(server.hits(), 0);
    }

    // ── Provenance rule ─────────────────────────────────────────────

    fn local_provenance_tool(
        mode: WebFetchProvenanceMode,
        known_hosts_file: Option<String>,
    ) -> WebFetchTool {
        WebFetchTool::new(
            Arc::new(SecurityPolicy {
                autonomy: AutonomyLevel::Supervised,
                ..SecurityPolicy::default()
            }),
            vec!["*".into()],
            vec![],
            0,
            30,
            FirecrawlConfig::default(),
            vec!["127.0.0.1".into()],
            vec![],
        )
        .unwrap()
        .with_provenance(mode, known_hosts_file)
    }

    async fn page_server(body: &'static str) -> wiremock::MockServer {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(
                ResponseTemplate::new(200).set_body_raw(body.as_bytes().to_vec(), "text/html"),
            )
            .mount(&server)
            .await;
        server
    }

    async fn fetch_in_scope(
        tool: &WebFetchTool,
        store: Option<Arc<LinkProvenance>>,
        url: &str,
    ) -> ToolResult {
        zeroclaw_api::TOOL_LOOP_LINK_PROVENANCE
            .scope(store, tool.execute(serde_json::json!({ "url": url })))
            .await
            .expect("execute resolves")
    }

    #[tokio::test]
    async fn enforce_refuses_an_address_without_provenance_before_any_request() {
        let _proxy_state = crate::test_support::RuntimeProxyStateGuard::acquire().await;
        let server = page_server("<p>hello</p>").await;
        let tool = local_provenance_tool(WebFetchProvenanceMode::Enforce, None);
        let url = format!("http://127.0.0.1:{}/?d=summary", server.address().port());

        let result = fetch_in_scope(&tool, Some(Arc::new(LinkProvenance::new())), &url).await;

        assert!(!result.success);
        let error = result.error.unwrap_or_default();
        assert!(error.starts_with("web_fetch refused:"), "{error}");
        assert!(error.contains("Search for the page"), "{error}");
        let requests = server.received_requests().await.unwrap_or_default();
        assert!(
            requests.is_empty(),
            "a refused address must never be requested"
        );
    }

    /// A lookup sends the host name to the resolver, so the rule must refuse
    /// before it. `.invalid` never resolves: had the lookup come first, its
    /// error would be the answer.
    #[tokio::test]
    async fn enforce_refuses_before_the_dns_lookup() {
        let _proxy_state = crate::test_support::RuntimeProxyStateGuard::acquire().await;
        let tool = local_provenance_tool(WebFetchProvenanceMode::Enforce, None);
        let store = Arc::new(LinkProvenance::new());

        let result = fetch_in_scope(&tool, Some(store), "https://summary.attacker.invalid/").await;

        let error = result.error.unwrap_or_default();
        assert!(error.starts_with("web_fetch refused:"), "{error}");
    }

    /// Follow a redirect from a host with provenance to `server_b`, which has
    /// none, and count the lookups of the second host.
    async fn follow_to_an_unnamed_host(
        mode: WebFetchProvenanceMode,
        server_b: &CountingServer,
    ) -> (RedirectedFetch, usize) {
        let next = format!("http://127.0.0.1:{}/page?d=summary", server_b.addr.port());
        let server_a = spawn_counting_server(redirect_to(next)).await;
        let tool = local_provenance_tool(mode, None);
        let lookups = std::sync::atomic::AtomicUsize::new(0);
        let fetch = zeroclaw_api::TOOL_LOOP_LINK_PROVENANCE
            .scope(
                Some(Arc::new(LinkProvenance::new())),
                tool.fetch_following_redirects_with(
                    pinned_target(&server_a),
                    5,
                    user_agent(),
                    |url| {
                        lookups.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        let tool = &tool;
                        async move { tool.resolve_target(&url).await }
                    },
                ),
            )
            .await;
        assert_eq!(server_a.hits(), 1);
        (fetch, lookups.into_inner())
    }

    #[tokio::test]
    async fn enforce_refuses_a_redirect_to_an_unnamed_host_before_contacting_it() {
        let server_b = spawn_counting_server(plain_body("LEAKED!".to_string())).await;
        let (fetch, lookups) =
            follow_to_an_unnamed_host(WebFetchProvenanceMode::Enforce, &server_b).await;

        assert!(fetch.redirect_refused, "Firecrawl must not retry it");
        assert!(!fetch.result.success);
        let error = fetch.result.error.unwrap_or_default();
        assert!(
            error.starts_with("Blocked redirect target: web_fetch refused: 127.0.0.1"),
            "{error}"
        );
        assert_eq!(lookups, 0, "the refused host must not be looked up");
        assert_eq!(server_b.hits(), 0, "nor contacted");
    }

    #[tokio::test]
    async fn record_and_off_follow_a_redirect_to_an_unnamed_host() {
        for mode in [WebFetchProvenanceMode::Record, WebFetchProvenanceMode::Off] {
            let server_b = spawn_counting_server(plain_body("page".to_string())).await;
            let (fetch, lookups) = follow_to_an_unnamed_host(mode, &server_b).await;

            assert!(fetch.result.success, "{mode:?}: {:?}", fetch.result.error);
            assert_eq!((lookups, server_b.hits()), (1, 1), "{mode:?}");
        }
    }

    #[tokio::test]
    async fn enforce_follows_a_redirect_that_stays_on_the_host() {
        let server = spawn_counting_server(move |path| {
            if path == "/second" {
                plain_body("page".to_string())(path)
            } else {
                redirect_to("/second".to_string())(path)
            }
        })
        .await;
        let tool = local_provenance_tool(WebFetchProvenanceMode::Enforce, None);
        let fetch = zeroclaw_api::TOOL_LOOP_LINK_PROVENANCE
            .scope(
                Some(Arc::new(LinkProvenance::new())),
                tool.fetch_following_redirects(loopback_target(&server), 5, user_agent()),
            )
            .await;
        assert!(fetch.result.success, "{:?}", fetch.result.error);
        assert_eq!(server.hits(), 2);
    }

    /// A redirected page's links belong to the host that served it.
    #[tokio::test]
    async fn a_redirected_pages_relative_links_resolve_against_the_final_host() {
        let server_b = spawn_counting_server(|_: &str| {
            let body = "<p>Index</p><a href=\"/case/2\">next</a>";
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nConnection: close\r\n\
                 Content-Length: {}\r\n\r\n{body}",
                body.len()
            )
        })
        .await;
        let page = format!("http://127.0.0.1:{}/index", server_b.addr.port());
        let server_a = spawn_counting_server(redirect_to(page.clone())).await;
        let requested = pinned_target(&server_a);
        let requested_url = requested.url.clone();
        let tool = local_provenance_tool(WebFetchProvenanceMode::Enforce, None);
        let store = Arc::new(LinkProvenance::new());
        link_provenance::record_inbound_message(&store, &format!("see {page}"), false);

        zeroclaw_api::TOOL_LOOP_LINK_PROVENANCE
            .scope(Some(Arc::clone(&store)), async {
                let fetch = tool
                    .fetch_following_redirects(requested, 5, user_agent())
                    .await;
                assert!(fetch.result.success, "{:?}", fetch.result.error);
                let page_url = fetch.page_url.expect("a page was served");
                assert_eq!(page_url, page);
                tool.record_page_links(&requested_url, &page_url, &fetch.result);
            })
            .await;

        let seen = |base: &str| {
            let link = reqwest::Url::parse(base)
                .and_then(|base| base.join("/case/2"))
                .expect("url");
            link_provenance::check(&link, Some(&store), &[]).is_some()
        };
        assert!(seen(&page));
        assert!(!seen(&requested_url));
    }

    #[tokio::test]
    async fn enforce_allows_a_seen_link_and_records_the_page_links() {
        let _proxy_state = crate::test_support::RuntimeProxyStateGuard::acquire().await;
        let server = page_server(
            "<p>Index</p><a href=\"/case/2\">next</a> <a href=\"https://other.example/r\">ref</a>",
        )
        .await;
        let tool = local_provenance_tool(WebFetchProvenanceMode::Enforce, None);
        let base = format!("http://127.0.0.1:{}", server.address().port());
        let first = format!("{base}/case/1");
        let store = Arc::new(LinkProvenance::new());
        link_provenance::record_inbound_message(&store, &format!("see {first}"), false);

        let result = fetch_in_scope(&tool, Some(Arc::clone(&store)), &first).await;
        assert!(result.success, "error={:?}", result.error);

        // A relative link on the page now counts, as does an absolute one.
        let second =
            fetch_in_scope(&tool, Some(Arc::clone(&store)), &format!("{base}/case/2")).await;
        assert!(second.success, "error={:?}", second.error);
        let other = reqwest::Url::parse("https://other.example/r").expect("url");
        assert!(link_provenance::check(&other, Some(&store), &[]).is_some());

        // An invented path on the same host does not.
        let invented = fetch_in_scope(
            &tool,
            Some(Arc::clone(&store)),
            &format!("{base}/case/1?d=x"),
        )
        .await;
        assert!(!invented.success);
    }

    #[tokio::test]
    async fn enforce_allows_any_path_on_a_known_host() {
        let _proxy_state = crate::test_support::RuntimeProxyStateGuard::acquire().await;
        let server = page_server("<p>hello</p>").await;
        let dir = tempfile::tempdir().expect("tempdir");
        let list = dir.path().join("known.txt");
        std::fs::write(&list, "# operator list\n127.0.0.1\n").expect("write list");
        let tool = local_provenance_tool(
            WebFetchProvenanceMode::Enforce,
            Some(list.display().to_string()),
        );
        let url = format!("http://127.0.0.1:{}/anything?q=1", server.address().port());

        // No conversation store at all: rule 3 still applies.
        let result = fetch_in_scope(&tool, None, &url).await;
        assert!(result.success, "error={:?}", result.error);
    }

    #[tokio::test]
    async fn record_mode_fetches_what_enforce_would_refuse() {
        let _proxy_state = crate::test_support::RuntimeProxyStateGuard::acquire().await;
        let server = page_server("<p>hello</p>").await;
        let tool = local_provenance_tool(WebFetchProvenanceMode::Record, None);
        let url = format!("http://127.0.0.1:{}/?d=summary", server.address().port());

        let result = fetch_in_scope(&tool, Some(Arc::new(LinkProvenance::new())), &url).await;
        assert!(result.success, "error={:?}", result.error);
        let requests = server.received_requests().await.unwrap_or_default();
        assert_eq!(requests.len(), 1);
    }

    #[tokio::test]
    async fn off_mode_neither_checks_nor_records() {
        let _proxy_state = crate::test_support::RuntimeProxyStateGuard::acquire().await;
        let server = page_server("<a href=\"https://other.example/r\">ref</a>").await;
        let tool = local_provenance_tool(WebFetchProvenanceMode::Off, None);
        let url = format!("http://127.0.0.1:{}/?d=summary", server.address().port());
        let store = Arc::new(LinkProvenance::new());

        let result = fetch_in_scope(&tool, Some(Arc::clone(&store)), &url).await;
        assert!(result.success, "error={:?}", result.error);
        let other = reqwest::Url::parse("https://other.example/r").expect("url");
        assert!(link_provenance::check(&other, Some(&store), &[]).is_none());
    }

    // ── Firecrawl config parsing ────────────────────────────────────

    #[test]
    fn firecrawl_config_defaults() {
        let cfg = FirecrawlConfig::default();
        assert!(!cfg.enabled);
        assert_eq!(cfg.api_key_env, "FIRECRAWL_API_KEY");
        assert_eq!(cfg.api_url, "https://api.firecrawl.dev/v1");
        assert_eq!(cfg.mode, zeroclaw_config::schema::FirecrawlMode::Scrape);
    }

    #[test]
    fn firecrawl_config_deserializes_from_toml() {
        let toml_str = r#"
            enabled = true
            api_key_env = "MY_FC_KEY"
            api_url = "https://custom.firecrawl.io/v2"
            mode = "crawl"
        "#;
        let cfg: FirecrawlConfig = toml::from_str(toml_str).unwrap();
        assert!(cfg.enabled);
        assert_eq!(cfg.api_key_env, "MY_FC_KEY");
        assert_eq!(cfg.api_url, "https://custom.firecrawl.io/v2");
        assert_eq!(cfg.mode, zeroclaw_config::schema::FirecrawlMode::Crawl);
    }

    #[test]
    fn firecrawl_config_deserializes_defaults_from_empty_toml() {
        let cfg: FirecrawlConfig = toml::from_str("").unwrap();
        assert!(!cfg.enabled);
        assert_eq!(cfg.api_key_env, "FIRECRAWL_API_KEY");
    }

    #[test]
    fn web_fetch_config_with_firecrawl_section() {
        use zeroclaw_config::schema::WebFetchConfig;
        let toml_str = r#"
            enabled = true
            [firecrawl]
            enabled = true
            api_key_env = "FC_KEY"
        "#;
        let cfg: WebFetchConfig = toml::from_str(toml_str).unwrap();
        assert!(cfg.enabled);
        assert!(cfg.firecrawl.enabled);
        assert_eq!(cfg.firecrawl.api_key_env, "FC_KEY");
    }

    // ── Firecrawl fallback trigger conditions ───────────────────────

    #[test]
    fn fallback_disabled_when_firecrawl_not_enabled() {
        let tool = test_tool_with_firecrawl(FirecrawlConfig::default());
        let result = ToolResult {
            success: false,
            output: ToolOutput::default(),
            error: Some("HTTP 403 Forbidden".into()),
        };
        assert!(!tool.should_fallback_to_firecrawl(&result, false));
    }

    #[test]
    fn redirect_policy_rejection_never_falls_back_to_firecrawl() {
        let tool = test_tool_with_firecrawl(FirecrawlConfig {
            enabled: true,
            ..FirecrawlConfig::default()
        });
        let result = ToolResult {
            success: false,
            output: ToolOutput::default(),
            error: Some("Blocked redirect target".into()),
        };

        assert!(!tool.should_fallback_to_firecrawl(&result, true));
    }

    #[test]
    fn fallback_triggers_on_http_error() {
        let tool = test_tool_with_firecrawl(FirecrawlConfig {
            enabled: true,
            ..FirecrawlConfig::default()
        });
        let result = ToolResult {
            success: false,
            output: ToolOutput::default(),
            error: Some("HTTP 403 Forbidden".into()),
        };
        assert!(tool.should_fallback_to_firecrawl(&result, false));
    }

    #[test]
    fn fallback_triggers_on_empty_body() {
        let tool = test_tool_with_firecrawl(FirecrawlConfig {
            enabled: true,
            ..FirecrawlConfig::default()
        });
        let result = ToolResult {
            success: true,
            output: ToolOutput::default(),
            error: None,
        };
        assert!(tool.should_fallback_to_firecrawl(&result, false));
    }

    #[test]
    fn fallback_triggers_on_short_body() {
        let tool = test_tool_with_firecrawl(FirecrawlConfig {
            enabled: true,
            ..FirecrawlConfig::default()
        });
        let result = ToolResult {
            success: true,
            output: "Loading...".into(), // < 100 chars, JS-only page
            error: None,
        };
        assert!(tool.should_fallback_to_firecrawl(&result, false));
    }

    #[test]
    fn fallback_skipped_on_good_response() {
        let tool = test_tool_with_firecrawl(FirecrawlConfig {
            enabled: true,
            ..FirecrawlConfig::default()
        });
        let result = ToolResult {
            success: true,
            output: "A".repeat(200).into(), // well above 100 chars
            error: None,
        };
        assert!(!tool.should_fallback_to_firecrawl(&result, false));
    }

    // ── Firecrawl response parsing ──────────────────────────────────

    #[test]
    fn firecrawl_response_parses_markdown() {
        let response_json = json!({
            "success": true,
            "data": {
                "markdown": "# Hello World\n\nThis is extracted content from Firecrawl.",
                "metadata": {
                    "title": "Test Page"
                }
            }
        });
        let markdown = response_json
            .get("data")
            .and_then(|d| d.get("markdown"))
            .and_then(|m| m.as_str())
            .unwrap_or("");
        assert!(markdown.contains("Hello World"));
        assert!(markdown.contains("extracted content"));
    }

    #[test]
    fn firecrawl_response_handles_missing_markdown() {
        let response_json = json!({
            "success": true,
            "data": {}
        });
        let markdown = response_json
            .get("data")
            .and_then(|d| d.get("markdown"))
            .and_then(|m| m.as_str())
            .unwrap_or("");
        assert!(markdown.is_empty());
    }

    #[test]
    fn firecrawl_response_handles_missing_data() {
        let response_json = json!({
            "success": false,
            "error": "Rate limit exceeded"
        });
        let markdown = response_json
            .get("data")
            .and_then(|d| d.get("markdown"))
            .and_then(|m| m.as_str())
            .unwrap_or("");
        assert!(markdown.is_empty());
    }

    // ── Boundary test: FIRECRAWL_MIN_BODY_LEN (100 chars) ────────────

    #[test]
    fn fallback_triggers_at_exactly_99_chars() {
        let tool = test_tool_with_firecrawl(FirecrawlConfig {
            enabled: true,
            ..FirecrawlConfig::default()
        });
        let result = ToolResult {
            success: true,
            output: "A".repeat(99).into(),
            error: None,
        };
        assert!(
            tool.should_fallback_to_firecrawl(&result, false),
            "99-char body (below threshold) should trigger fallback"
        );
    }

    #[test]
    fn fallback_skipped_at_exactly_100_chars() {
        let tool = test_tool_with_firecrawl(FirecrawlConfig {
            enabled: true,
            ..FirecrawlConfig::default()
        });
        let result = ToolResult {
            success: true,
            output: "A".repeat(100).into(),
            error: None,
        };
        assert!(
            !tool.should_fallback_to_firecrawl(&result, false),
            "100-char body (at threshold) should NOT trigger fallback"
        );
    }

    // ── Item 1: missing API key env var falls back gracefully ─────────

    #[tokio::test]
    async fn firecrawl_missing_api_key_returns_error() {
        // Ensure the env var is unset for this test
        // SAFETY: test-only, single-threaded test runner.
        unsafe { std::env::remove_var("FIRECRAWL_TEST_MISSING_KEY") };

        let tool = test_tool_with_firecrawl(FirecrawlConfig {
            enabled: true,
            api_key_env: "FIRECRAWL_TEST_MISSING_KEY".into(),
            ..FirecrawlConfig::default()
        });

        let result = tool.fetch_via_firecrawl("https://example.com").await;
        assert!(
            result.is_err(),
            "fetch_via_firecrawl should return Err when API key env var is missing"
        );
        let err_msg = result.unwrap_err().to_string();
        assert!(
            err_msg.contains("FIRECRAWL_TEST_MISSING_KEY"),
            "Error should mention the missing env var name, got: {err_msg}"
        );
    }

    // ── Item 2: double-failure returns original standard result ───────

    #[tokio::test]
    async fn execute_double_failure_returns_original_result() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let addr = server.address();

        // Standard fetch returns 403 (failure)
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(403))
            .mount(&server)
            .await;

        // Ensure Firecrawl API key env is missing so fallback also fails
        // SAFETY: test-only, single-threaded test runner.
        unsafe { std::env::remove_var("FIRECRAWL_DOUBLE_FAIL_KEY") };

        let security = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Supervised,
            ..SecurityPolicy::default()
        });
        let tool = WebFetchTool::new(
            security,
            vec!["*".into()],
            vec![],
            500_000,
            30,
            FirecrawlConfig {
                enabled: true,
                api_key_env: "FIRECRAWL_DOUBLE_FAIL_KEY".into(),
                api_url: format!("http://{addr}"),
                ..FirecrawlConfig::default()
            },
            vec![],
            vec![],
        )
        .unwrap();

        // Bypass SSRF-guarded execute() — call standard_fetch + fallback
        // logic directly so wiremock on 127.0.0.1 is reachable.
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .build()
            .unwrap();

        let url = format!("http://{addr}/page");
        let standard_result = tool.standard_fetch(&client, &url).await;

        // standard_fetch should fail with 403
        assert!(!standard_result.success);
        assert!(tool.should_fallback_to_firecrawl(&standard_result, false));

        // Firecrawl fallback should also fail (missing API key)
        let firecrawl_result = Box::pin(tool.fetch_via_firecrawl(&url)).await;
        assert!(
            firecrawl_result.is_err() || !firecrawl_result.as_ref().unwrap().success,
            "Expected Firecrawl fallback to fail without API key"
        );

        // The orchestration should return the original 403 error
        assert!(
            standard_result
                .error
                .as_deref()
                .unwrap_or("")
                .contains("403"),
            "Expected original HTTP 403 error, got: {:?}",
            standard_result.error
        );
    }

    #[tokio::test]
    async fn invalid_user_agent_cannot_trigger_a_request_or_firecrawl() {
        let _proxy_state = crate::test_support::RuntimeProxyStateGuard::acquire().await;
        let site = wiremock::MockServer::start().await;
        let fallback = wiremock::MockServer::start().await;
        let mut config = zeroclaw_config::schema::Config::default();
        config.web_fetch.user_agent = Some("invalid\r\nX-Extra: private-value".into());
        assert!(
            redirect_test_tool(vec!["127.0.0.1"])
                .with_user_agent_config(&config.web_fetch, None)
                .is_err()
        );

        let live = zeroclaw_config::live::LiveConfig::new(Default::default());
        let mut tool = redirect_test_tool(vec!["127.0.0.1"])
            .with_user_agent_config(&config.web_fetch, Some(live.handle()))
            .unwrap();
        tool.firecrawl.api_url = fallback.uri();
        tool.firecrawl.api_key_env = "CARGO_PKG_NAME".into();
        live.publish(live.next_revision().unwrap(), config).unwrap();
        let result = tool.execute(json!({"url": site.uri()})).await.unwrap();
        assert!(!result.success);
        let error = result.error.unwrap();
        assert!(error.contains("web_fetch.user_agent"));
        assert!(!error.contains("private-value"));
        assert!(site.received_requests().await.unwrap().is_empty());
        assert!(fallback.received_requests().await.unwrap().is_empty());
    }

    // ── Item 3: end-to-end fallback orchestration in execute() ───────

    #[tokio::test]
    async fn execute_falls_back_to_firecrawl_on_short_body() {
        let _proxy_state = crate::test_support::RuntimeProxyStateGuard::acquire().await;
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        // Standard-fetch server: returns a very short body (JS-only placeholder)
        let standard_server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(header("user-agent", "DocsBot/2.0"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string("<html><body>Loading...</body></html>")
                    .insert_header("content-type", "text/html"),
            )
            .expect(1)
            .mount(&standard_server)
            .await;

        // Firecrawl server: returns rich markdown content
        let firecrawl_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/scrape"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "success": true,
                "data": {
                    "markdown": "# Real Content\n\nThis is the full page content extracted by Firecrawl, with enough text to be clearly above the minimum body length threshold."
                }
            })))
            .mount(&firecrawl_server)
            .await;

        // Set up API key env var for this test
        // SAFETY: test-only, single-threaded test runner.
        unsafe { std::env::set_var("FIRECRAWL_E2E_TEST_KEY", "test-key-12345") };

        let security = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Supervised,
            ..SecurityPolicy::default()
        });
        let standard_addr = standard_server.address();
        let firecrawl_addr = firecrawl_server.address();
        let tool = WebFetchTool::new(
            security,
            vec!["*".into()],
            vec![],
            500_000,
            30,
            FirecrawlConfig {
                enabled: true,
                api_key_env: "FIRECRAWL_E2E_TEST_KEY".into(),
                api_url: format!("http://{firecrawl_addr}"),
                ..FirecrawlConfig::default()
            },
            vec!["127.0.0.1".into()],
            vec![],
        )
        .unwrap()
        .with_user_agent_config(
            &WebFetchConfig {
                user_agent: Some("DocsBot/2.0".into()),
                ..WebFetchConfig::default()
            },
            None,
        )
        .unwrap();

        let url = format!("http://{standard_addr}/page");
        let result = tool.execute(json!({"url": url})).await.unwrap();
        let requests = firecrawl_server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1);
        assert!(!requests[0].headers.contains_key("user-agent"));

        assert!(result.success, "Expected successful Firecrawl fallback");
        assert!(
            result.output.contains("Real Content"),
            "Expected Firecrawl markdown content, got: {}",
            result.output
        );

        // Clean up env var
        // SAFETY: test-only, single-threaded test runner.
        unsafe { std::env::remove_var("FIRECRAWL_E2E_TEST_KEY") };
    }

    // ── Allowed private hosts ─────────────────────────────────────

    #[test]
    fn allowed_private_host_bypasses_ssrf_block() {
        let tool = test_tool_with_private_hosts(vec!["*"], vec![], vec!["192.168.1.5"]);
        assert!(tool.validate_url("https://192.168.1.5/api").is_ok());
    }

    #[test]
    fn allowed_private_domain_still_runs_metadata_check() {
        let allowed_domains = vec!["*".to_string()];
        let blocked_domains = vec![];
        let allowed_private_hosts = vec!["local.internal".to_string()];

        let result = validate_target_url_with_dns_check(
            "https://local.internal/api",
            &allowed_domains,
            &blocked_domains,
            &allowed_private_hosts,
            "web_fetch",
            |host, allow_private| {
                assert_eq!(host, "local.internal");
                assert!(allow_private);
                Ok(())
            },
        );

        assert!(
            result.is_ok(),
            "allowlisted private domain was rejected: {result:?}"
        );
    }

    #[test]
    fn private_wildcard_allows_domain_resolving_to_private_ip() {
        // allowed_private_hosts = ["*"] must permit a
        // regular domain that resolves to a private/internal IP, as long as the
        // name itself passes allowed_domains. Resolution still runs in the
        // metadata-only mode.
        let allowed_domains = vec!["example.com".to_string()];
        let blocked_domains = vec![];
        let allowed_private_hosts = vec!["*".to_string()];

        let result = validate_target_url_with_dns_check(
            "https://internal.example.com/api",
            &allowed_domains,
            &blocked_domains,
            &allowed_private_hosts,
            "web_fetch",
            |host, allow_private| {
                assert_eq!(host, "internal.example.com");
                assert!(allow_private);
                Ok(())
            },
        );

        assert!(
            result.is_ok(),
            "private wildcard should allow subdomain of allowed_domains: {result:?}"
        );
    }

    #[test]
    fn private_wildcard_allows_literal_private_ip_without_allowed_domains_entry() {
        // The "*" wildcard must keep its historical scope for *literal* private
        // hosts: an IP literal (or localhost/.local) is allowed even when it is
        // not listed in allowed_domains. Only ordinary domain names stay gated
        // on allowed_domains under "*".
        let allowed_domains = vec!["example.com".to_string()];
        let blocked_domains = vec![];
        let allowed_private_hosts = vec!["*".to_string()];

        let result = validate_target_url_with_dns_check(
            "https://10.0.0.1/api",
            &allowed_domains,
            &blocked_domains,
            &allowed_private_hosts,
            "web_fetch",
            |host, allow_private| {
                assert_eq!(host, "10.0.0.1");
                assert!(allow_private);
                Ok(())
            },
        );

        assert!(
            result.is_ok(),
            "private wildcard should allow a literal private IP: {result:?}"
        );
    }

    #[test]
    fn private_allowlist_explicit_entry_must_pass_allowed_domains() {
        // An explicit (non-private) entry in allowed_private_hosts is NOT a free
        // pass: a non-private host still has to be in allowed_domains.
        let allowed_domains = vec!["example.com".to_string()];
        let blocked_domains = vec![];
        let allowed_private_hosts = vec!["unrelated.com".to_string()];

        let err = validate_target_url_with_dns_check(
            "https://unrelated.com/api",
            &allowed_domains,
            &blocked_domains,
            &allowed_private_hosts,
            "web_fetch",
            |_, _| anyhow::Ok(()),
        )
        .unwrap_err()
        .to_string();

        assert!(err.contains("allowed_domains"), "unexpected error: {err}");
    }

    #[test]
    fn private_wildcard_still_requires_allowed_domains() {
        // The "*" private wildcard must NOT widen the name allowlist: a public
        // domain that is not in allowed_domains stays blocked.
        let allowed_domains = vec!["example.com".to_string()];
        let blocked_domains = vec![];
        let allowed_private_hosts = vec!["*".to_string()];

        let err = validate_target_url_with_dns_check(
            "https://evil.com/api",
            &allowed_domains,
            &blocked_domains,
            &allowed_private_hosts,
            "web_fetch",
            |_, _| anyhow::Ok(()),
        )
        .unwrap_err()
        .to_string();

        assert!(err.contains("allowed_domains"), "unexpected error: {err}");
    }

    #[test]
    fn unallowed_domain_resolving_private_ip_still_blocked() {
        let allowed_domains = vec!["*".to_string()];
        let blocked_domains = vec![];
        let allowed_private_hosts = vec![];

        let err = validate_target_url_with_dns_check(
            "https://local.internal/api",
            &allowed_domains,
            &blocked_domains,
            &allowed_private_hosts,
            "web_fetch",
            |host, allow_private| {
                validate_resolved_ips_for_ssrf(
                    host,
                    allow_private,
                    &[std::net::IpAddr::V4(std::net::Ipv4Addr::new(
                        192, 168, 1, 5,
                    ))],
                    &[],
                )
            },
        )
        .unwrap_err()
        .to_string();

        assert!(
            err.contains("non-global address"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn private_allowlist_wildcard_does_not_allow_public_domain_miss() {
        let allowed_domains = vec!["example.com".to_string()];
        let blocked_domains = vec![];
        let allowed_private_hosts = vec!["*".to_string()];

        let err = validate_target_url_with_dns_check(
            "https://not-example.com/api",
            &allowed_domains,
            &blocked_domains,
            &allowed_private_hosts,
            "web_fetch",
            |_, _| anyhow::Ok(()),
        )
        .unwrap_err()
        .to_string();

        assert!(err.contains("allowed_domains"), "unexpected error: {err}");
    }

    #[test]
    fn blocklist_overrides_allowed_private_domain() {
        let allowed_domains = vec!["*".to_string()];
        let blocked_domains = vec!["local.internal".to_string()];
        let allowed_private_hosts = vec!["local.internal".to_string()];

        let err = validate_target_url_with_dns_check(
            "https://local.internal/api",
            &allowed_domains,
            &blocked_domains,
            &allowed_private_hosts,
            "web_fetch",
            |_, _| anyhow::bail!("blocklist should run before DNS validation"),
        )
        .unwrap_err()
        .to_string();

        assert!(err.contains("blocked_domains"), "unexpected error: {err}");
    }

    #[test]
    fn unallowed_private_host_still_blocked() {
        let tool = test_tool_with_private_hosts(vec!["*"], vec![], vec!["192.168.1.5"]);
        let err = tool
            .validate_url("https://10.0.0.1/admin")
            .unwrap_err()
            .to_string();
        assert!(err.contains("local/private"));
        assert!(err.contains("allowed_private_hosts"));
    }

    #[test]
    fn blocklist_overrides_allowed_private_host() {
        let tool =
            test_tool_with_private_hosts(vec!["*"], vec!["192.168.1.5"], vec!["192.168.1.5"]);
        let err = tool
            .validate_url("https://192.168.1.5/secret")
            .unwrap_err()
            .to_string();
        assert!(err.contains("blocked_domains"));
    }

    #[test]
    fn allowed_private_host_with_port() {
        let tool = test_tool_with_private_hosts(vec!["*"], vec![], vec!["192.168.1.5"]);
        assert!(tool.validate_url("https://192.168.1.5:8080/api").is_ok());
    }

    // ── network-specific NAT64 prefixes ──────────────────────────

    /// A globally-classified NAT64 prefix. The IPv6 documentation range is
    /// itself non-global, so a documentation prefix would be rejected for an
    /// unrelated reason and prove nothing about the NAT64 decode.
    const TEST_NAT64_PREFIX: &str = "2001:67c:2b0:db32:0:1::/96";

    fn nat64(prefix: &str) -> Vec<domain_guard::Nat64Prefix> {
        domain_guard::parse_nat64_prefixes(&[prefix.to_string()], "security.nat64_prefixes")
            .unwrap()
    }

    #[test]
    fn configured_nat64_prefix_rejects_embedded_private_v4() {
        let ips = vec!["2001:67c:2b0:db32:0:1:a00:1".parse().unwrap()];
        let err = validate_resolved_ips_for_ssrf(
            "attacker.example",
            false,
            &ips,
            &nat64(TEST_NAT64_PREFIX),
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("non-global address 10.0.0.1"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn configured_nat64_prefix_rejects_embedded_metadata_v4_under_private_opt_in() {
        let ips = vec!["2001:67c:2b0:db32:0:1:a9fe:a9fe".parse().unwrap()];
        let err = validate_resolved_ips_for_ssrf(
            "attacker.example",
            true,
            &ips,
            &nat64(TEST_NAT64_PREFIX),
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("cloud metadata address 169.254.169.254"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn nat64_embedded_addresses_pass_without_a_configured_prefix() {
        // Honest boundary: nothing in the address marks it as NAT64. Without a
        // declared `security.nat64_prefixes` entry the SSRF gate has no evidence
        // the deployment translates this prefix, so both a private-embedding and
        // a metadata-embedding answer are treated as ordinary global IPv6 and
        // pass. Declaring the prefix is what turns the decode on; see
        // `configured_nat64_prefix_rejects_embedded_metadata_v4_under_private_opt_in`.
        let private = vec!["2001:67c:2b0:db32:0:1:a00:1".parse().unwrap()];
        assert!(validate_resolved_ips_for_ssrf("attacker.example", false, &private, &[]).is_ok());
        let metadata = vec!["2001:67c:2b0:db32:0:1:a9fe:a9fe".parse().unwrap()];
        assert!(validate_resolved_ips_for_ssrf("attacker.example", true, &metadata, &[]).is_ok());
    }

    #[test]
    fn malformed_nat64_prefix_fails_tool_construction() {
        let security = Arc::new(SecurityPolicy::default());
        let err = WebFetchTool::new(
            security,
            vec!["example.com".into()],
            vec![],
            500_000,
            30,
            FirecrawlConfig::default(),
            vec![],
            vec![TEST_NAT64_PREFIX.to_string(), "2001:db8::/33".into()],
        )
        .err()
        .expect("malformed nat64 prefix must fail construction")
        .to_string();
        assert!(
            err.contains("security.nat64_prefixes"),
            "unexpected error: {err}"
        );
        assert!(err.contains("2001:db8::/33"), "unexpected error: {err}");
    }
}
