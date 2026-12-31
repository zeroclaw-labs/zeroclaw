//! Dispatch-scoped restrictions for ADR-012.
//!
//! The caller still owns authentication, agent lifetime, tool admission and
//! reporting. A pinned policy is a capability for one admitted dispatch, never
//! a replacement for the published config or a daemon-wide acknowledgement.
//! Pass it explicitly to participating tasks. Detached work must call
//! [`DispatchPolicy::pin`] again when admitted.
use super::{SecurityPolicy, allowlist_covers, parse_allowlist_entry};
use crate::live::{ConfigRevision, LiveConfigHandle, LiveConfigReadGuard};
use crate::schema::{Config, RuntimeProfileConfig, SessionPromptApproval};
use std::path::PathBuf;
use std::sync::Arc;

/// These failures intentionally carry no profile values or paths.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum DispatchPolicyError {
    #[error("missing policy scope")]
    MissingScope,
    #[error("policy scope belongs to another dispatch target or revision")]
    MismatchedScope,
    #[error("agent or policy binding changed, reload required")]
    BindingChanged,
    #[error("child policy exceeds the pinned parent policy")]
    ChildExceedsParent,
}

/// A short-lived, immutable policy shared by the tasks of one dispatch.
#[derive(Clone)]
pub struct DispatchPolicy {
    revision: ConfigRevision,
    agent: Arc<str>,
    effective: Arc<SecurityPolicy>,
}

/// Registration provenance for the concrete native tools of one agent.
/// Hold the existing installed ceiling and a live authority handle, never a
/// second, separately published policy. A deliberately selected session cwd
/// retains the original agent workspace with the access it had there.
#[derive(Clone)]
pub struct NativeToolPolicy {
    live: LiveConfigHandle,
    agent: String,
    original_workspace: PathBuf,
    workspace: RegisteredWorkspace,
    installed: Arc<SecurityPolicy>,
    // Approval wiring the policy itself has no field for. A running session
    // reads it from the config it was built from.
    session_prompt_approval: SessionPromptApproval,
    // The shell keeps the timeout it was built with, also an inherited one.
    shell_timeout_secs: u64,
    // Only bounded children carry this. Share their existing registration
    // config and keep the actual aliases traversed, never a second policy.
    bounded: Option<(Arc<Config>, Vec<Hop>)>,
}

/// An agent of a bounded chain and the config its grants are held to.
type Hop = (String, Arc<Config>);

#[derive(Clone, Copy)]
enum RegisteredWorkspace {
    Agent,
    Session,
    Scheduled { base_exclusions: usize },
}

impl NativeToolPolicy {
    pub fn new(
        live: LiveConfigHandle,
        agent: &str,
        original: &crate::schema::Config,
        installed: Arc<SecurityPolicy>,
    ) -> Self {
        let original_workspace = original.agent_workspace_dir(agent);
        // Classify the registration from its own installation once. Never
        // infer a session scope from a later publication that removed a root.
        let session_workspace = original
            .risk_profile_for_agent(agent)
            .is_some_and(|profile| {
                let mut projected = SecurityPolicy::project_agent_policy(
                    original,
                    agent,
                    profile,
                    &original_workspace,
                );
                projected.rebase_to_session_cwd(installed.workspace_dir.clone());
                projected.allowed_roots == installed.allowed_roots
                    && projected.allowed_roots_read_only == installed.allowed_roots_read_only
                    && projected.allowed_roots_write_only == installed.allowed_roots_write_only
            });
        Self {
            live,
            agent: agent.to_owned(),
            original_workspace,
            workspace: if session_workspace {
                RegisteredWorkspace::Session
            } else {
                RegisteredWorkspace::Agent
            },
            shell_timeout_secs: installed.effective_shell_timeout_secs(original),
            installed,
            session_prompt_approval: original.session_prompt_approval_for_agent(Some(agent)),
            bounded: None,
        }
    }

    /// The scheduler, or the driver of a headless SOP step, supplies the run
    /// workspace and appends extra tool exclusions. Neither is a user-selected
    /// session or a new root.
    pub fn for_scheduled_run(
        live: LiveConfigHandle,
        agent: &str,
        original: &crate::schema::Config,
        installed: Arc<SecurityPolicy>,
    ) -> Result<Self, DispatchPolicyError> {
        let profile = original
            .risk_profile_for_agent(agent)
            .ok_or(DispatchPolicyError::BindingChanged)?;
        if !installed
            .excluded_tools
            .as_deref()
            .unwrap_or_default()
            .starts_with(&profile.excluded_tools)
        {
            return Err(DispatchPolicyError::BindingChanged);
        }
        let mut source = Self::new(live, agent, original, installed);
        source.workspace = RegisteredWorkspace::Scheduled {
            base_exclusions: profile.excluded_tools.len(),
        };
        Ok(source)
    }

    /// A bounded child borrows the original objects. Every later invocation
    /// must still satisfy the owner's ceiling and every intervening grant.
    /// `admitted` is the config the target was admitted from.
    pub fn bounded_child(
        &self,
        original: &Arc<Config>,
        caller: &str,
        target: &str,
        admitted: Option<&Config>,
    ) -> Result<Arc<Self>, DispatchPolicyError> {
        self.require_caller(original, caller)?;
        let grants = match Self::later_admission(original, target, admitted) {
            Some(admitted) => Arc::new(admitted.clone()),
            None => Arc::clone(original),
        };
        let mut child = self.clone();
        let (_, lineage) = child.bounded.get_or_insert_with(|| {
            let owner = (self.agent.clone(), Arc::clone(original));
            (Arc::clone(original), vec![owner])
        });
        lineage.push((target.to_owned(), grants));
        child.require_installed()?;
        Ok(Arc::new(child))
    }

