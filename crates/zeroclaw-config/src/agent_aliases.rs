//! Portable names for new agents and host-local admission for existing workspaces.

use std::{
    fs, io,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail, ensure};
use caseless::Caseless;
use same_file::Handle;
use unicode_normalization::UnicodeNormalization;

use crate::schema::Config;

use zeroclaw_infra::agent_alias::{
    ARCHIVED_AGENTS, has_ignorable_characters, is_windows_agent_device_name,
};
pub use zeroclaw_infra::agent_alias::{MAX_AGENT_ALIAS_BYTES, validate_agent_alias};

const DEFAULT_AGENT: &str = "default";

#[derive(PartialEq, Eq)]
struct PortableKeys {
    folded: String,
    uppercase: String,
}

impl PortableKeys {
    fn new(alias: &str) -> Self {
        Self {
            folded: alias.nfd().default_case_fold().nfd().collect(),
            uppercase: alias.nfd().flat_map(char::to_uppercase).nfd().collect(),
        }
    }

    fn collides_with(&self, other: &Self) -> bool {
        self.folded == other.folded || self.uppercase == other.uppercase
    }
}

fn portable_conflict<'a>(alias: &str, others: impl Iterator<Item = &'a str>) -> Option<&'a str> {
    let candidate = PortableKeys::new(alias);
    others
        .filter(|other| *other != alias)
        .filter(|other| candidate.collides_with(&PortableKeys::new(other)))
        .min()
}

/// Host-local guard for a legacy alias. The stricter portable grammar applies
/// at creation. A platform-reserved name can still have a real directory on Unix.
fn check_path_alias(alias: &str) -> Result<()> {
    ensure!(
        !alias.is_empty()
            && !alias.eq_ignore_ascii_case(ARCHIVED_AGENTS)
            && !alias.contains(['.', '/', '\\', ':', '<', '>', '"', '|', '?', '*', '%', '#'])
            && !alias.chars().any(|c| c.is_control() || c.is_whitespace())
            && !has_ignorable_characters(alias)
            && (!cfg!(windows) || !is_windows_agent_device_name(alias)),
        "agent alias {alias:?} is unsafe for a workspace or config path. Run `zeroclaw config check-agent-aliases`"
    );
    Ok(())
}

fn directory(path: &Path) -> Result<Option<Handle>> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => Handle::from_path(path)
            .map(Some)
            .with_context(|| format!("inspect agent directory {}", path.display())),
        Ok(_) => bail!("expected a real agent directory at {}", path.display()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => {
            Err(error).with_context(|| format!("inspect agent directory {}", path.display()))
        }
    }
}

/// A case-insensitive lookup can find a differently named orphan. Confirm the
/// actual entry spelling, allowing canonical decomposition used by filesystems.
fn confirm_entry(parent: &Path, alias: &str, identity: &Handle) -> Result<()> {
    let spelling: String = alias.nfd().collect();
    for entry in parent
        .read_dir()
        .with_context(|| format!("list {}", parent.display()))?
    {
        let entry = entry?;
        let name = entry.file_name();
        if name
            .to_str()
            .is_some_and(|name| name.nfd().eq(spelling.chars()))
            && entry.file_type()?.is_dir()
            && directory(&entry.path())?.as_ref() == Some(identity)
        {
            return Ok(());
        }
    }
    bail!(
        "directory lookup for {alias:?} at {} selects a different name",
        parent.display()
    )
}

impl Config {
    pub(crate) fn validate_agent_alias_candidate(&self, alias: &str) -> Result<(), String> {
        validate_agent_alias(alias)?;
        if let Some(other) = portable_conflict(
            alias,
            self.agents
                .keys()
                .map(String::as_str)
                .chain([DEFAULT_AGENT]),
        ) {
            return Err(format!("agent alias {alias:?} conflicts with {other:?}"));
        }
        // A live map alone cannot see a directory left over from an older
        // config, or a filename equivalence specific to this volume.
        self.check_default_workspace(alias)
            .map_err(|error| error.to_string())?;
        Ok(())
    }

