//! Personality system — loads workspace identity files (SOUL.md, IDENTITY.md,
//! USER.md) and injects them into the system prompt pipeline.

use crate::agent::system_prompt::bootstrap_truncation_marker_with_file_read_excluded;
use std::path::{Path, PathBuf};

/// Maximum characters per personality file before truncation.
pub const MAX_FILE_CHARS: usize = 20_000;

/// Well-known personality files loaded from the workspace root.
pub const PERSONALITY_FILES: &[&str] = &[
    "SOUL.md",
    "IDENTITY.md",
    "USER.md",
    "AGENTS.md",
    "TOOLS.md",
    "HEARTBEAT.md",
    "BOOTSTRAP.md",
    "MEMORY.md",
];

/// The curated long-term memory file. Isolated sessions withhold this one file
/// from the provider-visible prompt; every other personality file still loads.
pub const MEMORY_PERSONALITY_FILE: &str = "MEMORY.md";

/// [`PERSONALITY_FILES`] minus [`MEMORY_PERSONALITY_FILE`], for isolated / ACP
/// sessions created with `exclude_memory: true`. Those sessions get no memory
/// tools, a `NoneMemory` backend and no automatic saves; the curated memory
/// *content* must be withheld from the provider-visible prompt too, otherwise
/// the "persistent memory isolated" guarantee is only half enforced.
///
/// Derived from [`PERSONALITY_FILES`] at call time so the canonical list stays
/// the single source of truth: a new non-memory personality file is picked up
/// by isolated sessions automatically, with no second list to update in
/// lockstep. Do not filter ad hoc at a call site — use this helper.
pub fn personality_files_without_memory() -> Vec<&'static str> {
    PERSONALITY_FILES
        .iter()
        .copied()
        .filter(|name| *name != MEMORY_PERSONALITY_FILE)
        .collect()
}

pub const EDITABLE_PERSONALITY_FILES: &[&str] = &[
    "SOUL.md",
    "IDENTITY.md",
    "USER.md",
    "AGENTS.md",
    "TOOLS.md",
    "HEARTBEAT.md",
    "MEMORY.md",
];

/// A single personality file loaded from the workspace.
#[derive(Debug, Clone)]
pub struct PersonalityFile {
    /// Filename (e.g. `SOUL.md`).
    pub name: String,
    /// Raw content (possibly truncated).
    pub content: String,
    /// Whether the content was truncated due to size limits.
    pub truncated: bool,
    /// Full path on disk.
    pub path: PathBuf,
}

/// Aggregated personality profile loaded from a workspace.
#[derive(Debug, Clone, Default)]
pub struct PersonalityProfile {
    /// Successfully loaded personality files.
    pub files: Vec<PersonalityFile>,
    /// Files that were expected but not found.
    pub missing: Vec<String>,
}

impl PersonalityProfile {
    /// Returns the content of a specific file by name, if loaded.
    pub fn get(&self, name: &str) -> Option<&str> {
        self.files
            .iter()
            .find(|f| f.name == name)
            .map(|f| f.content.as_str())
    }

    /// Returns `true` if no personality files were loaded.
    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    /// Render all loaded personality files into a prompt fragment.
    pub fn render(&self) -> String {
        self.render_with_file_read_excluded(false)
    }

    /// Render without suggesting a follow-up `file_read` call when excluded.
    pub(crate) fn render_with_file_read_excluded(&self, file_read_excluded: bool) -> String {
        let mut out = String::new();
        for file in &self.files {
            out.push_str(&file.content);
            if file.truncated {
                out.push_str(&bootstrap_truncation_marker_with_file_read_excluded(
                    &file.name,
                    MAX_FILE_CHARS,
                    file_read_excluded,
                ));
                out.push('\n');
            } else {
                out.push_str("\n\n");
            }
        }
        out
    }
}

/// Loads personality files from a workspace directory.
/// Each well-known file is read and validated.  Missing files are recorded
/// in `PersonalityProfile::missing` rather than treated as errors.
pub fn load_personality(workspace_dir: &Path) -> PersonalityProfile {
    load_personality_files(workspace_dir, PERSONALITY_FILES)
}

pub async fn seed_default_personality(
    config: &zeroclaw_config::schema::Config,
    alias: &str,
    workspace_dir: &Path,
) -> std::io::Result<Vec<&'static str>> {
    use zeroclaw_config::multi_agent::MemoryBackendKind;
    let include_memory = config
        .agents
        .get(alias)
        .map(|agent| agent.memory.backend != MemoryBackendKind::None)
        .unwrap_or(true);
    let ctx = crate::agent::personality_templates::TemplateContext {
        agent: alias.to_string(),
        include_memory,
        ..Default::default()
    };
    crate::agent::personality_templates::ensure_personality_preset(workspace_dir, &ctx).await
}

