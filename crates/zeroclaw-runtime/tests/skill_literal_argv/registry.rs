//! Exercise the sandbox selected by the native registry and carried into scoped skill assembly.
use super::{TOOL, write_manifest};
use anyhow::Context as _;
use std::{fs, os::unix::fs::PermissionsExt, path::Path, sync::Arc};
use zeroclaw_api::tool::ToolResult;
use zeroclaw_config::schema::{
    AliasedAgentConfig, Config, RiskProfileConfig, RuntimeProfileConfig,
};
use zeroclaw_memory::NoneMemory;
use zeroclaw_runtime::platform::{NativeRuntime, RuntimeAdapter};
use zeroclaw_runtime::security::SecurityPolicy;
use zeroclaw_runtime::skills::{Skill, load_skills_from_directory};
use zeroclaw_runtime::tools::{
    all_tools_with_runtime,
    scoped::{ScopedAssembly, ScopedToolRegistry},
};

const AGENT: &str = "fixture";
const TEXT: &str = "  two words, '雪'\n{{label}}  ";

struct Fixture<'a> {
    root: &'a Path,
    skills: Vec<Skill>,
}

impl<'a> Fixture<'a> {
    fn new(root: &'a Path, witness_dir: &Path) -> Self {
        // The production loader honors an environment opt-in ahead of config.
        // Don't let a developer's catalog sync run as part of this fixture.
        assert!(
            matches!(
                std::env::var("ZEROCLAW_OPEN_SKILLS_ENABLED").as_deref(),
                Err(_) | Ok("0" | "false" | "no" | "off")
            ),
            "unset ZEROCLAW_OPEN_SKILLS_ENABLED or set it to 0 for an offline registry test"
        );
        let witness = witness_dir.join("visibility-sample");
        fs::write(&witness, b"test fixture").unwrap();
        fs::write(
            root.join("witness-path"),
            format!("{}\n", witness.display()),
        )
        .unwrap();
        let recorder = root.join("recorder");
        // Record every start beside the executable, independently of cwd. Only
        // test the existence of our own disposable file; never read host data.
        fs::write(
            &recorder,
            r#"#!/bin/sh
printf '+' >> "${0%/*}/starts" || exit 1
IFS= read -r witness < "${0%/*}/witness-path" || exit 1
if [ -f "$witness" ]; then printf 'visible\n'; else printf 'absent\n'; fi
pwd -P || exit 1
for arg do printf '%s\000' "$arg"; done
"#,
        )
        .unwrap();
        fs::set_permissions(&recorder, fs::Permissions::from_mode(0o700)).unwrap();
        let skill_root = root.join("skills");
        write_manifest(
            &skill_root,
            "shell",
            "argv = ['recorder', '{{text}}', '{{label}}']",
        );
        let (skills, dropped) = load_skills_from_directory(&skill_root, false);
        assert!(dropped.is_empty(), "{dropped:?}");
        assert_eq!(skills.len(), 1);
        Self { root, skills }
    }

    async fn invoke(&self, backend: &str, workspace: &Path) -> anyhow::Result<ToolResult> {
        self.invoke_with_limit(backend, workspace, 0).await
    }

    async fn invoke_with_limit(
        &self,
        backend: &str,
        workspace: &Path,
        limit_mb: u64,
    ) -> anyhow::Result<ToolResult> {
        zeroclaw_runtime::install_default_ports();
        fs::create_dir_all(workspace)?;
        let profile = RiskProfileConfig {
            allowed_commands: vec![],
            skill_executable_grants: [(TOOL.into(), self.root.join("recorder"))].into(),
            sandbox_enabled: Some(backend != "none"),
            sandbox_backend: Some(backend.into()),
            ..Default::default()
        };
        let limits = RuntimeProfileConfig {
            shell_max_memory_mb: limit_mb,
            ..Default::default()
        };
        let mut config = Config {
            config_path: self.root.join("config.toml"),
            data_dir: self.root.join("data"),
            risk_profiles: [(AGENT.into(), profile)].into(),
            runtime_profiles: [(AGENT.into(), limits)].into(),
            ..Config::default()
        };
        config.tools.optional.clear();
        config.skills.open_skills_enabled = false;
        config.plugins.enabled = false;
        let mut agent = AliasedAgentConfig {
            risk_profile: AGENT.into(),
            runtime_profile: AGENT.into(),
            ..Default::default()
        };
        agent.workspace.path = Some(workspace.into());
        config.agents.insert(AGENT.into(), agent);
        let config = Arc::new(config);
        let policy = Arc::new(SecurityPolicy::for_agent(&config, AGENT).unwrap());
        let runtime: Arc<dyn RuntimeAdapter> = Arc::new(NativeRuntime::new());
        let built = all_tools_with_runtime(
            config.clone(),
            &policy,
            config.risk_profile_for_agent(AGENT).unwrap(),
            AGENT,
            runtime.clone(),
            Arc::new(NoneMemory::new(AGENT)),
            None,
            None,
            &config.browser,
            &config.http_request,
            &config.web_fetch,
            workspace,
            &config.agents,
            None,
            &config,
            None,
            false,
            None,
            None,
            None,
            None,
        )?;
        let assembled = ScopedToolRegistry::assemble(ScopedAssembly {
            interactive: false,
            config: &config,
            agent_alias: AGENT,
            security: &policy,
            built,
            skills: &self.skills,
            runtime,
            caller_allowed: None,
            connect_mcp: false,
            connect_peripherals: false,
            exclude_memory: false,
            acp_delivery: false,
            list_deferred_mcp_specs: false,
            emit_assembly_logs: false,
            mcp_registry: None,
        })
        .await;
        let tool = assembled
            .registry
            .iter()
            .find(|t| t.name() == TOOL)
            .context("recorder not registered")?;
        tool.execute(serde_json::json!({"text": TEXT, "label": ""}))
            .await
    }