    pub fn check_agent_identity(&self, alias: &str) -> Result<()> {
        check_path_alias(alias)?;
        ensure!(
            self.agents.contains_key(alias),
            "agent {alias:?} is not configured"
        );
        if let Some(other) = self
            .agents
            .keys()
            .find(|other| other.as_str() != alias && other.eq_ignore_ascii_case(alias))
        {
            bail!(
                "agent aliases {alias:?} and {other:?} are ambiguous in case-insensitive routing. Run `zeroclaw config check-agent-aliases`"
            );
        }
        Ok(())
    }

    fn check_default_workspace(&self, alias: &str) -> Result<bool> {
        check_path_alias(alias)?;
        let root = self.install_root_dir().join("agents");
        let parent = root.join(alias);
        let Some(identity) = directory(&parent)? else {
            return Ok(false);
        };
        confirm_entry(&root, alias, &identity)?;
        if alias != DEFAULT_AGENT
            && directory(&root.join(DEFAULT_AGENT))
                .is_ok_and(|found| found.as_ref() == Some(&identity))
        {
            bail!("agent alias {alias:?} shares the reserved default agent directory");
        }
        let workspace = directory(&parent.join("workspace"))?;
        if let Some(identity) = &workspace {
            confirm_entry(&parent, "workspace", identity)?;
        }
        for (other, agent) in &self.agents {
            if other == alias || agent.workspace.path.is_some() || check_path_alias(other).is_err()
            {
                continue;
            }
            let other_parent = root.join(other);
            // Handle equality also catches equivalences that Unicode
            // normalization and case folding do not model.
            if directory(&other_parent).is_ok_and(|found| found.as_ref() == Some(&identity))
                || workspace.as_ref().is_some_and(|identity| {
                    directory(&other_parent.join("workspace"))
                        .is_ok_and(|found| found.as_ref() == Some(identity))
                })
            {
                bail!("agent aliases {alias:?} and {other:?} share a workspace directory");
            }
        }
        Ok(workspace.is_some())
    }

    fn workspace_location(&self, alias: &str) -> Result<(PathBuf, bool)> {
        self.check_agent_identity(alias)?;
        let workspace = self.agent_workspace_dir(alias);
        let present = if self.agents[alias].workspace.path.is_some() {
            match fs::metadata(&workspace) {
                Ok(metadata) if metadata.is_dir() => true,
                Ok(_) => bail!("expected a workspace directory at {}", workspace.display()),
                Err(error) if error.kind() == io::ErrorKind::NotFound => false,
                Err(error) => {
                    return Err(error).with_context(|| format!("inspect {}", workspace.display()));
                }
            }
        } else {
            self.check_default_workspace(alias)?
        };
        Ok((workspace, present))
    }

    /// Check the exact configured alias and any materialized workspace.
    /// A missing directory remains lazy and is rechecked when it is created.
    pub fn checked_agent_workspace_dir(&self, alias: &str) -> Result<PathBuf> {
        self.workspace_location(alias)
            .map(|(workspace, _)| workspace)
    }

    /// Only a materialized workspace can be bound to a filesystem grant.
    pub fn existing_agent_workspace_dir(&self, alias: &str) -> Result<Option<PathBuf>> {
        self.workspace_location(alias)
            .map(|(workspace, present)| present.then_some(workspace))
    }

    /// Admit and create an agent workspace before a caller seeds or opens it.
    pub fn ensure_agent_workspace_dir(&self, alias: &str) -> Result<PathBuf> {
        let (workspace, present) = self.workspace_location(alias)?;
        if present {
            return Ok(workspace);
        }
        if self.agents[alias].workspace.path.is_some() {
            fs::create_dir_all(&workspace)
                .with_context(|| format!("create agent workspace {}", workspace.display()))?;
            return Ok(workspace);
        }
        self.ensure_default_workspace_parent(alias)?;
        self.create_checked_default_directory(alias, &workspace)?;
        Ok(workspace)
    }

