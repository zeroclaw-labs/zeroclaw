//! Scoped one-level directory browser. Gateway (`api_browse.rs`), CLI
//! (`src/browse.rs`), and the future TUI directory picker all reach the
//! same canonical implementation here.

use cap_std::ambient_authority;
use cap_std::fs::Dir;
use std::io::Read;
use std::path::{Component, Path, PathBuf};

use serde::Serialize;

use zeroclaw_config::paths::{RootEscapeError, resolve_under};
use zeroclaw_config::schema::Config;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BrowseEntry {
    pub name: String,
    /// `"dir"` or `"file"`. Symlinks resolve through their target.
    pub kind: &'static str,
    /// File size in bytes. `None` for directories.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    /// Set when this entry is on the runtime's protected list and the
    /// dashboard must hide delete/rename affordances. Server-side checks
    /// (delete/move/mkdir) reject mutations on these regardless of UI.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub protected: bool,
}

#[derive(Debug, Clone)]
pub struct BrowseResult {
    /// Path relative to `<install>/shared/` that the result describes.
    /// Useful for breadcrumb rendering.
    pub path: String,
    pub entries: Vec<BrowseEntry>,
}

#[derive(Debug, thiserror::Error)]
pub enum BrowseError {
    #[error(transparent)]
    Escape(#[from] RootEscapeError),
    #[error("path '{0}' does not exist")]
    NotFound(String),
    #[error("{0}")]
    AgentWorkspace(String),
    #[error("path '{0}' is not a directory")]
    NotADirectory(String),
    #[error("'{0}' is a system directory and cannot be removed via the dashboard")]
    Protected(String),
    #[error("'{0}' is a system file and cannot be modified or removed via the dashboard")]
    ProtectedFile(String),
    #[error("file '{0}' exceeds the {1}-byte read cap; download via CLI or zeroclaw shell")]
    TooLarge(String, u64),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

/// Browse one level of `<install>/shared/<raw>`. Returns entries sorted by
/// (kind, name) — directories first, then files, alphabetical within each.
pub fn list_directory(config: &Config, raw: &str) -> Result<BrowseResult, BrowseError> {
    let mut result = list_under_root(&config.shared_workspace_dir(), raw)?;
    if raw.trim_matches('/').is_empty() {
        for entry in &mut result.entries {
            if entry.kind == "dir" && PROTECTED_SHARED_TOP_LEVEL.contains(&entry.name.as_str()) {
                entry.protected = true;
            }
        }
    }
    Ok(result)
}

/// Open a verified capability-scoped directory handle to `root`.
/// Fails closed if `root` does not exist, is inaccessible, or cannot be opened as a directory.
fn open_confined_root(root: &Path, raw_for_err: &str) -> Result<Dir, BrowseError> {
    match Dir::open_ambient_dir(root, ambient_authority()) {
        Ok(dir) => Ok(dir),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            Err(BrowseError::NotFound(raw_for_err.to_string()))
        }
        Err(err) => Err(err.into()),
    }
}

/// Normalize `raw` relative to `root` without leaving `root` lexically, returning
/// both the relative `PathBuf` (for capability-scoped `cap_std::fs::Dir` ops) and
/// its slash-separated string form (for protected-entry checks).
fn normalize_relative_under(root: &Path, raw: &str) -> Result<(PathBuf, String), BrowseError> {
    let resolved = resolve_under(root, raw)?;
    let root_norm = zeroclaw_config::paths::normalize_lexical(root);
    let rel = resolved.strip_prefix(&root_norm).map_err(|_| {
        BrowseError::Escape(RootEscapeError {
            input: raw.to_string(),
            root: root_norm.display().to_string(),
        })
    })?;
    let mut rel_path = PathBuf::new();
    let mut parts = Vec::new();
    for c in rel.components() {
        if let Component::Normal(s) = c {
            rel_path.push(s);
            parts.push(s.to_string_lossy().into_owned());
        }
    }
    Ok((rel_path, parts.join("/")))
}

/// Map a `cap-std` I/O error onto `BrowseError`, translating sandbox escapes
/// (`PermissionDenied` with escape diagnostics or `InvalidInput`) cleanly.
fn map_cap_err(err: std::io::Error, root: &Path, raw: &str) -> BrowseError {
    if err.kind() == std::io::ErrorKind::NotFound {
        return BrowseError::NotFound(raw.to_string());
    }
    let msg = err.to_string().to_ascii_lowercase();
    if msg.contains("escape") || msg.contains("outside") || msg.contains("symlink") {
        return BrowseError::Escape(RootEscapeError {
            input: raw.to_string(),
            root: root.display().to_string(),
        });
    }
    BrowseError::Io(err)
}

fn list_under_root(root: &Path, raw: &str) -> Result<BrowseResult, BrowseError> {
    let (rel_path, rel_str) = normalize_relative_under(root, raw)?;
    let root_dir = open_confined_root(root, raw)?;

    let target_dir = if rel_path.as_os_str().is_empty() {
        root_dir
    } else {
        match root_dir.open_dir(&rel_path) {
            Ok(dir) => dir,
            Err(err) => {
                if let Ok(meta) = root_dir.metadata(&rel_path)
                    && !meta.is_dir()
                {
                    return Err(BrowseError::NotADirectory(raw.to_string()));
                }
                return Err(map_cap_err(err, root, raw));
            }
        }
    };

    let mut entries: Vec<BrowseEntry> = Vec::new();
    for child in target_dir
        .entries()
        .map_err(|err| map_cap_err(err, root, raw))?
        .flatten()
    {
        let Ok(file_type) = child.file_type() else {
            continue;
        };
        let name = child.file_name().to_string_lossy().into_owned();
        if file_type.is_dir() {
            entries.push(BrowseEntry {
                name,
                kind: "dir",
                size: None,
                protected: false,
            });
        } else if file_type.is_file() {
            let size = child.metadata().ok().map(|m| m.len());
            entries.push(BrowseEntry {
                name,
                kind: "file",
                size,
                protected: false,
            });
        }
    }
    entries.sort_by(|a, b| (a.kind, &a.name).cmp(&(b.kind, &b.name)));

    Ok(BrowseResult {
        path: rel_str,
        entries,
    })
}

const PROTECTED_SHARED_TOP_LEVEL: &[&str] = &["skills", "skill-bundles", "knowledge"];

/// Create a directory under a verified `cap_std::fs::Dir` handle so creation
/// cannot follow symlinks or drift outside `root` between resolution and mutation.
fn create_dir_under_handle(root: &Path, rel_path: &Path, raw: &str) -> Result<(), BrowseError> {
    // Create the root itself only when it genuinely does not exist yet (not when
    // it is inaccessible or non-directory).
    let root_dir = match Dir::open_ambient_dir(root, ambient_authority()) {
        Ok(dir) => dir,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            std::fs::create_dir_all(root)?;
            Dir::open_ambient_dir(root, ambient_authority())?
        }
        Err(err) => return Err(err.into()),
    };
    if rel_path.as_os_str().is_empty() {
        return Ok(());
    }
    if let Ok(meta) = root_dir.metadata(rel_path) {
        if meta.is_dir() {
            return Ok(());
        }
        return Err(BrowseError::NotADirectory(raw.to_string()));
    }
    root_dir
        .create_dir_all(rel_path)
        .map_err(|err| map_cap_err(err, root, raw))?;
    Ok(())
}

