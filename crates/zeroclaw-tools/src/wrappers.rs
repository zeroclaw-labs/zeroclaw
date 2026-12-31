//! Generic tool wrappers for crosscutting concerns.

use async_trait::async_trait;
use std::path::Path;
use std::sync::Arc;
use zeroclaw_api::attribution::{Attributable, Role, ToolProvenance};
use zeroclaw_api::tool::{Tool, ToolExecutionContext, ToolOutput, ToolResult};
use zeroclaw_config::policy::dispatch::NativeToolPolicy;
use zeroclaw_config::policy::{SecurityPolicy, canonicalize_best_effort};

/// Type alias for a path-extraction closure used by [`PathGuardedTool`].
type PathExtractor = dyn Fn(&serde_json::Value) -> Option<String> + Send + Sync;

/// How [`PathGuardedTool`] should interpret and check the string it extracts
/// from a tool's arguments.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathAccessMode {
    /// The extracted string is a literal single path the inner tool reads.
    /// Resolved (workspace-relative join, best-effort canonicalize) and
    /// checked against the canonical `deny_read`/`allow_read` policy
    /// (`SecurityPolicy::is_resolved_path_readable`) before the inner tool
    /// runs — the same check the file tools apply at their own read
    /// boundary, so a `deny_read` entry holds even for tools that have no
    /// internal check of their own.
    Read,
    /// The extracted string is a literal single path the inner tool
    /// writes/mutates. Checked against the canonical `deny_write`/`allow_write`
    /// policy (`SecurityPolicy::is_resolved_path_allowed`).
    Write,
    /// The extracted string is not a literal path — a glob pattern or search
    /// query — so it cannot be resolved/canonicalized as one. Keeps the
    /// legacy string-level `is_path_allowed` pre-filter unchanged. Every
    /// tool registered with this mode performs its own precise canonical
    /// check per resolved match internally (`glob_search`, `content_search`),
    /// so this mode is a coarse pre-filter only, never the enforcement
    /// boundary.
    Legacy,
}

// ── RateLimitedTool ───────────────────────────────────────────────────────────

pub struct RateLimitedTool<T: Tool> {
    inner: T,
    security: Arc<SecurityPolicy>,
    dispatch: Option<Box<DispatchBinding<T>>>,
}

type BindPolicy<T> = dyn Fn(&T, Arc<SecurityPolicy>) -> anyhow::Result<T> + Send + Sync;

struct DispatchBinding<T> {
    source: Arc<NativeToolPolicy>,
    bind: Box<BindPolicy<T>>,
}

impl<T: Tool> RateLimitedTool<T> {
    pub fn new(inner: T, security: Arc<SecurityPolicy>) -> Self {
        Self {
            inner,
            security,
            dispatch: None,
        }
    }

    /// Bind only concrete native tools whose entire policy chain can be
    /// projected onto one dispatch. The registered instance owns the sandbox,
    /// runtime and usage tracker. Children that capture the same tool handle
    /// enter here again, including when no task-local context is available.
    pub fn with_dispatch_policy(
        mut self,
        source: Option<&Arc<NativeToolPolicy>>,
        bind: impl Fn(&T, Arc<SecurityPolicy>) -> anyhow::Result<T> + Send + Sync + 'static,
    ) -> Self {
        self.dispatch = source.map(|source| {
            Box::new(DispatchBinding {
                source: source.clone(),
                bind: Box::new(bind),
            })
        });
        self
    }

    fn admitted_view(&self) -> anyhow::Result<Option<T>> {
        let Some(binding) = &self.dispatch else {
            return Ok(None);
        };
        let policy = binding.source.admit(&self.security)?;
        if Arc::ptr_eq(&policy, &self.security) {
            return Ok(None);
        }
        (binding.bind)(&self.inner, policy).map(Some)
    }
}

impl<T: Tool> Attributable for RateLimitedTool<T> {
    fn role(&self) -> Role {
        self.inner.role()
    }
    fn alias(&self) -> &str {
        self.inner.alias()
    }
    fn tool_provenance(&self) -> ToolProvenance {
        self.inner.tool_provenance()
    }
}

#[async_trait]
impl<T: Tool> Tool for RateLimitedTool<T> {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn description(&self) -> &str {
        self.inner.description()
    }

    fn parameters_schema(&self) -> serde_json::Value {
        self.inner.parameters_schema()
    }

    fn output_schema(&self) -> Option<serde_json::Value> {
        self.inner.output_schema()
    }

    fn param_domains(&self) -> Vec<(&'static str, zeroclaw_api::tool::OptionDomain)> {
        self.inner.param_domains()
    }

    fn invocation_triggers(&self) -> Vec<String> {
        self.inner.invocation_triggers()
    }

    async fn execute(&self, args: serde_json::Value) -> anyhow::Result<ToolResult> {
        self.execute_with_context(args, &ToolExecutionContext::current().unwrap_or_default())
            .await
    }