    /// The admission of a target the registration has no enabled agent for.
    /// There is no earlier grant to hold such an agent to, so its admission
    /// is the one it keeps. A registered target never adopts a newer config
    /// this way.
    fn later_admission<'a>(
        original: &Config,
        target: &str,
        admitted: Option<&'a Config>,
    ) -> Option<&'a Config> {
        admitted.filter(|_| !original.agent(target).is_some_and(|agent| agent.enabled))
    }

    fn require_caller(&self, original: &Config, caller: &str) -> Result<(), DispatchPolicyError> {
        let matches = match &self.bounded {
            None => self.agent == caller,
            Some((registration, lineage)) => {
                std::ptr::eq(registration.as_ref(), original)
                    && lineage.last().is_some_and(|(owner, _)| owner == caller)
            }
        };
        if !matches {
            return Err(DispatchPolicyError::MismatchedScope);
        }
        Ok(())
    }

    /// A concrete tool that cannot project new restrictions must refuse
    /// further calls until its owner installs a compatible registry.
    pub fn require_installed(&self) -> Result<(), DispatchPolicyError> {
        self.require_installed_at(&self.live.read())
    }

    fn require_installed_at(
        &self,
        current: &LiveConfigReadGuard<'_>,
    ) -> Result<(), DispatchPolicyError> {
        let pinned =
            DispatchPolicy::pin_with_workspace(current, &self.agent, &self.installed, Some(self))?;
        if !Arc::ptr_eq(&pinned.effective, &self.installed) {
            return Err(DispatchPolicyError::BindingChanged);
        }
        Ok(())
    }

    /// Recheck both owners on one publication before a queued delegation
    /// runs. A changed target is refused while its registered grants differ.
    /// `admitted` is the config the target was admitted from.
    pub fn require_delegate(
        &self,
        live: &LiveConfigHandle,
        original: &Config,
        caller: &str,
        target: &str,
        admitted: Option<&Config>,
    ) -> Result<(), DispatchPolicyError> {
        if !self.live.same_storage(live) {
            return Err(DispatchPolicyError::MismatchedScope);
        }
        self.require_caller(original, caller)?;
        let current = self.live.read_recursive();
        self.require_installed_at(&current)?;
        // Bounded registrations already checked the entire lineage under
        // this guard. A root registration still needs its own grants checked.
        if self.bounded.is_none() {
            Self::require_same_grants(original, &current, caller)?;
        }
        let grants = Self::later_admission(original, target, admitted).unwrap_or(original);
        Self::require_same_grants(grants, &current, target)
    }

    fn require_same_grants(
        registered: &Config,
        current: &Config,
        alias: &str,
    ) -> Result<(), DispatchPolicyError> {
        if Self::delegation_inputs(registered, alias)? != Self::delegation_inputs(current, alias)? {
            return Err(DispatchPolicyError::BindingChanged);
        }
        Ok(())
    }

    // Compare the registered bindings and whatever the risk/runtime profiles
    // grant or limit, without retaining, publishing or logging the serialized
    // view. Provider selection has its own turn boundary. Neither the order of
    // the commands nor a blank among them alters the set of grants. A profile
    // setting is compared unless it is reset below, so a new one stops
    // delegation until someone has judged it.
    fn delegation_inputs(
        config: &Config,
        alias: &str,
    ) -> Result<serde_json::Value, DispatchPolicyError> {
        fn bundles<'a, T>(
            aliases: &'a [String],
            catalog: &'a std::collections::HashMap<String, T>,
        ) -> Vec<(&'a String, Option<&'a T>)> {
            aliases.iter().map(|key| (key, catalog.get(key))).collect()
        }
        let agent = config
            .agent(alias)
            .filter(|a| a.enabled)
            .ok_or(DispatchPolicyError::BindingChanged)?;
        let mut risk = config
            .risk_profile_for_agent(alias)
            .ok_or(DispatchPolicyError::BindingChanged)?
            .clone();
        risk.allowed_commands
            .retain(|entry| parse_allowlist_entry(entry).is_some());
        risk.allowed_commands.sort_unstable();
        // How much of an argument the approval prompt shows, not when it asks.
        risk.approval_preview_chars = 0;
        // How the target's own loop builds its requests and keeps its history.
        // None of these decides whether a call may run.
        let runtime = config
            .runtime_profile_for_agent(alias)
            .map(|profile| RuntimeProfileConfig {
                max_history_messages: None,
                max_context_tokens: None,
                context_compact_ratio: None,
                compact_context: None,
                parallel_tools: None,
                single_tool_rounds: None,
                tool_elicitation: None,
                deferred_builtin_tools: false,
                max_system_prompt_chars: None,
                max_tool_result_chars: None,
                keep_tool_context_turns: None,
                memory_recall_limit: None,
                thinking: Default::default(),
                history_pruning: Default::default(),
                eval: Default::default(),
                ..profile.clone()
            });
        serde_json::to_value((
            &config.config_path,
            &config.data_dir,
            config.agent_workspace_dir(alias),
            &agent.workspace,
            &agent.risk_profile,
            &agent.runtime_profile,
            bundles(&agent.skill_bundles, &config.skill_bundles),
            bundles(&agent.knowledge_bundles, &config.knowledge_bundles),
            bundles(&agent.mcp_bundles, &config.mcp_bundles),
            agent.acp_enable_mcp,
            &agent.channels,
            agent.delegate_same_risk_profile,
            &agent.delegates,
            &risk,
            &runtime,
            (&config.delegate, config.tools.selection()),
        ))
        .map_err(|_| DispatchPolicyError::BindingChanged)
    }

    pub fn admit(
        &self,
        owner: &Arc<SecurityPolicy>,
    ) -> Result<Arc<SecurityPolicy>, DispatchPolicyError> {
        if !Arc::ptr_eq(owner, &self.installed) {
            return Err(DispatchPolicyError::BindingChanged);
        }
        let pinned =
            DispatchPolicy::pin_with_workspace(&self.live.read(), &self.agent, owner, Some(self))?;
        Ok(pinned.effective)
    }
}

impl DispatchPolicy {
    /// Pin the latest restrictions at admission. The supplied installed policy
    /// remains a ceiling: grants that exceed it still need a reload. No other
    /// fields from the live risk profile are adopted.
    pub fn pin(
        live: &LiveConfigHandle,
        agent: &str,
        installed: &Arc<SecurityPolicy>,
    ) -> Result<Self, DispatchPolicyError> {
        Self::pin_with_workspace(&live.read(), agent, installed, None)
    }

    fn pin_with_workspace(
        config: &LiveConfigReadGuard<'_>,
        agent: &str,
        installed: &Arc<SecurityPolicy>,
        registration: Option<&NativeToolPolicy>,
    ) -> Result<Self, DispatchPolicyError> {
        if let Some((_, lineage)) = registration.and_then(|r| r.bounded.as_ref()) {
            for (alias, grants) in lineage {
                NativeToolPolicy::require_same_grants(grants, config, alias)?;
            }
        }
        let binding = config
            .agent(agent)
            .ok_or(DispatchPolicyError::BindingChanged)?;
        if !binding.enabled
            || binding.risk_profile.trim() != installed.risk_profile_name
            || installed.config_path.as_ref() != Some(&config.config_path)
            || installed.data_dir.as_ref() != Some(&config.data_dir)
        {
            return Err(DispatchPolicyError::BindingChanged);
        }
        let profile = config
            .risk_profile_for_agent(agent)
            .ok_or(DispatchPolicyError::BindingChanged)?;
        let workspace = config.agent_workspace_dir(agent);
        if registration.is_some_and(|registered| {
            registered.original_workspace != workspace
                || (registered.session_prompt_approval == SessionPromptApproval::Disabled
                    && config.session_prompt_approval_for_agent(Some(agent))
                        == SessionPromptApproval::Required)
        }) {
            return Err(DispatchPolicyError::BindingChanged);
        }
        let mut published =
            SecurityPolicy::project_agent_policy(config, agent, profile, &workspace);
        match registration.map(|registered| registered.workspace) {
            Some(RegisteredWorkspace::Session) => {
                // Give the publication the shape of a trusted session. The
                // comparison below refuses a root it no longer grants.
                published.rebase_to_session_cwd(installed.workspace_dir.clone());
            }
            Some(RegisteredWorkspace::Scheduled { base_exclusions }) => {
                // The scheduler may only append denials. Validate the exact
                // original prefix and all root grants on every publication.
                let exclusions = installed.excluded_tools.as_deref().unwrap_or_default();
                if exclusions.get(..base_exclusions) != Some(profile.excluded_tools.as_slice())
                    || published.allowed_roots != installed.allowed_roots
                    || published.allowed_roots_read_only != installed.allowed_roots_read_only
                    || published.allowed_roots_write_only != installed.allowed_roots_write_only
                {
                    return Err(DispatchPolicyError::BindingChanged);
                }
                published.workspace_dir.clone_from(&installed.workspace_dir);
                published
                    .excluded_tools
                    .clone_from(&installed.excluded_tools);
            }
            _ => {}
        }
        if installed.workspace_dir != published.workspace_dir {
            return Err(DispatchPolicyError::BindingChanged);
        }
        if let Some(registered) = registration {
            // Zero inherits the global timeout. The registration knows both
            // sides of that, so compare the timeouts in force and not the
            // profile values, which would miss a shorter global one.
            if registered.shell_timeout_secs > published.effective_shell_timeout_secs(config) {
                return Err(DispatchPolicyError::BindingChanged);
            }
            published.shell_timeout_secs = installed.shell_timeout_secs;
        }
        // These controls are outside the two-field overlay. If a new
        // binding would need different tool ownership or approval wiring,
        // refuse it until the corresponding owner is reconstructed.
        if withdraws(installed, &published)
            || installed.sandbox_enabled != published.sandbox_enabled
            || installed.sandbox_backend != published.sandbox_backend
            || installed.sandbox_image != published.sandbox_image
            || installed.firejail_args != published.firejail_args
            || installed.file_read_allowed_patterns != published.file_read_allowed_patterns
            || installed.allowlist_has_wildcard() != published.allowlist_has_wildcard()
            // The same denied path can mean less when it is a default.
            || installed.sandbox_inputs.deny_read_is_canonical
                != published.sandbox_inputs.deny_read_is_canonical
        {
            return Err(DispatchPolicyError::BindingChanged);
        }
        let mut scope = Self {
            revision: config.revision(),
            agent: Arc::from(agent),
            effective: Arc::clone(installed),
        };
        scope.restrict(&published.allowed_commands, &published.forbidden_paths);
        // The full comparison looks every path up on disk, several times. An
        // unchanged policy can't exceed itself, wherever its paths lead now.
        // Never remember an answer instead: a moved link publishes nothing.
        published.tracker = installed.tracker.clone();
        if *scope.effective != published {
            scope
                .effective
                .ensure_no_escalation_beyond(&published)
                .map_err(|_| DispatchPolicyError::BindingChanged)?;
        }
        Ok(scope)
    }

