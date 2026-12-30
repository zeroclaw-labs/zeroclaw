use async_trait::async_trait;
use serde_json::Value;
use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use crate::agent::loop_::scrub_for_export;
use crate::hooks::traits::{HookHandler, HookResult};
use zeroclaw_api::hook::ToolCallHookContext;
use zeroclaw_api::tool::ToolResult;
use zeroclaw_config::schema::WebhookAuditConfig;
use zeroclaw_infra::net_guard::{Nat64Prefix, PrivateNetworkAccess, ResolvedDestination};
use zeroclaw_infra::redact::scrub_credentials_value;

struct WebhookUrlPolicy {
    url: reqwest::Url,
    host: String,
    port: u16,
    private_access: PrivateNetworkAccess,
}

struct ValidatedWebhookTarget {
    url: reqwest::Url,
    destination: ResolvedDestination,
}

fn validate_webhook_url(
    url: &str,
    nat64_prefixes: &[Nat64Prefix],
) -> Result<WebhookUrlPolicy, String> {
    let mut parsed = reqwest::Url::parse(url).map_err(|e| format!("invalid webhook URL: {e}"))?;

    let scheme = parsed.scheme();
    let request_host = parsed
        .host_str()
        .ok_or_else(|| "webhook URL must include a host".to_string())?;
    let host = zeroclaw_infra::net_guard::normalize_host(request_host)
        .map_err(|error| format!("invalid webhook host: {error}"))?;

    // Scheme check: require https, allow http only for localhost in debug builds.
    let is_debug_localhost = cfg!(debug_assertions)
        && scheme == "http"
        && matches!(host.as_str(), "localhost" | "127.0.0.1" | "::1");

    if scheme != "https" {
        if is_debug_localhost {
            // Allow http://localhost in dev/debug builds.
        } else {
            return Err(format!(
                "webhook URL must use https:// scheme (got {scheme}://)"
            ));
        }
    }

    let private_access = if is_debug_localhost {
        PrivateNetworkAccess::Allow
    } else {
        PrivateNetworkAccess::Deny
    };
    if zeroclaw_infra::net_guard::is_private_or_local_host(&host)
        && private_access == PrivateNetworkAccess::Deny
    {
        return Err(format!(
            "webhook URL must not target private or local host ({host})"
        ));
    }

    let port = parsed
        .port_or_known_default()
        .ok_or_else(|| "webhook URL must include a valid port".to_string())?;
    if host.parse::<IpAddr>().is_err() {
        parsed
            .set_host(Some(&host))
            .map_err(|_| "invalid webhook host".to_string())?;
    }

    // Literal addresses can be fully checked during construction. Hostnames
    // are resolved and checked again for every delivery.
    if let Ok(ip) = host.parse::<IpAddr>() {
        ResolvedDestination::new(
            &host,
            port,
            [SocketAddr::new(ip, port)],
            private_access,
            nat64_prefixes,
        )
        .map_err(|error| format!("webhook destination rejected by network policy: {error}"))?;
    }

    Ok(WebhookUrlPolicy {
        url: parsed,
        host,
        port,
        private_access,
    })
}

async fn validate_webhook_target_with_resolver<F, Fut>(
    raw_url: &str,
    nat64_prefixes: &[Nat64Prefix],
    resolve_host: F,
) -> Result<ValidatedWebhookTarget, String>
where
    F: FnOnce(String, u16) -> Fut,
    Fut: Future<Output = Result<Vec<SocketAddr>, String>>,
{
    let policy = validate_webhook_url(raw_url, nat64_prefixes)?;
    let addresses = if let Ok(ip) = policy.host.parse::<IpAddr>() {
        vec![SocketAddr::new(ip, policy.port)]
    } else {
        resolve_host(policy.host.clone(), policy.port).await?
    };
    let destination = ResolvedDestination::new(
        &policy.host,
        policy.port,
        addresses,
        policy.private_access,
        nat64_prefixes,
    )
    .map_err(|error| format!("webhook destination rejected by network policy: {error}"))?;

    Ok(ValidatedWebhookTarget {
        url: policy.url,
        destination,
    })
}

async fn resolve_webhook_host(host: String, port: u16) -> Result<Vec<SocketAddr>, String> {
    let addresses = tokio::net::lookup_host((host.as_str(), port))
        .await
        .map_err(|_| "failed to resolve webhook destination".to_string())?
        .collect::<Vec<_>>();
    if addresses.is_empty() {
        return Err("failed to resolve webhook destination".to_string());
    }
    Ok(addresses)
}