    async fn execute_with_context(
        &self,
        args: serde_json::Value,
        context: &ToolExecutionContext,
    ) -> anyhow::Result<ToolResult> {
        // Pin before the first await. A refusal cannot spend a reservation
        // or fall through to the stale inner tool.
        let view = self.admitted_view()?;
        let inner = view.as_ref().unwrap_or(&self.inner);
        let reservation = match self.security.reserve_action() {
            Some(reservation) => reservation,
            None => {
                return Ok(ToolResult {
                    success: false,
                    output: ToolOutput::default(),
                    error: Some("Rate limit exceeded: too many actions in the last hour".into()),
                });
            }
        };

        let result = inner.execute_with_context(args, context).await?;

        if result.success {
            reservation.commit();
        }

        Ok(result)
    }
}

// ── PathGuardedTool ───────────────────────────────────────────────────────────

pub struct PathGuardedTool<T: Tool> {
    inner: T,
    security: Arc<SecurityPolicy>,
    mode: PathAccessMode,
    /// Optional override: extract a path string from the args JSON.
    extractor: Option<Box<PathExtractor>>,
}

impl<T: Tool> PathGuardedTool<T> {
    /// `mode` must name how the extracted string should be checked — every
    /// call site declares it explicitly (see [`PathAccessMode`]) rather than
    /// defaulting to the legacy string-level check, so adding a new wrapped
    /// tool forces a conscious choice instead of a silent bypass.
    pub fn new(inner: T, security: Arc<SecurityPolicy>, mode: PathAccessMode) -> Self {
        Self {
            inner,
            security,
            mode,
            extractor: None,
        }
    }

    /// Supply a custom path-extraction closure for tools with non-standard arg names.
    pub fn with_extractor<F>(mut self, f: F) -> Self
    where
        F: Fn(&serde_json::Value) -> Option<String> + Send + Sync + 'static,
    {
        self.extractor = Some(Box::new(f));
        self
    }

    fn extract_path_string(&self, args: &serde_json::Value) -> Option<String> {
        if let Some(ref f) = self.extractor {
            return f(args);
        }
        // Default: check common argument names used across ZeroClaw tools.
        for field in &["path", "command", "pattern", "query", "file"] {
            if let Some(s) = args.get(field).and_then(|v| v.as_str()) {
                return Some(s.to_string());
            }
        }
        None
    }

    /// Resolve `raw` (workspace-relative join, best-effort canonicalize —
    /// tolerant of a not-yet-existing write target, matching the pattern
    /// `file_write`/`file_edit` already use at their own boundary) and check
    /// it against the canonical policy for `self.mode`. Returns `Some(raw)`
    /// when the path is denied.
    async fn check_canonical(&self, raw: &str) -> Option<String> {
        if raw.contains('\0') {
            return Some(raw.to_string());
        }
        let candidate = self.security.resolve_tool_path(raw);
        let allowed = match self.mode {
            // The policy checks both the named entry and its followed target.
            PathAccessMode::Read => self.security.is_resolved_path_readable(&candidate),
            PathAccessMode::Write => {
                let resolved = match tokio::fs::canonicalize(&candidate).await {
                    Ok(p) => p,
                    Err(_) => canonicalize_best_effort(&candidate),
                };
                self.security.is_resolved_path_allowed(&resolved)
            }
            PathAccessMode::Legacy => unreachable!("check_canonical is not called in Legacy mode"),
        };
        if allowed { None } else { Some(raw.to_string()) }
    }
}

impl<T: Tool> Attributable for PathGuardedTool<T> {
    fn role(&self) -> Role {
        self.inner.role()
    }
    fn alias(&self) -> &str {
        self.inner.alias()
    }
    fn tool_provenance(&self) -> ToolProvenance {
        self.inner.tool_provenance()
    }
}

#[async_trait]
impl<T: Tool> Tool for PathGuardedTool<T> {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn description(&self) -> &str {
        self.inner.description()
    }

    fn parameters_schema(&self) -> serde_json::Value {
        self.inner.parameters_schema()
    }

    fn output_schema(&self) -> Option<serde_json::Value> {
        self.inner.output_schema()
    }

    fn param_domains(&self) -> Vec<(&'static str, zeroclaw_api::tool::OptionDomain)> {
        self.inner.param_domains()
    }

    fn invocation_triggers(&self) -> Vec<String> {
        self.inner.invocation_triggers()
    }

    async fn execute(&self, args: serde_json::Value) -> anyhow::Result<ToolResult> {
        self.execute_with_context(args, &ToolExecutionContext::current().unwrap_or_default())
            .await
    }

    async fn execute_with_context(
        &self,
        args: serde_json::Value,
        context: &ToolExecutionContext,
    ) -> anyhow::Result<ToolResult> {
        if let Some(arg) = self.extract_path_string(&args) {
            // For shell command arguments, use the full token-aware scanner.
            // For a literal path in Read/Write mode, resolve and apply the
            // canonical deny_read/deny_write policy — the same check the
            // wrapped tool would apply at its own boundary, so a tool with no
            // internal check of its own is still covered. Legacy mode (glob
            // patterns, search paths) keeps the string-level pre-filter, since
            // those strings can't be resolved/canonicalized as a path. A
            // relative argument is judged by its workspace-joined form: the
            // absolute pass weighs a deeper `allow_read` against a relative
            // denial, while the relative fallback only prefix-matches the raw
            // denial and would refuse `private/public` under
            // `deny_read = ["private"]` with `allow_read = ["private/public"]`.
            let blocked = if self.extractor.is_none()
                && args.get("command").and_then(|v| v.as_str()).is_some()
            {
                self.security.forbidden_workspace_path_argument(&arg)
            } else if self.mode == PathAccessMode::Legacy {
                let lexical = if !arg.starts_with('~') && Path::new(&arg).is_relative() {
                    self.security
                        .workspace_dir
                        .join(&arg)
                        .to_string_lossy()
                        .into_owned()
                } else {
                    arg.clone()
                };
                if !self.security.is_path_allowed(&lexical) {
                    Some(arg.clone())
                } else {
                    None
                }
            } else {
                self.check_canonical(&arg).await
            };

            if let Some(path) = blocked {
                return Ok(ToolResult {
                    success: false,
                    output: ToolOutput::default(),
                    error: Some(format!("Path blocked by security policy: {path}")),
                });
            }
        }

        self.inner.execute_with_context(args, context).await
    }
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::Notify;
    use zeroclaw_config::autonomy::AutonomyLevel;
    use zeroclaw_config::policy::SecurityPolicy;

