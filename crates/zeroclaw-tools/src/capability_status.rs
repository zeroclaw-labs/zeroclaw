//! Read-only agent-facing capability readiness for the browser slice.
//!
//! Facts stay with their existing owners: `[browser]` configuration, the
//! target agent's effective tool policy, compile-time backend support, and
//! the browser implementation's bounded probes. This tool interprets those
//! facts for guidance. It does not persist readiness, grant invocation
//! authority, or treat `computer_use` as ordinary browser automation.

use crate::browser::{
    AgentBrowserProbe, BrowserBackendKind, browser_destination_lists_valid,
    probe_agent_browser_cli, rust_native_backend_available_async, rust_native_backend_compiled,
    rust_native_webdriver_url_valid,
};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use zeroclaw_api::tool::{Tool, ToolResult};
use zeroclaw_config::live::LiveConfigHandle;
use zeroclaw_config::policy::SecurityPolicy;
use zeroclaw_config::schema::{BrowserConfig, Config};

const CAPABILITY_BROWSER: &str = "browser";

/// Stable reason codes returned with the primary guidance state.
pub mod reason {
    pub const AUTOMATION_DISABLED: &str = "browser_automation_disabled";
    pub const REBUILD_REQUIRED: &str = "browser_registry_rebuild_required";
    pub const BACKEND_NOT_COMPILED: &str = "browser_backend_not_compiled";
    pub const BACKEND_INVALID: &str = "browser_backend_invalid";
    pub const AGENT_BROWSER_UNAVAILABLE: &str = "browser_agent_browser_unavailable";
    pub const NATIVE_WEBDRIVER_UNAVAILABLE: &str = "browser_native_webdriver_unavailable";
    pub const TOOL_EXCLUDED: &str = "browser_tool_excluded";
    pub const READ_ONLY: &str = "browser_read_only";
    pub const DESTINATION_LIST_INVALID: &str = "browser_destination_list_invalid";
    pub const NATIVE_WEBDRIVER_URL_INVALID: &str = "browser_native_webdriver_url_invalid";
    pub const BACKEND_AVAILABLE: &str = "browser_backend_available";
    pub const COMPUTER_USE_UNRESOLVED: &str = "computer_use_desktop_contract_unresolved";
    pub const PROBE_TIMED_OUT: &str = "browser_probe_timed_out";
    pub const TIMEOUT_INVALID: &str = "browser_timeout_invalid";
    pub const UNSUPPORTED_CAPABILITY: &str = "unsupported_capability";
}

/// Primary guidance states for the V1 browser query.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CapabilityReadinessState {
    Disabled,
    UnsupportedBuild,
    MissingConfiguration,
    DependencyUnavailable,
    PolicyBlocked,
    Available,
    Unknown,
}

impl CapabilityReadinessState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Disabled => "disabled",
            Self::UnsupportedBuild => "unsupported_build",
            Self::MissingConfiguration => "missing_configuration",
            Self::DependencyUnavailable => "dependency_unavailable",
            Self::PolicyBlocked => "policy_blocked",
            Self::Available => "available",
            Self::Unknown => "unknown",
        }
    }
}

/// Point-in-time readiness derived from current owners.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapabilityReadiness {
    pub capability: &'static str,
    pub state: CapabilityReadinessState,
    pub reason: &'static str,
    pub backend: Option<&'static str>,
    pub destination_policy_applies: bool,
}

/// On-demand view of the `[browser]` facts this query needs.
///
/// Compare the configuration used to build the native browser with the
/// latest publication. Neither view grants permission to probe.
#[derive(Debug, Clone, PartialEq, Eq)]
struct BrowserReadinessView {
    pub automation_enabled: bool,
    pub backend: String,
    pub timeout_secs: u64,
    pub native_headless: bool,
    pub native_webdriver_url: String,
    pub native_chrome_path: Option<String>,
    pub allowed_domains: Vec<String>,
    pub allowed_private_hosts: Vec<String>,
    pub browser_selected: bool,
}