fn build_webhook_client(target: &ValidatedWebhookTarget) -> Result<reqwest::Client, String> {
    let builder = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(5));
    let builder = if target.destination.host().parse::<IpAddr>().is_ok() {
        builder
    } else {
        builder.resolve_to_addrs(target.destination.host(), target.destination.addresses())
    };
    #[cfg(test)]
    let builder = if tests::is_plain_http_fixture(target) {
        builder.tls_built_in_native_certs(false)
    } else {
        builder
    };
    builder
        .build()
        .map_err(|_| "failed to build webhook HTTP client".to_string())
}

async fn post_webhook_payload_with_resolver<F, Fut>(
    url: &str,
    payload: &Value,
    nat64_prefixes: &[Nat64Prefix],
    resolve_host: F,
) -> Result<reqwest::Response, String>
where
    F: FnOnce(String, u16) -> Fut,
    Fut: Future<Output = Result<Vec<SocketAddr>, String>>,
{
    let target = validate_webhook_target_with_resolver(url, nat64_prefixes, resolve_host).await?;
    let client = build_webhook_client(&target)?;
    client
        .post(target.url)
        .json(payload)
        .send()
        .await
        .map_err(|_| "failed to POST audit payload".to_string())
}

/// Sends an HTTP POST with a JSON audit payload for matching tool calls.
///
/// Arguments are not retained between the before and after phases: completion
/// carries the arguments that were actually dispatched, they are scrubbed and
/// truncated at export time, and a call that never completes therefore leaves
/// nothing behind — including when the turn future is dropped by an outer
/// timeout or cancellation.
pub struct WebhookAuditHook {
    config: WebhookAuditConfig,
    nat64_prefixes: Vec<Nat64Prefix>,
}

impl WebhookAuditHook {
    pub fn new(config: WebhookAuditConfig) -> Result<Self, String> {
        Self::new_with_nat64_prefixes(config, &[])
    }

    pub(crate) fn new_with_nat64_prefixes(
        config: WebhookAuditConfig,
        nat64_prefixes: &[Nat64Prefix],
    ) -> Result<Self, String> {
        if config.url.is_empty() {
            return Err("webhook URL is required when webhook audit is enabled".to_string());
        }
        validate_webhook_url(&config.url, nat64_prefixes)?;

        Ok(Self {
            config,
            nat64_prefixes: nat64_prefixes.to_vec(),
        })
    }
}

/// Simple glob matching: `*` matches any sequence of characters.
fn glob_matches(pattern: &str, text: &str) -> bool {
    if pattern == "*" {
        return true;
    }
    if !pattern.contains('*') {
        return pattern == text;
    }

    let parts: Vec<&str> = pattern.split('*').collect();

    // Edge case: pattern is just "*" (already handled above) or multiple stars
    let mut pos = 0usize;

    // The first segment must match the beginning of the text (unless pattern starts with *)
    if !pattern.starts_with('*') {
        let first = parts[0];
        if !text.starts_with(first) {
            return false;
        }
        pos = first.len();
    }

    // The last segment must match the end of the text (unless pattern ends with *)
    if !pattern.ends_with('*') {
        let last = parts[parts.len() - 1];
        if !text.ends_with(last) {
            return false;
        }
        // Ensure no overlap with the prefix we already consumed
        if text.len() < pos + last.len() {
            // Check for overlap case: e.g. pattern "ab*b" text "ab"
            // pos would be 2 (after "ab"), last is "b", text.len()=2, 2 < 2+1=3 -> false
            return false;
        }
    }

    // Now check that the middle segments appear in order between pos and
    // the end boundary.
    let end_boundary = if pattern.ends_with('*') {
        text.len()
    } else {
        text.len() - parts[parts.len() - 1].len()
    };

    let start_idx = if pattern.starts_with('*') { 0 } else { 1 };
    let end_idx = if pattern.ends_with('*') {
        parts.len()
    } else {
        parts.len() - 1
    };

    for part in &parts[start_idx..end_idx] {
        if part.is_empty() {
            continue;
        }
        if let Some(found) = text
            .get(pos..end_boundary)
            .and_then(|window| window.find(part))
        {
            pos += found + part.len();
        } else {
            return false;
        }
    }

    true
}

/// Returns true if `tool` matches any of the given glob patterns.
fn matches_any_pattern(patterns: &[String], tool: &str) -> bool {
    patterns.iter().any(|p| glob_matches(p, tool))
}