/// Load a specific set of personality files from a workspace directory.
pub fn load_personality_files(workspace_dir: &Path, filenames: &[&str]) -> PersonalityProfile {
    let mut profile = PersonalityProfile::default();

    for &filename in filenames {
        let path = workspace_dir.join(filename);
        match std::fs::read_to_string(&path) {
            Ok(raw) => {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    profile.missing.push(filename.to_string());
                    continue;
                }
                let (content, truncated) = truncate_content(trimmed);
                profile.files.push(PersonalityFile {
                    name: filename.to_string(),
                    content,
                    truncated,
                    path,
                });
            }
            Err(_) => {
                profile.missing.push(filename.to_string());
            }
        }
    }

    profile
}

/// Truncate content to `MAX_FILE_CHARS` if necessary.
fn truncate_content(content: &str) -> (String, bool) {
    if content.chars().count() <= MAX_FILE_CHARS {
        return (content.to_string(), false);
    }
    let truncated: String = content.chars().take(MAX_FILE_CHARS).collect();
    (truncated, true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup_workspace(files: &[(&str, &str)]) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "zeroclaw_personality_test_{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        for (name, content) in files {
            std::fs::write(dir.join(name), content).unwrap();
        }
        dir
    }

    #[test]
    fn isolated_personality_view_is_canonical_list_minus_memory() {
        let isolated = personality_files_without_memory();

        // The isolated view must be derived from the canonical list, not a
        // hand-maintained copy: exactly the canonical selection minus the one
        // memory file, in canonical order.
        let expected: Vec<&str> = PERSONALITY_FILES
            .iter()
            .copied()
            .filter(|name| *name != MEMORY_PERSONALITY_FILE)
            .collect();
        assert_eq!(
            isolated, expected,
            "isolated view must equal the canonical list minus the memory file"
        );

        // Nothing but the memory file may be dropped.
        assert_eq!(
            isolated.len(),
            PERSONALITY_FILES.len() - 1,
            "exactly one file (the memory file) may be withheld from isolated sessions"
        );
        assert!(
            !isolated.contains(&MEMORY_PERSONALITY_FILE),
            "isolated sessions must not load the curated memory file"
        );
        for name in PERSONALITY_FILES
            .iter()
            .filter(|name| **name != MEMORY_PERSONALITY_FILE)
        {
            assert!(
                isolated.contains(name),
                "isolated sessions must still load canonical personality file {name}"
            );
        }

        // Guards the actual regression: the canonical list is the only place a
        // new personality file is registered, so a future addition reaches
        // isolated sessions with no second list to update.
        assert!(
            PERSONALITY_FILES.contains(&MEMORY_PERSONALITY_FILE),
            "the memory file must be part of the canonical list it is filtered from"
        );
    }

    #[test]
    fn load_personality_reads_existing_files() {
        let ws = setup_workspace(&[
            ("SOUL.md", "I am a helpful assistant."),
            ("IDENTITY.md", "Name: Nova"),
        ]);

        let profile = load_personality(&ws);
        assert_eq!(profile.files.len(), 2);
        assert_eq!(profile.get("SOUL.md").unwrap(), "I am a helpful assistant.");
        assert_eq!(profile.get("IDENTITY.md").unwrap(), "Name: Nova");
        assert!(!profile.is_empty());

        let _ = std::fs::remove_dir_all(ws);
    }

    #[test]
    fn load_personality_records_missing_files() {
        let ws = setup_workspace(&[("SOUL.md", "soul content")]);

        let profile = load_personality(&ws);
        assert_eq!(profile.files.len(), 1);
        assert!(profile.missing.contains(&"IDENTITY.md".to_string()));
        assert!(profile.missing.contains(&"USER.md".to_string()));

        let _ = std::fs::remove_dir_all(ws);
    }

    #[test]
    fn load_personality_treats_empty_files_as_missing() {
        let ws = setup_workspace(&[("SOUL.md", "   \n  ")]);

        let profile = load_personality(&ws);
        assert!(profile.is_empty());
        assert!(profile.missing.contains(&"SOUL.md".to_string()));

        let _ = std::fs::remove_dir_all(ws);
    }

    #[test]
    fn load_personality_truncates_large_files() {
        let large = "x".repeat(MAX_FILE_CHARS + 500);
        let ws = setup_workspace(&[("SOUL.md", &large)]);

        let profile = load_personality(&ws);
        let soul = profile.files.iter().find(|f| f.name == "SOUL.md").unwrap();
        assert!(soul.truncated);
        assert_eq!(soul.content.chars().count(), MAX_FILE_CHARS);

        let _ = std::fs::remove_dir_all(ws);
    }

    #[test]
    fn render_produces_markdown_sections() {
        let ws = setup_workspace(&[("SOUL.md", "Be kind."), ("IDENTITY.md", "Name: Nova")]);

        let profile = load_personality(&ws);
        let rendered = profile.render();
        assert!(!rendered.contains("SOUL.md"), "heading removed: {rendered}");
        assert!(rendered.contains("Be kind."));
        assert!(
            !rendered.contains("IDENTITY.md"),
            "heading removed: {rendered}"
        );
        assert!(rendered.contains("Name: Nova"));

        let _ = std::fs::remove_dir_all(ws);
    }

    #[test]
    fn render_truncated_file_shows_notice() {
        let large = "y".repeat(MAX_FILE_CHARS + 100);
        let ws = setup_workspace(&[("SOUL.md", &large)]);

        let profile = load_personality(&ws);
        let rendered = profile.render();
        assert!(
            rendered.contains("SOUL.md truncated"),
            "expected filename in truncation notice: {rendered}"
        );
        assert!(
            rendered.contains("read `SOUL.md` with file_read"),
            "the notice must name the real read tool: {rendered}"
        );
        assert!(
            !rendered.contains("use `read"),
            "`read` is not a tool name: {rendered}"
        );

        let _ = std::fs::remove_dir_all(ws);
    }

    #[test]
    fn get_returns_none_for_missing_file() {
        let ws = setup_workspace(&[]);
        let profile = load_personality(&ws);
        assert!(profile.get("SOUL.md").is_none());
        let _ = std::fs::remove_dir_all(ws);
    }

    #[test]
    fn load_personality_files_custom_subset() {
        let ws = setup_workspace(&[("SOUL.md", "soul"), ("USER.md", "user")]);

        let profile = load_personality_files(&ws, &["SOUL.md", "USER.md"]);
        assert_eq!(profile.files.len(), 2);
        assert!(profile.missing.is_empty());

        let _ = std::fs::remove_dir_all(ws);
    }

    #[test]
    fn empty_workspace_yields_empty_profile() {
        let ws = setup_workspace(&[]);
        let profile = load_personality(&ws);
        assert!(profile.is_empty());
        assert!(!profile.missing.is_empty());
        let _ = std::fs::remove_dir_all(ws);
    }

    fn config_with_agent_memory_backend(
        alias: &str,
        backend: zeroclaw_config::multi_agent::MemoryBackendKind,
    ) -> zeroclaw_config::schema::Config {
        let mut config = zeroclaw_config::schema::Config::default();
        config.agents.insert(
            alias.to_string(),
            zeroclaw_config::schema::AliasedAgentConfig {
                memory: zeroclaw_config::multi_agent::AgentMemoryConfig {
                    backend,
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        config
    }

    #[tokio::test]
    async fn seed_default_personality_memoryless_agent_uses_no_memory_variant() {
        use zeroclaw_config::multi_agent::MemoryBackendKind;
        let dir = tempfile::tempdir().unwrap();
        // The agent's OWN backend is `none`, even though the install-wide
        // default (config.memory.backend) is memory-enabled (sqlite).
        let config = config_with_agent_memory_backend("clawdia", MemoryBackendKind::None);
        assert_eq!(config.memory.backend.as_str(), "sqlite");

        let written = seed_default_personality(&config, "clawdia", dir.path())
            .await
            .unwrap();

        // MEMORY.md must be skipped for a memoryless agent.
        assert!(
            !written.contains(&"MEMORY.md"),
            "memoryless agent must not be seeded MEMORY.md"
        );
        assert!(
            !dir.path().join("MEMORY.md").exists(),
            "MEMORY.md must not exist on disk for a none-backend agent"
        );
        // AGENTS.md must be the no-memory variant.
        let agents = std::fs::read_to_string(dir.path().join("AGENTS.md")).unwrap();
        assert!(
            agents.contains("memory.backend = \"none\""),
            "memoryless agent must get the no-memory AGENTS.md variant, got:\n{agents}"
        );
    }

    #[tokio::test]
    async fn seed_default_personality_memory_agent_gets_memory_variant() {
        use zeroclaw_config::multi_agent::MemoryBackendKind;
        let dir = tempfile::tempdir().unwrap();
        let config = config_with_agent_memory_backend("clawdia", MemoryBackendKind::Sqlite);

        let written = seed_default_personality(&config, "clawdia", dir.path())
            .await
            .unwrap();

        assert!(
            written.contains(&"MEMORY.md"),
            "a memory-backed agent must be seeded MEMORY.md"
        );
        let agents = std::fs::read_to_string(dir.path().join("AGENTS.md")).unwrap();
        assert!(
            agents.contains("Daily notes"),
            "memory-backed agent must get the memory-on AGENTS.md variant"
        );
    }
}