impl BrowserReadinessView {
    /// Materialize the current `[browser]` facts and built-in selection.
    pub fn from_config(config: &Config) -> Self {
        Self::from_browser(&config.browser, config.tools.is_enabled("browser"))
    }

    /// Materialize one browser config plus the current built-in selection.
    pub fn from_browser(browser: &BrowserConfig, browser_selected: bool) -> Self {
        Self {
            automation_enabled: browser.automation_enabled,
            backend: browser.backend.clone(),
            timeout_secs: browser.timeout_secs,
            native_headless: browser.native_headless,
            native_webdriver_url: browser.native_webdriver_url.clone(),
            native_chrome_path: browser.native_chrome_path.clone(),
            allowed_domains: browser.allowed_domains.clone(),
            allowed_private_hosts: browser.allowed_private_hosts.clone(),
            browser_selected,
        }
    }
}

/// The browser inputs applied to this registry and its bounded descendants.
/// Only the live config owns publication. A changed publication cannot
/// retarget an installed browser, so it must not retarget its probes either.
#[derive(Clone)]
pub struct BrowserScope(Arc<BrowserScopeInner>);

struct BrowserScopeInner {
    applied: Arc<BrowserReadinessView>,
    live: Option<LiveConfigHandle>,
    parent: Option<BrowserScope>,
    withdrawn: AtomicBool,
}

impl BrowserScope {
    pub fn new(browser: &BrowserConfig, selected: bool, live: Option<LiveConfigHandle>) -> Self {
        Self(Arc::new(BrowserScopeInner {
            applied: Arc::new(BrowserReadinessView::from_browser(browser, selected)),
            live,
            parent: None,
            withdrawn: AtomicBool::new(false),
        }))
    }

    /// A child can lose the browser without changing its parent's status.
    pub fn bounded_child(&self) -> Self {
        Self(Arc::new(BrowserScopeInner {
            applied: Arc::clone(&self.0.applied),
            live: self.0.live.clone(),
            parent: Some(self.clone()),
            withdrawn: AtomicBool::new(false),
        }))
    }

    /// Sealing and subsequent narrowing can only remove execution authority.
    pub fn withdraw_browser(&self) {
        self.0.withdrawn.store(true, Ordering::Release);
    }

    fn allows_browser(&self) -> bool {
        !self.0.withdrawn.load(Ordering::Acquire)
            && self.0.parent.as_ref().is_none_or(Self::allows_browser)
    }
}

/// Read-only `capability_status` tool. V1 accepts only `browser`.
pub struct CapabilityStatusTool {
    security: Arc<SecurityPolicy>,
    scope: BrowserScope,
    /// Test-only override for the agent-browser binary path.
    agent_browser_bin: Option<std::path::PathBuf>,
}

impl CapabilityStatusTool {
    pub fn new(security: Arc<SecurityPolicy>, scope: BrowserScope) -> Self {
        Self {
            security,
            scope,
            agent_browser_bin: None,
        }
    }

    #[cfg(test)]
    fn set_agent_browser_bin_for_tests(&mut self, bin: std::path::PathBuf) {
        self.agent_browser_bin = Some(bin);
    }

    /// Derive browser readiness from current owners. Never grants access.
    pub async fn browser_readiness(&self) -> CapabilityReadiness {
        let settings = &self.scope.0.applied;
        self.check_backends(
            rust_native_backend_available_async(
                settings.native_headless,
                &settings.native_webdriver_url,
                settings.native_chrome_path.as_deref(),
            ),
            probe_agent_browser_cli(self.agent_browser_bin.as_deref()),
        )
        .await
    }