    fn ensure_default_workspace_parent(&self, alias: &str) -> Result<()> {
        let root = self.install_root_dir().join("agents");
        fs::create_dir_all(&root)?;
        self.create_checked_default_directory(alias, &root.join(alias))
    }

    fn create_checked_default_directory(&self, alias: &str, path: &Path) -> Result<()> {
        let created = match fs::create_dir(path) {
            Ok(()) => directory(path)?,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => None,
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("create agent directory {}", path.display()));
            }
        };
        let check = self.check_default_workspace(alias).map(|_| ());
        if check.is_err()
            && let Some(identity) = created.as_ref()
            && directory(path).is_ok_and(|found| found.as_ref() == Some(identity))
        {
            // An unaccepted spelling must not capture a previously absent
            // alias on this volume. Only an empty directory we created is
            // eligible for removal.
            if let Err(error) = fs::remove_dir(path)
                && !matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::DirectoryNotEmpty
                )
            {
                return check
                    .with_context(|| format!("could not remove {}: {error}", path.display()));
            }
        }
        check
    }

    /// Inspect an old default directory during an explicit rename retry. Never
    /// derive it from a spelling that could address a currently configured agent.
    pub fn check_agent_rename_source(
        &self,
        alias: &str,
        destination: &str,
    ) -> Result<Option<PathBuf>> {
        if self.agents.contains_key(alias) {
            return self.checked_agent_workspace_dir(alias).map(Some);
        }
        check_path_alias(alias)?;
        if let Some(other) = portable_conflict(
            alias,
            self.agents
                .keys()
                .map(String::as_str)
                .chain([DEFAULT_AGENT]),
        ) {
            bail!("old agent alias {alias:?} conflicts with {other:?}");
        }
        ensure!(alias != DEFAULT_AGENT, "agent alias {alias:?} is reserved");
        // An explicitly configured destination never moves its workspace.
        // An unrelated default directory under the old name is not residue.
        if self
            .agents
            .get(destination)
            .is_some_and(|agent| agent.workspace.path.is_some())
        {
            return Ok(None);
        }
        self.check_default_workspace(alias)?;
        Ok(Some(self.agent_workspace_dir(alias)))
    }

    /// Prepare a free destination on the actual volume before moving data.
    /// A rename without materialized workspace data keeps its lazy layout.
    pub fn prepare_agent_rename_workspace(
        &self,
        alias: &str,
        old: Option<&Path>,
        retry: bool,
    ) -> Result<PathBuf> {
        let destination = self.checked_agent_workspace_dir(alias)?;
        if let Some(old) = old.filter(|old| *old != destination) {
            let has_workspace = old.try_exists()?;
            if has_workspace && self.agents[alias].workspace.path.is_none() {
                self.ensure_default_workspace_parent(alias)?;
            }
            if (!retry || has_workspace) && destination.try_exists()? {
                bail!(
                    "rename workspace destination already exists at {}",
                    destination.display()
                );
            }
        }
        Ok(destination)
    }

    /// Inspect effective agent keys without creating workspaces or opening state stores.
    #[must_use]
    pub fn inspect_agent_aliases(&self) -> Vec<AgentAliasCheck<'_>> {
        let mut aliases: Vec<&str> = self.agents.keys().map(String::as_str).collect();
        aliases.sort_unstable();
        aliases.iter().map(|&alias| {
            let workspace = self.agent_workspace_dir(alias);
            let portability = validate_agent_alias(alias).err().or_else(|| {
                portable_conflict(alias, aliases.iter().copied().chain([DEFAULT_AGENT]))
                    .map(|other| format!("agent alias {alias:?} conflicts with {other:?} on portable installs"))
            });
            let (workspace_status, problem) = match self.workspace_location(alias) {
                Ok((_, true)) => (WorkspaceStatus::Present, None),
                Ok((_, false)) => (WorkspaceStatus::Unverified, None),
                Err(error) => (WorkspaceStatus::Blocked, Some(format!("{error:#}"))),
            };
            AgentAliasCheck { alias, workspace, workspace_status, problem, portability }
        }).collect()
    }
}

