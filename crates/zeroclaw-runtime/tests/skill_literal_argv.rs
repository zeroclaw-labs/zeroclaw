//! Executable skill contracts against the manifest, production binder and tool registry.
use zeroclaw_tools::skill_tool::argv as binding;

use serde_json::json;
use std::collections::HashMap;
use std::fs;
use std::path::Path;
use zeroclaw_runtime::skills::{audit::audit_skill_directory, load_skills_from_directory};

fn write_manifest(root: &Path, kind: &str, declaration: &str) {
    let skill = root.join("sample");
    fs::create_dir_all(&skill).unwrap();
    fs::write(
        skill.join("SKILL.toml"),
        format!(
            "[skill]\nname = 'sample'\ndescription = 'Test skill'\n\n[[tools]]\nname = 'record'\ndescription = 'Record arguments'\nkind = '{kind}'\n{declaration}\n[tools.args]\ntext = 'Text to record'\nlabel = 'Label'\n"
        ),
    )
    .unwrap();
}

#[test]
fn binder_rejects_invalid_templates_and_non_string_input() {
    let declared = HashMap::from([("text".into(), "Text".into())]);
    let bad_input = "expected one string per declared argument";
    for (raw, input, reason) in [
        (vec![], json!({"text":"ok"}), "missing program"),
        (vec![" "], json!({"text":"ok"}), "expected a fixed program"),
        (
            vec!["{{text}}"],
            json!({"text":"ok"}),
            "expected a fixed program",
        ),
        (
            vec!["recorder", "{{other}}"],
            json!({"text":"ok"}),
            "unknown placeholder",
        ),
        (
            vec!["recorder", "{{text"],
            json!({"text":"ok"}),
            "unclosed placeholder",
        ),
        (
            vec!["recorder", "text}}"],
            json!({"text":"ok"}),
            "unexpected closing delimiter",
        ),
        (
            vec!["recorder", "{{a{{b}}"],
            json!({"text":"ok"}),
            "invalid placeholder",
        ),
        (vec!["recorder", "{{text}}"], json!({}), bad_input),
        (
            vec!["recorder", "{{text}}"],
            json!({"text":true}),
            bad_input,
        ),
        (
            vec!["recorder", "{{text}}"],
            json!({"text":"a\0b"}),
            bad_input,
        ),
        (
            vec!["recorder", "{{text}}"],
            json!({"text":"ok", "extra":"value"}),
            bad_input,
        ),
    ] {
        let template = raw.into_iter().map(String::from).collect::<Vec<_>>();
        assert_eq!(
            binding::bind(&template, &declared, &input).unwrap_err(),
            reason
        );
    }
}

#[test]
fn manifest_keeps_legacy_command_and_rejects_ambiguous_forms() {
    for (declaration, valid) in [
        ("command = 'echo ready'", true),
        ("argv = ['recorder', '--text={{text}}']", true),
        ("command = 'echo ready'\nargv = ['recorder']", false),
        ("argv = []", false),
        ("argv = ['{{text}}']", false),
        ("argv = ['recorder', 1]", false),
        ("argv = ['recorder', '{{undeclared}}']", false),
    ] {
        let root = tempfile::tempdir().unwrap();
        write_manifest(root.path(), "shell", declaration);
        let audit = audit_skill_directory(&root.path().join("sample")).unwrap();
        assert_eq!(audit.is_clean(), valid, "audit: {declaration}");
        let (skills, dropped) = load_skills_from_directory(root.path(), false);
        assert_eq!(
            (skills.len(), dropped.len()),
            if valid { (1, 0) } else { (0, 1) },
            "load: {declaration}"
        );
    }
}

#[cfg(unix)]
const TOOL: &str = "sample__record";

#[cfg(target_os = "linux")]
#[path = "skill_literal_argv/registry.rs"]
mod registry;

#[cfg(unix)]
mod unix {
    use super::*;
    use serde_json::Value;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use std::process::Command;
    use std::sync::Arc;
    use zeroclaw_api::tool::Tool;
    use zeroclaw_runtime::i18n::get_required_cli_string;
    use zeroclaw_runtime::platform::{NativeRuntime, RuntimeAdapter, ShellDialect};
    use zeroclaw_runtime::security::SecurityPolicy;
    use zeroclaw_runtime::skills::skills_to_tools_with_context_and_runtime;