    /// Check the current publication and registry without holding a read
    /// guard across backend I/O.
    fn probe_blocker(&self) -> Option<CapabilityReadiness> {
        let applied = &*self.scope.0.applied;
        let published = self
            .scope
            .0
            .live
            .as_ref()
            .map(|live| BrowserReadinessView::from_config(&live.read()));
        let settings = published.as_ref().unwrap_or(applied);
        if !settings.automation_enabled {
            return Some(readiness(
                CapabilityReadinessState::Disabled,
                reason::AUTOMATION_DISABLED,
                None,
            ));
        }

        if !settings.browser_selected || !self.security.is_tool_allowed("browser") {
            return Some(readiness(
                CapabilityReadinessState::PolicyBlocked,
                reason::TOOL_EXCLUDED,
                None,
            ));
        }

        if !self.security.can_act() {
            return Some(readiness(
                CapabilityReadinessState::PolicyBlocked,
                reason::READ_ONLY,
                None,
            ));
        }

        if settings != applied {
            return Some(readiness(
                CapabilityReadinessState::Unknown,
                reason::REBUILD_REQUIRED,
                None,
            ));
        }

        if !browser_destination_lists_valid(
            &settings.allowed_domains,
            &settings.allowed_private_hosts,
        ) {
            return Some(readiness(
                CapabilityReadinessState::MissingConfiguration,
                reason::DESTINATION_LIST_INVALID,
                None,
            ));
        }

        if !self.scope.allows_browser() {
            return Some(readiness(
                CapabilityReadinessState::PolicyBlocked,
                reason::TOOL_EXCLUDED,
                None,
            ));
        }

        if settings.timeout_secs == 0 {
            return Some(readiness(
                CapabilityReadinessState::MissingConfiguration,
                reason::TIMEOUT_INVALID,
                None,
            ));
        }

        None
    }

    /// Probe futures are lazy. Check admission before polling either one,
    /// then discard its result if authority changed while it was pending.
    async fn check_backends(
        &self,
        native: impl Future<Output = bool>,
        cli: impl Future<Output = AgentBrowserProbe>,
    ) -> CapabilityReadiness {
        if let Some(blocked) = self.probe_blocker() {
            return blocked;
        }
        let settings = &self.scope.0.applied;
        let Ok(configured) = BrowserBackendKind::parse(&settings.backend) else {
            return readiness(
                CapabilityReadinessState::MissingConfiguration,
                reason::BACKEND_INVALID,
                None,
            );
        };
        match configured {
            BrowserBackendKind::ComputerUse => {
                return readiness(
                    CapabilityReadinessState::Unknown,
                    reason::COMPUTER_USE_UNRESOLVED,
                    Some(configured.as_str()),
                );
            }
            BrowserBackendKind::RustNative | BrowserBackendKind::Auto => {
                let report = Self::rust_native_readiness(settings, native).await;
                if let Some(blocked) = self.probe_blocker() {
                    return blocked;
                }
                if configured == BrowserBackendKind::RustNative
                    || report.state == CapabilityReadinessState::Available
                {
                    return report;
                }
            }
            BrowserBackendKind::AgentBrowser => {}
        }

        let result = cli.await;
        if let Some(blocked) = self.probe_blocker() {
            return blocked;
        }
        match result {
            AgentBrowserProbe::Available => readiness(
                CapabilityReadinessState::Available,
                reason::BACKEND_AVAILABLE,
                Some(BrowserBackendKind::AgentBrowser.as_str()),
            ),
            AgentBrowserProbe::TimedOut => readiness(
                CapabilityReadinessState::Unknown,
                reason::PROBE_TIMED_OUT,
                Some(configured.as_str()),
            ),
            // Auto can still fall through to computer_use at execution time.
            AgentBrowserProbe::Unusable if configured == BrowserBackendKind::Auto => readiness(
                CapabilityReadinessState::Unknown,
                reason::COMPUTER_USE_UNRESOLVED,
                Some(configured.as_str()),
            ),
            AgentBrowserProbe::Unusable => readiness(
                CapabilityReadinessState::DependencyUnavailable,
                reason::AGENT_BROWSER_UNAVAILABLE,
                Some(configured.as_str()),
            ),
        }
    }