/// Create a new directory at `<install>/shared/<raw>`. Idempotent — if the
/// path already exists as a directory, returns Ok without re-creating.
/// Rejects path traversal and refuses to create over an existing file.
pub fn make_directory(config: &Config, raw: &str) -> Result<(), BrowseError> {
    let shared = config.shared_workspace_dir();
    let (rel_path, _) = normalize_relative_under(&shared, raw)?;
    create_dir_under_handle(&shared, &rel_path, raw)
}

/// Delete the directory at `<install>/shared/<raw>` recursively. Refuses
/// to remove protected top-level entries (skills/, skill-bundles/,
/// knowledge/) or the shared root itself. Rejects path traversal.
pub fn remove_directory(config: &Config, raw: &str) -> Result<(), BrowseError> {
    let shared = config.shared_workspace_dir();
    let (rel_path, rel_str) = normalize_relative_under(&shared, raw)?;
    if rel_str.is_empty() {
        return Err(BrowseError::Protected("shared".to_string()));
    }
    let top = rel_str.split('/').next().unwrap_or("");
    if PROTECTED_SHARED_TOP_LEVEL.contains(&top) && !rel_str.contains('/') {
        return Err(BrowseError::Protected(format!("shared/{top}")));
    }
    let root_dir = open_confined_root(&shared, raw)?;
    let metadata = root_dir
        .symlink_metadata(&rel_path)
        .map_err(|err| map_cap_err(err, &shared, raw))?;
    if !metadata.is_dir() {
        return Err(BrowseError::NotADirectory(raw.to_string()));
    }
    root_dir
        .remove_dir_all(&rel_path)
        .map_err(|err| map_cap_err(err, &shared, raw))?;
    Ok(())
}

/// Hard byte cap on file-read responses. Anything larger surfaces as
/// `BrowseError::TooLarge`; the dashboard can offer a CLI hint.
pub const AGENT_WORKSPACE_READ_CAP: u64 = 4 * 1024 * 1024; // 4 MiB

const AGENT_WORKSPACE_PROTECTED_FILES: &[&str] = &[
    "IDENTITY.md",
    "SOUL.md",
    "USER.md",
    "AGENTS.md",
    "MEMORY.md",
    "DAILY.md",
];