    const TEXT: &str = "  Don't split: 雪; $5, `label`\n{{label}}  ";

    fn recorder(root: &Path, name: &str) -> PathBuf {
        let executable = root.join(name);
        fs::write(
            &executable,
            "#!/bin/sh\n: > \"${0%/*}/called\"\nfor arg do printf '%s\\000' \"$arg\"; done\n",
        )
        .unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
        executable
    }

    fn template(program: &Path) -> Vec<String> {
        [
            program.to_str().unwrap(),
            "--text={{text}}",
            "{{label}}",
            "",
        ]
        .map(String::from)
        .into()
    }

    fn input() -> Value {
        json!({"text": TEXT, "label": "--flag-looking"})
    }

    fn expected() -> String {
        format!("--text={TEXT}\0--flag-looking\0\0")
    }

    #[test]
    fn binder_transports_each_element_to_the_disposable_cli() {
        let root = tempfile::tempdir().unwrap();
        let executable = recorder(root.path(), "recorder");
        let template = template(&executable);
        let declared = HashMap::from([
            ("text".into(), "Text".into()),
            ("label".into(), "Label".into()),
        ]);
        let (program, argv) = binding::bind(&template, &declared, &input()).unwrap();
        assert_eq!(Path::new(program), executable);
        // This is fixture invocation, not a proposed skill executor. Only launch
        // the test-created program; do not take the executable from a tool input.
        let out = Command::new(executable)
            .args(argv)
            .env_clear()
            .current_dir(root.path())
            .output()
            .unwrap();
        assert!(out.status.success());
        assert_eq!(out.stdout, expected().as_bytes());
    }

    fn native_policy(root: &Path, launcher: &str) -> SecurityPolicy {
        SecurityPolicy {
            workspace_dir: root.to_owned(),
            sandbox_enabled: Some(false),
            allowed_commands: vec![],
            skill_executable_grants: [(TOOL.into(), PathBuf::from(launcher))].into(),
            ..SecurityPolicy::default()
        }
    }

    fn assemble(
        kind: &str,
        argv: &[String],
        policy: SecurityPolicy,
        runtime: Arc<dyn RuntimeAdapter>,
    ) -> Vec<Box<dyn Tool>> {
        let skill_root = policy.workspace_dir.join("skills");
        let array = toml::Value::Array(argv.iter().cloned().map(toml::Value::String).collect());
        write_manifest(&skill_root, kind, &format!("argv = {array}"));
        let audit = audit_skill_directory(&skill_root.join("sample")).unwrap();
        assert!(audit.is_clean(), "install audit: {}", audit.summary());
        let (skills, dropped) = load_skills_from_directory(&skill_root, false);
        assert!(dropped.is_empty(), "load: {dropped:?}");
        skills_to_tools_with_context_and_runtime(&skills, Arc::new(policy), &[], runtime, &[])
    }

    fn registered(root: &Path, kind: &str, argv: &[String]) -> Box<dyn Tool> {
        let mut tools = assemble(
            kind,
            argv,
            native_policy(root, &argv[0]),
            Arc::new(NativeRuntime::new()),
        );
        assert_eq!(tools.len(), 1);
        let tool = tools.pop().unwrap();
        assert_eq!(tool.name(), TOOL);
        tool
    }

    #[tokio::test]
    async fn registered_argv_tool_delivers_exact_bytes() {
        for kind in ["shell", "script"] {
            let root = tempfile::tempdir().unwrap();
            let argv = template(&recorder(root.path(), "recorder"));
            let tool = registered(root.path(), kind, &argv);
            let result = tool.execute(input()).await.unwrap();
            assert!(result.success, "{:?}", result.error);
            assert_eq!(result.output.as_bytes(), expected().as_bytes());
        }
    }

