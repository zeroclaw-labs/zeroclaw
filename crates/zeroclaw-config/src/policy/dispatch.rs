//! Dispatch-scoped restrictions for ADR-012.
//!
//! The caller still owns authentication, agent lifetime, tool admission and
//! reporting. A pinned policy is a capability for one admitted dispatch, never
//! a replacement for the published config or a daemon-wide acknowledgement.
//! Pass it explicitly to participating tasks. Detached work must call
//! [`DispatchPolicy::pin`] again when admitted.
use super::{SecurityPolicy, allowlist_covers};
use crate::live::{ConfigRevision, LiveConfigHandle};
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

impl DispatchPolicy {
    /// Pin the latest restrictions at admission. The supplied installed policy
    /// remains a ceiling: grants that exceed it still need a reload. No other
    /// fields from the live risk profile are adopted.
    pub fn pin(
        live: &LiveConfigHandle,
        agent: &str,
        installed: &Arc<SecurityPolicy>,
    ) -> Result<Self, DispatchPolicyError> {
        let config = live.read();
        let binding = config
            .agent(agent)
            .ok_or(DispatchPolicyError::BindingChanged)?;
        if !binding.enabled
            || binding.risk_profile.trim() != installed.risk_profile_name
            || installed.config_path.as_ref() != Some(&config.config_path)
            || installed.data_dir.as_ref() != Some(&config.data_dir)
            || installed.workspace_dir != config.agent_workspace_dir(agent)
        {
            return Err(DispatchPolicyError::BindingChanged);
        }
        let profile = config
            .risk_profile_for_agent(agent)
            .ok_or(DispatchPolicyError::BindingChanged)?;
        let published =
            SecurityPolicy::project_agent_policy(&config, agent, profile, &installed.workspace_dir);
        // These controls are outside the two-field overlay. If a new
        // binding would need different tool ownership or approval wiring,
        // refuse it until the corresponding owner is reconstructed.
        if installed.allowed_tools != published.allowed_tools
            || installed.excluded_tools != published.excluded_tools
            || installed.auto_approve != published.auto_approve
            || installed.always_ask != published.always_ask
            || installed.delegation_policy != published.delegation_policy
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
        scope
            .effective
            .ensure_no_escalation_beyond(&published)
            .map_err(|_| DispatchPolicyError::BindingChanged)?;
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
        if commands != self.effective.allowed_commands {
            Arc::make_mut(&mut self.effective)
                .allowed_commands
                .retain(|entry| allowlist_covers(commands, entry));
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