/// Top-level agent-workspace directories the runtime owns. `sessions/`
/// holds the per-agent session DB (`sessions/sessions.db`) created on first
/// session write by `zeroclaw_infra::session_sqlite`. Deleting it wipes
/// session history.
const AGENT_WORKSPACE_PROTECTED_DIRS: &[&str] = &["sessions"];

fn agent_root(config: &Config, agent_alias: &str) -> Result<PathBuf, BrowseError> {
    if agent_alias.is_empty()
        || agent_alias == "."
        || agent_alias == ".."
        || agent_alias.contains('/')
        || agent_alias.contains('\\')
        || agent_alias.contains('\0')
    {
        return Err(BrowseError::Escape(RootEscapeError {
            input: agent_alias.to_string(),
            root: "agents".to_string(),
        }));
    }
    config
        .checked_agent_workspace_dir(agent_alias)
        .map_err(|error| BrowseError::AgentWorkspace(error.to_string()))
}

fn protected_file(rel: &str) -> bool {
    AGENT_WORKSPACE_PROTECTED_FILES.contains(&rel)
}

fn protected_dir(rel: &str) -> bool {
    let top = rel.split('/').next().unwrap_or("");
    AGENT_WORKSPACE_PROTECTED_DIRS.contains(&top)
}

/// One-level listing inside the agent's workspace. Top-level entries that
/// match the protected file/dir lists are tagged so the dashboard hides
/// destructive affordances; server-side mutations still re-check.
pub fn list_agent_workspace(
    config: &Config,
    agent_alias: &str,
    raw: &str,
) -> Result<BrowseResult, BrowseError> {
    let root = agent_root(config, agent_alias)?;
    let mut result = list_under_root(&root, raw)?;
    if result.path.is_empty() {
        for entry in &mut result.entries {
            entry.protected = match entry.kind {
                "file" => protected_file(&entry.name),
                "dir" => protected_dir(&entry.name),
                _ => false,
            };
        }
    }
    Ok(result)
}

/// Create a directory under the agent's workspace. Idempotent — if the
/// path already exists as a directory, returns Ok. Rejects path traversal
/// and refuses to create over an existing file or to overwrite a protected
/// top-level file path.
pub fn make_agent_workspace_directory(
    config: &Config,
    agent_alias: &str,
    raw: &str,
) -> Result<(), BrowseError> {
    let root = agent_root(config, agent_alias)?;
    let (rel_path, rel_str) = normalize_relative_under(&root, raw)?;
    if rel_str.is_empty() {
        return Err(BrowseError::NotFound(raw.to_string()));
    }
    if protected_file(&rel_str) {
        return Err(BrowseError::ProtectedFile(rel_str));
    }
    let root = config
        .ensure_agent_workspace_dir(agent_alias)
        .map_err(|error| BrowseError::AgentWorkspace(error.to_string()))?;
    create_dir_under_handle(&root, &rel_path, raw)
}

/// Result of reading a file from the agent workspace.
#[derive(Debug, Clone)]
pub struct FileReadResult {
    pub path: String,
    pub bytes: Vec<u8>,
    pub size: u64,
    /// True when the bytes look like UTF-8 text. Drives whether the
    /// dashboard renders inline or offers a download.
    pub is_text: bool,
}

/// Read a file from the agent's workspace through a capability-scoped handle.
/// Refuses paths that don't resolve to a regular file; enforces the size cap
/// on the opened handle itself.
pub fn read_agent_workspace_file(
    config: &Config,
    agent_alias: &str,
    raw: &str,
) -> Result<FileReadResult, BrowseError> {
    let root = agent_root(config, agent_alias)?;
    let (rel_path, rel_str) = normalize_relative_under(&root, raw)?;
    if rel_path.as_os_str().is_empty() {
        return Err(BrowseError::NotADirectory(raw.to_string()));
    }
    let root_dir = open_confined_root(&root, raw)?;
    // Open with `O_NONBLOCK` on Unix so a FIFO swapped in before or during open
    // can never block a worker thread, then verify `is_file()` on the opened
    // handle itself before reading bounded bytes.
    let mut open_opts = cap_std::fs::OpenOptions::new();
    open_opts.read(true);
    #[cfg(unix)]
    {
        use cap_std::fs::OpenOptionsExt;
        open_opts.custom_flags(libc::O_NONBLOCK);
    }
    let file = root_dir
        .open_with(&rel_path, &open_opts)
        .map_err(|err| map_cap_err(err, &root, raw))?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(BrowseError::NotADirectory(raw.to_string()));
    }
    if metadata.len() > AGENT_WORKSPACE_READ_CAP {
        return Err(BrowseError::TooLarge(
            raw.to_string(),
            AGENT_WORKSPACE_READ_CAP,
        ));
    }
    let mut bytes = Vec::with_capacity(usize::try_from(metadata.len()).unwrap_or(0));
    file.take(AGENT_WORKSPACE_READ_CAP + 1)
        .read_to_end(&mut bytes)?;
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > AGENT_WORKSPACE_READ_CAP {
        return Err(BrowseError::TooLarge(
            raw.to_string(),
            AGENT_WORKSPACE_READ_CAP,
        ));
    }
    let size = u64::try_from(bytes.len()).unwrap_or(metadata.len());
    let is_text = std::str::from_utf8(&bytes).is_ok();
    Ok(FileReadResult {
        path: rel_str,
        size,
        bytes,
        is_text,
    })
}