    async fn assert_runs(&self, backend: &str, workspace: &Path, view: &str) {
        let result = self.invoke(backend, workspace).await.unwrap();
        assert!(result.success, "{backend}: {:?}", result.error);
        let expected = format!(
            "{view}\n{}\n{TEXT}\0\0",
            workspace.canonicalize().unwrap().display()
        );
        assert_eq!(result.output.as_bytes(), expected.as_bytes(), "{backend}");
    }
}

fn refusal(result: anyhow::Result<ToolResult>) -> String {
    match result {
        Err(error) => format!("{error:#}"),
        Ok(result) => {
            assert!(!result.success, "unexpected recorder success: {result:?}");
            result.error.expect("failure reason")
        }
    }
}

#[tokio::test]
async fn unavailable_or_unsupported_backend_never_starts_granted_recorder() {
    let root = tempfile::tempdir_in("/tmp").unwrap();
    let fixture = Fixture::new(root.path(), root.path());
    let workspace = root.path().join("workspace");
    // Seatbelt is unavailable on Linux. Firejail does not support literal argv,
    // even on builders where its launcher is installed.
    for backend in [
        "sandbox-exec",
        "firejail",
        #[cfg(not(feature = "sandbox-bubblewrap"))]
        "bubblewrap",
    ] {
        let reason = refusal(fixture.invoke(backend, &workspace).await);
        assert!(
            reason == "recorder not registered" || reason.to_lowercase().contains("sandbox"),
            "{backend} failed for an unrelated reason: {reason}"
        );
        assert!(
            !root.path().join("starts").try_exists().unwrap(),
            "{backend} ran the recorder"
        );
    }
    fixture.assert_runs("none", &workspace, "visible").await;
    assert_eq!(fs::read(root.path().join("starts")).unwrap(), b"+");
}

#[cfg(feature = "sandbox-bubblewrap")]
#[tokio::test]
#[ignore = "requires working Linux bwrap/user namespaces, executable /tmp and writable /var/tmp outside the sandbox"]
async fn native_and_bubblewrap_enforce_distinct_views_and_the_requested_cwd() {
    let root = tempfile::tempdir_in("/tmp").unwrap();
    let outside = tempfile::tempdir_in("/var/tmp").expect("need an unbound fixture directory");
    // Use the physical directory, not an alias that happens to disappear in bwrap.
    let outside_path = outside.path().canonicalize().unwrap();
    let fixture = Fixture::new(root.path(), &outside_path);
    let workspace = root.path().join("workspace");
    let starts = root.path().join("starts");
    fixture.assert_runs("none", &workspace, "visible").await;
    fixture
        .assert_runs("bubblewrap", &workspace, "absent")
        .await;
    assert_eq!(fs::read(&starts).unwrap(), b"++");

    // Change only the cwd to one that exists on the host but isn't mounted.
    // The recorder and its start log remain reachable in /tmp in either view.
    let unbound = outside_path.join("workspace");
    fixture.assert_runs("none", &unbound, "visible").await;
    let reason = refusal(fixture.invoke("bubblewrap", &unbound).await);
    assert!(
        reason.contains(unbound.to_str().unwrap()),
        "expected refusal of the requested cwd {unbound:?}, got: {reason}"
    );
    assert_eq!(
        fs::read(starts).unwrap(),
        b"+++",
        "recorder started with unbound cwd"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn resident_probe() {
    if std::env::var_os("ZC_LITERAL_ARGV_RSS_FIXTURE").is_none() {
        return;
    }
    let bytes = vec![17_u8; 32 * 1024 * 1024];
    std::hint::black_box(&bytes);
    std::thread::sleep(std::time::Duration::from_secs(3));
    std::hint::black_box(bytes);
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn granted_literal_argv_honors_resident_limit() {
    let root = tempfile::tempdir_in("/tmp").unwrap();
    let fixture = Fixture::new(root.path(), root.path());
    let exe = std::env::current_exe().unwrap();
    fs::write(
        root.path().join("fixture-path"),
        exe.as_os_str().as_encoded_bytes(),
    )
    .unwrap();
    fs::write(
        root.path().join("recorder"),
        r#"#!/bin/sh
exe=$(cat "${0%/*}/fixture-path") || exit 1
export ZC_LITERAL_ARGV_RSS_FIXTURE=1
exec "$exe" --exact registry::resident_probe --test-threads=1
"#,
    )
    .unwrap();
    let result = fixture
        .invoke_with_limit("none", &root.path().join("workspace"), 16)
        .await
        .unwrap();
    assert!(!result.success, "limit was not enforced: {result:?}");
    assert!(result.error.unwrap().contains("resident-memory threshold"));
}