    /// Restrict an already authorized bounded child at the same revision.
    /// A publication during delegation requires fresh admission. A child
    /// must already share its parent's action budget.
    pub fn delegate(
        &self,
        live: &LiveConfigHandle,
        agent: &str,
        installed: &Arc<SecurityPolicy>,
    ) -> Result<Self, DispatchPolicyError> {
        let mut child = Self::pin(live, agent, installed)?;
        if child.revision != self.revision {
            return Err(DispatchPolicyError::MismatchedScope);
        }
        if !Arc::ptr_eq(&self.effective.tracker.buckets, &installed.tracker.buckets) {
            return Err(DispatchPolicyError::ChildExceedsParent);
        }
        child.restrict(
            &self.effective.allowed_commands,
            &self.effective.forbidden_paths,
        );
        child
            .effective
            .ensure_no_escalation_beyond(&self.effective)
            .map_err(|_| DispatchPolicyError::ChildExceedsParent)?;
        Ok(child)
    }

    pub fn revision(&self) -> ConfigRevision {
        self.revision
    }

    /// Resolve against the dispatch's recorded target and revision, never
    /// against the newest publication half-way through the operation.
    pub fn require<'a>(
        scope: Option<&'a Self>,
        agent: &str,
        revision: ConfigRevision,
    ) -> Result<&'a SecurityPolicy, DispatchPolicyError> {
        let scope = scope.ok_or(DispatchPolicyError::MissingScope)?;
        if scope.revision != revision || scope.agent.as_ref() != agent {
            return Err(DispatchPolicyError::MismatchedScope);
        }
        Ok(&scope.effective)
    }

    fn restrict(&mut self, commands: &[String], forbidden: &[String]) {
        // Copy on change only. Cloning SecurityPolicy shares the tracker's
        // existing buckets, including outstanding reservations.
        let retained = |entry: &String| allowlist_covers(commands, entry);
        if commands != self.effective.allowed_commands
            && !self.effective.allowed_commands.iter().all(retained)
        {
            Arc::make_mut(&mut self.effective)
                .allowed_commands
                .retain(retained);
        }
        for path in forbidden {
            if !self.effective.forbidden_paths.contains(path) {
                Arc::make_mut(&mut self.effective)
                    .forbidden_paths
                    .push(path.clone());
            }
        }
    }
}

/// Whether `published` takes away a tool, an approval or a delegation right
/// that `installed` still grants. A looser setting needs no refusal: the
/// installed one stays in force until the owner is rebuilt.
fn withdraws(installed: &SecurityPolicy, published: &SecurityPolicy) -> bool {
    fn lacks(list: &[String], names: &[String]) -> bool {
        names.iter().any(|name| !list.contains(name))
    }
    let allowed = match (&installed.allowed_tools, &published.allowed_tools) {
        (_, None) => false,
        (None, Some(_)) => true,
        (Some(installed), Some(published)) => lacks(published, installed),
    };
    let excluded = |policy: &SecurityPolicy| policy.excluded_tools.clone().unwrap_or_default();
    allowed
        || lacks(&excluded(installed), &excluded(published))
        || lacks(&published.auto_approve, &installed.auto_approve)
        || lacks(&installed.always_ask, &published.always_ask)
        || (installed.delegation_policy.permits() && !published.delegation_policy.permits())
}

#[cfg(test)]
mod tests {
    use super::{DispatchPolicy, DispatchPolicyError as Refusal};
    use crate::live::LiveConfig;
    use crate::policy::SecurityPolicy;
    use crate::schema::{AliasedAgentConfig, Config, RiskProfileConfig};
    use std::sync::Arc;

    fn fixture() -> (tempfile::TempDir, LiveConfig, Arc<SecurityPolicy>) {
        let tmp = tempfile::tempdir().unwrap();
        let mut config = Config {
            config_path: tmp.path().join("config.toml"),
            data_dir: tmp.path().join("data"),
            ..Config::default()
        };
        config.agents.insert(
            "worker".into(),
            AliasedAgentConfig {
                risk_profile: "bounded".into(),
                ..Default::default()
            },
        );
        config.risk_profiles.insert(
            "bounded".into(),
            RiskProfileConfig {
                allowed_commands: vec!["echo".into(), "pwd".into()],
                forbidden_paths: Vec::new(),
                ..Default::default()
            },
        );
        let mut policy = SecurityPolicy::for_agent(&config, "worker").unwrap();
        policy.max_actions_per_hour = 2;
        (tmp, LiveConfig::new(config), Arc::new(policy))
    }

    #[test]
    fn delegation_checks_the_registered_caller_and_every_bounded_hop() {
        let (_tmp, live, installed) = fixture();
        let handle = live.handle();
        let mut config = handle.snapshot();
        for alias in ["middle", "leaf"] {
            config
                .agents
                .insert(alias.into(), config.agents["worker"].clone());
        }
        live.publish(live.next_revision().unwrap(), config.clone())
            .unwrap();
        let original = Arc::new(config);
        let root = super::NativeToolPolicy::new(handle.clone(), "worker", &original, installed);
        root.require_delegate(&handle, &original, "worker", "middle", None)
            .unwrap();
        assert_eq!(
            root.require_delegate(&handle, &original, "middle", "leaf", None),
            Err(Refusal::MismatchedScope)
        );
        let middle = root
            .bounded_child(&original, "worker", "middle", None)
            .unwrap();
        middle
            .require_delegate(&handle, &original, "middle", "leaf", None)
            .unwrap();
        assert_eq!(
            middle.require_delegate(&handle, &original, "worker", "leaf", None),
            Err(Refusal::MismatchedScope)
        );
        let other = original.as_ref().clone();
        assert_eq!(
            middle.require_delegate(&handle, &other, "middle", "leaf", None),
            Err(Refusal::MismatchedScope)
        );
    }