/// Delete a file or directory inside the agent's workspace. Recursive
/// for directories. Refuses to delete the workspace root itself or any
/// of the protected bootstrap files.
pub fn delete_agent_workspace_path(
    config: &Config,
    agent_alias: &str,
    raw: &str,
) -> Result<(), BrowseError> {
    let root = agent_root(config, agent_alias)?;
    let (rel_path, rel_str) = normalize_relative_under(&root, raw)?;
    if rel_str.is_empty() {
        return Err(BrowseError::Protected(format!(
            "agents/{agent_alias}/workspace"
        )));
    }
    if protected_file(&rel_str) {
        return Err(BrowseError::ProtectedFile(rel_str));
    }
    if protected_dir(&rel_str) {
        return Err(BrowseError::Protected(format!(
            "agents/{agent_alias}/workspace/{rel_str}"
        )));
    }
    let root_dir = open_confined_root(&root, raw)?;
    let metadata = root_dir
        .symlink_metadata(&rel_path)
        .map_err(|err| map_cap_err(err, &root, raw))?;
    if metadata.is_dir() {
        root_dir
            .remove_dir_all(&rel_path)
            .map_err(|err| map_cap_err(err, &root, raw))?;
    } else {
        root_dir
            .remove_file(&rel_path)
            .map_err(|err| map_cap_err(err, &root, raw))?;
    }
    Ok(())
}