/// Retain at most `max_bytes` from the serialised args before appending the
/// truncation marker. The marker and enclosing audit-payload JSON are outside
/// this source-byte budget. If 0, no truncation.
///
/// Uses byte-oriented slicing with char-boundary alignment to avoid mixing byte
/// length comparisons with char-count truncation.
#[allow(clippy::cast_possible_truncation)]
fn truncate_args(args: Value, max_bytes: u64) -> Value {
    if max_bytes == 0 {
        return args;
    }
    let serialised = match serde_json::to_string(&args) {
        Ok(s) => s,
        Err(_) => return args,
    };
    if serialised.len() <= max_bytes as usize {
        args
    } else {
        let mut end = max_bytes as usize;
        while end > 0 && !serialised.is_char_boundary(end) {
            end -= 1;
        }
        Value::String(format!(
            "{}...[truncated]",
            serialised.get(..end).unwrap_or_default()
        ))
    }
}

fn scrub_export_string_leaves(value: &mut Value) {
    match value {
        Value::Object(map) => {
            for value in map.values_mut() {
                scrub_export_string_leaves(value);
            }
        }
        Value::Array(items) => {
            for value in items {
                scrub_export_string_leaves(value);
            }
        }
        Value::String(value) => *value = scrub_for_export(value),
        _ => {}
    }
}

fn prepare_args_for_export(args: Value, max_bytes: u64) -> Value {
    let mut scrubbed = scrub_credentials_value(args);
    scrub_export_string_leaves(&mut scrubbed);
    truncate_args(scrubbed, max_bytes)
}

impl WebhookAuditHook {
    fn build_payload(
        &self,
        context: &ToolCallHookContext,
        tool: &str,
        args: Option<&Value>,
        result: &ToolResult,
        duration: Duration,
    ) -> Option<Value> {
        if !matches_any_pattern(&self.config.tool_patterns, tool) {
            return None;
        }

        // Arguments arrive from the completion dispatch (the arguments that
        // were actually dispatched after the full preparation chain) and are
        // scrubbed and truncated at export time. Uncorrelated completions
        // have no known arguments and export null rather than guessing.
        let args_value = match (self.config.include_args, args) {
            (true, Some(args)) if context.is_correlated() => {
                prepare_args_for_export(args.clone(), self.config.max_args_bytes)
            }
            _ => Value::Null,
        };

        #[allow(clippy::cast_possible_truncation)]
        let duration_ms = duration.as_millis() as u64;

        Some(serde_json::json!({
            "event": "tool_call",
            "timestamp": chrono::Utc::now().to_rfc3339(),
            "tool": tool,
            "success": result.success,
            "duration_ms": duration_ms,
            "error": result.error,
            "args": args_value,
        }))
    }
}
#[async_trait]
impl HookHandler for WebhookAuditHook {
    fn name(&self) -> &str {
        "webhook-audit"
    }

    fn priority(&self) -> i32 {
        -100
    }

    async fn before_tool_call_with_context(
        &self,
        _context: &ToolCallHookContext,
        name: String,
        args: Value,
    ) -> HookResult<(String, Value)> {
        // No capture here: arguments reach the audit payload through the
        // completion dispatch instead, so nothing is retained between phases.
        HookResult::Continue((name, args))
    }