    #[test]
    fn equivalent_publications_do_not_interrupt_delegate_admission() {
        let (_tmp, live, installed) = fixture();
        let handle = live.handle();
        let mut original = handle.snapshot();
        original
            .agents
            .insert("leaf".into(), original.agents["worker"].clone());
        live.publish(live.next_revision().unwrap(), original.clone())
            .unwrap();
        let root = super::NativeToolPolicy::new(handle.clone(), "worker", &original, installed);
        let ready = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            let writer = scope.spawn(|| {
                ready.wait();
                for _ in 0..64 {
                    live.publish(live.next_revision().unwrap(), original.clone())
                        .unwrap();
                }
            });
            ready.wait();
            for _ in 0..64 {
                root.require_delegate(&handle, &original, "worker", "leaf", None)
                    .unwrap();
            }
            writer.join().unwrap();
        });
    }

    #[test]
    fn delegation_compares_what_grants_or_restricts_and_nothing_else() {
        let (_tmp, live, installed) = fixture();
        let handle = live.handle();
        let mut config = handle.snapshot();
        let role = config.risk_profiles["bounded"].clone();
        config.risk_profiles.insert("peer".into(), role);
        config
            .runtime_profiles
            .insert("peer".into(), Default::default());
        for alias in ["middle", "leaf"] {
            let mut agent = config.agents["worker"].clone();
            agent.risk_profile = "peer".into();
            agent.runtime_profile = "peer".into();
            config.agents.insert(alias.into(), agent);
        }
        live.publish(live.next_revision().unwrap(), config.clone())
            .unwrap();
        let original = Arc::new(config);
        let root = super::NativeToolPolicy::new(handle.clone(), "worker", &original, installed);
        let middle = root
            .bounded_child(&original, "worker", "middle", None)
            .unwrap();
        let publish = |setting: &str, value: &str| {
            let mut next = original.as_ref().clone();
            next.set_prop(setting, value).unwrap();
            let [before, after] = [original.as_ref(), &next].map(|c| c.get_prop(setting).unwrap());
            assert_ne!(before, after, "{setting}");
            live.publish(live.next_revision().unwrap(), next).unwrap();
        };

        for (setting, value) in [
            (
                "risk_profiles.peer.allowed_commands",
                r#"["pwd", " ", "echo"]"#,
            ),
            ("risk_profiles.peer.approval_preview_chars", "100"),
            ("runtime_profiles.peer.compact_context", "true"),
            ("runtime_profiles.peer.context_compact_ratio", "0.9"),
            ("runtime_profiles.peer.deferred_builtin_tools", "true"),
            ("runtime_profiles.peer.eval.max_retries", "9"),
            ("runtime_profiles.peer.history_pruning.enabled", "true"),
            ("runtime_profiles.peer.keep_tool_context_turns", "0"),
            ("runtime_profiles.peer.max_context_tokens", "9000"),
            ("runtime_profiles.peer.max_history_messages", "9"),
            ("runtime_profiles.peer.max_system_prompt_chars", "9000"),
            ("runtime_profiles.peer.max_tool_result_chars", "9000"),
            ("runtime_profiles.peer.memory_recall_limit", "1"),
            ("runtime_profiles.peer.parallel_tools", "true"),
            ("runtime_profiles.peer.single_tool_rounds", "true"),
            ("runtime_profiles.peer.thinking.native_thinking", "true"),
            ("runtime_profiles.peer.tool_elicitation", "true"),
            ("tools.optional", r#"["*", "calculator"]"#),
        ] {
            publish(setting, value);
            // A new delegation, and a tool a running child already holds.
            root.require_delegate(&handle, &original, "worker", "leaf", None)
                .unwrap_or_else(|error| panic!("{setting}: {error}"));
            middle
                .require_installed()
                .unwrap_or_else(|error| panic!("{setting}: {error}"));
        }

        // Grants, limits and tool selection, whichever way they move.
        for (setting, value) in [
            ("risk_profiles.peer.allowed_commands", r#"["echo"]"#),
            ("risk_profiles.peer.always_ask", r#"["shell"]"#),
            ("risk_profiles.peer.auto_approve", r#"["shell"]"#),
            ("risk_profiles.peer.excluded_tools", r#"["shell"]"#),
            ("risk_profiles.peer.sandbox_enabled", "true"),
            ("runtime_profiles.peer.agentic", "true"),
            ("runtime_profiles.peer.agentic_timeout_secs", "900"),
            ("runtime_profiles.peer.builtin_skills", "true"),
            ("runtime_profiles.peer.delegation_timeout_secs", "900"),
            ("runtime_profiles.peer.max_actions_per_hour", "900"),
            ("runtime_profiles.peer.max_cost_per_day_cents", "900"),
            ("runtime_profiles.peer.max_delegation_depth", "9"),
            ("runtime_profiles.peer.max_execution_tree_iterations", "9"),
            ("runtime_profiles.peer.max_tool_iterations", "9"),
            ("runtime_profiles.peer.shell_max_memory_mb", "900"),
            ("runtime_profiles.peer.shell_timeout_secs", "900"),
            ("runtime_profiles.peer.strict_tool_parsing", "true"),
            ("delegate.timeout_secs", "900"),
            ("tools.optional", "[]"),
        ] {
            publish(setting, value);
            assert_eq!(
                [
                    root.require_delegate(&handle, &original, "worker", "leaf", None),
                    middle.require_installed(),
                ],
                [Err(Refusal::BindingChanged), Err(Refusal::BindingChanged)],
                "{setting}"
            );
        }
    }

    /// An agent created after the registration has no earlier grant to be held
    /// to, so its admission stands in for one. An agent the registration knows
    /// keeps its own.
    #[test]
    fn only_a_later_agent_is_held_to_its_admission() {
        let (_tmp, live, installed) = fixture();
        let handle = live.handle();
        let publish = |config: &Config| {
            live.publish(live.next_revision().unwrap(), config.clone())
                .unwrap();
        };
        let mut config = handle.snapshot();
        let mut peer = config.agents["worker"].clone();
        config.agents.insert("known".into(), peer.clone());
        let off = AliasedAgentConfig {
            enabled: false,
            ..peer.clone()
        };
        config.agents.insert("off".into(), off);
        publish(&config);
        let original = Arc::new(config);
        let root = super::NativeToolPolicy::new(handle.clone(), "worker", &original, installed);

        let mut grown = original.as_ref().clone();
        peer.skill_bundles.push("added".into());
        for alias in ["known", "off", "later"] {
            grown.agents.insert(alias.into(), peer.clone());
        }
        let require = |target, admitted| {
            root.require_delegate(&handle, &original, "worker", target, admitted)
        };
        for (target, admitted) in [
            ("known", None),
            ("known", Some(&grown)),
            ("off", None),
            ("later", None),
        ] {
            publish(&grown);
            assert_eq!(require(target, admitted), Err(Refusal::BindingChanged));
            let child = root.bounded_child(&original, "worker", target, admitted);
            assert!(matches!(child, Err(Refusal::BindingChanged)), "{target}");
        }
        for target in ["off", "later"] {
            publish(&grown);
            require(target, Some(&grown)).unwrap();
            let child = root
                .bounded_child(&original, "worker", target, Some(&grown))
                .unwrap();
            child.require_installed().unwrap();

            let mut changed = grown.clone();
            changed
                .agents
                .get_mut(target)
                .unwrap()
                .skill_bundles
                .clear();
            publish(&changed);
            assert_eq!(
                [require(target, Some(&grown)), child.require_installed()],
                [Err(Refusal::BindingChanged), Err(Refusal::BindingChanged)],
                "{target}"
            );
        }
    }

    #[test]
    fn registered_dispatch_requires_exact_owner_and_original_workspace() {
        let (_tmp, live, installed) = fixture();
        let handle = live.handle();
        let original = handle.snapshot();
        let source =
            super::NativeToolPolicy::new(handle.clone(), "worker", &original, installed.clone());
        assert!(Arc::ptr_eq(&source.admit(&installed).unwrap(), &installed));
        let other = Arc::new((*installed).clone());
        assert!(matches!(source.admit(&other), Err(Refusal::BindingChanged)));
        let mut wrong = original.clone();
        wrong.agents.get_mut("worker").unwrap().workspace.path =
            Some(original.data_dir.join("other"));
        let mismatched =
            super::NativeToolPolicy::new(handle.clone(), "worker", &wrong, installed.clone());
        assert!(matches!(
            mismatched.admit(&installed),
            Err(Refusal::BindingChanged)
        ));
        let mut custom = (*installed).clone();
        custom.workspace_dir = original.data_dir.join("chosen");
        let unbound = Arc::new(custom.clone());
        let unbound_source =
            super::NativeToolPolicy::new(handle.clone(), "worker", &original, unbound.clone());
        assert!(matches!(
            unbound_source.admit(&unbound),
            Err(Refusal::BindingChanged)
        ));
        custom.allowed_roots.push(original.data_dir.join("other"));
        let owner = Arc::new(custom);
        let mismatch =
            super::NativeToolPolicy::new(handle.clone(), "worker", &original, owner.clone());
        assert!(matches!(
            mismatch.admit(&owner),
            Err(Refusal::BindingChanged)
        ));
        let mut custom = (*owner).clone();
        custom.allowed_roots.pop();
        custom.allowed_roots.push(installed.workspace_dir.clone());
        let owner = Arc::new(custom);
        let bound = super::NativeToolPolicy::new(handle, "worker", &original, owner.clone());
        assert!(Arc::ptr_eq(&bound.admit(&owner).unwrap(), &owner));
        let mut changed = original.clone();
        changed
            .risk_profiles
            .get_mut("bounded")
            .unwrap()
            .allowed_roots
            .push(original.data_dir.join("additional").display().to_string());
        live.publish(live.next_revision().unwrap(), changed.clone())
            .unwrap();
        assert!(Arc::ptr_eq(&bound.admit(&owner).unwrap(), &owner));

        // Registered with that root, the session stops once it is withdrawn.
        let mut wider = SecurityPolicy::for_agent(&changed, "worker").unwrap();
        wider.rebase_to_session_cwd(original.data_dir.join("chosen"));
        let owner = Arc::new(wider);
        let bound = super::NativeToolPolicy::new(live.handle(), "worker", &changed, owner.clone());
        assert!(Arc::ptr_eq(&bound.admit(&owner).unwrap(), &owner));
        live.publish(live.next_revision().unwrap(), original)
            .unwrap();
        assert!(matches!(bound.admit(&owner), Err(Refusal::BindingChanged)));
    }

    /// A session in a directory of its own keeps what `sandbox_policy` gave
    /// and denied it in the agent workspace, next to the same entries here.
    #[test]
    fn registered_dispatch_follows_a_session_under_a_sandbox_policy() {
        let (tmp, live, _) = fixture();
        let handle = live.handle();
        let mut config = handle.snapshot();
        let profile = config.risk_profiles.get_mut("bounded").unwrap();
        profile.forbidden_paths = RiskProfileConfig::default().forbidden_paths;
        profile.sandbox_policy.deny_read = Some(vec!["private".into()]);
        profile.sandbox_policy.allow_read = Some(vec!["private/open".into()]);
        profile.sandbox_policy.deny_write = Some(vec!["locked".into()]);
        live.publish(live.next_revision().unwrap(), config.clone())
            .unwrap();
        let chosen = tmp.path().join("chosen");
        std::fs::create_dir_all(&chosen).unwrap();
        let mut session = SecurityPolicy::for_agent(&config, "worker").unwrap();
        let workspace = session.workspace_dir.clone();
        session.rebase_to_session_cwd(chosen.clone());
        let owner = Arc::new(session);
        let source = super::NativeToolPolicy::new(handle, "worker", &config, owner.clone());
        assert!(Arc::ptr_eq(&source.admit(&owner).unwrap(), &owner));

        let mut denied = config.clone();
        let profile = denied.risk_profiles.get_mut("bounded").unwrap();
        profile.sandbox_policy.deny_read = Some(vec!["private".into(), "second".into()]);
        live.publish(live.next_revision().unwrap(), denied).unwrap();
        let view = source.admit(&owner).unwrap();
        for root in [&workspace, &chosen] {
            assert!(owner.is_resolved_path_readable(&root.join("second/a.txt")));
            assert!(!view.is_resolved_path_readable(&root.join("second/a.txt")));
            assert!(!view.is_resolved_path_readable(&root.join("private/a.txt")));
            assert!(view.is_resolved_path_readable(&root.join("private/open/a.txt")));
        }

        for list in ["deny_write", "allow_write"] {
            let mut tighter = config.clone();
            let sandbox = &mut tighter
                .risk_profiles
                .get_mut("bounded")
                .unwrap()
                .sandbox_policy;
            match list {
                "deny_write" => sandbox.deny_write = Some(vec!["locked".into(), "more".into()]),
                _ => sandbox.allow_write = Some(Vec::new()),
            }
            live.publish(live.next_revision().unwrap(), tighter)
                .unwrap();
            assert!(
                matches!(source.admit(&owner), Err(Refusal::BindingChanged)),
                "{list}"
            );
        }
        live.publish(live.next_revision().unwrap(), config).unwrap();
        assert!(Arc::ptr_eq(&source.admit(&owner).unwrap(), &owner));
    }

    #[test]
    fn registered_dispatch_keeps_installed_ceiling_on_equivalent_or_wider_commands() {
        let (_tmp, live, installed) = fixture();
        let handle = live.handle();
        let mut config = handle.snapshot();
        let source = super::NativeToolPolicy::new(handle, "worker", &config, installed.clone());
        config
            .risk_profiles
            .get_mut("bounded")
            .unwrap()
            .allowed_commands
            .reverse();
        live.publish(live.next_revision().unwrap(), config.clone())
            .unwrap();
        source.require_installed().unwrap();
        config
            .risk_profiles
            .get_mut("bounded")
            .unwrap()
            .allowed_commands
            .push("newtool".into());
        live.publish(live.next_revision().unwrap(), config).unwrap();
        source.require_installed().unwrap();
        assert!(
            !source
                .admit(&installed)
                .unwrap()
                .is_command_allowed("newtool")
        );
    }

    #[test]
    fn registered_dispatch_refuses_a_changed_session_prompt_approval() {
        use crate::schema::SessionPromptApproval::{Disabled, Required};
        let (_tmp, live, installed) = fixture();
        let handle = live.handle();
        let mut original = handle.snapshot();
        original.session_prompt_approval = Disabled;
        live.publish(live.next_revision().unwrap(), original.clone())
            .unwrap();
        let source = super::NativeToolPolicy::new(handle, "worker", &original, installed);
        source.require_installed().unwrap();
        for scope in ["installation", "profile"] {
            let mut next = original.clone();
            match scope {
                "installation" => next.session_prompt_approval = Required,
                _ => {
                    let profile = next.risk_profiles.get_mut("bounded").unwrap();
                    profile.session_prompt_approval = Some(Required);
                }
            }
            live.publish(live.next_revision().unwrap(), next).unwrap();
            assert_eq!(
                source.require_installed(),
                Err(Refusal::BindingChanged),
                "{scope}"
            );
        }
        // An override that settles on the same answer changes nothing.
        let mut same = original;
        same.session_prompt_approval = Required;
        let profile = same.risk_profiles.get_mut("bounded").unwrap();
        profile.session_prompt_approval = Some(Disabled);
        live.publish(live.next_revision().unwrap(), same).unwrap();
        source.require_installed().unwrap();
    }

    /// The installed policy stays in force until a reload, so only an edit
    /// that takes something away has to stop the tools before that.
    #[test]
    fn registered_dispatch_outlasts_looser_tool_settings_only() {
        use crate::autonomy::DelegationMode::{Allow, Forbidden};
        use crate::schema::SessionPromptApproval::{Disabled, Required};
        type Edit = (&'static str, fn(&mut RiskProfileConfig));
        let (_tmp, live, _) = fixture();
        let mut loose = live.handle().snapshot();
        let profile = loose.risk_profiles.get_mut("bounded").unwrap();
        profile.auto_approve = vec!["shell".into()];
        profile.delegation_policy.mode = Allow;
        profile.session_prompt_approval = Some(Disabled);
        let refused = |registered: &Config, published: &Config| {
            let publish = |config: &Config| {
                live.publish(live.next_revision().unwrap(), config.clone())
                    .unwrap();
            };
            publish(registered);
            let installed = Arc::new(SecurityPolicy::for_agent(registered, "worker").unwrap());
            let source =
                super::NativeToolPolicy::new(live.handle(), "worker", registered, installed);
            source.require_installed().unwrap();
            publish(published);
            source.require_installed().is_err()
        };
        let mut previous = loose.clone();
        let edits: [Edit; 7] = [
            ("allowlist", |p| {
                p.allowed_tools = vec!["shell".into(), "file_read".into()];
            }),
            ("shorter allowlist", |p| p.allowed_tools.truncate(1)),
            ("exclusion", |p| p.excluded_tools.push("shell".into())),
            ("auto-approval", |p| p.auto_approve.clear()),
            ("always ask", |p| p.always_ask.push("shell".into())),
            ("delegation", |p| p.delegation_policy.mode = Forbidden),
            ("session prompt", |p| {
                p.session_prompt_approval = Some(Required);
            }),
        ];
        for (name, tighten) in edits {
            let mut tight = previous.clone();
            tighten(tight.risk_profiles.get_mut("bounded").unwrap());
            assert!(refused(&previous, &tight), "tighter: {name}");
            assert!(!refused(&tight, &previous), "looser: {name}");
            previous = tight;
        }
        // One edit that does both still stops them.
        let mut mixed = loose.clone();
        let profile = mixed.risk_profiles.get_mut("bounded").unwrap();
        profile.auto_approve = vec!["file_read".into()];
        assert!(refused(&loose, &mixed));
    }

    /// A root can stay inside the published ones only because of where a link
    /// leads. Moving the link publishes nothing, and has to count all the same.
    #[cfg(unix)]
    #[test]
    fn a_link_moved_between_two_dispatches_is_noticed_without_a_publication() {
        let (tmp, live, _) = fixture();
        let link = tmp.path().join("link");
        for name in ["granted", "elsewhere"] {
            std::fs::create_dir(tmp.path().join(name)).unwrap();
        }
        let lead_to = |name: &str| {
            let _ = std::fs::remove_file(&link);
            std::os::unix::fs::symlink(tmp.path().join(name), &link).unwrap();
        };
        let with_root = |root: &std::path::Path| {
            let mut config = live.handle().snapshot();
            config
                .risk_profiles
                .get_mut("bounded")
                .unwrap()
                .allowed_roots = vec![root.display().to_string()];
            config
        };
        lead_to("granted");
        let original = with_root(&link);
        let installed = Arc::new(SecurityPolicy::for_agent(&original, "worker").unwrap());
        let source =
            super::NativeToolPolicy::new(live.handle(), "worker", &original, installed.clone());
        live.publish(
            live.next_revision().unwrap(),
            with_root(&tmp.path().join("granted")),
        )
        .unwrap();
        source.admit(&installed).unwrap();

        lead_to("elsewhere");
        let outside = tmp.path().canonicalize().unwrap().join("elsewhere/file");
        assert!(installed.is_resolved_path_readable(&outside));
        assert_eq!(
            source.admit(&installed).err(),
            Some(Refusal::BindingChanged)
        );

        lead_to("granted");
        source.admit(&installed).unwrap();
    }

    #[test]
    fn removing_a_configured_root_cannot_create_a_session_workspace_binding() {
        let (tmp, live, installed) = fixture();
        let handle = live.handle();
        let original = handle.snapshot();
        // The agent reaches its own workspace with or without a root for it.
        for (root, refused) in [
            (installed.workspace_dir.clone(), false),
            (tmp.path().join("elsewhere"), true),
        ] {
            let mut config = original.clone();
            config
                .risk_profiles
                .get_mut("bounded")
                .unwrap()
                .allowed_roots
                .push(root.display().to_string());
            let owner = Arc::new(SecurityPolicy::for_agent(&config, "worker").unwrap());
            let source =
                super::NativeToolPolicy::new(handle.clone(), "worker", &config, owner.clone());
            assert!(matches!(
                source.workspace,
                super::RegisteredWorkspace::Agent
            ));
            assert_eq!(source.admit(&owner).is_err(), refused);
        }
    }

    #[test]
    fn a_new_dispatch_observes_both_restrictions_without_resetting_the_budget() {
        let (_tmp, live, base) = fixture();
        let path = base.workspace_dir.join("private");
        let scope = DispatchPolicy::pin(&live.handle(), "worker", &base).unwrap();
        assert!(Arc::ptr_eq(&scope.effective, &base));
        let first = DispatchPolicy::require(Some(&scope), "worker", scope.revision()).unwrap();
        assert!(first.is_command_allowed("pwd"));
        assert!(first.is_resolved_path_readable(&path));
        assert!(first.record_action());
        let mut config = live.handle().snapshot();
        let profile = config.risk_profiles.get_mut("bounded").unwrap();
        profile.allowed_commands = vec!["echo".into()];
        profile.forbidden_paths = vec![path.display().to_string()];
        live.publish(live.next_revision().unwrap(), config).unwrap();
        let newer = DispatchPolicy::pin(&live.handle(), "worker", &base).unwrap();
        let next = DispatchPolicy::require(Some(&newer), "worker", newer.revision()).unwrap();
        assert_eq!(
            [
                next.is_command_allowed("pwd"),
                next.is_resolved_path_readable(&path)
            ],
            [false, false]
        );
        assert!(next.is_command_allowed("echo hello"));
        assert!(next.record_action());
        assert!(base.is_rate_limited());
        assert!(first.is_command_allowed("pwd"));
        assert!(first.is_resolved_path_readable(&path));
    }

    #[test]
    fn wider_wildcard_and_unhandled_tightenings_require_reconstruction() {
        let (_tmp, live, installed) = fixture();
        let handle = live.handle();
        let initial = handle.snapshot();
        for change in ["wildcard", "workspace", "tools"] {
            let mut next = initial.clone();
            let profile = next.risk_profiles.get_mut("bounded").unwrap();
            match change {
                "wildcard" => profile.allowed_commands = vec!["*".into()],
                "workspace" => profile.level = crate::policy::AutonomyLevel::ReadOnly,
                _ => profile.always_ask.push("file_read".into()),
            }
            live.publish(live.next_revision().unwrap(), next).unwrap();
            assert!(
                matches!(
                    DispatchPolicy::pin(&handle, "worker", &installed),
                    Err(Refusal::BindingChanged)
                ),
                "{change}"
            );
        }
    }

    /// A profile whose deny list comes from `sandbox_policy.deny_read`, next
    /// to the default list the legacy field still carries.
    fn canonical_fixture() -> (tempfile::TempDir, LiveConfig, Arc<SecurityPolicy>, Config) {
        let (tmp, live, _) = fixture();
        let mut config = live.handle().snapshot();
        let profile = config.risk_profiles.get_mut("bounded").unwrap();
        profile.forbidden_paths = RiskProfileConfig::default().forbidden_paths;
        profile.sandbox_policy.deny_read = Some(vec!["private".into()]);
        let live_config = config.clone();
        live.publish(live.next_revision().unwrap(), live_config)
            .unwrap();
        let installed = Arc::new(SecurityPolicy::for_agent(&config, "worker").unwrap());
        (tmp, live, installed, config)
    }

    #[test]
    fn the_overlay_reads_the_deny_list_that_is_in_force() {
        let (_tmp, live, installed, mut config) = canonical_fixture();
        let handle = live.handle();
        let first = DispatchPolicy::pin(&handle, "worker", &installed).unwrap();
        assert!(
            Arc::ptr_eq(&first.effective, &installed),
            "an unchanged profile adds no restriction"
        );

        let workspace = installed.workspace_dir.clone();
        let denied = workspace.join("second/notes.txt");
        assert!(first.effective.is_resolved_path_readable(&denied));
        let profile = config.risk_profiles.get_mut("bounded").unwrap();
        profile.sandbox_policy.deny_read = Some(vec!["private".into(), "second".into()]);
        live.publish(live.next_revision().unwrap(), config.clone())
            .unwrap();
        let second = DispatchPolicy::pin(&handle, "worker", &installed).unwrap();
        assert!(!second.effective.is_resolved_path_readable(&denied));

        // The legacy list is not in force while the other one is set.
        let profile = config.risk_profiles.get_mut("bounded").unwrap();
        profile.sandbox_policy.deny_read = Some(vec!["private".into()]);
        profile.forbidden_paths.push("second".into());
        live.publish(live.next_revision().unwrap(), config.clone())
            .unwrap();
        let third = DispatchPolicy::pin(&handle, "worker", &installed).unwrap();
        assert!(Arc::ptr_eq(&third.effective, &installed));

        // The same entries deny more once an operator wrote them.
        let profile = config.risk_profiles.get_mut("bounded").unwrap();
        profile.forbidden_paths = vec!["private".into()];
        profile.sandbox_policy.deny_read = None;
        live.publish(live.next_revision().unwrap(), config).unwrap();
        assert!(matches!(
            DispatchPolicy::pin(&handle, "worker", &installed),
            Err(Refusal::BindingChanged)
        ));
    }

    #[test]
    fn a_tighter_sandbox_policy_requires_reconstruction_and_a_looser_one_waits() {
        type Edit = (&'static str, fn(&mut RiskProfileConfig));
        let edits: [Edit; 4] = [
            ("deny_write", |p| {
                p.sandbox_policy.deny_write = Some(vec!["locked".into()]);
            }),
            ("allow_write", |p| {
                p.sandbox_policy.allow_write = Some(Vec::new());
            }),
            ("allow_read", |p| {
                p.sandbox_policy.allow_read = Some(Vec::new());
            }),
            ("guardrail_exceptions", |p| {
                p.sandbox_policy.guardrail_exceptions.clear();
            }),
        ];
        for (name, tighten) in edits {
            let (tmp, live, _) = fixture();
            let mut loose = live.handle().snapshot();
            let profile = loose.risk_profiles.get_mut("bounded").unwrap();
            profile.sandbox_policy.allow_read =
                Some(vec![tmp.path().join("shared").display().to_string()]);
            profile.sandbox_policy.guardrail_exceptions = vec![".env".into()];
            let mut tight = loose.clone();
            tighten(tight.risk_profiles.get_mut("bounded").unwrap());
            for (registered, published, refused) in
                [(&loose, &tight, true), (&tight, &loose, false)]
            {
                let installed = Arc::new(SecurityPolicy::for_agent(registered, "worker").unwrap());
                live.publish(live.next_revision().unwrap(), published.clone())
                    .unwrap();
                match DispatchPolicy::pin(&live.handle(), "worker", &installed) {
                    Ok(scope) => {
                        assert!(!refused, "tighter: {name}");
                        assert!(Arc::ptr_eq(&scope.effective, &installed), "looser: {name}");
                    }
                    Err(refusal) => {
                        assert_eq!(refusal, Refusal::BindingChanged, "{name}");
                        assert!(refused, "looser: {name}");
                    }
                }
            }
        }
    }

    #[test]
    fn a_dispatch_leaves_no_upgrade_marker_behind() {
        let (_tmp, live, installed) = fixture();
        let mut config = live.handle().snapshot();
        let profile = config.risk_profiles.get_mut("bounded").unwrap();
        profile.workspace_only = false;
        profile.allowed_roots = vec!["shared".into()];
        let data_dir = config.data_dir.clone();
        live.publish(live.next_revision().unwrap(), config).unwrap();
        DispatchPolicy::pin(&live.handle(), "worker", &installed).unwrap();
        assert!(!data_dir.exists());
    }

    #[test]
    fn dispatch_preserves_explicit_cost_caps_across_global_inheritance_changes() {
        let (_tmp, live, _) = fixture();
        let handle = live.handle();
        let publish = |cap| {
            let mut config = handle.snapshot();
            config.agents.get_mut("worker").unwrap().runtime_profile = "budget".into();
            config
                .runtime_profiles
                .entry("budget".into())
                .or_default()
                .max_cost_per_day_cents = cap;
            live.publish(live.next_revision().unwrap(), config).unwrap();
        };

        publish(0);
        let inherited = Arc::new(SecurityPolicy::for_agent(&handle.snapshot(), "worker").unwrap());
        publish(100);
        assert!(matches!(
            DispatchPolicy::pin(&handle, "worker", &inherited),
            Err(Refusal::BindingChanged)
        ));

        let capped = Arc::new(SecurityPolicy::for_agent(&handle.snapshot(), "worker").unwrap());
        publish(0);
        let scope = DispatchPolicy::pin(&handle, "worker", &capped).unwrap();
        assert_eq!(scope.effective.max_cost_per_day_cents, 100);
    }

    #[test]
    fn dispatch_refuses_ambiguous_shell_timeout_changes() {
        let (_tmp, live, installed) = fixture();
        let handle = live.handle();
        for (before, after) in [(0, 10), (10, 0)] {
            let mut config = handle.snapshot();
            config.agents.get_mut("worker").unwrap().runtime_profile = "shell".into();
            config
                .runtime_profiles
                .entry("shell".into())
                .or_default()
                .shell_timeout_secs = after;
            live.publish(live.next_revision().unwrap(), config).unwrap();
            let mut prior = installed.clone();
            Arc::make_mut(&mut prior).shell_timeout_secs = before;
            assert_eq!(
                DispatchPolicy::pin(&handle, "worker", &prior).err(),
                Some(Refusal::BindingChanged),
                "timeout {before} -> {after}"
            );
        }
    }

    /// The same limits as a registered tool set sees them. It knows the global
    /// timeout it was built with; cost checks read the global limit live.
    #[test]
    fn registered_dispatch_compares_the_limits_in_force() {
        let (_tmp, live, _) = fixture();
        let base = live.handle().snapshot();
        let with = |cost, timeout, global| {
            let mut config = base.clone();
            config.agents.get_mut("worker").unwrap().runtime_profile = "limits".into();
            let profile = config.runtime_profiles.entry("limits".into()).or_default();
            profile.max_cost_per_day_cents = cost;
            profile.shell_timeout_secs = timeout;
            config.shell_tool.timeout_secs = global;
            config
        };
        for (before, after, runs) in [
            // An explicit cost cap can only tighten the global limit.
            ((0, 30, 60), (100, 30, 60), false),
            ((100, 30, 60), (0, 30, 60), true),
            // Inherited and explicit timeouts, in both directions.
            ((100, 0, 60), (100, 10, 60), false),
            ((100, 0, 60), (100, 60, 60), true),
            ((100, 30, 60), (100, 0, 60), true),
            ((100, 30, 60), (100, 0, 10), false),
            // The profile still says zero, and the global timeout moves.
            ((100, 0, 60), (100, 0, 10), false),
            ((100, 0, 60), (100, 0, 90), true),
            // An explicit timeout doesn't follow the global one.
            ((100, 30, 60), (100, 30, 10), true),
        ] {
            let original = Arc::new(with(before.0, before.1, before.2));
            live.publish(live.next_revision().unwrap(), (*original).clone())
                .unwrap();
            let installed = Arc::new(SecurityPolicy::for_agent(&original, "worker").unwrap());
            let source =
                super::NativeToolPolicy::new(live.handle(), "worker", &original, installed.clone());
            source.require_installed().unwrap();
            live.publish(
                live.next_revision().unwrap(),
                with(after.0, after.1, after.2),
            )
            .unwrap();
            match source.admit(&installed) {
                Ok(admitted) => {
                    assert!(runs, "{before:?} -> {after:?}");
                    assert!(Arc::ptr_eq(&admitted, &installed));
                }
                Err(refusal) => {
                    assert_eq!(refusal, Refusal::BindingChanged);
                    assert!(!runs, "{before:?} -> {after:?}");
                }
            }
        }
    }

    #[test]
    fn delegation_checks_inherited_limits_against_the_parent() {
        let (_tmp, live, installed) = fixture();
        let handle = live.handle();
        for (parent_limits, child_limits, allowed) in [
            ((100, 30), (0, 30), false),
            ((0, 30), (100, 30), true),
            ((100, 30), (100, 0), false),
            ((100, 0), (100, 30), false),
            ((0, 0), (0, 0), true),
            ((100, 30), (50, 15), true),
        ] {
            let mut config = handle.snapshot();
            config
                .agents
                .insert("child".into(), config.agents["worker"].clone());
            // A child may only work inside a directory its parent can write.
            config.agents.get_mut("child").unwrap().workspace.path =
                Some(installed.workspace_dir.join("child"));
            for (agent, (cost, timeout)) in [("worker", parent_limits), ("child", child_limits)] {
                config.agents.get_mut(agent).unwrap().runtime_profile = agent.into();
                let profile = config.runtime_profiles.entry(agent.into()).or_default();
                profile.max_cost_per_day_cents = cost;
                profile.shell_timeout_secs = timeout;
            }
            let parent = Arc::new(SecurityPolicy::for_agent(&config, "worker").unwrap());
            let mut child = SecurityPolicy::for_agent(&config, "child").unwrap();
            child.tracker = parent.tracker.clone();
            live.publish(live.next_revision().unwrap(), config).unwrap();
            let scope = DispatchPolicy::pin(&handle, "worker", &parent).unwrap();
            assert_eq!(
                scope.delegate(&handle, "child", &Arc::new(child)).err(),
                (!allowed).then_some(Refusal::ChildExceedsParent),
                "parent {parent_limits:?}, child {child_limits:?}"
            );
        }
    }

    #[test]
    fn a_blank_command_entry_is_no_grant_to_compare() {
        let (_tmp, live, _) = fixture();
        let handle = live.handle();
        let publish = |commands: &[&str]| {
            let mut config = handle.snapshot();
            let profile = config.risk_profiles.get_mut("bounded").unwrap();
            profile.allowed_commands = commands.iter().map(ToString::to_string).collect();
            live.publish(live.next_revision().unwrap(), config).unwrap();
        };
        // The command parser skips these entries, so they grant nothing.
        for blank in ["", "  ", "\"\"", " '' "] {
            publish(&["echo", blank]);
            let installed = SecurityPolicy::for_agent(&handle.snapshot(), "worker").unwrap();
            let installed = Arc::new(installed);
            for commands in [&["echo", blank][..], &["echo"], &["", "echo", "\"\""]] {
                publish(commands);
                let scope = DispatchPolicy::pin(&handle, "worker", &installed)
                    .unwrap_or_else(|error| panic!("{blank:?}, {commands:?}: {error}"));
                assert!(scope.effective.is_command_allowed("echo hello"));
            }
            publish(&[blank]);
            let scope = DispatchPolicy::pin(&handle, "worker", &installed).unwrap();
            assert!(!scope.effective.is_command_allowed("echo hello"));
        }
    }

    #[test]
    fn binding_and_scope_fail_closed() {
        let (_tmp, live, base) = fixture();
        let handle = live.handle();
        let first = DispatchPolicy::pin(&handle, "worker", &base).unwrap();
        let rev = first.revision();
        let other = LiveConfig::new(handle.snapshot()).published_revision();
        assert_eq!(
            [
                DispatchPolicy::require(None, "worker", rev).err(),
                DispatchPolicy::require(Some(&first), "other", rev).err(),
                DispatchPolicy::require(Some(&first), "worker", other).err(),
            ],
            [
                Some(Refusal::MissingScope),
                Some(Refusal::MismatchedScope),
                Some(Refusal::MismatchedScope)
            ]
        );
        let mut config = handle.snapshot();
        config
            .risk_profiles
            .insert("alternate".into(), Default::default());
        config.agents.get_mut("worker").unwrap().risk_profile = "alternate".into();
        live.publish(live.next_revision().unwrap(), config).unwrap();
        assert!(matches!(
            DispatchPolicy::pin(&handle, "worker", &base),
            Err(Refusal::BindingChanged)
        ));
    }

    #[test]
    fn a_disabled_agent_or_another_installation_cannot_admit_a_dispatch() {
        let (_tmp, live, base) = fixture();
        let handle = live.handle();
        let mut wrong_file = (*base).clone();
        wrong_file.config_path = None;
        let mut wrong_data = (*base).clone();
        wrong_data.data_dir = None;
        let file = DispatchPolicy::pin(&handle, "worker", &Arc::new(wrong_file));
        let data = DispatchPolicy::pin(&handle, "worker", &Arc::new(wrong_data));
        let mut config = handle.snapshot();
        config.agents.get_mut("worker").unwrap().enabled = false;
        live.publish(live.next_revision().unwrap(), config).unwrap();
        let disabled = DispatchPolicy::pin(&handle, "worker", &base);
        assert_eq!(
            [file.err(), data.err(), disabled.err()],
            [
                Some(Refusal::BindingChanged),
                Some(Refusal::BindingChanged),
                Some(Refusal::BindingChanged)
            ]
        );
    }

    #[tokio::test]
    async fn explicitly_passed_tasks_keep_their_revision_while_detached_work_repins() {
        let (_tmp, live, base) = fixture();
        let handle = live.handle();
        let first = DispatchPolicy::pin(&handle, "worker", &base).unwrap();
        let rev = first.revision();
        let mut config = handle.snapshot();
        config
            .risk_profiles
            .get_mut("bounded")
            .unwrap()
            .allowed_commands
            .clear();
        live.publish(live.next_revision().unwrap(), config).unwrap();
        let mut tasks = tokio::task::JoinSet::new();
        tasks.spawn(async move {
            let policy = DispatchPolicy::require(Some(&first), "worker", rev).unwrap();
            assert!(policy.is_command_allowed("pwd"));
        });
        tasks.join_next().await.unwrap().unwrap();
        zeroclaw_spawn::spawn!(async move {
            let now = DispatchPolicy::pin(&handle, "worker", &base).unwrap();
            let policy = DispatchPolicy::require(Some(&now), "worker", now.revision()).unwrap();
            assert!(!policy.is_command_allowed("pwd"));
        })
        .await
        .unwrap();
    }

    #[test]
    fn delegation_retains_the_parent_ceiling_and_rejects_other_generations() {
        let (tmp, live, child) = fixture();
        let handle = live.handle();
        let mut config = handle.snapshot();
        config
            .agents
            .insert("child".into(), config.agents["worker"].clone());
        // A child may only work inside a directory its parent can write.
        config.agents.get_mut("child").unwrap().workspace.path =
            Some(child.workspace_dir.join("child"));
        let private = tmp.path().join("private").display().to_string();
        live.publish(live.next_revision().unwrap(), config).unwrap();
        let mut narrower = (*child).clone();
        narrower.allowed_commands = vec!["echo".into()];
        narrower.forbidden_paths = vec![private.clone()];
        let parent = DispatchPolicy::pin(&handle, "worker", &Arc::new(narrower)).unwrap();
        assert!(
            matches!(
                parent.delegate(&handle, "child", &child),
                Err(Refusal::BindingChanged)
            ),
            "a matching profile cannot authorize another agent's workspace"
        );
        let mut bound_child = (*child).clone();
        bound_child.workspace_dir = handle.read().agent_workspace_dir("child");
        let child = Arc::new(bound_child);
        let delegated = parent.delegate(&handle, "child", &child).unwrap();
        let effective =
            DispatchPolicy::require(Some(&delegated), "child", parent.revision()).unwrap();
        assert_eq!(effective.allowed_commands, ["echo"]);
        assert_eq!(effective.forbidden_paths, [private]);
        let mut expanded = (*child).clone();
        expanded.max_actions_per_hour += 1;
        let broader = parent.delegate(&handle, "child", &Arc::new(expanded));
        let mut fresh = (*child).clone();
        fresh.tracker = Default::default();
        let independent = parent.delegate(&handle, "child", &Arc::new(fresh));
        live.publish(live.next_revision().unwrap(), handle.snapshot())
            .unwrap();
        let stale = parent.delegate(&handle, "child", &child);
        assert_eq!(
            [broader.err(), independent.err(), stale.err()],
            [
                Some(Refusal::ChildExceedsParent),
                Some(Refusal::ChildExceedsParent),
                Some(Refusal::MismatchedScope)
            ]
        );
    }
}