    #[tokio::test]
    async fn registered_argv_refusals_use_the_disk_locale_and_fall_back_per_key() {
        const PROBE: &str = "ZC_ARGV_LOCALE_TEST_CHILD";
        if std::env::var_os(PROBE).is_none() {
            // Locale selection is cached process-wide. Use a fresh process so the
            // other registry tests and the operator's config are never modified.
            let root = tempfile::tempdir().unwrap();
            let locale = root.path().join("data/ftl/fi");
            fs::create_dir_all(&locale).unwrap();
            fs::write(root.path().join("config.toml"), "locale = 'fi'\n").unwrap();
            fs::write(
                locale.join("cli.ftl"),
                concat!(
                    "tool-skill-argv-executable-denied = Ei oikeutta.\n",
                    "tool-skill-argv-invalid-arguments = Tarkista argumentit.\n",
                ),
            )
            .unwrap();
            let output = Command::new(std::env::current_exe().unwrap())
                .env("ZEROCLAW_CONFIG_DIR", root.path())
                .env(PROBE, "1")
                .args([
                    "--exact",
                    "unix::registered_argv_refusals_use_the_disk_locale_and_fall_back_per_key",
                ])
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stdout)
            );
            assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let argv = template(&recorder(root.path(), "recorder"));
        let mut policy = native_policy(root.path(), &argv[0]);
        policy.skill_executable_grants.clear();
        let tools = assemble("shell", &argv, policy, Arc::new(NativeRuntime::new()));
        let err = tools[0].execute(input()).await.unwrap_err();
        assert_eq!(err.to_string(), "Ei oikeutta.");
        let err = tools[0].execute(json!({})).await.unwrap_err();
        assert_eq!(err.to_string(), "Tarkista argumentit.");
        let missing = template(&root.path().join("missing-recorder"));
        let error = registered(root.path(), "shell", &missing)
            .execute(input())
            .await
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "The granted executable could not be resolved."
        );
        assert!(!root.path().join("called").try_exists().unwrap());
    }

    #[tokio::test]
    async fn denied_executable_never_starts() {
        for kind in ["shell", "script"] {
            let root = tempfile::tempdir().unwrap();
            let argv = template(&recorder(root.path(), "recorder"));
            let marker = root.path().join("called");
            let mut policy = native_policy(root.path(), &argv[0]);
            // Neither the shell's exact-path allowlist nor a different tool's
            // grant to this same recorder authorizes sample__record.
            policy.allowed_commands = vec![argv[0].clone()];
            policy.skill_executable_grants =
                [("sibling__record".into(), PathBuf::from(&argv[0]))].into();
            let tools = assemble(kind, &argv, policy, Arc::new(NativeRuntime::new()));
            let [tool] = tools.as_slice() else {
                panic!("valid manifest must reach executable policy");
            };
            let error = tool
                .execute(input())
                .await
                .expect_err("denied executable must not run");
            assert_eq!(
                error.to_string(),
                get_required_cli_string("tool-skill-argv-executable-denied")
            );
            assert!(!marker.try_exists().unwrap(), "denied recorder started");

            // The same recorder runs with its own grant and an empty shell allowlist.
            let control = registered(root.path(), kind, &argv)
                .execute(input())
                .await
                .unwrap();
            assert!(control.success, "{:?}", control.error);
            assert!(
                marker.try_exists().unwrap(),
                "allowed recorder never started"
            );
            assert_eq!(control.output.as_bytes(), expected().as_bytes());
        }
    }

    #[tokio::test]
    async fn missing_sandbox_context_is_not_permission_for_host_execution() {
        let root = tempfile::tempdir().unwrap();
        let argv = template(&recorder(root.path(), "recorder"));
        for setting in [None, Some(true)] {
            let mut policy = native_policy(root.path(), &argv[0]);
            policy.sandbox_enabled = setting;
            let tools = assemble("shell", &argv, policy, Arc::new(NativeRuntime::new()));
            let [tool] = tools.as_slice() else {
                panic!("expected registered skill");
            };
            let error = tool.execute(input()).await.expect_err("missing sandbox");
            assert_eq!(
                error.to_string(),
                get_required_cli_string("tool-skill-argv-no-sandbox-context")
            );
            assert!(!root.path().join("called").try_exists().unwrap());
        }
    }

    #[tokio::test]
    async fn supervised_skill_does_not_grant_itself_command_approval() {
        let root = tempfile::tempdir().unwrap();
        let argv = vec![
            recorder(root.path(), "git").to_str().unwrap().to_owned(),
            "{{text}}".into(),
        ];
        let tool = registered(root.path(), "shell", &argv);
        let error = tool
            .execute(json!({"text":"commit","label":""}))
            .await
            .expect_err("operation requires approval");
        assert_eq!(
            error.to_string(),
            get_required_cli_string("tool-skill-argv-medium-approval")
        );
        assert!(!root.path().join("called").try_exists().unwrap());
    }

    #[derive(Default)]
    struct ShellOnly(std::sync::atomic::AtomicBool);

    impl RuntimeAdapter for ShellOnly {
        fn name(&self) -> &str {
            "fixture-shell-only"
        }
        fn shell_dialect(&self) -> ShellDialect {
            ShellDialect::Posix
        }
        fn has_filesystem_access(&self) -> bool {
            true
        }
        fn supports_long_running(&self) -> bool {
            false
        }
        fn storage_path(&self) -> PathBuf {
            PathBuf::new()
        }
        fn build_literal_command(
            &self,
            _: &Path,
            _: &[String],
            _: &Path,
        ) -> anyhow::Result<tokio::process::Command> {
            panic!("must check runtime capability before building a command")
        }
        fn build_shell_command(
            &self,
            _: &str,
            _: &Path,
        ) -> anyhow::Result<tokio::process::Command> {
            self.0.store(true, std::sync::atomic::Ordering::SeqCst);
            anyhow::bail!("unexpected shell construction")
        }
    }

    #[test]
    fn unsupported_runtime_neither_builds_a_shell_nor_launches_on_host() {
        let root = tempfile::tempdir().unwrap();
        let argv = template(&recorder(root.path(), "recorder"));
        // The exact same manifest and grant register on a supported runtime.
        let _control = registered(root.path(), "shell", &argv);
        let runtime = Arc::new(ShellOnly::default());
        let policy = native_policy(root.path(), &argv[0]);
        assert!(!runtime.supports_literal_argv());
        let declared = HashMap::from([
            ("text".into(), "Text".into()),
            ("label".into(), "Label".into()),
        ]);
        assert!(matches!(
            binding::prepare(TOOL, &argv, &declared, &input(), &policy, runtime.as_ref()),
            Err(binding::PrepareError::Runtime)
        ));
        assert!(assemble("shell", &argv, policy, runtime.clone()).is_empty());
        assert!(!runtime.0.load(std::sync::atomic::Ordering::SeqCst));
        assert!(!root.path().join("called").exists());
    }

    #[tokio::test]
    async fn granted_program_still_subject_to_argument_policy() {
        let root = tempfile::tempdir().unwrap();
        // The fake CLI has no git behavior. A launcher grant does not waive
        // the existing argument restrictions for the executable's basename.
        let executable = recorder(root.path(), "git");
        let argv = vec![executable.to_str().unwrap().to_owned(), "{{text}}".into()];
        let tool = registered(root.path(), "shell", &argv);
        let call = |text| json!({"text":text,"label":""});
        for (blocked, key) in [
            ("config", "tool-skill-argv-argument-denied"),
            // A bare first argument is checked as a Git subcommand before path checks.
            ("../outside-fixture", "tool-skill-argv-argument-denied"),
            ("--file=../outside-fixture", "tool-skill-argv-path-denied"),
            ("-C../outside-fixture", "tool-skill-argv-path-denied"),
        ] {
            let error = tool
                .execute(call(blocked))
                .await
                .expect_err("blocked skill argument");
            assert_eq!(error.to_string(), get_required_cli_string(key), "{blocked}");
            assert!(!root.path().join("called").exists());
        }
        let control = tool.execute(call("status")).await.unwrap();
        assert!(control.success, "{:?}", control.error);
        assert_eq!(control.output.as_bytes(), b"status\0");
    }
}
