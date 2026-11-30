use super::*;

impl SecurityPolicy {
    /// An unavailable or undetermined sandbox is not an operator opt-out.
    pub fn explicitly_disables_sandbox(&self) -> bool {
        self.sandbox_enabled == Some(false)
            || self
                .sandbox_backend
                .as_deref()
                .is_some_and(|name| name.trim().eq_ignore_ascii_case("none"))
    }

    /// Admit the manifest's fixed program only through the registered tool's own
    /// grant. Return the checked, canonical host pathname, never a PATH token.
    /// Callers must use it unchanged in the trusted native filesystem namespace.
    pub fn validate_literal_argv(
        &self,
        tool_name: &str,
        program: &str,
        args: &[String],
    ) -> Result<PathBuf, String> {
        const DENIED: &str = "Executable not allowed by security policy";
        if !cfg!(unix) || self.autonomy == AutonomyLevel::ReadOnly {
            return Err(DENIED.into());
        }
        let launcher = self.skill_executable_grants.get(tool_name).ok_or(DENIED)?;
        let declared = Path::new(program);
        let matches = if declared.is_absolute() {
            declared.as_os_str() == launcher.as_os_str()
        } else {
            program
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
                && launcher.file_name() == Some(declared.as_os_str())
        };
        if !launcher.is_absolute() || !matches {
            return Err(DENIED.into());
        }

        let resolved = crate::platform::resolve_executable_with_path(
            launcher.as_os_str(),
            std::iter::empty::<&Path>(),
        )
        .map_err(|e| format!("Granted executable could not be resolved: {e}"))?;
        let installed = launcher
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or(DENIED)?;
        let target = resolved
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or(DENIED)?;
        // Versioned installs may end in either <name>-<version> or just
        // <version>. Do not silently accept an unrelated multicall alias.
        if installed != target && !is_version_target(installed, target) {
            return Err("Direct executable identity differs after resolution".into());
        }
        if args.iter().any(|arg| arg.contains('\0')) {
            return Err("NUL in direct argument".into());
        }
        let lower = args
            .iter()
            .map(|s| s.to_ascii_lowercase())
            .collect::<Vec<_>>();
        for name in [installed, target] {
            let name = name.to_ascii_lowercase();
            self.check_literal_operation(&name, args, &lower)?;
            if let Some(stem) = version_stem(&name) {
                self.check_literal_operation(stem, args, &lower)?;
            }
        }
        for arg in args {
            let check = |value: &str| {
                self.forbidden_path_candidate(value, ShellDialect::Posix, true)
                    .is_some()
            };
            if check(arg)
                || (arg.starts_with('-')
                    && (arg.split_once('=').is_some_and(|(_, value)| check(value))
                        || attached_short_option_value(arg).is_some_and(check)))
            {
                return Err("Path blocked by security policy".into());
            }
        }
        Ok(resolved)
    }

    fn check_literal_operation(
        &self,
        base: &str,
        args: &[String],
        lower: &[String],
    ) -> Result<(), String> {
        // An interpreter or launcher could treat a literal operand as another
        // program. A shell-backed skill is not a grant to do that with argv.
        if matches!(
            base,
            "sh" | "bash"
                | "dash"
                | "ash"
                | "zsh"
                | "ksh"
                | "fish"
                | "csh"
                | "tcsh"
                | "powershell"
                | "pwsh"
                | "cmd"
                | "busybox"
                | "env"
                | "tee"
                | "xargs"
                | "exec"
                | "command"
                | "sudo"
                | "su"
        ) {
            return Err("Direct invocation not permitted for this executable".into());
        }
        if !self.is_args_safe(base, lower, args) {
            return Err("Argument blocked by security policy".into());
        }
        // Shell syntax is not present. Only executable/argument based risk
        // applies. No implicit approval, including for direct or nested calls.
        let risk = generic_segment_risk(base, args, "").unwrap_or(CommandRiskLevel::Low);
        // A launcher binding is not an exemption from the high-risk block.
        self.authorize_command_risk(risk, false, || false)?;
        Ok(())
    }
}

// Restrict version aliases to dotted decimal releases, not arbitrary names.
fn is_version_target(launcher: &str, target: &str) -> bool {
    let version = target
        .strip_prefix(launcher)
        .and_then(|s| s.strip_prefix('-'))
        .unwrap_or(target);
    version.contains('.')
        && version
            .split('.')
            .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
}