#[derive(Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceStatus {
    Present,
    Unverified,
    Blocked,
}

pub struct AgentAliasCheck<'a> {
    pub alias: &'a str,
    pub workspace: PathBuf,
    pub workspace_status: WorkspaceStatus,
    pub problem: Option<String>,
    pub portability: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{alias_refs, schema::AliasedAgentConfig};

    fn fixture(root: &Path) -> Config {
        Config {
            config_path: root.join("config.toml"),
            ..Config::default()
        }
    }

    #[tokio::test]
    async fn native_alias_round_trips_config_paths_and_rename_references() {
        let root = tempfile::tempdir().unwrap();
        let mut config = fixture(root.path());
        let alias = "审核-助手";
        assert!(config.create_map_key("agents", alias).unwrap());
        config
            .set_prop(&format!("agents.{alias}.model_provider"), "ollama.default")
            .unwrap();
        config.heartbeat.agent = alias.to_string();
        config.mark_dirty("agents");
        config.mark_dirty("heartbeat.agent");
        Box::pin(config.save_dirty()).await.unwrap();
        let original = fs::read_to_string(&config.config_path).unwrap();
        assert!(original.contains("[agents.\"审核-助手\"]"));
        assert_eq!(
            crate::migration::migrate_to_current(&original)
                .unwrap()
                .get_prop("agents.审核-助手.model_provider")
                .unwrap(),
            "ollama.default"
        );
        let report = alias_refs::rename_with_cascade(
            &mut config,
            &alias_refs::AliasKind::Agent,
            alias,
            "監査助手",
        )
        .unwrap();
        for path in &report.dirty_paths {
            config.mark_dirty(path);
        }
        Box::pin(config.save_dirty()).await.unwrap();
        let written = fs::read_to_string(&config.config_path).unwrap();
        let config = crate::migration::migrate_to_current(&written).unwrap();
        assert_eq!(config.heartbeat.agent, "監査助手");
        assert!(config.agents.contains_key("監査助手"));
        assert!(!config.agents.contains_key(alias));
    }

    #[test]
    fn new_keys_obey_portable_limits_and_detect_equivalent_names() {
        let root = tempfile::tempdir().unwrap();
        let mut config = fixture(root.path());
        for alias in [
            "Review",
            "Café",
            "Straße",
            "idea",
            "build_bot",
            "build-bot",
            "审核助手",
            &"审".repeat(21),
        ] {
            assert!(config.create_map_key("agents", alias).unwrap(), "{alias:?}");
        }
        for alias in [
            "review",
            "Cafe\u{301}",
            "STRASSE",
            "ıdea",
            "Default",
            "_DeLeTeD",
            "NUL",
            "COM¹",
            "a.b",
            "a/b",
            r"a\b",
            "a b",
            "a\u{202e}b",
            "a\u{85}b",
            "a\u{034f}b",
            &"审".repeat(22),
        ] {
            assert!(config.create_map_key("agents", alias).is_err(), "{alias:?}");
        }
        assert!(config.rename_map_key("agents", "Review", "review").is_err());
        assert_eq!(
            crate::helpers::resolve_field_path(
                &[
                    "agents.build-bot.model-provider".into(),
                    "agents.build_bot.model-provider".into()
                ],
                "agents.build_bot.model_provider"
            ),
            "agents.build_bot.model-provider"
        );
        assert!(
            config
                .create_map_key("providers.models.ollama", "审核助手")
                .is_err()
        );
    }

    #[test]
    fn legacy_spelling_requires_exact_selection_and_keeps_its_workspace() {
        let root = tempfile::tempdir().unwrap();
        let mut config = fixture(root.path());
        config
            .agents
            .insert("_legacy".into(), AliasedAgentConfig::default());
        let path = config.ensure_agent_workspace_dir("_legacy").unwrap();
        assert_eq!(path, root.path().join("agents/_legacy/workspace"));
        assert!(config.checked_agent_workspace_dir("_Legacy").is_err());
        assert!(config.inspect_agent_aliases()[0].portability.is_some());
        assert!(config.inspect_agent_aliases()[0].problem.is_none());

        config
            .agents
            .insert("_Legacy".into(), AliasedAgentConfig::default());
        assert!(config.checked_agent_workspace_dir("_legacy").is_err());
        assert!(
            config
                .check_agent_rename_source("_LEGACY", "_legacy")
                .is_err()
        );
    }

    #[test]
    fn cjk_workspace_is_materialized_only_on_use() {
        let root = tempfile::tempdir().unwrap();
        let mut config = fixture(root.path());
        assert!(config.create_map_key("agents", "审核助手").unwrap());
        assert!(config.inspect_agent_aliases()[0].workspace_status == WorkspaceStatus::Unverified);
        assert!(!root.path().join("agents").exists());
        let workspace = config.ensure_agent_workspace_dir("审核助手").unwrap();
        assert_eq!(workspace, root.path().join("agents/审核助手/workspace"));
        assert!(workspace.is_dir());
        assert!(config.inspect_agent_aliases()[0].workspace_status == WorkspaceStatus::Present);
    }

    #[test]
    fn preflight_refuses_a_file_as_an_explicit_workspace() {
        let root = tempfile::tempdir().unwrap();
        let mut config = fixture(root.path());
        let target = root.path().join("not-a-directory");
        fs::write(&target, b"keep").unwrap();
        config
            .agents
            .insert("审核助手".into(), AliasedAgentConfig::default());
        config.agents.get_mut("审核助手").unwrap().workspace.path = Some(target.clone());
        assert!(config.inspect_agent_aliases()[0].workspace_status == WorkspaceStatus::Blocked);
        assert!(config.ensure_agent_workspace_dir("审核助手").is_err());
        assert_eq!(fs::read(target).unwrap(), b"keep");
    }

    #[test]
    fn retry_with_an_explicit_destination_leaves_old_default_directories_alone() {
        let root = tempfile::tempdir().unwrap();
        let mut config = fixture(root.path());
        let target = root.path().join("custom");
        let residue = root.path().join("agents/reviewer/workspace");
        fs::create_dir_all(&residue).unwrap();
        config
            .agents
            .insert("审核助手".into(), AliasedAgentConfig::default());
        config.agents.get_mut("审核助手").unwrap().workspace.path = Some(target.clone());
        let source = config
            .check_agent_rename_source("reviewer", "审核助手")
            .unwrap();
        assert!(source.is_none());
        assert_eq!(
            config
                .prepare_agent_rename_workspace("审核助手", source.as_deref(), true)
                .unwrap(),
            target
        );
        assert!(residue.is_dir());
    }

    #[test]
    fn normalized_legacy_workspace_paths_are_checked_on_the_actual_volume() {
        let root = tempfile::tempdir().unwrap();
        let mut config = fixture(root.path());
        let nfc = "Café";
        let nfd = "Cafe\u{301}";
        config
            .agents
            .insert(nfc.into(), AliasedAgentConfig::default());
        config.ensure_agent_workspace_dir(nfc).unwrap();
        config
            .agents
            .insert(nfd.into(), AliasedAgentConfig::default());
        if config.agent_workspace_dir(nfd).exists() {
            assert!(config.checked_agent_workspace_dir(nfd).is_err());
            assert!(config.checked_agent_workspace_dir(nfc).is_err());
        } else {
            config.ensure_agent_workspace_dir(nfd).unwrap();
            assert!(config.checked_agent_workspace_dir(nfc).is_ok());
            assert!(
                config
                    .inspect_agent_aliases()
                    .iter()
                    .all(|entry| entry.portability.is_some())
            );
        }
    }
}