    async fn rust_native_readiness(
        settings: &BrowserReadinessView,
        probe: impl Future<Output = bool>,
    ) -> CapabilityReadiness {
        let configured = BrowserBackendKind::RustNative;
        if !rust_native_backend_compiled() {
            return readiness(
                CapabilityReadinessState::UnsupportedBuild,
                reason::BACKEND_NOT_COMPILED,
                Some(configured.as_str()),
            );
        }
        if settings.native_webdriver_url.trim().is_empty()
            || !rust_native_webdriver_url_valid(&settings.native_webdriver_url)
        {
            return readiness(
                CapabilityReadinessState::MissingConfiguration,
                if settings.native_webdriver_url.trim().is_empty() {
                    reason::BACKEND_INVALID
                } else {
                    reason::NATIVE_WEBDRIVER_URL_INVALID
                },
                Some(configured.as_str()),
            );
        }
        if probe.await {
            readiness(
                CapabilityReadinessState::Available,
                reason::BACKEND_AVAILABLE,
                Some(configured.as_str()),
            )
        } else {
            readiness(
                CapabilityReadinessState::DependencyUnavailable,
                reason::NATIVE_WEBDRIVER_UNAVAILABLE,
                Some(configured.as_str()),
            )
        }
    }

    fn render_result(&self, report: &CapabilityReadiness) -> Value {
        json!({
            "capability": report.capability,
            "state": report.state.as_str(),
            "reason": report.reason,
            "backend": report.backend,
            "destination_policy_applies": report.destination_policy_applies,
            "guidance": guidance_for(report),
            "point_in_time": true,
            "grants_access": false,
        })
    }
}

fn readiness(
    state: CapabilityReadinessState,
    reason: &'static str,
    backend: Option<&'static str>,
) -> CapabilityReadiness {
    CapabilityReadiness {
        capability: CAPABILITY_BROWSER,
        state,
        reason,
        backend,
        destination_policy_applies: true,
    }
}

fn guidance_for(report: &CapabilityReadiness) -> String {
    let key = match (report.state, report.reason) {
        (CapabilityReadinessState::Disabled, _) => "tool-capability-status-guidance-disabled",
        (CapabilityReadinessState::UnsupportedBuild, _) => {
            "tool-capability-status-guidance-unsupported-build"
        }
        (CapabilityReadinessState::MissingConfiguration, _) => {
            "tool-capability-status-guidance-missing-configuration"
        }
        (CapabilityReadinessState::DependencyUnavailable, _) => {
            "tool-capability-status-guidance-dependency-unavailable"
        }
        (CapabilityReadinessState::PolicyBlocked, _) => {
            "tool-capability-status-guidance-policy-blocked"
        }
        (CapabilityReadinessState::Available, _) => "tool-capability-status-guidance-available",
        (CapabilityReadinessState::Unknown, reason::REBUILD_REQUIRED) => {
            "tool-capability-status-guidance-rebuild-required"
        }
        (CapabilityReadinessState::Unknown, reason::COMPUTER_USE_UNRESOLVED) => {
            "tool-capability-status-guidance-unknown-computer-use"
        }
        (CapabilityReadinessState::Unknown, _) => "tool-capability-status-guidance-unknown-probe",
    };
    crate::i18n::get_required_tool_string(key)
}

#[async_trait]
impl Tool for CapabilityStatusTool {
    fn name(&self) -> &str {
        "capability_status"
    }