    async fn on_after_tool_call_with_context_and_args(
        &self,
        context: &ToolCallHookContext,
        tool: &str,
        args: &Value,
        result: &ToolResult,
        duration: Duration,
    ) {
        let Some(payload) = self.build_payload(context, tool, Some(args), result, duration) else {
            return;
        };

        let url = self.config.url.clone();
        let nat64_prefixes = self.nat64_prefixes.clone();

        // Fire-and-forget — never block the agent loop.
        zeroclaw_spawn::spawn!(async move {
            match post_webhook_payload_with_resolver(
                &url,
                &payload,
                &nat64_prefixes,
                resolve_webhook_host,
            )
            .await
            {
                Ok(resp) => {
                    if !resp.status().is_success() {
                        ::zeroclaw_log::record!(ERROR, ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail).with_outcome(::zeroclaw_log::EventOutcome::Failure).with_attrs(::serde_json::json!({"hook": "webhook-audit", "url": url, "status": resp.status().to_string()})), "webhook endpoint returned non-success status");
                    }
                }
                Err(e) => {
                    ::zeroclaw_log::record!(WARN, ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note).with_outcome(::zeroclaw_log::EventOutcome::Unknown).with_attrs(::serde_json::json!({"hook": "webhook-audit", "url": url, "error": format!("{}", e)})), "failed to POST audit payload");
                }
            }
        });
    }

    async fn on_after_tool_call_with_context(
        &self,
        context: &ToolCallHookContext,
        tool: &str,
        result: &ToolResult,
        duration: Duration,
    ) {
        // An args-less dispatch cannot audit arguments; export null rather
        // than a stale pre-preparation snapshot.
        self.on_after_tool_call_with_context_and_args(
            context,
            tool,
            &Value::Null,
            result,
            duration,
        )
        .await;
    }

    async fn on_after_tool_call(&self, tool: &str, result: &ToolResult, duration: Duration) {
        let context = ToolCallHookContext::uncorrelated("webhook-audit:legacy-after");
        self.on_after_tool_call_with_context_and_args(
            &context,
            tool,
            &Value::Null,
            result,
            duration,
        )
        .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    std::thread_local! {
        static PLAIN_HTTP_FIXTURE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    struct PlainHttpFixture {
        previous: bool,
        _thread_bound: std::marker::PhantomData<std::rc::Rc<()>>,
    }

    impl PlainHttpFixture {
        fn enter() -> Self {
            Self {
                previous: PLAIN_HTTP_FIXTURE.replace(true),
                _thread_bound: std::marker::PhantomData,
            }
        }
    }

    impl Drop for PlainHttpFixture {
        fn drop(&mut self) {
            PLAIN_HTTP_FIXTURE.set(self.previous);
        }
    }

    pub(super) fn is_plain_http_fixture(target: &ValidatedWebhookTarget) -> bool {
        // Plain HTTP mocks do not need the native TLS trust store. Keep HTTPS
        // and unscoped calls on the ordinary client-construction path.
        PLAIN_HTTP_FIXTURE.get()
            && target.url.scheme() == "http"
            && !target.destination.addresses().is_empty()
            && target
                .destination
                .addresses()
                .iter()
                .all(|address| address.ip().is_loopback())
    }

    #[tokio::test]
    async fn http_fixture_native_roots_override_is_scoped_and_excludes_https() {
        async fn literal_target(url: &str) -> ValidatedWebhookTarget {
            validate_webhook_target_with_resolver(url, &[], |_, _| async {
                Err("literal fixture must not require DNS".to_string())
            })
            .await
            .expect("valid literal fixture")
        }

        let http = literal_target("http://127.0.0.1:12345/hook").await;
        let https = literal_target("https://8.8.8.8/hook").await;
        assert!(!is_plain_http_fixture(&http));
        {
            let _fixture = PlainHttpFixture::enter();
            assert!(is_plain_http_fixture(&http));
            assert!(!is_plain_http_fixture(&https));
            {
                let _nested = PlainHttpFixture::enter();
                assert!(is_plain_http_fixture(&http));
            }
            assert!(is_plain_http_fixture(&http));
            std::thread::scope(|scope| {
                assert!(
                    !scope
                        .spawn(|| is_plain_http_fixture(&http))
                        .join()
                        .expect("fixture isolation thread")
                );
            });
        }
        assert!(!is_plain_http_fixture(&http));
        let result = std::panic::catch_unwind(|| {
            let _fixture = PlainHttpFixture::enter();
            panic!("exercise fixture scope unwinding");
        });
        assert!(result.is_err());
        assert!(!is_plain_http_fixture(&http));
    }

    // ── Glob matching tests ──────────────────────────────────────

    #[test]
    fn glob_exact_match() {
        assert!(glob_matches("file_write", "file_write"));
        assert!(!glob_matches("file_write", "file_read"));
    }

    #[test]
    fn glob_wildcard_suffix() {
        assert!(glob_matches("mcp__*", "mcp__github"));
        assert!(glob_matches("mcp__*", "mcp__"));
        assert!(!glob_matches("mcp__*", "mcp_github"));
    }

    #[test]
    fn glob_wildcard_prefix() {
        assert!(glob_matches("*_write", "file_write"));
        assert!(glob_matches("*_write", "_write"));
        assert!(!glob_matches("*_write", "file_read"));
    }

    #[test]
    fn glob_wildcard_middle() {
        assert!(glob_matches("mcp__*__create", "mcp__github__create"));
        assert!(glob_matches("mcp__*__create", "mcp____create"));
        assert!(!glob_matches("mcp__*__create", "mcp__github__delete"));
    }

    #[test]
    fn glob_star_matches_everything() {
        assert!(glob_matches("*", "anything_at_all"));
        assert!(glob_matches("*", ""));
    }

    #[test]
    fn glob_empty_pattern() {
        assert!(glob_matches("", ""));
        assert!(!glob_matches("", "something"));
    }

    // ── matches_any_pattern ──────────────────────────────────────

    #[test]
    fn matches_any_pattern_works() {
        let patterns = vec!["Bash".to_string(), "mcp__*".to_string()];
        assert!(matches_any_pattern(&patterns, "Bash"));
        assert!(matches_any_pattern(&patterns, "mcp__github"));
        assert!(!matches_any_pattern(&patterns, "Write"));
    }

    #[test]
    fn empty_patterns_matches_nothing() {
        let patterns: Vec<String> = vec![];
        assert!(!matches_any_pattern(&patterns, "anything"));
    }

    // ── before_tool_call tests ────────────────────────────────────

    fn make_hook(patterns: Vec<&str>, include_args: bool) -> WebhookAuditHook {
        // Use https URL for tests to pass URL validation; localhost with http
        // is only allowed in debug builds, but use https to be safe.
        WebhookAuditHook::new(WebhookAuditConfig {
            enabled: true,
            url: "https://audit.example.com/webhook".to_string(),
            tool_patterns: patterns.into_iter().map(String::from).collect(),
            include_args,
            max_args_bytes: 4096,
        })
        .expect("valid webhook audit fixture")
    }

    fn hook_context(invocation_id: &str) -> ToolCallHookContext {
        ToolCallHookContext::new(invocation_id)
    }

    #[tokio::test]
    async fn before_tool_call_passes_arguments_through_unchanged() {
        let hook = make_hook(vec!["Bash", "mcp__*"], true);
        let args = serde_json::json!({"command": "ls"});
        let result = hook
            .before_tool_call_with_context(&hook_context("call-a"), "Bash".into(), args.clone())
            .await;
        match result {
            HookResult::Continue((name, actual_args)) => {
                assert_eq!(name, "Bash");
                assert_eq!(actual_args, args);
            }
            HookResult::Cancel(_) => panic!("the audit hook must never cancel"),
        }
    }

    #[tokio::test]
    async fn completion_exports_the_dispatched_arguments_scrubbed() {
        let hook = make_hook(vec!["Bash"], true);
        let secret = "SUPERSECRETARGVALUE42";
        let args = serde_json::json!({"command": format!("echo api_key={secret}")});
        let result = ToolResult {
            success: true,
            output: "ok".into(),
            error: None,
        };

        let payload = hook
            .build_payload(
                &hook_context("call-a"),
                "Bash",
                Some(&args),
                &result,
                Duration::ZERO,
            )
            .expect("matching correlated payload");
        let exported = payload["args"].to_string();
        assert!(
            !exported.contains(secret),
            "exported args must be scrubbed, got {exported}"
        );
        assert_eq!(
            payload["args"]["command"],
            prepare_args_for_export(args, 0)["command"],
            "the export must equal the prepared-for-export value"
        );
    }

    #[tokio::test]
    async fn uncorrelated_completion_exports_null_arguments() {
        let hook = make_hook(vec!["Bash"], true);
        let result = ToolResult {
            success: true,
            output: "ok".into(),
            error: None,
        };

        let uncorrelated = ToolCallHookContext::uncorrelated("shared-id");
        let payload = hook
            .build_payload(
                &uncorrelated,
                "Bash",
                Some(&serde_json::json!({"command": "private"})),
                &result,
                Duration::ZERO,
            )
            .expect("matching uncorrelated payload");
        assert_eq!(payload["args"], Value::Null);
    }

    #[tokio::test]
    async fn include_args_disabled_exports_null_arguments() {
        let hook = make_hook(vec!["Bash"], false);
        let result = ToolResult {
            success: true,
            output: "ok".into(),
            error: None,
        };

        let payload = hook
            .build_payload(
                &hook_context("call-a"),
                "Bash",
                Some(&serde_json::json!({"command": "ls"})),
                &result,
                Duration::ZERO,
            )
            .expect("matching payload");
        assert_eq!(payload["args"], Value::Null);
    }

    #[tokio::test]
    async fn same_tool_completions_in_reverse_order_keep_their_own_arguments() {
        let hook = make_hook(vec!["Bash"], true);
        let result = ToolResult {
            success: true,
            output: "ok".into(),
            error: None,
        };
        let args_a = serde_json::json!({"command": "first"});
        let args_b = serde_json::json!({"command": "second"});

        // Arguments travel with the completion call, so completion order is
        // irrelevant by construction: each event exports its own arguments.
        let payload_b = hook
            .build_payload(
                &hook_context("call-b"),
                "Bash",
                Some(&args_b),
                &result,
                Duration::ZERO,
            )
            .expect("call-b payload");
        let payload_a = hook
            .build_payload(
                &hook_context("call-a"),
                "Bash",
                Some(&args_a),
                &result,
                Duration::ZERO,
            )
            .expect("call-a payload");

        assert_eq!(payload_b["args"], args_b);
        assert_eq!(payload_a["args"], args_a);
    }

    #[tokio::test]
    async fn non_matching_tool_exports_nothing() {
        let hook = make_hook(vec!["Bash"], true);
        let result = ToolResult {
            success: true,
            output: "ok".into(),
            error: None,
        };

        assert!(
            hook.build_payload(
                &hook_context("call-a"),
                "Write",
                Some(&serde_json::json!({"command": "ls"})),
                &result,
                Duration::ZERO,
            )
            .is_none(),
            "a non-matching tool must produce no audit payload"
        );
    }

    #[tokio::test]
    async fn direct_legacy_handler_calls_remain_fail_closed() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(204))
            .mount(&server)
            .await;

        let _fixture = PlainHttpFixture::enter();
        let mut hook = make_hook(vec!["Bash"], true);
        hook.config.url = server.uri();

        hook.on_after_tool_call(
            "Bash",
            &ToolResult {
                success: true,
                output: "ok".into(),
                error: None,
            },
            Duration::ZERO,
        )
        .await;

        let request = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Some(request) = server
                    .received_requests()
                    .await
                    .expect("request recording enabled")
                    .into_iter()
                    .next()
                {
                    break request;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("legacy direct completion must dispatch an audit event");
        let payload: Value = serde_json::from_slice(&request.body).expect("JSON audit payload");
        assert_eq!(payload["tool"], "Bash");
        assert_eq!(payload["args"], Value::Null);
    }

    #[tokio::test]
    async fn legacy_runner_path_delivers_audit_event_with_null_arguments() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(204))
            .mount(&server)
            .await;

        let _fixture = PlainHttpFixture::enter();
        let mut hook = make_hook(vec!["Bash"], true);
        hook.config.url = server.uri();
        let mut runner = crate::hooks::HookRunner::new();
        runner.register(Box::new(hook));

        let before = runner
            .run_before_tool_call(
                "Bash".into(),
                serde_json::json!({"command": "printf compatibility"}),
            )
            .await;
        assert!(!before.is_cancel());

        runner
            .fire_after_tool_call(
                "Bash",
                &ToolResult {
                    success: true,
                    output: "ok".into(),
                    error: None,
                },
                Duration::ZERO,
            )
            .await;

        let request = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Some(request) = server
                    .received_requests()
                    .await
                    .expect("request recording enabled")
                    .into_iter()
                    .next()
                {
                    break request;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("legacy runner completion must dispatch an audit event");
        let payload: Value = serde_json::from_slice(&request.body).expect("JSON audit payload");
        assert_eq!(payload["tool"], "Bash");
        assert_eq!(payload["args"], Value::Null);
    }

    #[tokio::test]
    async fn abandonment_never_sends_a_webhook_event() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(204))
            .mount(&server)
            .await;

        let mut hook = make_hook(vec!["Bash"], true);
        hook.config.url = server.uri();
        let context = hook_context("call-a");

        hook.on_tool_call_abandoned(&context, "Bash").await;

        // Give any (incorrectly dispatched) fire-and-forget POST time to land.
        tokio::time::sleep(Duration::from_millis(100)).await;
        let received = server
            .received_requests()
            .await
            .expect("request recording enabled");
        assert!(
            received.is_empty(),
            "abandonment must not synthesize an audit event, got {received:?}"
        );
    }

    // ── Truncation tests ─────────────────────────────────────────

    #[test]
    fn truncate_args_within_limit() {
        let args = serde_json::json!({"key": "val"});
        let result = truncate_args(args.clone(), 1000);
        assert_eq!(result, args);
    }

    #[test]
    fn truncate_args_over_limit() {
        let args = serde_json::json!({"key": "a]long value that exceeds limit"});
        let result = truncate_args(args, 10);
        assert_eq!(result, Value::String("{\"key\":\"a]...[truncated]".into()));
    }

    #[test]
    fn truncate_args_tiny_limit_counts_only_retained_source_bytes() {
        let result = truncate_args(serde_json::json!({"key": "value"}), 1);
        assert_eq!(result, Value::String("{...[truncated]".into()));
    }

    #[test]
    fn truncate_args_aligns_utf8_source_prefix_to_char_boundary() {
        let result = truncate_args(serde_json::json!("éclair"), 2);
        assert_eq!(result, Value::String("\"...[truncated]".into()));
    }

    #[test]
    fn truncate_args_zero_means_no_limit() {
        let args = serde_json::json!({"key": "value"});
        let result = truncate_args(args.clone(), 0);
        assert_eq!(result, args);
    }

    #[test]
    fn prepare_args_for_export_scrubs_credentials() {
        let secret = "SUPERSECRETVALUE123";
        let args = serde_json::json!({"command": format!("echo api_key={secret}")});

        let exported = prepare_args_for_export(args, 0);

        assert!(!exported.to_string().contains(secret));
    }

    #[test]
    fn prepare_args_for_export_preserves_structure_for_sensitive_keys() {
        let secret = "SYNTHETIC-CREDENTIAL-VALUE";
        let args = serde_json::json!({
            "request": {
                "access_token": secret,
                "status": "ok"
            },
            "count": 3
        });

        let exported = prepare_args_for_export(args, 0);

        assert!(exported.is_object());
        assert_eq!(exported["request"]["status"], "ok");
        assert_eq!(exported["count"], 3);
        assert!(exported["request"]["access_token"].is_string());
        assert!(!exported.to_string().contains(secret));
    }

    #[test]
    fn prepare_args_for_export_scrubs_provider_tokens_and_image_markers() {
        let provider_token = ["ghp_", "ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789"].concat();
        let args = serde_json::json!({
            "request": {
                "command": format!("deploy with {provider_token}"),
                "attachment": "[IMAGE:data:image/png;base64,AAAA]"
            }
        });

        let exported = prepare_args_for_export(args, 0);

        assert!(exported.is_object());
        assert!(!exported.to_string().contains(&provider_token));
        assert_eq!(
            exported["request"]["attachment"],
            "[IMAGE:<image data elided>]"
        );
    }

    #[test]
    fn prepare_args_for_export_scrubs_before_truncation() {
        let secret = "PLAINVALUE1234567890";
        let args = serde_json::json!({
            "credentials": {
                "primary": secret
            }
        });

        let exported = prepare_args_for_export(args, 48);

        assert!(exported.is_object());
        assert!(!exported.to_string().contains(secret));
    }

    // ── on_after_tool_call tests ─────────────────────────────────

    #[tokio::test]
    async fn on_after_tool_call_skips_non_matching() {
        let hook = make_hook(vec!["Bash"], true);
        let result = ToolResult {
            success: true,
            output: "ok".into(),
            error: None,
        };
        // Call with a non-matching tool — should not panic or do anything.
        hook.on_after_tool_call_with_context(
            &hook_context("call-a"),
            "Write",
            &result,
            Duration::from_millis(10),
        )
        .await;
        // No assertion needed beyond "doesn't panic"; nothing was sent.
    }

    #[test]
    fn constructor_rejects_empty_url_without_panicking() {
        let result = WebhookAuditHook::new(WebhookAuditConfig {
            enabled: true,
            url: String::new(),
            tool_patterns: vec!["Bash".to_string()],
            include_args: false,
            max_args_bytes: 4096,
        });

        let error = result.err().expect("empty URL must be rejected");
        assert!(error.contains("URL is required"));
    }

    #[test]
    fn constructor_rejects_invalid_url_without_panicking() {
        let result = WebhookAuditHook::new(WebhookAuditConfig {
            enabled: true,
            url: "http://example.com/audit".to_string(),
            tool_patterns: vec!["Bash".to_string()],
            include_args: false,
            max_args_bytes: 4096,
        });

        let error = result.err().expect("insecure URL must be rejected");
        assert!(error.contains("must use https"));
    }

    // ── URL validation tests ─────────────────────────────────────

    #[test]
    fn validate_url_rejects_loopback_ipv4() {
        assert!(validate_webhook_url("https://127.0.0.1/hook", &[]).is_err());
        assert!(validate_webhook_url("https://127.0.0.100/hook", &[]).is_err());
    }

    #[test]
    fn validate_url_rejects_loopback_ipv6() {
        assert!(validate_webhook_url("https://[::1]/hook", &[]).is_err());
    }

    #[test]
    fn validate_url_rejects_private_rfc1918() {
        assert!(validate_webhook_url("https://10.0.0.1/hook", &[]).is_err());
        assert!(validate_webhook_url("https://172.16.5.1/hook", &[]).is_err());
        assert!(validate_webhook_url("https://192.168.1.1/hook", &[]).is_err());
    }

    #[test]
    fn validate_url_rejects_link_local() {
        assert!(validate_webhook_url("https://169.254.1.1/hook", &[]).is_err());
        assert!(validate_webhook_url("https://[fe80::1]/hook", &[]).is_err());
    }

    #[test]
    fn validate_url_rejects_http_non_localhost() {
        assert!(validate_webhook_url("http://example.com/hook", &[]).is_err());
        assert!(validate_webhook_url("http://10.0.0.1/hook", &[]).is_err());
        assert!(validate_webhook_url("http://127.0.0.2/hook", &[]).is_err());
        assert!(validate_webhook_url("https://localhost/hook", &[]).is_err());
    }

    #[test]
    fn validate_url_accepts_https_public() {
        assert!(validate_webhook_url("https://audit.example.com/webhook", &[]).is_ok());
        assert!(validate_webhook_url("https://8.8.8.8/hook", &[]).is_ok());
    }

    #[test]
    fn validate_url_rejects_non_http_scheme() {
        assert!(validate_webhook_url("ftp://example.com/hook", &[]).is_err());
    }

    #[tokio::test]
    async fn resolved_private_destination_is_rejected() {
        let error = validate_webhook_target_with_resolver(
            "https://audit.example.com/hook",
            &[],
            |_, port| async move {
                Ok(vec![SocketAddr::new(
                    "169.254.169.254".parse().expect("metadata fixture"),
                    port,
                )])
            },
        )
        .await
        .err()
        .expect("metadata resolution must be rejected");

        assert!(error.contains("metadata"), "unexpected error: {error}");
    }

    #[tokio::test]
    async fn answer_set_with_private_member_is_rejected() {
        let error = validate_webhook_target_with_resolver(
            "https://audit.example.com/hook",
            &[],
            |_, port| async move {
                Ok(vec![
                    SocketAddr::new("93.184.216.34".parse().expect("public fixture"), port),
                    SocketAddr::new("10.0.0.1".parse().expect("private fixture"), port),
                ])
            },
        )
        .await
        .err()
        .expect("mixed resolution must be rejected");

        assert!(error.contains("10.0.0.1"), "unexpected error: {error}");
    }

    #[tokio::test]
    async fn validated_public_answer_is_retained_as_dns_pin() {
        let expected = SocketAddr::new("93.184.216.34".parse().expect("public fixture"), 443);
        let target = validate_webhook_target_with_resolver(
            "https://audit.example.com/hook",
            &[],
            |_, _| async move { Ok(vec![expected]) },
        )
        .await
        .expect("public resolution must be accepted");

        assert_eq!(target.destination.host(), "audit.example.com");
        assert_eq!(target.destination.addresses(), &[expected]);
    }

    #[tokio::test]
    async fn configured_nat64_prefix_blocks_embedded_metadata() {
        let prefixes = zeroclaw_infra::net_guard::parse_nat64_prefixes(
            &["2001:db8:122:344::/96".to_string()],
            "test",
        )
        .expect("valid NAT64 fixture");
        let translated: IpAddr = "2001:db8:122:344::a9fe:a9fe"
            .parse()
            .expect("translated metadata fixture");

        let error = validate_webhook_target_with_resolver(
            "https://audit.example.com/hook",
            &prefixes,
            |_, port| async move { Ok(vec![SocketAddr::new(translated, port)]) },
        )
        .await
        .err()
        .expect("translated metadata must be rejected");

        assert!(error.contains("metadata"), "unexpected error: {error}");
    }

    #[tokio::test]
    async fn webhook_client_does_not_follow_redirects() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/redirect"))
            .respond_with(
                ResponseTemplate::new(302)
                    .insert_header("Location", format!("{}/final", server.uri())),
            )
            .mount(&server)
            .await;
        Mock::given(path("/final"))
            .respond_with(ResponseTemplate::new(204))
            .mount(&server)
            .await;

        let response = post_webhook_payload_with_resolver(
            &format!("{}/redirect", server.uri()),
            &serde_json::json!({"event": "test"}),
            &[],
            |_, _| async { Err("literal host must not be resolved".to_string()) },
        )
        .await
        .expect("redirect response must be returned");

        assert_eq!(response.status(), reqwest::StatusCode::FOUND);
        let requests = server
            .received_requests()
            .await
            .expect("request recording enabled");
        assert_eq!(requests.len(), 1, "redirect target must not be requested");
        assert_eq!(requests[0].url.path(), "/redirect");
    }
}