/// Only for applying restrictions, never for matching grants. Treat a build
/// suffix beginning with a digit (e.g. python3.13, python3.13t or git-2.47)
/// conservatively as the unversioned operation, rather than as an unknown CLI.
fn version_stem(name: &str) -> Option<&str> {
    let (prefix, _) = name.split_once(|c: char| c.is_ascii_digit())?;
    let stem = prefix
        .strip_suffix("-v")
        .unwrap_or(prefix)
        .trim_end_matches(['-', '_', '.']);
    (!stem.is_empty()).then_some(stem)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::{PermissionsExt, symlink};

    const TOOL: &str = "sample__report";

    fn fixture(dir: &Path, name: &str) -> (SecurityPolicy, PathBuf) {
        let path = dir.join(name);
        fs::write(&path, b"").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        let policy = SecurityPolicy {
            workspace_dir: dir.into(),
            skill_executable_grants: BTreeMap::from([(TOOL.into(), path.clone())]),
            ..SecurityPolicy::default()
        };
        (policy, path)
    }

    #[test]
    fn versioned_operation_retains_argument_path_and_approval_checks() {
        let dir = tempfile::tempdir().unwrap();
        let name = "git-2.47";
        let (mut policy, _) = fixture(dir.path(), name);
        let check =
            |p: &SecurityPolicy, arg: &str| p.validate_literal_argv(TOOL, name, &[arg.into()]);
        assert!(check(&policy, "status").is_ok());
        assert!(
            check(&policy, "config")
                .unwrap_err()
                .contains("Argument blocked")
        );
        assert!(
            check(&policy, "--file=../outside")
                .unwrap_err()
                .contains("Path blocked")
        );
        assert!(
            check(&policy, "commit")
                .unwrap_err()
                .contains("requires explicit approval")
        );
        policy.autonomy = AutonomyLevel::ReadOnly;
        assert!(check(&policy, "status").is_err());
    }

    #[test]
    fn stable_launcher_can_point_at_a_numeric_release() {
        let dir = tempfile::tempdir().unwrap();
        let (mut policy, target) = fixture(dir.path(), "2.1.332");
        let launcher = dir.path().join("claude");
        symlink(&target, &launcher).unwrap();
        policy.skill_executable_grants.insert(TOOL.into(), launcher);
        assert_eq!(
            policy.validate_literal_argv(TOOL, "claude", &[]).unwrap(),
            target.canonicalize().unwrap()
        );
    }

    #[test]
    fn interpreter_target_checks_do_not_depend_on_symlink_spelling() {
        let dir = tempfile::tempdir().unwrap();
        let name = "python3.13";
        let (mut policy, target) = fixture(dir.path(), name);
        let links = dir.path().join("bin");
        fs::create_dir(&links).unwrap();
        let link = links.join(name);
        symlink(&target, &link).unwrap();
        for path in [target.clone(), link] {
            policy.skill_executable_grants.insert(TOOL.into(), path);
            assert_eq!(
                policy
                    .validate_literal_argv(TOOL, name, &["--version".into()])
                    .unwrap(),
                target.canonicalize().unwrap()
            );
            assert!(
                policy
                    .validate_literal_argv(TOOL, name, &["-m".into()])
                    .unwrap_err()
                    .contains("Argument blocked")
            );
        }
        let renamed = links.join("reporter");
        symlink(&target, &renamed).unwrap();
        policy.skill_executable_grants.insert(TOOL.into(), renamed);
        assert!(
            policy
                .validate_literal_argv(TOOL, "reporter", &[])
                .unwrap_err()
                .contains("identity differs")
        );
    }

    #[test]
    fn high_risk_block_is_independent_of_launcher_and_shell_grants() {
        let dir = tempfile::tempdir().unwrap();
        let (mut policy, _) = fixture(dir.path(), "curl");
        policy.allowed_commands = vec!["curl".into()];
        policy.autonomy = AutonomyLevel::Full;
        assert!(
            policy
                .validate_literal_argv(TOOL, "curl", &[])
                .unwrap_err()
                .contains("high-risk command is disallowed")
        );
        policy.block_high_risk_commands = false;
        policy.autonomy = AutonomyLevel::Supervised;
        assert!(
            policy
                .validate_literal_argv(TOOL, "curl", &[])
                .unwrap_err()
                .contains("requires explicit approval")
        );
    }

    #[test]
    fn child_can_drop_but_cannot_add_or_rebind_a_grant() {
        let parent = SecurityPolicy {
            skill_executable_grants: BTreeMap::from([(TOOL.into(), "/opt/bin/report".into())]),
            ..SecurityPolicy::default()
        };
        let mut child = parent.clone();
        assert!(child.ensure_no_escalation_beyond(&parent).is_ok());
        child.skill_executable_grants.clear();
        assert!(child.ensure_no_escalation_beyond(&parent).is_ok());
        for (name, path) in [
            (TOOL, "/other/report"),
            ("sibling__report", "/opt/bin/report"),
        ] {
            child.skill_executable_grants = BTreeMap::from([(name.into(), path.into())]);
            assert_eq!(
                child.ensure_no_escalation_beyond(&parent),
                Err(EscalationViolation::SkillExecutableGrantNotInParent { tool: name.into() })
            );
        }
    }
}