    zeroclaw_api::mock_tool_attribution!(CountingTool);

    // ── Helpers ───────────────────────────────────────────────────────────────

    fn policy(autonomy: AutonomyLevel) -> Arc<SecurityPolicy> {
        Arc::new(SecurityPolicy {
            autonomy,
            workspace_dir: std::env::temp_dir(),
            ..SecurityPolicy::default()
        })
    }

    #[cfg(target_os = "windows")]
    fn absolute_path_outside_workspace() -> &'static str {
        r"C:\Windows\win.ini"
    }

    #[cfg(not(target_os = "windows"))]
    fn absolute_path_outside_workspace() -> &'static str {
        "/etc/passwd"
    }

    /// A minimal tool that records how many times `execute` was called.
    struct CountingTool {
        calls: Arc<AtomicUsize>,
    }

    impl CountingTool {
        fn new() -> (Self, Arc<AtomicUsize>) {
            let counter = Arc::new(AtomicUsize::new(0));
            (
                CountingTool {
                    calls: counter.clone(),
                },
                counter,
            )
        }
    }

    #[async_trait]
    impl Tool for CountingTool {
        fn name(&self) -> &str {
            "counting"
        }
        fn description(&self) -> &str {
            "counts calls"
        }
        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({})
        }
        async fn execute(&self, _args: serde_json::Value) -> anyhow::Result<ToolResult> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(ToolResult {
                success: true,
                output: "ok".into(),
                error: None,
            })
        }
    }

    // ── RateLimitedTool tests ─────────────────────────────────────────────────

    struct DispatchProbe {
        policy: Arc<SecurityPolicy>,
        entered: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
    }

    zeroclaw_api::mock_tool_attribution!(DispatchProbe);

    #[async_trait]
    impl Tool for DispatchProbe {
        fn name(&self) -> &str {
            "dispatch_probe"
        }
        fn description(&self) -> &str {
            "checks the admitted view without starting a process"
        }
        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({})
        }

        async fn execute(&self, args: serde_json::Value) -> anyhow::Result<ToolResult> {
            if args["wait"] == true {
                self.entered.notify_one();
                self.release.notified().await;
            }
            // Child work receives the actual policy handle, even with no
            // task-local execution context on the spawned task.
            let policy = Arc::clone(&self.policy);
            let mut jobs = tokio::task::JoinSet::new();
            jobs.spawn(async move { policy.is_command_allowed("pwd") });
            let allowed = jobs.join_next().await.unwrap()?;
            Ok(ToolResult {
                success: allowed,
                output: "probe".into(),
                error: None,
            })
        }
    }

    #[tokio::test]
    async fn dispatch_binding_pins_one_operation_and_rechecks_the_next() {
        use zeroclaw_config::schema::{AliasedAgentConfig, Config, RiskProfileConfig};
        let tmp = tempfile::tempdir().unwrap();
        let mut config = Config {
            config_path: tmp.path().join("config.toml"),
            data_dir: tmp.path().join("data"),
            ..Config::default()
        };
        config.risk_profiles.insert(
            "bound".into(),
            RiskProfileConfig {
                allowed_commands: vec!["echo".into(), "pwd".into()],
                ..Default::default()
            },
        );
        config.agents.insert(
            "worker".into(),
            AliasedAgentConfig {
                risk_profile: "bound".into(),
                ..Default::default()
            },
        );
        let live = zeroclaw_config::live::LiveConfig::new(config.clone());
        let policy = Arc::new(SecurityPolicy::for_agent(&config, "worker").unwrap());
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let probe = DispatchProbe {
            policy: Arc::clone(&policy),
            entered: entered.clone(),
            release: release.clone(),
        };
        let source = Arc::new(NativeToolPolicy::new(
            live.handle(),
            "worker",
            &config,
            policy.clone(),
        ));
        let tool = Arc::new(RateLimitedTool::new(probe, policy).with_dispatch_policy(
            Some(&source),
            |inner, policy| {
                Ok(DispatchProbe {
                    policy,
                    entered: inner.entered.clone(),
                    release: inner.release.clone(),
                })
            },
        ));
        let first = Arc::clone(&tool);
        let mut calls = tokio::task::JoinSet::new();
        calls.spawn(async move { first.execute(serde_json::json!({"wait":true})).await });
        tokio::time::timeout(std::time::Duration::from_secs(5), entered.notified())
            .await
            .unwrap();
        config
            .risk_profiles
            .get_mut("bound")
            .unwrap()
            .allowed_commands = vec!["echo".into()];
        live.publish(live.next_revision().unwrap(), config.clone())
            .unwrap();
        release.notify_one();
        assert!(calls.join_next().await.unwrap().unwrap().unwrap().success);
        let next = Arc::clone(&tool);
        calls.spawn(async move { next.execute(serde_json::json!({})).await });
        assert!(!calls.join_next().await.unwrap().unwrap().unwrap().success);
        config.agents.get_mut("worker").unwrap().enabled = false;
        live.publish(live.next_revision().unwrap(), config).unwrap();
        assert!(tool.execute(serde_json::json!({})).await.is_err());
    }

    #[tokio::test]
    async fn rate_limited_allows_call_within_budget() {
        let (inner, counter) = CountingTool::new();
        let tool = RateLimitedTool::new(inner, policy(AutonomyLevel::Full));
        let result = tool
            .execute(serde_json::json!({}))
            .await
            .expect("should succeed");
        assert!(result.success);
        assert_eq!(counter.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn rate_limited_delegates_name_and_schema() {
        let (inner, _) = CountingTool::new();
        let tool = RateLimitedTool::new(inner, policy(AutonomyLevel::Full));
        assert_eq!(tool.name(), "counting");
        assert_eq!(tool.description(), "counts calls");
        assert!(tool.parameters_schema().is_object());
    }

    #[tokio::test]
    async fn rate_limited_blocks_when_exhausted() {
        // Use a policy with a tiny action budget (1 action per window).
        let sec = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Full,
            workspace_dir: std::env::temp_dir(),
            max_actions_per_hour: 1,
            ..SecurityPolicy::default()
        });
        let (inner, counter) = CountingTool::new();
        let tool = RateLimitedTool::new(inner, sec);

        let r1 = tool.execute(serde_json::json!({})).await.unwrap();
        assert!(r1.success, "first call should succeed");

        let r2 = tool.execute(serde_json::json!({})).await.unwrap();
        assert!(!r2.success, "second call should be rate-limited");
        assert!(r2.error.unwrap().contains("Rate limit exceeded"));
        // Inner tool must NOT have been called on the blocked attempt.
        assert_eq!(counter.load(Ordering::SeqCst), 1);
    }

    struct BlockingTool {
        entered: Arc<Notify>,
        release: Arc<Notify>,
    }

    zeroclaw_api::mock_tool_attribution!(BlockingTool);

    #[async_trait]
    impl Tool for BlockingTool {
        fn name(&self) -> &str {
            "blocking"
        }
        fn description(&self) -> &str {
            "waits until released"
        }
        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({})
        }
        async fn execute(&self, _args: serde_json::Value) -> anyhow::Result<ToolResult> {
            self.entered.notify_one();
            self.release.notified().await;
            Ok(ToolResult {
                success: true,
                output: "ok".into(),
                error: None,
            })
        }
    }

    #[tokio::test]
    async fn rate_limited_parallel_calls_cannot_overbook_one_slot() {
        let sec = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Full,
            workspace_dir: std::env::temp_dir(),
            max_actions_per_hour: 1,
            ..SecurityPolicy::default()
        });
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let first = RateLimitedTool::new(
            BlockingTool {
                entered: entered.clone(),
                release: release.clone(),
            },
            sec.clone(),
        );
        let first_call =
            zeroclaw_spawn::spawn!(async move { first.execute(serde_json::json!({})).await });
        entered.notified().await;

        let (second_inner, second_calls) = CountingTool::new();
        let second = RateLimitedTool::new(second_inner, sec);
        let blocked = second.execute(serde_json::json!({})).await.unwrap();
        assert!(!blocked.success, "the in-flight call owns the only slot");
        assert_eq!(second_calls.load(Ordering::SeqCst), 0);

        release.notify_one();
        assert!(first_call.await.unwrap().unwrap().success);
    }

    // ── PathGuardedTool tests ─────────────────────────────────────────────────

    #[tokio::test]
    async fn path_guard_allows_safe_path() {
        let (inner, counter) = CountingTool::new();
        let tool = PathGuardedTool::new(inner, policy(AutonomyLevel::Full), PathAccessMode::Read);
        let result = tool
            .execute(serde_json::json!({"path": "src/main.rs"}))
            .await
            .unwrap();
        assert!(result.success);
        assert_eq!(counter.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn path_guard_blocks_forbidden_path() {
        let (inner, counter) = CountingTool::new();
        let tool = PathGuardedTool::new(inner, policy(AutonomyLevel::Full), PathAccessMode::Read);
        let result = tool
            .execute(serde_json::json!({"command": format!("cat {}", absolute_path_outside_workspace())}))
            .await
            .unwrap();
        assert!(!result.success);
        assert!(result.error.unwrap().contains("Path blocked"));
        assert_eq!(
            counter.load(Ordering::SeqCst),
            0,
            "inner must not be called"
        );
    }

    #[tokio::test]
    async fn path_guard_no_path_arg_passes_through() {
        let (inner, counter) = CountingTool::new();
        let tool = PathGuardedTool::new(inner, policy(AutonomyLevel::Full), PathAccessMode::Read);
        // No recognised path field — wrapper must not block.
        let result = tool
            .execute(serde_json::json!({"value": "hello"}))
            .await
            .unwrap();
        assert!(result.success);
        assert_eq!(counter.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn path_guard_custom_extractor() {
        let (inner, counter) = CountingTool::new();
        let tool = PathGuardedTool::new(inner, policy(AutonomyLevel::Full), PathAccessMode::Read)
            .with_extractor(|args| {
                args.get("target")
                    .and_then(|v| v.as_str())
                    .map(String::from)
            });
        let result = tool
            .execute(serde_json::json!({"target": absolute_path_outside_workspace()}))
            .await
            .unwrap();
        assert!(!result.success);
        assert!(result.error.unwrap().contains("Path blocked"));
        assert_eq!(counter.load(Ordering::SeqCst), 0);
    }

    // ── Canonical read/write enforcement (defense-in-depth boundary) ──────────
    //
    // `CountingTool` has no internal path check of its own, so these isolate
    // the wrapper's own decision — every currently-registered real tool
    // (file_read, file_write, ...) additionally re-checks internally, which
    // would mask a regression here if tested only end-to-end through those
    // tools.

    #[tokio::test]
    async fn path_guard_read_mode_denies_absolute_workspace_deny_read_target() {
        // The legacy `is_path_allowed` bug this mode replaces only manifests
        // for an ABSOLUTE in-workspace path: its `expanded_path.is_absolute()`
        // branch returns `true` for any in-workspace path before the
        // forbidden_paths/deny_read check ever runs. A relative arg does not
        // hit that branch, so the absolute form is the one that actually
        // exercises the defect.
        let tmp = tempfile::TempDir::new().unwrap();
        let sec = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Full,
            workspace_dir: tmp.path().to_path_buf(),
            forbidden_paths: vec!["secret.txt".to_string()],
            ..SecurityPolicy::default()
        });
        let (inner, counter) = CountingTool::new();
        let tool = PathGuardedTool::new(inner, sec, PathAccessMode::Read);

        let absolute = tmp.path().join("secret.txt");
        let result = tool
            .execute(serde_json::json!({"path": absolute.to_str().unwrap()}))
            .await
            .unwrap();

        assert!(
            !result.success,
            "an absolute in-workspace deny_read target must be refused by the wrapper itself"
        );
        assert_eq!(
            counter.load(Ordering::SeqCst),
            0,
            "inner must not be called when the wrapper denies the read"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn path_guard_read_mode_checks_the_symlink_entry_before_dispatch() {
        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path();
        std::fs::create_dir(root.join("private")).unwrap();
        std::fs::write(root.join("public.txt"), "public").unwrap();
        std::os::unix::fs::symlink("../public.txt", root.join("private/link")).unwrap();
        let mut profile = zeroclaw_config::schema::RiskProfileConfig::default();
        profile.sandbox_policy.deny_read = Some(vec!["private".into()]);
        let security = Arc::new(SecurityPolicy::from_risk_profile(&profile, root));
        let (inner, counter) = CountingTool::new();
        let tool = PathGuardedTool::new(inner, security, PathAccessMode::Read);
        let result = tool
            .execute(serde_json::json!({"path": "private/link"}))
            .await
            .unwrap();
        assert!(!result.success);
        assert_eq!(counter.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn path_guard_read_mode_blocks_canonical_deny_read_in_default_spelling() {
        // Round-6 execution-level regression: the read wrapper consumes
        // `is_resolved_path_readable`, so a canonical
        // `sandbox_policy.deny_read = ["/tmp"]` with the workspace rooted at
        // exactly `/tmp` must block a tool read at the wrapper boundary, not
        // only in the unit checker. The policy is built through
        // `from_risk_profile` so the shared resolver sets the
        // `deny_read_is_canonical` provenance flag the workspace-root
        // carve-out consults — a directly-constructed `SecurityPolicy` cannot
        // represent this configuration.
        #[cfg(not(target_os = "windows"))]
        let (deny_spelling, workspace) = ("/tmp".to_string(), std::path::PathBuf::from("/tmp"));
        #[cfg(target_os = "windows")]
        let (deny_spelling, workspace) = (
            r"C:\Windows".to_string(),
            std::path::PathBuf::from(r"C:\Windows"),
        );

        let mut profile = zeroclaw_config::schema::RiskProfileConfig::default();
        profile.sandbox_policy.deny_read = Some(vec![deny_spelling]);
        let sec = Arc::new(SecurityPolicy::from_risk_profile(&profile, &workspace));

        let (inner, counter) = CountingTool::new();
        let tool = PathGuardedTool::new(inner, sec, PathAccessMode::Read);

        let target = workspace.join("zeroclaw_round6_probe.txt");
        std::fs::write(&target, b"x").ok();
        let result = tool
            .execute(serde_json::json!({"path": target.to_str().unwrap()}))
            .await
            .unwrap();
        let _ = std::fs::remove_file(&target);

        assert!(
            !result.success,
            "a canonical deny_read in default spelling must block the read at the wrapper"
        );
        assert_eq!(
            counter.load(Ordering::SeqCst),
            0,
            "inner must not be called when the wrapper denies the read"
        );
    }

    #[tokio::test]
    async fn path_guard_read_mode_allows_unrelated_absolute_workspace_target() {
        let tmp = tempfile::TempDir::new().unwrap();
        let sec = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Full,
            workspace_dir: tmp.path().to_path_buf(),
            forbidden_paths: vec!["secret.txt".to_string()],
            ..SecurityPolicy::default()
        });
        let (inner, counter) = CountingTool::new();
        let tool = PathGuardedTool::new(inner, sec, PathAccessMode::Read);

        let absolute = tmp.path().join("public.txt");
        let result = tool
            .execute(serde_json::json!({"path": absolute.to_str().unwrap()}))
            .await
            .unwrap();

        assert!(
            result.success,
            "an unrelated target must pass: {:?}",
            result.error
        );
        assert_eq!(counter.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn path_guard_write_mode_denies_deny_write_target() {
        let tmp = tempfile::TempDir::new().unwrap();
        let denied = tmp.path().join("protected.txt");
        let sec = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Full,
            workspace_dir: tmp.path().to_path_buf(),
            deny_write: vec![denied],
            ..SecurityPolicy::default()
        });
        let (inner, counter) = CountingTool::new();
        let tool = PathGuardedTool::new(inner, sec, PathAccessMode::Write);

        let result = tool
            .execute(serde_json::json!({"path": "protected.txt"}))
            .await
            .unwrap();

        assert!(
            !result.success,
            "a deny_write target must be refused by the wrapper itself"
        );
        assert_eq!(
            counter.load(Ordering::SeqCst),
            0,
            "inner must not be called when the wrapper denies the write"
        );
    }

    #[tokio::test]
    async fn path_guard_write_mode_allows_unrelated_workspace_target() {
        let tmp = tempfile::TempDir::new().unwrap();
        let denied = tmp.path().join("protected.txt");
        let sec = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Full,
            workspace_dir: tmp.path().to_path_buf(),
            deny_write: vec![denied],
            ..SecurityPolicy::default()
        });
        let (inner, counter) = CountingTool::new();
        let tool = PathGuardedTool::new(inner, sec, PathAccessMode::Write);

        let result = tool
            .execute(serde_json::json!({"path": "new_file.txt"}))
            .await
            .unwrap();

        assert!(
            result.success,
            "an unrelated target must pass: {:?}",
            result.error
        );
        assert_eq!(counter.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn path_guard_read_mode_specific_deny_read_beats_broad_allow_read() {
        // Execution-level regression for the read-specificity contract
        // (RFC 6996: "allow_read overrides deny_read for a more specific
        // allowed path"): a broad allow_read root must NOT re-open a
        // more-specific deny_read subtree at the registered read-mode
        // wrapper boundary. The unit contract lives in zeroclaw-config
        // (`deny_read_more_specific_than_allow_read_blocks`); this proves
        // the wrapper's own decision path inherits it, not just the method.
        let tmp = tempfile::TempDir::new().unwrap();
        let workspace = tmp.path().join("ws");
        let allow_root = tmp.path().join("secret");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::create_dir_all(allow_root.join("private")).unwrap();
        std::fs::create_dir_all(allow_root.join("public")).unwrap();
        std::fs::write(allow_root.join("private/file.txt"), "denied").unwrap();
        std::fs::write(allow_root.join("public/file.txt"), "allowed").unwrap();
        let sec = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Full,
            workspace_dir: workspace,
            allowed_roots: vec![allow_root.clone()],
            forbidden_paths: vec![allow_root.join("private").to_string_lossy().into_owned()],
            ..SecurityPolicy::default()
        });
        let (inner, counter) = CountingTool::new();
        let tool = PathGuardedTool::new(inner, sec, PathAccessMode::Read);

        let denied = tool
            .execute(
                serde_json::json!({"path": allow_root.join("private/file.txt").to_str().unwrap()}),
            )
            .await
            .unwrap();
        assert!(
            !denied.success,
            "a deny_read subtree nested under a broad allow_read root must be refused by the wrapper"
        );
        assert_eq!(
            counter.load(Ordering::SeqCst),
            0,
            "inner must not be called when the wrapper denies the read"
        );

        let allowed = tool
            .execute(
                serde_json::json!({"path": allow_root.join("public/file.txt").to_str().unwrap()}),
            )
            .await
            .unwrap();
        assert!(
            allowed.success,
            "a sibling under the same allow root but outside the denied subtree must pass: {:?}",
            allowed.error
        );
        assert_eq!(counter.load(Ordering::SeqCst), 1);
    }

    // ── Composition test ──────────────────────────────────────────────────────

    struct ContextAwareTool {
        calls: Arc<AtomicUsize>,
        tokens: Arc<std::sync::Mutex<Vec<tokio_util::sync::CancellationToken>>>,
    }

    zeroclaw_api::mock_tool_attribution!(ContextAwareTool);

    #[async_trait]
    impl Tool for ContextAwareTool {
        fn name(&self) -> &str {
            "context_aware"
        }
        fn description(&self) -> &str {
            "Records explicit execution contexts"
        }
        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({})
        }
        async fn execute(&self, _args: serde_json::Value) -> anyhow::Result<ToolResult> {
            anyhow::bail!("the wrapper must forward execute_with_context")
        }
        async fn execute_with_context(
            &self,
            _args: serde_json::Value,
            context: &ToolExecutionContext,
        ) -> anyhow::Result<ToolResult> {
            context
                .run(async {
                    self.calls.fetch_add(1, Ordering::SeqCst);
                    self.tokens.lock().unwrap().push(
                        ToolExecutionContext::current()
                            .unwrap()
                            .cancellation_token()
                            .unwrap()
                            .clone(),
                    );
                    Ok(ToolResult::ok("ok"))
                })
                .await
        }
    }

    #[tokio::test]
    async fn tool_context_wrapper_chain_preserves_policy_and_forwards_token() {
        let sec = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Full,
            workspace_dir: std::env::temp_dir(),
            max_actions_per_hour: 1,
            ..SecurityPolicy::default()
        });
        let calls = Arc::new(AtomicUsize::new(0));
        let tokens = Arc::new(std::sync::Mutex::new(Vec::new()));
        let tool = RateLimitedTool::new(
            PathGuardedTool::new(
                ContextAwareTool {
                    calls: calls.clone(),
                    tokens: tokens.clone(),
                },
                sec.clone(),
                PathAccessMode::Read,
            ),
            sec,
        );
        let token = tokio_util::sync::CancellationToken::new();
        let context = ToolExecutionContext::new(Some(token.clone()));

        let blocked = tool
            .execute_with_context(
                serde_json::json!({"path": absolute_path_outside_workspace()}),
                &context,
            )
            .await
            .unwrap();
        assert!(!blocked.success);
        assert!(blocked.error.unwrap().contains("Path blocked"));
        assert_eq!(calls.load(Ordering::SeqCst), 0);

        // A rejected path releases the reservation, and the legacy wrapper
        // entrypoint must still forward the active explicit context.
        let allowed = context
            .run(tool.execute(serde_json::json!({"path": "src/main.rs"})))
            .await
            .unwrap();
        assert!(allowed.success);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let exhausted = tool
            .execute_with_context(serde_json::json!({"path": "src/main.rs"}), &context)
            .await
            .unwrap();
        assert!(!exhausted.success);
        assert!(exhausted.error.unwrap().contains("Rate limit exceeded"));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        token.cancel();
        assert!(tokens.lock().unwrap()[0].is_cancelled());
    }

    #[tokio::test]
    async fn tool_context_wrapper_cancellation_releases_rate_reservation() {
        let sec = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Full,
            workspace_dir: std::env::temp_dir(),
            max_actions_per_hour: 1,
            ..SecurityPolicy::default()
        });
        let entered = Arc::new(Notify::new());
        let tool = RateLimitedTool::new(
            BlockingTool {
                entered: entered.clone(),
                release: Arc::new(Notify::new()),
            },
            sec.clone(),
        );
        let token = tokio_util::sync::CancellationToken::new();
        let context = ToolExecutionContext::new(Some(token.clone()));
        let mut call = Box::pin(tool.execute_with_context(serde_json::json!({}), &context));
        tokio::select! {
            result = &mut call => panic!("blocking tool completed early: {result:?}"),
            () = entered.notified() => {},
            () = tokio::time::sleep(std::time::Duration::from_secs(5)) => panic!("blocking tool did not start")
        }
        token.cancel();
        let error = tokio::time::timeout(std::time::Duration::from_secs(1), call)
            .await
            .expect("cancellation should release the reservation")
            .unwrap_err();
        assert!(error.is::<zeroclaw_api::tool::ToolExecutionCancelled>());

        let (inner, calls) = CountingTool::new();
        assert!(
            RateLimitedTool::new(inner, sec)
                .execute(serde_json::json!({}))
                .await
                .unwrap()
                .success
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn composed_wrappers_both_enforce() {
        // RateLimited(PathGuarded(CountingTool)) — path check happens inside
        // the rate-limit window, so a forbidden path must still be blocked
        // (and not consume a rate-limit slot).
        let sec = policy(AutonomyLevel::Full);
        let (inner, counter) = CountingTool::new();
        let tool = RateLimitedTool::new(
            PathGuardedTool::new(inner, sec.clone(), PathAccessMode::Read),
            sec,
        );

        let blocked = tool
            .execute(serde_json::json!({"path": absolute_path_outside_workspace()}))
            .await
            .unwrap();
        assert!(!blocked.success);
        assert_eq!(counter.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn rate_limited_does_not_consume_budget_on_failure() {
        // Inner tool that always reports failure (e.g. validation error).
        // Its reservation must be released so a later successful call can run.
        struct AlwaysFails;
        impl ::zeroclaw_api::attribution::Attributable for AlwaysFails {
            fn role(&self) -> ::zeroclaw_api::attribution::Role {
                ::zeroclaw_api::attribution::Role::Tool(
                    ::zeroclaw_api::attribution::ToolKind::Plugin,
                )
            }
            fn alias(&self) -> &str {
                <Self as Tool>::name(self)
            }
        }
        #[async_trait]
        impl Tool for AlwaysFails {
            fn name(&self) -> &str {
                "always_fails"
            }
            fn description(&self) -> &str {
                ""
            }
            fn parameters_schema(&self) -> serde_json::Value {
                serde_json::json!({})
            }
            async fn execute(&self, _args: serde_json::Value) -> anyhow::Result<ToolResult> {
                Ok(ToolResult {
                    success: false,
                    output: ToolOutput::default(),
                    error: Some("validation failed".into()),
                })
            }
        }

        let sec = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Full,
            workspace_dir: std::env::temp_dir(),
            max_actions_per_hour: 1,
            ..SecurityPolicy::default()
        });
        let failing = RateLimitedTool::new(AlwaysFails, sec.clone());

        // Three failed calls — none should consume the single-slot budget.
        for _ in 0..3 {
            let r = failing.execute(serde_json::json!({})).await.unwrap();
            assert!(!r.success);
            assert!(r.error.unwrap().contains("validation failed"));
        }

        // Now a fresh successful tool wrapped against the same policy must
        // still have its slot available.
        let (success_inner, counter) = CountingTool::new();
        let succeeding = RateLimitedTool::new(success_inner, sec);
        let r = succeeding.execute(serde_json::json!({})).await.unwrap();
        assert!(r.success);
        assert_eq!(counter.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn rate_limited_releases_budget_on_inner_error() {
        struct AlwaysErrors;
        zeroclaw_api::mock_tool_attribution!(AlwaysErrors);

        #[async_trait]
        impl Tool for AlwaysErrors {
            fn name(&self) -> &str {
                "always_errors"
            }
            fn description(&self) -> &str {
                ""
            }
            fn parameters_schema(&self) -> serde_json::Value {
                serde_json::json!({})
            }
            async fn execute(&self, _args: serde_json::Value) -> anyhow::Result<ToolResult> {
                anyhow::bail!("inner error")
            }
        }

        let sec = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Full,
            workspace_dir: std::env::temp_dir(),
            max_actions_per_hour: 1,
            ..SecurityPolicy::default()
        });
        let erroring = RateLimitedTool::new(AlwaysErrors, sec.clone());
        assert!(erroring.execute(serde_json::json!({})).await.is_err());

        let (inner, calls) = CountingTool::new();
        let succeeding = RateLimitedTool::new(inner, sec);
        assert!(
            succeeding
                .execute(serde_json::json!({}))
                .await
                .unwrap()
                .success
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn rate_limited_releases_budget_when_call_is_cancelled() {
        let sec = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Full,
            workspace_dir: std::env::temp_dir(),
            max_actions_per_hour: 1,
            ..SecurityPolicy::default()
        });
        let entered = Arc::new(Notify::new());
        let tool = RateLimitedTool::new(
            BlockingTool {
                entered: entered.clone(),
                release: Arc::new(Notify::new()),
            },
            sec.clone(),
        );
        let call = zeroclaw_spawn::spawn!(async move { tool.execute(serde_json::json!({})).await });
        entered.notified().await;
        call.abort();
        assert!(call.await.unwrap_err().is_cancelled());

        let (inner, calls) = CountingTool::new();
        let succeeding = RateLimitedTool::new(inner, sec);
        assert!(
            succeeding
                .execute(serde_json::json!({}))
                .await
                .unwrap()
                .success
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn rate_limited_releases_budget_when_inner_panics() {
        struct PanickingTool;
        zeroclaw_api::mock_tool_attribution!(PanickingTool);

        #[async_trait]
        impl Tool for PanickingTool {
            fn name(&self) -> &str {
                "panicking"
            }
            fn description(&self) -> &str {
                ""
            }
            fn parameters_schema(&self) -> serde_json::Value {
                serde_json::json!({})
            }
            async fn execute(&self, _args: serde_json::Value) -> anyhow::Result<ToolResult> {
                panic!("inner panic")
            }
        }

        let sec = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Full,
            workspace_dir: std::env::temp_dir(),
            max_actions_per_hour: 1,
            ..SecurityPolicy::default()
        });
        let tool = RateLimitedTool::new(PanickingTool, sec.clone());
        let call = zeroclaw_spawn::spawn!(async move { tool.execute(serde_json::json!({})).await });
        assert!(call.await.unwrap_err().is_panic());

        let (inner, calls) = CountingTool::new();
        let succeeding = RateLimitedTool::new(inner, sec);
        assert!(
            succeeding
                .execute(serde_json::json!({}))
                .await
                .unwrap()
                .success
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn composed_wrappers_path_block_preserves_budget() {
        // RateLimited(PathGuarded(CountingTool)) — PathGuard blocks the call,
        // budget must NOT be consumed, so a subsequent allowed call still runs.
        let sec = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Full,
            workspace_dir: std::env::temp_dir(),
            max_actions_per_hour: 1,
            ..SecurityPolicy::default()
        });
        let (inner, counter) = CountingTool::new();
        let tool = RateLimitedTool::new(
            PathGuardedTool::new(inner, sec.clone(), PathAccessMode::Read),
            sec,
        );

        let blocked = tool
            .execute(serde_json::json!({"path": absolute_path_outside_workspace()}))
            .await
            .unwrap();
        assert!(!blocked.success);
        assert_eq!(counter.load(Ordering::SeqCst), 0);

        // Budget intact: an allowed call should still pass.
        let allowed = tool
            .execute(serde_json::json!({"path": "src/main.rs"}))
            .await
            .unwrap();
        assert!(allowed.success, "budget should still have a slot");
        assert_eq!(counter.load(Ordering::SeqCst), 1);
    }
}