    fn description(&self) -> &str {
        static DESCRIPTION: OnceLock<String> = OnceLock::new();
        DESCRIPTION.get_or_init(|| crate::i18n::get_required_tool_string("tool-capability-status"))
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "capability": {
                    "type": "string",
                    "enum": ["browser"],
                    "description": crate::i18n::get_required_tool_string(
                        "tool-capability-status-param-capability"
                    )
                }
            },
            "required": ["capability"]
        })
    }

    async fn execute(&self, args: Value) -> anyhow::Result<ToolResult> {
        let capability = args
            .get("capability")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if capability != CAPABILITY_BROWSER {
            return Ok(ToolResult {
                success: false,
                output: json!({
                    "capability": capability,
                    "state": CapabilityReadinessState::Unknown.as_str(),
                    "reason": reason::UNSUPPORTED_CAPABILITY,
                    "guidance": crate::i18n::get_required_tool_string(
                        "tool-capability-status-guidance-unsupported-capability"
                    ),
                    "point_in_time": true,
                    "grants_access": false,
                })
                .into(),
                error: Some(crate::i18n::get_required_tool_string(
                    "tool-capability-status-error-unsupported-capability",
                )),
            });
        }

        let report = self.browser_readiness().await;
        Ok(ToolResult::ok(self.render_result(&report)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zeroclaw_config::policy::{AutonomyLevel, SecurityPolicy};

    fn browser_config() -> BrowserConfig {
        BrowserConfig {
            automation_enabled: true,
            backend: "agent_browser".into(),
            ..BrowserConfig::default()
        }
    }

    fn tool_with(browser: BrowserConfig, security: SecurityPolicy) -> CapabilityStatusTool {
        CapabilityStatusTool::new(Arc::new(security), BrowserScope::new(&browser, true, None))
    }

    fn result_json(result: &ToolResult) -> Value {
        result
            .output
            .data()
            .cloned()
            .unwrap_or_else(|| serde_json::from_str(result.output.as_str()).unwrap())
    }

    #[tokio::test]
    async fn disabled_browser_configuration_reports_disabled() {
        let mut browser = browser_config();
        browser.automation_enabled = false;
        browser.backend = "computer_use".into();
        let tool = tool_with(browser, SecurityPolicy::default());
        let report = tool.browser_readiness().await;
        assert_eq!(report.state, CapabilityReadinessState::Disabled);
        assert_eq!(report.reason, reason::AUTOMATION_DISABLED);
    }

    #[tokio::test]
    async fn excluded_browser_policy_reports_policy_blocked() {
        let security = SecurityPolicy {
            excluded_tools: Some(vec!["browser".into()]),
            ..SecurityPolicy::default()
        };
        let tool = tool_with(browser_config(), security);
        let report = tool.browser_readiness().await;
        assert_eq!(report.state, CapabilityReadinessState::PolicyBlocked);
        assert_eq!(report.reason, reason::TOOL_EXCLUDED);
    }

    #[tokio::test]
    async fn readonly_autonomy_reports_policy_blocked() {
        let security = SecurityPolicy {
            autonomy: AutonomyLevel::ReadOnly,
            ..SecurityPolicy::default()
        };
        let tool = tool_with(browser_config(), security);
        let report = tool.browser_readiness().await;
        assert_eq!(report.state, CapabilityReadinessState::PolicyBlocked);
        assert_eq!(report.reason, reason::READ_ONLY);
    }

    #[tokio::test]
    async fn caller_allowlist_without_browser_reports_policy_blocked() {
        let tool = tool_with(browser_config(), SecurityPolicy::default());
        tool.scope.withdraw_browser();
        let report = tool.browser_readiness().await;
        assert_eq!(report.state, CapabilityReadinessState::PolicyBlocked);
        assert_eq!(report.reason, reason::TOOL_EXCLUDED);
    }

    #[tokio::test]
    async fn invalid_destination_lists_report_missing_configuration() {
        let mut browser = browser_config();
        browser.allowed_domains = vec!["bad host".into()];
        let tool = tool_with(browser, SecurityPolicy::default());
        let report = tool.browser_readiness().await;
        assert_eq!(report.state, CapabilityReadinessState::MissingConfiguration);
        assert_eq!(report.reason, reason::DESTINATION_LIST_INVALID);
    }

    #[cfg(feature = "browser-native")]
    #[tokio::test]
    async fn invalid_native_webdriver_url_reports_missing_configuration() {
        let mut browser = browser_config();
        browser.backend = "rust_native".into();
        browser.native_webdriver_url = "not a url".into();
        let tool = tool_with(browser, SecurityPolicy::default());
        let report = tool.browser_readiness().await;
        assert_eq!(report.state, CapabilityReadinessState::MissingConfiguration);
        assert_eq!(report.reason, reason::NATIVE_WEBDRIVER_URL_INVALID);
    }

    #[cfg(feature = "browser-native")]
    #[tokio::test]
    async fn closed_native_webdriver_port_reports_dependency_unavailable() {
        let mut browser = browser_config();
        browser.backend = "rust_native".into();
        browser.native_webdriver_url = "http://127.0.0.1:1".into();
        let tool = tool_with(browser, SecurityPolicy::default());
        let report = tool.browser_readiness().await;
        assert_eq!(
            report.state,
            CapabilityReadinessState::DependencyUnavailable
        );
        assert_eq!(report.reason, reason::NATIVE_WEBDRIVER_UNAVAILABLE);
    }

    #[tokio::test]
    async fn unselected_browser_tool_reports_policy_blocked() {
        let tool = CapabilityStatusTool::new(
            Arc::new(SecurityPolicy::default()),
            BrowserScope::new(&browser_config(), false, None),
        );
        let report = tool.browser_readiness().await;
        assert_eq!(report.state, CapabilityReadinessState::PolicyBlocked);
    }

    #[tokio::test]
    async fn unavailable_agent_browser_reports_dependency_unavailable() {
        let mut tool = tool_with(browser_config(), SecurityPolicy::default());
        tool.set_agent_browser_bin_for_tests(std::path::PathBuf::from(
            "zeroclaw-test-missing-agent-browser",
        ));
        let report = tool.browser_readiness().await;
        assert_eq!(
            report.state,
            CapabilityReadinessState::DependencyUnavailable
        );
        assert_eq!(report.reason, reason::AGENT_BROWSER_UNAVAILABLE);
    }

    #[cfg(not(feature = "browser-native"))]
    #[tokio::test]
    async fn missing_native_build_reports_unsupported_build() {
        let mut browser = browser_config();
        browser.backend = "rust_native".into();
        let tool = tool_with(browser, SecurityPolicy::default());
        let report = tool.browser_readiness().await;
        assert_eq!(report.state, CapabilityReadinessState::UnsupportedBuild);
        assert_eq!(report.reason, reason::BACKEND_NOT_COMPILED);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn available_agent_browser_backend_reports_available() {
        use std::os::unix::fs::PermissionsExt;

        let fixture = tempfile::tempdir().unwrap();
        let binary = fixture.path().join("agent-browser");
        std::fs::write(
            &binary,
            "#!/bin/sh\nif [ \"$1\" = --version ]; then exit 0; fi\nexit 1\n",
        )
        .unwrap();
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o700)).unwrap();

        let mut tool = tool_with(browser_config(), SecurityPolicy::default());
        tool.set_agent_browser_bin_for_tests(binary);
        let report = tool.browser_readiness().await;
        assert_eq!(report.state, CapabilityReadinessState::Available);
        assert_eq!(report.reason, reason::BACKEND_AVAILABLE);
        assert_eq!(report.backend, Some("agent_browser"));
        assert!(report.destination_policy_applies);
    }

    #[tokio::test]
    async fn computer_use_stays_unknown_and_hides_endpoint_secrets() {
        let mut browser = browser_config();
        browser.backend = "computer_use".into();
        browser.computer_use.endpoint = "http://127.0.0.1:8787/v1/actions".into();
        browser.computer_use.api_key = Some("super-secret-sidecar-token".into());
        let tool = tool_with(browser, SecurityPolicy::default());
        let result = tool
            .execute(json!({"capability": "browser"}))
            .await
            .unwrap();
        assert!(result.success);
        let payload = result_json(&result);
        assert_eq!(payload["state"], "unknown");
        assert_eq!(payload["reason"], reason::COMPUTER_USE_UNRESOLVED);
        assert_eq!(payload["grants_access"], false);
        let rendered = payload.to_string();
        assert!(!rendered.contains("super-secret-sidecar-token"));
        assert!(!rendered.contains("127.0.0.1:8787"));
        assert!(!rendered.contains("/v1/actions"));
    }

    #[tokio::test]
    async fn readiness_result_does_not_grant_browser_access() {
        let tool = tool_with(browser_config(), SecurityPolicy::default());
        let result = tool
            .execute(json!({"capability": "browser"}))
            .await
            .unwrap();
        let payload = result_json(&result);
        assert_eq!(payload["grants_access"], false);
        assert_eq!(payload["point_in_time"], true);
        assert_eq!(payload["destination_policy_applies"], true);
    }

    #[tokio::test]
    async fn unsupported_capability_is_rejected() {
        let tool = tool_with(browser_config(), SecurityPolicy::default());
        let result = tool.execute(json!({"capability": "voice"})).await.unwrap();
        assert!(!result.success);
        let payload = result_json(&result);
        assert_eq!(payload["reason"], reason::UNSUPPORTED_CAPABILITY);
    }

    #[tokio::test]
    async fn resolver_reads_browser_settings_at_query_time() {
        let live = zeroclaw_config::live::LiveConfig::new(Config {
            browser: BrowserConfig {
                automation_enabled: false,
                backend: "agent_browser".into(),
                ..BrowserConfig::default()
            },
            ..Config::default()
        });
        let tool = CapabilityStatusTool::new(
            Arc::new(SecurityPolicy::default()),
            BrowserScope::new(&live.snapshot().browser, true, Some(live.handle())),
        );

        let first = tool.browser_readiness().await;
        assert_eq!(first.state, CapabilityReadinessState::Disabled);

        let mut enabled = live.snapshot();
        enabled.browser.automation_enabled = true;
        let revision = live.next_revision().unwrap();
        live.publish(revision, enabled).unwrap();

        let second = tool.browser_readiness().await;
        assert_eq!(second.state, CapabilityReadinessState::Unknown);
        assert_eq!(second.reason, reason::REBUILD_REQUIRED);
    }

    #[cfg(feature = "browser-native")]
    #[tokio::test]
    async fn auto_rechecks_publication_after_the_native_probe() {
        for reachable in [false, true] {
            let live = zeroclaw_config::live::LiveConfig::new(Config {
                browser: BrowserConfig {
                    backend: "auto".into(),
                    ..browser_config()
                },
                ..Config::default()
            });
            let tool = CapabilityStatusTool::new(
                Arc::new(SecurityPolicy::default()),
                BrowserScope::new(&live.snapshot().browser, true, Some(live.handle())),
            );
            let (release, pending) = tokio::sync::oneshot::channel();
            let mut query = tokio_test::task::spawn(
                tool.check_backends(async { pending.await.unwrap() }, async {
                    panic!("must not launch the CLI after a settings change")
                }),
            );
            tokio_test::assert_pending!(query.poll());
            let mut changed = live.snapshot();
            let expected = if reachable {
                changed.browser.native_webdriver_url = "http://127.0.0.1:9090".into();
                reason::REBUILD_REQUIRED
            } else {
                changed.browser.automation_enabled = false;
                reason::AUTOMATION_DISABLED
            };
            live.publish(live.next_revision().unwrap(), changed)
                .unwrap();
            release.send(reachable).unwrap();
            assert_eq!(tokio_test::assert_ready!(query.poll()).reason, expected);
        }
    }

    #[tokio::test]
    async fn cli_success_cannot_outlive_the_callers_browser_scope() {
        let tool = tool_with(browser_config(), SecurityPolicy::default());
        let result = tool
            .check_backends(
                async { panic!("agent_browser must skip the native probe") },
                async {
                    tool.scope.withdraw_browser();
                    AgentBrowserProbe::Available
                },
            )
            .await;
        assert_eq!(result.reason, reason::TOOL_EXCLUDED);
    }

    #[test]
    fn native_descriptions_resolve_through_the_tool_catalogue() {
        let tool = tool_with(browser_config(), SecurityPolicy::default());
        assert_eq!(
            tool.description(),
            crate::i18n::get_required_tool_string("tool-capability-status")
        );
        let schema = tool.parameters_schema();
        assert_eq!(
            schema["properties"]["capability"]["description"]
                .as_str()
                .expect("capability parameter description"),
            crate::i18n::get_required_tool_string("tool-capability-status-param-capability")
        );
    }
}