/// Move (rename) a path inside the agent's workspace. Both `from` and
/// `to` are relative to the workspace root; both must stay inside it.
/// Refuses to touch protected files on either side.
pub fn move_agent_workspace_path(
    config: &Config,
    agent_alias: &str,
    from: &str,
    to: &str,
) -> Result<(), BrowseError> {
    let root = agent_root(config, agent_alias)?;
    let (src_rel, from_rel) = normalize_relative_under(&root, from)?;
    let (dst_rel, to_rel) = normalize_relative_under(&root, to)?;
    if from_rel.is_empty() || to_rel.is_empty() {
        return Err(BrowseError::NotFound(from.to_string()));
    }
    if protected_file(&from_rel) || protected_file(&to_rel) {
        return Err(BrowseError::ProtectedFile(if protected_file(&from_rel) {
            from_rel
        } else {
            to_rel
        }));
    }
    if protected_dir(&from_rel) || protected_dir(&to_rel) {
        return Err(BrowseError::Protected(format!(
            "agents/{agent_alias}/workspace/{}",
            if protected_dir(&from_rel) {
                from_rel
            } else {
                to_rel
            }
        )));
    }
    let root_dir = open_confined_root(&root, from)?;
    if !root_dir.exists(&src_rel) {
        return Err(BrowseError::NotFound(from.to_string()));
    }
    if root_dir.exists(&dst_rel) {
        return Err(BrowseError::NotADirectory(format!(
            "target '{to_rel}' already exists"
        )));
    }
    if let Some(parent) = dst_rel.parent()
        && !parent.as_os_str().is_empty()
    {
        root_dir
            .create_dir_all(parent)
            .map_err(|err| map_cap_err(err, &root, to))?;
    }
    root_dir
        .rename(&src_rel, &root_dir, &dst_rel)
        .map_err(|err| map_cap_err(err, &root, to))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn fixture() -> (TempDir, Config) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("shared/skills/alpha")).unwrap();
        std::fs::create_dir_all(dir.path().join("shared/skills/beta")).unwrap();
        std::fs::write(dir.path().join("shared/readme.txt"), b"hi").unwrap();

        let cfg = Config {
            config_path: dir.path().join("config.toml"),
            ..Config::default()
        };
        (dir, cfg)
    }

    #[test]
    fn lists_shared_root_when_path_empty() {
        let (_dir, cfg) = fixture();
        let result = list_directory(&cfg, "").unwrap();
        assert_eq!(result.entries.len(), 2);
        assert_eq!(result.entries[0].name, "skills");
        assert_eq!(result.entries[0].kind, "dir");
        assert_eq!(result.entries[1].name, "readme.txt");
        assert_eq!(result.entries[1].kind, "file");
    }

    #[test]
    fn descends_one_level() {
        let (_dir, cfg) = fixture();
        let result = list_directory(&cfg, "skills").unwrap();
        let names: Vec<_> = result.entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, vec!["alpha", "beta"]);
    }

    #[test]
    fn rejects_escape() {
        let (_dir, cfg) = fixture();
        let err = list_directory(&cfg, "../etc").unwrap_err();
        assert!(matches!(err, BrowseError::Escape(_)));
    }

    #[test]
    fn errors_on_missing_path() {
        let (_dir, cfg) = fixture();
        let err = list_directory(&cfg, "ghost").unwrap_err();
        assert!(matches!(err, BrowseError::NotFound(_)));
    }

    #[test]
    fn errors_when_path_is_a_file() {
        let (_dir, cfg) = fixture();
        let err = list_directory(&cfg, "readme.txt").unwrap_err();
        assert!(matches!(err, BrowseError::NotADirectory(_)));
    }

    #[test]
    fn make_directory_creates_nested_path() {
        let (dir, cfg) = fixture();
        make_directory(&cfg, "skills/gamma/sub").unwrap();
        assert!(dir.path().join("shared/skills/gamma/sub").is_dir());
    }

    #[test]
    fn make_directory_verifies_or_creates_shared_root() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = Config {
            config_path: dir.path().join("config.toml"),
            ..Config::default()
        };
        let root = cfg.shared_workspace_dir();
        make_directory(&cfg, ".").unwrap();
        assert!(root.is_dir());
        make_directory(&cfg, "/").unwrap();
        std::fs::remove_dir(&root).unwrap();
        std::fs::write(&root, b"regular file").unwrap();
        assert!(make_directory(&cfg, ".").is_err());
    }

    #[test]
    fn make_directory_is_idempotent() {
        let (_dir, cfg) = fixture();
        make_directory(&cfg, "skills/alpha").unwrap();
        make_directory(&cfg, "skills/alpha").unwrap();
    }

    #[test]
    fn make_directory_rejects_escape() {
        let (_dir, cfg) = fixture();
        let err = make_directory(&cfg, "../etc").unwrap_err();
        assert!(matches!(err, BrowseError::Escape(_)));
    }

    #[test]
    fn make_directory_refuses_over_existing_file() {
        let (_dir, cfg) = fixture();
        let err = make_directory(&cfg, "readme.txt").unwrap_err();
        assert!(matches!(err, BrowseError::NotADirectory(_)));
    }

    #[test]
    fn remove_directory_recursively_drops_subtree() {
        let (dir, cfg) = fixture();
        make_directory(&cfg, "skills/alpha/nested/deep").unwrap();
        remove_directory(&cfg, "skills/alpha").unwrap();
        assert!(!dir.path().join("shared/skills/alpha").exists());
        assert!(dir.path().join("shared/skills/beta").is_dir());
    }

    #[test]
    fn remove_directory_refuses_protected_top_level() {
        let (_dir, cfg) = fixture();
        for name in ["skills", "skill-bundles", "knowledge"] {
            let err = remove_directory(&cfg, name).unwrap_err();
            assert!(
                matches!(err, BrowseError::Protected(_)),
                "must refuse to remove protected top-level '{name}', got {err:?}"
            );
        }
    }

    #[test]
    fn remove_directory_refuses_empty_path() {
        let (_dir, cfg) = fixture();
        let err = remove_directory(&cfg, "").unwrap_err();
        assert!(matches!(err, BrowseError::Protected(_)));
    }

    #[test]
    fn remove_directory_rejects_escape() {
        let (_dir, cfg) = fixture();
        let err = remove_directory(&cfg, "../etc").unwrap_err();
        assert!(matches!(err, BrowseError::Escape(_)));
    }

    #[test]
    fn remove_directory_errors_on_missing() {
        let (_dir, cfg) = fixture();
        let err = remove_directory(&cfg, "skills/ghost").unwrap_err();
        assert!(matches!(err, BrowseError::NotFound(_)));
    }

    #[test]
    fn remove_directory_allows_nested_under_protected_top_level() {
        // skills/ is protected, but skills/alpha is operator-owned.
        let (dir, cfg) = fixture();
        remove_directory(&cfg, "skills/alpha").unwrap();
        assert!(!dir.path().join("shared/skills/alpha").exists());
        assert!(dir.path().join("shared/skills").is_dir());
    }

    // ── agent workspace ──────────────────────────────────────────────

    fn workspace_fixture() -> (TempDir, Config) {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("agents/alpha/workspace");
        std::fs::create_dir_all(ws.join("notes/sub")).unwrap();
        std::fs::write(ws.join("notes/draft.md"), b"draft content").unwrap();
        std::fs::write(ws.join("IDENTITY.md"), b"identity").unwrap();
        std::fs::write(ws.join("SOUL.md"), b"soul").unwrap();
        let mut cfg = Config {
            config_path: dir.path().join("config.toml"),
            ..Config::default()
        };
        cfg.create_map_key("agents", "alpha").unwrap();
        (dir, cfg)
    }

    #[test]
    fn list_agent_workspace_returns_one_level() {
        let (_dir, cfg) = workspace_fixture();
        let result = list_agent_workspace(&cfg, "alpha", "").unwrap();
        let names: Vec<_> = result.entries.iter().map(|e| e.name.as_str()).collect();
        assert!(names.contains(&"notes"));
        assert!(names.contains(&"IDENTITY.md"));
    }

    #[test]
    fn native_alias_workspace_requires_the_exact_configured_name() {
        let (dir, mut config) = workspace_fixture();
        config.create_map_key("agents", "审核助手").unwrap();
        let workspace = config.ensure_agent_workspace_dir("审核助手").unwrap();
        std::fs::write(workspace.join("message.txt"), "review").unwrap();
        assert_eq!(
            read_agent_workspace_file(&config, "审核助手", "message.txt")
                .unwrap()
                .bytes,
            b"review"
        );
        assert!(list_agent_workspace(&config, "Alpha", "").is_err());
        assert_eq!(workspace, dir.path().join("agents/审核助手/workspace"));
    }

    #[test]
    fn list_agent_workspace_rejects_escape() {
        let (_dir, cfg) = workspace_fixture();
        let err = list_agent_workspace(&cfg, "alpha", "../../etc").unwrap_err();
        assert!(matches!(err, BrowseError::Escape(_)));
    }

    #[test]
    fn read_agent_workspace_file_returns_bytes_and_text_flag() {
        let (_dir, cfg) = workspace_fixture();
        let r = read_agent_workspace_file(&cfg, "alpha", "notes/draft.md").unwrap();
        assert_eq!(r.bytes, b"draft content");
        assert!(r.is_text);
        assert_eq!(r.size, 13);
    }

    #[test]
    fn read_agent_workspace_file_errors_on_directory() {
        let (_dir, cfg) = workspace_fixture();
        let err = read_agent_workspace_file(&cfg, "alpha", "notes").unwrap_err();
        assert!(matches!(err, BrowseError::NotADirectory(_)));
    }

    #[test]
    fn read_agent_workspace_file_enforces_size_cap() {
        let (dir, cfg) = workspace_fixture();
        let ws = dir.path().join("agents/alpha/workspace");
        let big = vec![b'x'; (AGENT_WORKSPACE_READ_CAP + 1) as usize];
        std::fs::write(ws.join("big.bin"), &big).unwrap();
        let err = read_agent_workspace_file(&cfg, "alpha", "big.bin").unwrap_err();
        assert!(matches!(err, BrowseError::TooLarge(_, _)));
    }

    #[test]
    fn delete_agent_workspace_path_removes_file() {
        let (dir, cfg) = workspace_fixture();
        delete_agent_workspace_path(&cfg, "alpha", "notes/draft.md").unwrap();
        assert!(
            !dir.path()
                .join("agents/alpha/workspace/notes/draft.md")
                .exists()
        );
    }

    #[test]
    fn delete_agent_workspace_path_removes_directory_recursively() {
        let (dir, cfg) = workspace_fixture();
        delete_agent_workspace_path(&cfg, "alpha", "notes").unwrap();
        assert!(!dir.path().join("agents/alpha/workspace/notes").exists());
    }

    #[test]
    fn delete_agent_workspace_path_refuses_protected_files() {
        let (_dir, cfg) = workspace_fixture();
        for name in ["IDENTITY.md", "SOUL.md"] {
            let err = delete_agent_workspace_path(&cfg, "alpha", name).unwrap_err();
            assert!(
                matches!(err, BrowseError::ProtectedFile(_)),
                "must refuse {name}, got {err:?}"
            );
        }
    }

    #[test]
    fn delete_agent_workspace_path_refuses_root() {
        let (_dir, cfg) = workspace_fixture();
        let err = delete_agent_workspace_path(&cfg, "alpha", "").unwrap_err();
        assert!(matches!(err, BrowseError::Protected(_)));
    }

    #[test]
    fn delete_agent_workspace_path_rejects_escape() {
        let (_dir, cfg) = workspace_fixture();
        let err = delete_agent_workspace_path(&cfg, "alpha", "../../etc").unwrap_err();
        assert!(matches!(err, BrowseError::Escape(_)));
    }

    #[test]
    fn move_agent_workspace_path_renames_within_jail() {
        let (dir, cfg) = workspace_fixture();
        move_agent_workspace_path(&cfg, "alpha", "notes/draft.md", "notes/final.md").unwrap();
        assert!(
            !dir.path()
                .join("agents/alpha/workspace/notes/draft.md")
                .exists()
        );
        assert!(
            dir.path()
                .join("agents/alpha/workspace/notes/final.md")
                .is_file()
        );
    }

    #[test]
    fn move_agent_workspace_path_creates_intermediate_dirs() {
        let (dir, cfg) = workspace_fixture();
        move_agent_workspace_path(&cfg, "alpha", "notes/draft.md", "archive/2026/draft.md")
            .unwrap();
        assert!(
            dir.path()
                .join("agents/alpha/workspace/archive/2026/draft.md")
                .is_file()
        );
    }

    #[test]
    fn move_agent_workspace_path_refuses_protected_src() {
        let (_dir, cfg) = workspace_fixture();
        let err = move_agent_workspace_path(&cfg, "alpha", "IDENTITY.md", "id.md").unwrap_err();
        assert!(matches!(err, BrowseError::ProtectedFile(_)));
    }

    #[test]
    fn move_agent_workspace_path_refuses_protected_dst() {
        let (_dir, cfg) = workspace_fixture();
        let err =
            move_agent_workspace_path(&cfg, "alpha", "notes/draft.md", "IDENTITY.md").unwrap_err();
        assert!(matches!(err, BrowseError::ProtectedFile(_)));
    }

    #[test]
    fn move_agent_workspace_path_rejects_escape() {
        let (_dir, cfg) = workspace_fixture();
        let err = move_agent_workspace_path(&cfg, "alpha", "notes/draft.md", "../../etc/draft.md")
            .unwrap_err();
        assert!(matches!(err, BrowseError::Escape(_)));
    }

    #[test]
    fn move_agent_workspace_path_refuses_overwrite() {
        let (_dir, cfg) = workspace_fixture();
        let err =
            move_agent_workspace_path(&cfg, "alpha", "notes/draft.md", "notes/sub").unwrap_err();
        assert!(matches!(err, BrowseError::NotADirectory(_)));
    }

    #[test]
    fn list_agent_workspace_tags_protected_top_level_entries() {
        let (dir, cfg) = workspace_fixture();
        std::fs::create_dir_all(dir.path().join("agents/alpha/workspace/sessions")).unwrap();
        let result = list_agent_workspace(&cfg, "alpha", "").unwrap();
        let sessions = result
            .entries
            .iter()
            .find(|e| e.name == "sessions")
            .unwrap();
        assert!(sessions.protected, "sessions/ must be tagged protected");
        let identity = result
            .entries
            .iter()
            .find(|e| e.name == "IDENTITY.md")
            .unwrap();
        assert!(identity.protected, "IDENTITY.md must be tagged protected");
        let notes = result.entries.iter().find(|e| e.name == "notes").unwrap();
        assert!(!notes.protected, "operator dirs must not be tagged");
    }

    #[test]
    fn list_agent_workspace_does_not_tag_protected_names_below_root() {
        let (dir, cfg) = workspace_fixture();
        std::fs::create_dir_all(dir.path().join("agents/alpha/workspace/notes/sessions")).unwrap();
        let result = list_agent_workspace(&cfg, "alpha", "notes").unwrap();
        let sessions = result
            .entries
            .iter()
            .find(|e| e.name == "sessions")
            .unwrap();
        assert!(
            !sessions.protected,
            "protection only applies at workspace root"
        );
    }

    #[test]
    fn delete_agent_workspace_path_refuses_protected_dir() {
        let (dir, cfg) = workspace_fixture();
        std::fs::create_dir_all(dir.path().join("agents/alpha/workspace/sessions")).unwrap();
        let err = delete_agent_workspace_path(&cfg, "alpha", "sessions").unwrap_err();
        assert!(matches!(err, BrowseError::Protected(_)));
        assert!(dir.path().join("agents/alpha/workspace/sessions").is_dir());
    }

    #[test]
    fn move_agent_workspace_path_refuses_protected_src_dir() {
        let (dir, cfg) = workspace_fixture();
        std::fs::create_dir_all(dir.path().join("agents/alpha/workspace/sessions")).unwrap();
        let err = move_agent_workspace_path(&cfg, "alpha", "sessions", "old_sessions").unwrap_err();
        assert!(matches!(err, BrowseError::Protected(_)));
    }

    #[test]
    fn move_agent_workspace_path_refuses_protected_dst_dir() {
        let (_dir, cfg) = workspace_fixture();
        let err = move_agent_workspace_path(&cfg, "alpha", "notes", "sessions").unwrap_err();
        assert!(matches!(err, BrowseError::Protected(_)));
    }

    #[test]
    fn make_agent_workspace_directory_creates_nested_path() {
        let (dir, cfg) = workspace_fixture();
        make_agent_workspace_directory(&cfg, "alpha", "archive/2026").unwrap();
        assert!(
            dir.path()
                .join("agents/alpha/workspace/archive/2026")
                .is_dir()
        );
    }

    #[test]
    fn make_agent_workspace_directory_is_idempotent() {
        let (_dir, cfg) = workspace_fixture();
        make_agent_workspace_directory(&cfg, "alpha", "notes").unwrap();
        make_agent_workspace_directory(&cfg, "alpha", "notes").unwrap();
    }

    #[test]
    fn make_agent_workspace_directory_rejects_escape() {
        let (_dir, cfg) = workspace_fixture();
        let err = make_agent_workspace_directory(&cfg, "alpha", "../../etc").unwrap_err();
        assert!(matches!(err, BrowseError::Escape(_)));
    }

    #[test]
    fn make_agent_workspace_directory_refuses_over_existing_file() {
        let (_dir, cfg) = workspace_fixture();
        let err = make_agent_workspace_directory(&cfg, "alpha", "notes/draft.md").unwrap_err();
        assert!(matches!(err, BrowseError::NotADirectory(_)));
    }

    #[test]
    fn make_agent_workspace_directory_refuses_protected_file_path() {
        let (_dir, cfg) = workspace_fixture();
        let err = make_agent_workspace_directory(&cfg, "alpha", "IDENTITY.md").unwrap_err();
        assert!(matches!(err, BrowseError::ProtectedFile(_)));
    }

    #[test]
    fn make_agent_workspace_directory_refuses_empty_path() {
        let (_dir, cfg) = workspace_fixture();
        let err = make_agent_workspace_directory(&cfg, "alpha", "").unwrap_err();
        assert!(matches!(err, BrowseError::NotFound(_)));
    }

    #[test]
    fn browse_blocks_normalized_protected_bypasses_alias_traversal_and_symlinks() {
        let (dir, cfg) = workspace_fixture();
        std::fs::create_dir_all(dir.path().join("agents/alpha/workspace/sessions")).unwrap();
        std::fs::write(
            dir.path()
                .join("agents/alpha/workspace/sessions/sessions.db"),
            b"db",
        )
        .unwrap();

        // Dot/traversal normalization must not bypass protected files or dirs
        assert!(matches!(
            delete_agent_workspace_path(&cfg, "alpha", "./IDENTITY.md"),
            Err(BrowseError::ProtectedFile(_))
        ));
        assert!(matches!(
            delete_agent_workspace_path(&cfg, "alpha", "notes/../IDENTITY.md"),
            Err(BrowseError::ProtectedFile(_))
        ));
        assert!(matches!(
            delete_agent_workspace_path(&cfg, "alpha", "sessions/sessions.db"),
            Err(BrowseError::Protected(_))
        ));
        assert!(matches!(
            remove_directory(&cfg, "foo/../skills"),
            Err(BrowseError::Protected(_))
        ));

        // Alias traversal must be rejected
        assert!(matches!(
            list_agent_workspace(&cfg, "../shared", ""),
            Err(BrowseError::Escape(_))
        ));
        assert!(matches!(
            read_agent_workspace_file(&cfg, "..", "config.toml"),
            Err(BrowseError::Escape(_))
        ));

        // Symlink escape must be rejected
        #[cfg(unix)]
        {
            let outside = dir.path().join("outside-secret.txt");
            std::fs::write(&outside, b"top-secret").unwrap();
            let link = dir.path().join("agents/alpha/workspace/escape.txt");
            std::os::unix::fs::symlink(&outside, &link).unwrap();
            assert!(matches!(
                read_agent_workspace_file(&cfg, "alpha", "escape.txt"),
                Err(BrowseError::Escape(_))
            ));

            // Directory symlink escape on create/move/remove must also fail closed
            // through the capability-scoped Dir handle.
            let outside_dir = dir.path().join("outside-dir");
            std::fs::create_dir_all(&outside_dir).unwrap();
            let dir_link = dir.path().join("agents/alpha/workspace/escape_dir");
            std::os::unix::fs::symlink(&outside_dir, &dir_link).unwrap();
            assert!(
                make_agent_workspace_directory(&cfg, "alpha", "escape_dir/sub").is_err(),
                "create_dir_all through an escaping symlink must fail"
            );
            assert!(
                !outside_dir.join("sub").exists(),
                "escaping symlink must never be mutated outside root"
            );
            assert!(
                move_agent_workspace_path(&cfg, "alpha", "notes/draft.md", "escape_dir/moved.md")
                    .is_err(),
                "move into an escaping symlink must fail"
            );
            assert!(!outside_dir.join("moved.md").exists());

            // An invalid/non-directory root fails closed rather than silently succeeding.
            let file_root = dir.path().join("agents/broken/workspace");
            std::fs::create_dir_all(file_root.parent().unwrap()).unwrap();
            std::fs::write(&file_root, b"not-a-dir").unwrap();
            assert!(make_agent_workspace_directory(&cfg, "broken", "child").is_err());

            // Reading a FIFO in the workspace must return promptly as non-file
            // rather than blocking indefinitely in open().
            let fifo_path = dir.path().join("agents/alpha/workspace/pipe.fifo");
            let status = std::process::Command::new("mkfifo")
                .arg(&fifo_path)
                .status()
                .expect("mkfifo should be available on unix");
            assert!(status.success(), "mkfifo failed");
            assert!(matches!(
                read_agent_workspace_file(&cfg, "alpha", "pipe.fifo"),
                Err(BrowseError::NotADirectory(_))
            ));
        }
    }
}
