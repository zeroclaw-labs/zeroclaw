use async_trait::async_trait;
use serde_json::json;
use std::collections::BTreeSet;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use zeroclaw_api::tool::{Tool, ToolOutput, ToolResult};
use zeroclaw_config::autonomy::AutonomyLevel;
use zeroclaw_config::policy::SecurityPolicy;

use crate::util_helpers::clean_verbatim_path;

/// Runtime-owned boundary applied to write-classified Git subprocesses.
///
/// The tool crate owns Git operation classification and must not depend on a
/// concrete runtime sandbox. The production registry injects the per-agent
/// sandbox through this narrow command-wrapping contract instead.
///
/// The boundary receives a bare `git` command before the tool applies Git
/// arguments, its working directory, or its environment. Boundaries that need
/// to remove inherited environment variables must use individual
/// [`std::process::Command::env_remove`] calls; a blanket `env_clear` is
/// superseded by the tool's Git environment hardening. Git-specific variables
/// set by a boundary are also discarded: the tool owns the Git environment.
pub trait GitCommandBoundary: Send + Sync {
    fn wrap_command(&self, command: &mut std::process::Command) -> anyhow::Result<()>;
}

struct UnconfiguredGitCommandBoundary;

impl GitCommandBoundary for UnconfiguredGitCommandBoundary {
    fn wrap_command(&self, _command: &mut std::process::Command) -> anyhow::Result<()> {
        anyhow::bail!("Git write commands require a configured execution boundary")
    }
}

#[cfg(test)]
#[derive(Default)]
struct DirectGitCommandBoundary;

#[cfg(test)]
impl GitCommandBoundary for DirectGitCommandBoundary {
    fn wrap_command(&self, _command: &mut std::process::Command) -> anyhow::Result<()> {
        Ok(())
    }
}

/// Git operations tool for structured repository management.
/// Provides safe, parsed git operations with JSON output.
#[derive(Clone)]
pub struct GitOperationsTool {
    security: Arc<SecurityPolicy>,
    git_command_boundary: Arc<dyn GitCommandBoundary>,
    /// Test-only observer run after each read-path Git command completes,
    /// so a test can race a reference update between two reads of one
    /// operation.
    #[cfg(test)]
    read_observer: Option<Arc<ReadObserver>>,
}

/// Test-only callback receiving a completed read command's arguments.
#[cfg(test)]
type ReadObserver = dyn Fn(&[&str]) + Send + Sync;

#[derive(Clone, Debug, Eq, PartialEq)]
enum RepositoryAuthorization {
    Authorized(PathBuf),
    NotFound,
    DiscoveryBoundaryReached,
    Denied,
}

#[derive(Default)]
struct ModuleMetadata {
    configs: BTreeSet<PathBuf>,
    objects: BTreeSet<PathBuf>,
}

struct ValidatedRepository {
    root: PathBuf,
    git_dir: PathBuf,
}

/// Which side of the canonical policy a Git-affected path set is checked
/// against. `GitOperationsTool` is registered without the `PathGuardedTool`
/// wrapper, so these checks are the only enforcement of `deny_read` /
/// `deny_write` over the working-tree files Git reads or changes. Git's own
/// metadata is checked separately by `validate_metadata_closure`.
#[derive(Clone, Copy)]
enum GitAccess {
    Read,
    Write,
}

impl GitAccess {
    fn denial_key(self) -> &'static str {
        match self {
            Self::Read => "tool-git-operations-error-preflight-read-denied",
            Self::Write => "tool-git-operations-error-preflight-write-denied",
        }
    }
}

/// A per-file check found a path the canonical policy denies. Kept as its own
/// error type so callers can tell a policy refusal (reported as a failed
/// `ToolResult`) from a Git failure while listing the paths (propagated like
/// any other Git error for that operation).
#[derive(Debug)]
struct PolicyDenial(String);

impl std::fmt::Display for PolicyDenial {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for PolicyDenial {}

/// Report a per-file check result the way the calling operation reports
/// errors. A policy denial is always a failed `ToolResult`. Any other error
/// (Git could not list the paths) is a failed `ToolResult` when
/// `propagate_git_errors` is false, and is returned as `Err` otherwise, for
/// operations (`diff`, `worktree`) that already propagate Git failures.
fn preflight_outcome(
    result: anyhow::Result<()>,
    propagate_git_errors: bool,
) -> anyhow::Result<Option<ToolResult>> {
    match result {
        Ok(()) => Ok(None),
        Err(e) if propagate_git_errors && !e.is::<PolicyDenial>() => Err(e),
        Err(e) => Ok(Some(ToolResult {
            success: false,
            output: ToolOutput::default(),
            error: Some(e.to_string()),
        })),
    }
}

/// Config overrides for every mutating Git command. Pathset preflights list
/// superproject entries only, so recursion into submodules (repository or
/// user `submodule.recurse = true`) would rewrite nested files no preflight
/// checked. Recursion is disabled instead: a checkout updates the gitlink
/// and leaves the submodule's working tree untouched.
const WRITE_GIT_CONFIG_OVERRIDES: &[&str] = &["-c", "submodule.recurse=false"];

const READ_GIT_CONFIG_OVERRIDES: &[&str] = &[
    "-c",
    "core.fsmonitor=false",
    "-c",
    "core.pager=cat",
    "-c",
    "log.showSignature=false",
    "-c",
    "log.mailmap=false",
];
const GIT_LOG_FORMAT: &str = "--pretty=format:%H|%an|%ae|%ad|%s";

/// The exact tree a `git checkout` or `git worktree add` will materialize,
/// resolved by the tool before anything runs.
///
/// Git resolves a bare short name differently per command: `ls-tree`/`diff`
/// follow rev-parse precedence (tags before branches before remotes) while
/// `checkout` and `worktree add` interpret the same string branch-first,
/// and both additionally dwim a not-found branch name to a unique
/// remote-tracking branch. Passing the same bare string to a preflight
/// listing and to the mutating command can therefore check one tree and
/// write another (observed with Git 2.49/2.50: a tag/branch name collision,
/// and `worktree.guessRemote` after a fetch). Resolving to a fully-spelled
/// refname or SHA here — and handing THAT form to both commands — removes
/// the selection ambiguity by construction: the mutating command performs
/// no dwim of its own.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ResolvedGitReference {
    /// Check out this existing local branch (full `refs/heads/…` refname);
    /// no branch is created.
    Branch(String),
    /// Git's dwim: the named branch does not exist locally, but exactly one
    /// remote carries it. Create `new_branch` at this remote-tracking ref
    /// (full `refs/remotes/…` refname) and mark it upstream — the
    /// documented equivalent of the bare-name convenience.
    RemoteTrack { refname: String, new_branch: String },
    /// Any other commit-ish: a custom `refs/…` refname, a full
    /// `refs/tags/…` refname, or a commit SHA. Both `git checkout` and
    /// `git worktree add` detach HEAD at this commit — no branch is
    /// created (basename-branch creation applies only to the omitted and
    /// dwim selections above).
    Commit(String),
}

/// A resolver selection pinned to the exact commit it designated when it
/// was made. `reference` carries the form the mutating command and its
/// messages need (attachment-correct spelling per variant), while
/// `commit` is the immutable id the preflight lists and the post-exec
/// verification demands, so a reference that moves or vanishes between
/// resolution and execution cannot silently substitute a tree the
/// preflight never checked.
struct ResolvedReference {
    reference: ResolvedGitReference,
    commit: String,
}

/// The bare branch name Git attaches a checkout or new worktree to; only
/// the short spelling keeps HEAD attached (`refs/heads/x` detaches).
fn short_branch_name(refname: &str) -> &str {
    refname.strip_prefix("refs/heads/").unwrap_or(refname)
}

impl GitOperationsTool {
    /// Construct the tool without a runtime execution boundary.
    ///
    /// Read-classified operations remain available. Write-classified operations
    /// fail closed; production callers should use
    /// [`Self::new_with_command_boundary`].
    pub fn new(security: Arc<SecurityPolicy>) -> Self {
        Self::new_with_command_boundary(security, Arc::new(UnconfiguredGitCommandBoundary))
    }

    /// Construct the tool with the runtime-owned execution boundary used for
    /// write-classified Git subprocesses.
    pub fn new_with_command_boundary(
        security: Arc<SecurityPolicy>,
        git_command_boundary: Arc<dyn GitCommandBoundary>,
    ) -> Self {
        Self {
            security,
            git_command_boundary,
            #[cfg(test)]
            read_observer: None,
        }
    }

    /// Sanitize git arguments to prevent injection attacks
    fn sanitize_git_args(&self, args: &str) -> anyhow::Result<Vec<String>> {
        let mut result = Vec::new();
        for arg in args.split_whitespace() {
            // Block dangerous git options that could lead to command injection
            let arg_lower = arg.to_lowercase();
            if arg_lower.starts_with("--exec=")
                || arg_lower.starts_with("--upload-pack=")
                || arg_lower.starts_with("--receive-pack=")
                || arg_lower.starts_with("--pager=")
                || arg_lower.starts_with("--editor=")
                || arg_lower == "--no-verify"
                || arg_lower.contains("$(")
                || arg_lower.contains('`')
                || arg.contains('|')
                || arg.contains(';')
                || arg.contains('>')
            {
                anyhow::bail!("Blocked potentially dangerous git argument: {arg}");
            }
            // Block `-c` config injection (exact match or `-c=...` prefix).
            // This must not false-positive on `--cached` or `-cached`.
            if arg_lower == "-c" || arg_lower.starts_with("-c=") {
                anyhow::bail!("Blocked potentially dangerous git argument: {arg}");
            }
            result.push(arg.to_string());
        }
        Ok(result)
    }

    /// Check if an operation requires write access.
    fn requires_write_access(&self, operation: &str, args: &serde_json::Value) -> bool {
        matches!(
            operation,
            "commit" | "add" | "checkout" | "reset" | "revert"
        ) || (operation == "stash"
            && !matches!(
                args.get("action").and_then(|value| value.as_str()),
                Some("list")
            ))
            || (operation == "worktree"
                && !matches!(
                    args.get("subcommand").and_then(|value| value.as_str()),
                    Some("list")
                ))
    }

    /// Return whether a repository's Git metadata is within any authorized root.
    ///
    /// Git normally discovers repositories by walking to parent directories. That
    /// would let an approved child path operate on an unapproved parent repository,
    /// so discovery must stop after it leaves every root that authorized the
    /// requested path.
    /// Linked worktrees use a `.git` file that points at a per-worktree Git
    /// directory, which then points at a common Git directory. Both indirection
    /// targets must be physical and independently authorized for the requested
    /// operation.
    fn has_repository_within_authorized_roots(
        &self,
        working_dir: &Path,
        authorized_roots: &[PathBuf],
        requires_write_access: bool,
    ) -> RepositoryAuthorization {
        let discovery_is_unbounded = !self.security.workspace_only;
        let mut current_dir = working_dir;
        loop {
            let git_metadata = current_dir.join(".git");
            if let Ok(metadata) = std::fs::symlink_metadata(&git_metadata) {
                let current_dir_is_authorized = discovery_is_unbounded
                    || authorized_roots
                        .iter()
                        .any(|root| current_dir.starts_with(root));
                // Git binds to the first `.git` entry it discovers. A rejected
                // entry must therefore deny the operation rather than allowing
                // discovery to continue to an ancestor repository.
                if metadata.file_type().is_dir() {
                    return if current_dir_is_authorized
                        && self
                            .metadata_directory_is_authorized(&git_metadata, requires_write_access)
                    {
                        RepositoryAuthorization::Authorized(current_dir.to_path_buf())
                    } else {
                        RepositoryAuthorization::Denied
                    };
                }
                if metadata.file_type().is_file() {
                    return if current_dir_is_authorized
                        && self.metadata_path_is_authorized(&git_metadata, requires_write_access)
                        && self.linked_worktree_metadata_is_authorized(
                            &git_metadata,
                            requires_write_access,
                        ) {
                        RepositoryAuthorization::Authorized(current_dir.to_path_buf())
                    } else {
                        RepositoryAuthorization::Denied
                    };
                }
                // A `.git` symlink or other non-regular entry is not an
                // acceptable metadata boundary and must not fall through.
                return RepositoryAuthorization::Denied;
            }
            let Some(parent) = current_dir.parent() else {
                return RepositoryAuthorization::NotFound;
            };
            if !discovery_is_unbounded
                && !authorized_roots.iter().any(|root| parent.starts_with(root))
            {
                return RepositoryAuthorization::DiscoveryBoundaryReached;
            }
            current_dir = parent;
        }
    }

    fn linked_worktree_metadata_is_authorized(
        &self,
        git_file: &Path,
        requires_write_access: bool,
    ) -> bool {
        let Ok(contents) = std::fs::read_to_string(git_file) else {
            return false;
        };
        let Some(gitdir) = contents.strip_prefix("gitdir: ") else {
            return false;
        };
        let gitdir = gitdir.trim_end_matches(['\r', '\n']);
        if gitdir.is_empty() || gitdir.contains('\n') || gitdir.contains('\r') {
            return false;
        }
        let gitdir = Path::new(gitdir);
        let gitdir = if gitdir.is_absolute() {
            gitdir.to_path_buf()
        } else {
            git_file
                .parent()
                .unwrap_or_else(|| Path::new(""))
                .join(gitdir)
        };
        if !std::fs::symlink_metadata(&gitdir).is_ok_and(|metadata| metadata.file_type().is_dir()) {
            return false;
        }
        let Ok(gitdir) = gitdir.canonicalize() else {
            return false;
        };
        // A gitfile without `commondir` is a submodule-style indirection.
        // `metadata_directory_is_authorized` checks the gitdir itself and,
        // when present, its linked-worktree common directory.
        self.metadata_directory_is_authorized(&gitdir, requires_write_access)
    }

    fn metadata_directory_is_authorized(&self, path: &Path, requires_write_access: bool) -> bool {
        if !std::fs::symlink_metadata(path).is_ok_and(|metadata| metadata.file_type().is_dir())
            || !self.metadata_path_is_authorized(path, requires_write_access)
        {
            return false;
        }

        let commondir_file = path.join("commondir");
        match std::fs::symlink_metadata(&commondir_file) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return true,
            Err(_) => return false,
            Ok(metadata) if !metadata.file_type().is_file() => return false,
            Ok(_) => {}
        }
        let Ok(commondir) = std::fs::read_to_string(&commondir_file) else {
            return false;
        };
        let commondir = commondir.trim_end_matches(['\r', '\n']);
        if commondir.is_empty() || commondir.contains('\n') || commondir.contains('\r') {
            return false;
        }
        let commondir = Path::new(commondir);
        let commondir = if commondir.is_absolute() {
            commondir.to_path_buf()
        } else {
            path.join(commondir)
        };
        if !std::fs::symlink_metadata(&commondir)
            .is_ok_and(|metadata| metadata.file_type().is_dir())
        {
            return false;
        }
        let Ok(commondir) = commondir.canonicalize() else {
            return false;
        };
        self.metadata_path_is_authorized(&commondir, requires_write_access)
    }

    fn metadata_path_is_authorized(&self, path: &Path, requires_write_access: bool) -> bool {
        self.security.is_resolved_path_readable(path)
            && (!requires_write_access || self.security.is_resolved_managed_store_writable(path))
    }

    /// Validate the complete, currently reachable repository metadata tree before
    /// handing it to Git.  Validating only `.git`/`gitdir`/`commondir` leaves
    /// Git free to follow a later internal symlink (for example `index` or
    /// `objects`) outside the policy boundary.
    fn validate_metadata_closure(
        &self,
        repository_root: &Path,
        requires_write_access: bool,
    ) -> anyhow::Result<PathBuf> {
        let git = repository_root.join(".git");
        let metadata = std::fs::symlink_metadata(&git)?;
        if metadata.file_type().is_symlink() {
            anyhow::bail!("Git metadata symlink is not authorized");
        }
        let git_dir = if metadata.file_type().is_dir() {
            git.canonicalize()?
        } else {
            let contents = std::fs::read_to_string(&git)?;
            let value = contents
                .strip_prefix("gitdir: ")
                .ok_or_else(|| anyhow::Error::msg("Invalid Git metadata file"))?
                .trim_end_matches(['\r', '\n']);
            if value.is_empty() || value.contains(['\r', '\n']) {
                anyhow::bail!("Invalid Git metadata file");
            }
            let target = Path::new(value);
            let target = if target.is_absolute() {
                target.to_path_buf()
            } else {
                git.parent()
                    .ok_or_else(|| anyhow::Error::msg("Invalid Git metadata path"))?
                    .join(target)
            };
            if std::fs::symlink_metadata(&target)?.file_type().is_symlink() {
                anyhow::bail!("Git metadata symlink is not authorized");
            }
            target.canonicalize()?
        };
        let common_file = git_dir.join("commondir");
        let common_dir = if common_file.exists() {
            if std::fs::symlink_metadata(&common_file)?
                .file_type()
                .is_symlink()
            {
                anyhow::bail!("Git metadata symlink is not authorized");
            }
            let value = std::fs::read_to_string(&common_file)?;
            let value = value.trim_end_matches(['\r', '\n']);
            if value.is_empty() || value.contains(['\r', '\n']) {
                anyhow::bail!("Invalid Git commondir");
            }
            let target = Path::new(value);
            let target = if target.is_absolute() {
                target.to_path_buf()
            } else {
                git_dir.join(target)
            };
            if std::fs::symlink_metadata(&target)?.file_type().is_symlink() {
                anyhow::bail!("Git metadata symlink is not authorized");
            }
            target.canonicalize()?
        } else {
            git_dir.clone()
        };
        let mut visited = BTreeSet::new();
        let mut alternate_visited = BTreeSet::new();
        let mut module_metadata = ModuleMetadata::default();
        let module_roots = [git_dir.join("modules"), common_dir.join("modules")];
        self.validate_metadata_tree(
            &git_dir,
            requires_write_access,
            &mut visited,
            &mut module_metadata,
            &module_roots,
        )?;
        self.validate_metadata_tree(
            &common_dir,
            requires_write_access,
            &mut visited,
            &mut module_metadata,
            &module_roots,
        )?;
        self.validate_object_alternates(
            &git_dir,
            requires_write_access,
            &mut visited,
            &mut alternate_visited,
            &mut module_metadata,
            &module_roots,
        )?;
        self.validate_object_alternates(
            &common_dir,
            requires_write_access,
            &mut visited,
            &mut alternate_visited,
            &mut module_metadata,
            &module_roots,
        )?;
        self.validate_metadata_config(
            &git_dir,
            repository_root,
            requires_write_access,
            &mut visited,
            &mut module_metadata,
            &module_roots,
        )?;
        if common_dir != git_dir {
            self.validate_metadata_config(
                &common_dir,
                repository_root,
                requires_write_access,
                &mut visited,
                &mut module_metadata,
                &module_roots,
            )?;
        }
        let module_configs = module_metadata.configs.iter().cloned().collect::<Vec<_>>();
        let module_objects = module_metadata.objects.iter().cloned().collect::<Vec<_>>();
        for config in module_configs {
            self.validate_module_metadata_config(&config, requires_write_access)?;
        }
        for objects in module_objects {
            self.validate_object_alternates_at(
                &objects,
                requires_write_access,
                &mut visited,
                &mut alternate_visited,
                &mut module_metadata,
                &module_roots,
            )?;
        }
        Ok(git_dir)
    }

    fn validate_metadata_tree(
        &self,
        root: &Path,
        write: bool,
        visited: &mut BTreeSet<PathBuf>,
        module_metadata: &mut ModuleMetadata,
        module_roots: &[PathBuf],
    ) -> anyhow::Result<()> {
        let root = match root.canonicalize() {
            Ok(root) => root,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error.into()),
        };
        if !visited.insert(root.clone()) {
            return Ok(());
        }
        if !self.metadata_path_is_authorized(&root, write) {
            anyhow::bail!("Git metadata is not authorized");
        }
        let entries = match std::fs::read_dir(&root) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error.into()),
        };
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error.into()),
            };
            let path = entry.path();
            let meta = match std::fs::symlink_metadata(&path) {
                Ok(meta) => meta,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error.into()),
            };
            if meta.file_type().is_symlink() {
                anyhow::bail!("Git metadata symlink is not authorized");
            }
            if !self.metadata_path_is_authorized(&path, write) {
                anyhow::bail!("Git metadata is not authorized");
            }
            if module_roots.iter().any(|root| path.starts_with(root)) {
                match path.file_name().and_then(|name| name.to_str()) {
                    Some("config") | Some("config.worktree") => {
                        module_metadata.configs.insert(path.clone());
                    }
                    Some("objects") if meta.file_type().is_dir() => {
                        module_metadata.objects.insert(path.clone());
                    }
                    _ => {}
                }
            }
            if meta.file_type().is_dir() {
                self.validate_metadata_tree(&path, write, visited, module_metadata, module_roots)?;
            } else if !meta.file_type().is_file() {
                // Git's fsmonitor daemon and lock-file lifecycle can leave
                // sockets/FIFOs in metadata. They are not pathname edges that
                // Git follows for these operations; symlinks above remain
                // rejected before any command is launched.
                continue;
            }
        }
        Ok(())
    }

    fn validate_object_alternates(
        &self,
        root: &Path,
        write: bool,
        visited: &mut BTreeSet<PathBuf>,
        alternate_visited: &mut BTreeSet<PathBuf>,
        module_metadata: &mut ModuleMetadata,
        module_roots: &[PathBuf],
    ) -> anyhow::Result<()> {
        let objects = root.join("objects");
        self.validate_object_alternates_at(
            &objects,
            write,
            visited,
            alternate_visited,
            module_metadata,
            module_roots,
        )
    }

    fn validate_object_alternates_at(
        &self,
        objects: &Path,
        write: bool,
        visited: &mut BTreeSet<PathBuf>,
        alternate_visited: &mut BTreeSet<PathBuf>,
        module_metadata: &mut ModuleMetadata,
        module_roots: &[PathBuf],
    ) -> anyhow::Result<()> {
        let objects = match objects.canonicalize() {
            Ok(objects) => objects,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error.into()),
        };
        if !alternate_visited.insert(objects.clone()) {
            return Ok(());
        }
        let alternate_file = objects.join("info/alternates");
        if objects.join("info/http-alternates").exists() {
            anyhow::bail!("Remote Git alternates are not authorized");
        }
        if !alternate_file.exists() {
            return Ok(());
        }
        if std::fs::symlink_metadata(&alternate_file)?
            .file_type()
            .is_symlink()
        {
            anyhow::bail!("Git metadata symlink is not authorized");
        }
        for line in std::fs::read_to_string(alternate_file)?.split('\n') {
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if line.contains('\r') {
                anyhow::bail!("Invalid Git object alternate");
            }
            // Git also accepts C-quoted alternate paths.  This validator does
            // not interpret that grammar, so reject the form rather than
            // validating its literal quote-prefixed spelling.
            if line.starts_with('"') {
                anyhow::bail!("Quoted Git object alternates are not authorized");
            }
            let target = Path::new(line);
            let target = if target.is_absolute() {
                target.to_path_buf()
            } else {
                objects.join(target)
            };
            if std::fs::symlink_metadata(&target)
                .is_ok_and(|metadata| metadata.file_type().is_symlink())
            {
                anyhow::bail!("Git metadata symlink is not authorized");
            }
            self.validate_metadata_tree(&target, write, visited, module_metadata, module_roots)?;
            self.validate_object_alternates_at(
                &target,
                write,
                visited,
                alternate_visited,
                module_metadata,
                module_roots,
            )?;
        }
        Ok(())
    }

    fn validate_metadata_config(
        &self,
        directory: &Path,
        repository_root: &Path,
        write: bool,
        visited: &mut BTreeSet<PathBuf>,
        module_metadata: &mut ModuleMetadata,
        module_roots: &[PathBuf],
    ) -> anyhow::Result<()> {
        for config in [directory.join("config"), directory.join("config.worktree")] {
            if !config.exists() {
                continue;
            }
            let keys = Self::git_config_values(&config, &["--name-only", "--list"])?;
            if keys.iter().any(|key| {
                key.eq_ignore_ascii_case("include.path")
                    || (key.to_ascii_lowercase().starts_with("includeif.")
                        && key.to_ascii_lowercase().ends_with(".path"))
            }) {
                anyhow::bail!("Repository config includes are not authorized");
            }
            let hooks_values = Self::git_config_values(&config, &["--get-all", "core.hooksPath"])?;
            self.validate_configured_metadata_paths(&config, &keys, repository_root, write)?;
            if write
                && hooks_values.is_empty()
                && keys
                    .iter()
                    .any(|key| key.eq_ignore_ascii_case("core.hookspath"))
            {
                anyhow::bail!("Empty Git hooks path is not authorized");
            }
            for value in hooks_values {
                if !write {
                    continue;
                }
                // Git expands `~`, strips its `:(optional)` pathname prefix,
                // and interpolates `%(prefix)/` before resolving hooksPath.
                // Do not validate those raw spellings as in-worktree paths.
                if value.starts_with('~') || value.starts_with(":(") || value.starts_with("%(") {
                    anyhow::bail!("Interpolated Git hooks path is not authorized");
                }
                if Path::new(&value)
                    .components()
                    .any(|component| matches!(component, std::path::Component::ParentDir))
                {
                    anyhow::bail!("Git hooks path is not authorized");
                }
                let path = Path::new(&value);
                let path = if path.is_absolute() {
                    path.to_path_buf()
                } else {
                    repository_root.join(path)
                };
                if std::fs::symlink_metadata(&path)
                    .is_ok_and(|metadata| metadata.file_type().is_symlink())
                {
                    anyhow::bail!("Git metadata symlink is not authorized");
                }
                if path.exists() {
                    self.validate_metadata_tree(
                        &path,
                        write,
                        visited,
                        module_metadata,
                        module_roots,
                    )?;
                } else if !self.metadata_path_is_authorized(&path, false) {
                    anyhow::bail!("Git hooks path is not authorized");
                }
            }
        }
        Ok(())
    }

    fn validate_configured_metadata_paths(
        &self,
        config: &Path,
        keys: &[String],
        repository_root: &Path,
        write: bool,
    ) -> anyhow::Result<()> {
        for key in ["core.attributesFile", "core.excludesFile"] {
            let values = Self::git_config_values(config, &["--get-all", key])?;
            if values.is_empty()
                && keys
                    .iter()
                    .any(|configured| configured.eq_ignore_ascii_case(key))
            {
                anyhow::bail!("Empty Git metadata config path is not authorized");
            }
            for value in values {
                self.validate_configured_metadata_path(&value, Some(repository_root), write)?;
            }
        }
        Ok(())
    }

    fn validate_configured_metadata_path(
        &self,
        value: &str,
        relative_base: Option<&Path>,
        write: bool,
    ) -> anyhow::Result<()> {
        // Git expands `~` and `%(prefix)` in pathname configuration values.
        // The closure deliberately does not interpret those spellings; treating
        // them as literal in-worktree paths would validate a different file.
        if value.is_empty()
            || value.starts_with('~')
            || value.starts_with("%(")
            || value.starts_with(":(")
        {
            anyhow::bail!("Interpolated Git metadata config path is not authorized");
        }
        let configured = Path::new(value);
        if configured
            .components()
            .any(|component| matches!(component, std::path::Component::ParentDir))
        {
            anyhow::bail!("Git metadata config path is not authorized");
        }
        let path = if configured.is_absolute() {
            configured.to_path_buf()
        } else {
            relative_base
                .ok_or_else(|| {
                    anyhow::Error::msg("Relative module metadata path is not authorized")
                })?
                .join(configured)
        };
        match std::fs::symlink_metadata(&path) {
            Ok(metadata) => {
                if metadata.file_type().is_symlink() || !metadata.file_type().is_file() {
                    anyhow::bail!("Git metadata config path is not authorized");
                }
                if !self.metadata_path_is_authorized(&path, write) {
                    anyhow::bail!("Git metadata config path is not authorized");
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                if !self.metadata_path_is_authorized(&path, false) {
                    anyhow::bail!("Git metadata config path is not authorized");
                }
            }
            Err(error) => return Err(error.into()),
        }
        Ok(())
    }

    fn validate_module_metadata_config(&self, config: &Path, write: bool) -> anyhow::Result<()> {
        let keys = Self::git_config_values(config, &["--name-only", "--list"])?;
        if keys.iter().any(|key| {
            key.eq_ignore_ascii_case("include.path")
                || (key.to_ascii_lowercase().starts_with("includeif.")
                    && key.to_ascii_lowercase().ends_with(".path"))
        }) {
            anyhow::bail!("Repository config includes are not authorized");
        }
        if write
            && keys
                .iter()
                .any(|key| key.eq_ignore_ascii_case("core.hookspath"))
        {
            // A module config is discovered from its Git directory, not its
            // worktree, so a relative hooksPath cannot be resolved safely here.
            anyhow::bail!("Module Git hooks path is not authorized");
        }
        for key in ["core.attributesFile", "core.excludesFile"] {
            for value in Self::git_config_values(config, &["--get-all", key])? {
                self.validate_configured_metadata_path(&value, None, write)?;
            }
        }
        Ok(())
    }

    fn git_config_values(config: &Path, query: &[&str]) -> anyhow::Result<Vec<String>> {
        let mut command = std::process::Command::new("git");
        command
            .args(["config", "--file"])
            .arg(clean_verbatim_path(config))
            .arg("--no-includes")
            .arg("--null")
            .args(query)
            .current_dir(Self::git_subprocess_current_dir(
                config.parent().unwrap_or_else(|| Path::new(".")),
            ))
            .stdin(std::process::Stdio::null());
        // `git config --file` parses only the named configuration file; it
        // does not access the object database and cannot trigger transport.
        Self::configure_git_base_environment(&mut command);
        command.env("GIT_CONFIG_NOSYSTEM", "1");
        let output = command.output()?;
        if !output.status.success() {
            if output.status.code() == Some(1) {
                return Ok(Vec::new());
            }
            anyhow::bail!("Cannot inspect Git metadata configuration");
        }
        output
            .stdout
            .split(|byte| *byte == b'\0')
            .filter(|value| !value.is_empty())
            .map(|value| {
                std::str::from_utf8(value)
                    .map(str::to_owned)
                    .map_err(Into::into)
            })
            .collect()
    }

    fn candidate_path(&self, raw_path: &str) -> anyhow::Result<PathBuf> {
        if raw_path.contains('\0') {
            anyhow::bail!("Path not allowed: contains null byte");
        }
        if Path::new(raw_path)
            .components()
            .any(|component| matches!(component, std::path::Component::ParentDir))
        {
            anyhow::bail!("Path not allowed: parent-directory traversal is not allowed");
        }
        let path = Path::new(raw_path);
        Ok(if path.is_absolute() {
            path.to_path_buf()
        } else {
            self.security.workspace_dir.join(path)
        })
    }

    fn ensure_worktree_add_target_allowed(&self, raw_path: &str) -> anyhow::Result<PathBuf> {
        let candidate = self.candidate_path(raw_path)?;
        let parent = candidate
            .parent()
            .ok_or_else(|| anyhow::Error::msg("Worktree path must have a parent directory"))?;
        let name = candidate.file_name().ok_or_else(|| {
            anyhow::Error::msg("Worktree path must include a final path component")
        })?;
        let parent = parent.canonicalize().map_err(|error| {
            anyhow::Error::msg(format!(
                "Cannot resolve worktree parent '{}': {error}",
                parent.display()
            ))
        })?;
        let target = parent.join(name);
        if !self.metadata_path_is_authorized(&target, true) {
            anyhow::bail!(
                "Worktree path '{}' resolves outside the workspace or allowed roots",
                raw_path
            );
        }
        // Git also writes the new worktree's `.git` link file. The tracked-file
        // listing never contains it, so check it here before Git runs.
        let link = target.join(".git");
        if !self.metadata_path_is_authorized(&link, true) {
            anyhow::bail!(crate::i18n::get_required_tool_string_with_args(
                "tool-git-operations-error-repository-not-authorized",
                &[("path", &link.display().to_string())],
            ));
        }
        Ok(target)
    }

    fn ensure_worktree_remove_target_allowed(&self, raw_path: &str) -> anyhow::Result<PathBuf> {
        let candidate = self.candidate_path(raw_path)?;
        let resolved = candidate.canonicalize().map_err(|error| {
            anyhow::Error::msg(format!(
                "Cannot resolve worktree path '{}': {error}",
                raw_path
            ))
        })?;
        if !self.metadata_path_is_authorized(&resolved, true) {
            anyhow::bail!(
                "Worktree path '{}' resolves outside the workspace or allowed roots",
                raw_path
            );
        }
        Ok(resolved)
    }

    /// Resolve an explicit path through the security policy, or return the
    /// policy's canonical workspace directory when no path is provided.
    fn resolve_working_dir(
        &self,
        path: Option<&str>,
        requires_write_access: bool,
    ) -> anyhow::Result<std::path::PathBuf> {
        let base = match path {
            Some(p) if !p.is_empty() => {
                let candidate = if std::path::Path::new(p).is_absolute() {
                    std::path::PathBuf::from(p)
                } else {
                    self.security.workspace_dir.join(p)
                };
                let resolved = candidate.canonicalize().map_err(|e| {
                    ::zeroclaw_log::record!(
                        WARN,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                            .with_attrs(::serde_json::json!({
                                "path": p,
                                "error": format!("{}", e),
                            })),
                        "git_operations: cannot resolve path"
                    );
                    anyhow::Error::msg(crate::i18n::get_required_tool_string_with_args(
                        "tool-git-operations-error-path-not-authorized",
                        &[("path", p)],
                    ))
                })?;
                if !self.security.is_resolved_path_readable(&resolved)
                    || (requires_write_access && !self.security.is_resolved_path_allowed(&resolved))
                {
                    anyhow::bail!(crate::i18n::get_required_tool_string_with_args(
                        "tool-git-operations-error-path-not-authorized",
                        &[("path", p)],
                    ));
                }
                resolved
            }
            _ => self
                .security
                .workspace_dir
                .canonicalize()
                .map_err(|error| {
                    ::zeroclaw_log::record!(
                        WARN,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                            .with_attrs(::serde_json::json!({
                                "path": self.security.workspace_dir,
                                "error": format!("{error}"),
                            })),
                        "git_operations: cannot resolve workspace path"
                    );
                    anyhow::Error::msg(crate::i18n::get_required_tool_string_with_args(
                        "tool-git-operations-error-path-not-authorized",
                        &[("path", &self.security.workspace_dir.display().to_string())],
                    ))
                })?,
        };
        Ok(base)
    }

    async fn run_git_command(
        &self,
        args: &[&str],
        working_dir: &std::path::Path,
    ) -> anyhow::Result<String> {
        let repository = self
            .validated_repository_root_async(working_dir, true)
            .await?;
        let mut command = tokio::process::Command::new("git");
        self.git_command_boundary
            .wrap_command(command.as_std_mut())
            .map_err(|error| {
                ::zeroclaw_log::record!(
                    ERROR,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({"error": format!("{error}")})),
                    "git_operations: write command boundary rejected Git subprocess"
                );
                error
            })?;
        let boundary_env = Self::non_git_command_env_snapshot(command.as_std());
        Self::bind_git_worktree(command.as_std_mut(), &repository.root, &repository.git_dir);
        command
            .args(WRITE_GIT_CONFIG_OVERRIDES)
            .args(args)
            .current_dir(Self::git_subprocess_current_dir(working_dir))
            .stdin(std::process::Stdio::null());
        self.configure_git_environment(command.as_std_mut(), working_dir, true)?;
        Self::restore_command_env(command.as_std_mut(), boundary_env);
        let output = command.output().await?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            anyhow::bail!("Git command failed: {stderr}");
        }

        Ok(String::from_utf8_lossy(&output.stdout).to_string())
    }

    /// Run a read-classified Git command without repository-configured command
    /// hooks. `status` can invoke `core.fsmonitor`; `log` and `stash list` can
    /// invoke `gpg.program` for signature display; `log` disables unsupported
    /// mailmap resolution. Together with the fixed raw author placeholders in
    /// `git_log`, that prevents Git from reading `.mailmap` or `mailmap.file`.
    /// `diff` also disables its external-diff, text-conversion, and nested
    /// submodule-diff paths at the call site below. Missing promisor objects
    /// fail closed instead of triggering transport.
    async fn run_git_read_command(
        &self,
        args: &[&str],
        working_dir: &std::path::Path,
    ) -> anyhow::Result<String> {
        let (_, stdout) = self.run_git_read_output(args, working_dir).await?;
        Ok(String::from_utf8_lossy(&stdout).to_string())
    }

    /// Byte-preserving variant of [`Self::run_git_read_command`] that also
    /// returns the validated repository root. Per-file checks use it: they
    /// must authorize the EXACT pathnames Git will act on, so they split raw
    /// NUL-delimited output and decode strictly, and they join root-relative
    /// Git output onto the same root Git was bound to.
    async fn run_git_read_output(
        &self,
        args: &[&str],
        working_dir: &std::path::Path,
    ) -> anyhow::Result<(PathBuf, Vec<u8>)> {
        let repository = self
            .validated_repository_root_async(working_dir, false)
            .await?;
        let filter_drivers = self
            .configured_filter_drivers(working_dir, &repository)
            .await?;
        let mut command = tokio::process::Command::new("git");
        Self::bind_git_worktree(command.as_std_mut(), &repository.root, &repository.git_dir);
        command
            .args(READ_GIT_CONFIG_OVERRIDES)
            .current_dir(Self::git_subprocess_current_dir(working_dir))
            .stdin(std::process::Stdio::null());
        Self::disable_filter_drivers(command.as_std_mut(), &filter_drivers);
        command.args(args);
        self.configure_git_environment(command.as_std_mut(), working_dir, false)?;
        let output = command.output().await?;
        #[cfg(test)]
        if let Some(observer) = &self.read_observer {
            observer(args);
        }

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            anyhow::bail!("Git command failed: {stderr}");
        }

        Ok((repository.root, output.stdout))
    }

    /// Decode NUL-delimited `-z` pathset output into exact pathnames.
    ///
    /// Every entry must be strict UTF-8 and the stream must end with the
    /// terminal NUL Git emits; anything else (undecodable bytes, an interior
    /// empty entry, trailing non-NUL bytes) means the check cannot prove the
    /// pathset, so the caller fails closed instead of guessing which pathname
    /// Git actually holds. `String::from_utf8_lossy` plus newline splitting
    /// would silently authorize a different path than Git will touch when a
    /// name is non-UTF-8 or contains a newline (Git C-quotes those in
    /// non-`-z` output).
    fn decode_nul_path_list(bytes: &[u8], operation: &str) -> anyhow::Result<Vec<String>> {
        if bytes.is_empty() {
            return Ok(Vec::new());
        }
        if bytes.last() != Some(&0) {
            anyhow::bail!(crate::i18n::get_required_tool_string_with_args(
                "tool-git-operations-error-pathset-trailing-bytes",
                &[("operation", operation)],
            ));
        }
        let entries: Vec<&[u8]> = bytes.split(|b| *b == 0).collect();
        // Drop the terminal NUL's empty tail; any OTHER empty entry is a
        // malformed stream, not a pathname.
        let interior = &entries[..entries.len() - 1];
        let mut paths = Vec::with_capacity(interior.len());
        for entry in interior {
            if entry.is_empty() {
                anyhow::bail!(crate::i18n::get_required_tool_string_with_args(
                    "tool-git-operations-error-pathset-empty-entry",
                    &[("operation", operation)],
                ));
            }
            match std::str::from_utf8(entry) {
                Ok(path) => paths.push(path.to_string()),
                Err(_) => {
                    let lossy = String::from_utf8_lossy(entry).to_string();
                    anyhow::bail!(crate::i18n::get_required_tool_string_with_args(
                        "tool-git-operations-error-pathset-non-utf8",
                        &[("operation", operation), ("path", &format!("{lossy:?}"))],
                    ));
                }
            }
        }
        Ok(paths)
    }

    /// Run a read-classified Git listing and return its exact pathset with
    /// the repository root every entry is relative to. Every listing below
    /// asks Git for root-relative names (`--no-relative`, `--full-name`,
    /// `--full-tree`) so the check never depends on the caller's
    /// subdirectory.
    async fn list_git_paths(
        &self,
        args: &[&str],
        working_dir: &Path,
        operation: &str,
    ) -> anyhow::Result<(PathBuf, Vec<String>)> {
        let (root, bytes) = self
            .run_git_read_output(args, working_dir)
            .await
            .map_err(|e| {
                anyhow::Error::msg(crate::i18n::get_required_tool_string_with_args(
                    "tool-git-operations-error-pathset-unlisted",
                    &[("operation", operation), ("error", &e.to_string())],
                ))
            })?;
        let paths = Self::decode_nul_path_list(&bytes, operation)?;
        Ok((root, paths))
    }

    /// Apply the canonical policy to a Git-reported path set before Git runs.
    ///
    /// `paths` are exact pathnames relative to `base`. Each is resolved and
    /// checked in `mode` with the FULL policy check (working-tree files keep
    /// the built-in write guardrails; only Git's own metadata uses
    /// `is_resolved_managed_store_writable`). The first denial aborts the
    /// whole operation, because a partially applied Git command cannot be
    /// rolled back from here.
    ///
    /// Git acts on the directory entry itself: it replaces or deletes a
    /// tracked symlink rather than writing through it. Each path is passed
    /// with only its parent resolved, so the policy sees the entry; the write
    /// decision checks that entry as well as the followed target, so an
    /// allowed target cannot authorize replacing a denied `.env` symlink.
    fn ensure_git_paths_allowed(
        &self,
        paths: &[String],
        base: &Path,
        mode: GitAccess,
        operation: &str,
    ) -> anyhow::Result<()> {
        for relative in paths {
            let candidate = base.join(relative);
            let entry = match (candidate.parent(), candidate.file_name()) {
                (Some(parent), Some(name)) => {
                    zeroclaw_config::policy::canonicalize_best_effort(parent).join(name)
                }
                _ => zeroclaw_config::policy::canonicalize_best_effort(&candidate),
            };
            let allowed = match mode {
                GitAccess::Read => self.security.is_resolved_path_readable(&entry),
                GitAccess::Write => self.security.is_resolved_path_allowed(&entry),
            };
            if !allowed {
                return Err(anyhow::Error::new(PolicyDenial(
                    crate::i18n::get_required_tool_string_with_args(
                        mode.denial_key(),
                        &[("operation", operation), ("path", relative)],
                    ),
                )));
            }
        }
        Ok(())
    }

    /// A diff prints file contents, so every file the pathspec selects has to
    /// clear the canonical read policy before Git runs. Git expands the
    /// pathspec itself (`--name-only -z` over the same arguments), so a glob
    /// or directory that selects a denied file is caught. `--no-renames` keeps
    /// rename detection from collapsing a rename to its destination, so the
    /// deleted source is read-checked too. Fails closed when the set cannot
    /// be listed.
    async fn preflight_diff(
        &self,
        files: &str,
        cached: bool,
        working_dir: &Path,
    ) -> anyhow::Result<()> {
        let mut args = vec![
            "--no-optional-locks",
            "diff",
            "--name-only",
            "-z",
            "--no-relative",
            "--no-renames",
            "--ignore-submodules=dirty",
            "--no-ext-diff",
            "--no-textconv",
        ];
        if cached {
            args.push("--cached");
        }
        args.push("--");
        args.push(files);
        let (root, paths) = self.list_git_paths(&args, working_dir, "Diff").await?;
        self.ensure_git_paths_allowed(&paths, &root, GitAccess::Read, "Diff")
    }

    /// Staging copies a file's bytes into the object store, so `add` is a
    /// read of every path it stages. `git add --dry-run` only renders quoted
    /// display lines, so the set is listed through NUL-delimited `ls-files`:
    /// cached, modified, deleted, and untracked-not-ignored entries matching
    /// the pathspec are exactly what `add` stages content from.
    async fn preflight_add(&self, pathspec: &[String], working_dir: &Path) -> anyhow::Result<()> {
        let mut args: Vec<&str> = vec![
            "--no-optional-locks",
            "ls-files",
            "-z",
            "--full-name",
            "--cached",
            "--modified",
            "--deleted",
            "--others",
            "--exclude-standard",
            "--",
        ];
        args.extend(pathspec.iter().map(String::as_str));
        let (root, paths) = self.list_git_paths(&args, working_dir, "Add").await?;
        self.ensure_git_paths_allowed(&paths, &root, GitAccess::Read, "Add")
    }

    /// Reject a `checkout` before it runs if any file that differs between
    /// `HEAD` and the target would land on a `deny_write`-guarded path (for
    /// example the `.env`/`.git/config` guardrails). `listing_ref` is the
    /// caller-resolved rev the checkout is pinned to — never the bare
    /// user-supplied name, whose tag/branch collisions `diff` and
    /// `checkout` resolve differently. `--no-renames` is essential here:
    /// with rename detection a rename lists only its destination, but
    /// checkout also deletes the source, which must be checked. Fails
    /// closed if the difference cannot be listed (unknown ref, unborn
    /// `HEAD`).
    async fn preflight_checkout(
        &self,
        branch_name: &str,
        listing_ref: &str,
        working_dir: &Path,
    ) -> anyhow::Result<()> {
        let operation = format!("Checkout of '{branch_name}'");
        let args = [
            "--no-optional-locks",
            "diff",
            "--name-only",
            "-z",
            "--no-relative",
            "--no-renames",
            "--ignore-submodules=dirty",
            "--no-ext-diff",
            "--no-textconv",
            "--end-of-options",
            "HEAD",
            listing_ref,
            "--",
        ];
        let (root, paths) = self.list_git_paths(&args, working_dir, &operation).await?;
        self.ensure_git_paths_allowed(&paths, &root, GitAccess::Write, &operation)
    }

    /// Check the files restoring stash entry `stash_commit` writes against
    /// the write policy, including the untracked half stored by
    /// `git stash push -u` (`--include-untracked`; without it Git lists only
    /// the tracked half). The listing names the entry's commit id, not
    /// `stash@{0}`, so the entry checked is the entry the caller then applies
    /// even if the stash list changes in between. `--no-renames`: a stashed
    /// rename restores the source path as well as the destination, and
    /// rename detection would list only the destination.
    async fn preflight_stash_pop(
        &self,
        stash_commit: &str,
        working_dir: &Path,
    ) -> anyhow::Result<()> {
        let operation = "Stash pop".to_string();
        let args = [
            "--no-optional-locks",
            "stash",
            "show",
            "--name-only",
            "--include-untracked",
            "-z",
            "--no-relative",
            "--no-renames",
            "--no-ext-diff",
            "--no-textconv",
            stash_commit,
        ];
        let (root, paths) = self.list_git_paths(&args, working_dir, &operation).await?;
        self.ensure_git_paths_allowed(&paths, &root, GitAccess::Write, &operation)?;

        // Stash apply merges against the current index. A path removed
        // since the stash base may have moved, so the stash listing alone
        // cannot prove the merge destinations. Include staged renames too.
        let base = format!("{stash_commit}^1");
        let args = [
            "--no-optional-locks",
            "diff",
            "--cached",
            "--name-only",
            "-z",
            "--no-relative",
            "--no-renames",
            "--diff-filter=DT",
            "--no-ext-diff",
            "--no-textconv",
            "--ignore-submodules=dirty",
            "--end-of-options",
            &base,
            "--",
        ];
        let (_, removed) = self.list_git_paths(&args, working_dir, &operation).await?;
        if !removed.is_empty() {
            return Err(anyhow::Error::new(PolicyDenial(
                crate::i18n::get_required_tool_string(
                    "tool-git-operations-error-stash-base-changed",
                ),
            )));
        }
        Ok(())
    }

    /// Check a stash action's mutation set against `deny_write`. `push`/`save`
    /// revert tracked modifications (and, with `include_untracked`, remove
    /// untracked files); `pop` is checked by [`Self::preflight_stash_pop`].
    /// Both halves list with `--no-renames`: a stashed rename reverts the
    /// source path as well as the destination, and rename detection would
    /// list only the destination. With `keep_index`, push leaves the
    /// index in place and rewrites the working tree to match it, so every
    /// path where the working tree differs from the index is checked as well:
    /// a file whose working-tree content equals `HEAD` but whose staged
    /// content differs is absent from the `HEAD` listing yet gets rewritten.
    async fn preflight_stash(
        &self,
        action: &str,
        include_untracked: bool,
        keep_index: bool,
        pathspec: &[String],
        working_dir: &Path,
    ) -> anyhow::Result<()> {
        let operation = format!("Stash {action}");

        let mut tracked_args: Vec<&str> = vec![
            "--no-optional-locks",
            "diff",
            "--name-only",
            "-z",
            "--no-relative",
            "--no-renames",
            "--ignore-submodules=dirty",
            "--no-ext-diff",
            "--no-textconv",
            "HEAD",
            "--",
        ];
        tracked_args.extend(pathspec.iter().map(String::as_str));
        let (root, paths) = self
            .list_git_paths(&tracked_args, working_dir, &operation)
            .await?;
        self.ensure_git_paths_allowed(&paths, &root, GitAccess::Write, &operation)?;

        if keep_index {
            let mut index_args: Vec<&str> = vec![
                "--no-optional-locks",
                "diff",
                "--name-only",
                "-z",
                "--no-relative",
                "--no-renames",
                "--ignore-submodules=dirty",
                "--no-ext-diff",
                "--no-textconv",
                "--",
            ];
            index_args.extend(pathspec.iter().map(String::as_str));
            let (root, paths) = self
                .list_git_paths(&index_args, working_dir, &operation)
                .await?;
            self.ensure_git_paths_allowed(&paths, &root, GitAccess::Write, &operation)?;
        }

        if include_untracked {
            let mut untracked_args: Vec<&str> = vec![
                "--no-optional-locks",
                "ls-files",
                "-z",
                "--full-name",
                "--others",
                "--exclude-standard",
                "--",
            ];
            untracked_args.extend(pathspec.iter().map(String::as_str));
            let (root, paths) = self
                .list_git_paths(&untracked_args, working_dir, &operation)
                .await?;
            self.ensure_git_paths_allowed(&paths, &root, GitAccess::Write, &operation)?;
        }
        Ok(())
    }

    /// Enumerate refnames under `namespaces` through the read-classified
    /// runner. Reference matching elsewhere compares these strings for EXACT
    /// equality, so pattern characters in a user-supplied name can never
    /// widen a match the way a `for-each-ref` pattern argument would.
    async fn list_ref_names(
        &self,
        namespaces: &[&str],
        working_dir: &Path,
    ) -> anyhow::Result<Vec<String>> {
        let mut args: Vec<&str> =
            vec!["--no-optional-locks", "for-each-ref", "--format=%(refname)"];
        args.extend(namespaces.iter().copied());
        let (_, stdout) = self.run_git_read_output(&args, working_dir).await?;
        let listing = String::from_utf8(stdout).map_err(|_| {
            anyhow::Error::msg("Git reference listing is not valid UTF-8; refusing to guess")
        })?;
        Ok(listing
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_string)
            .collect())
    }

    /// `checkout`/`worktree add` tracking setup requires the dwim's
    /// `<remote>/<branch>` spelling — a full `refs/remotes/…` refname is
    /// rejected as "not a branch". That short spelling resolves through
    /// rev-parse precedence, so refuse it when anything under a
    /// higher-precedence namespace (`refs/…`, `refs/heads/…`,
    /// `refs/tags/…`) would shadow the remote-tracking ref it must map
    /// back to.
    fn ensure_unshadowed_remote_start_point(refs: &[String], refname: &str) -> anyhow::Result<()> {
        let Some(short) = refname.strip_prefix("refs/remotes/") else {
            anyhow::bail!("Internal error: '{refname}' is not a remote-tracking ref");
        };
        for shadow in [
            format!("refs/{short}"),
            format!("refs/heads/{short}"),
            format!("refs/tags/{short}"),
        ] {
            if refs.contains(&shadow) {
                anyhow::bail!(
                    "Reference '{short}' is shadowed by '{shadow}'; refusing a \
                     selection that cannot be named exactly"
                );
            }
        }
        Ok(())
    }

    /// Remote-tracking branches named exactly `name`
    /// (`refs/remotes/<remote>/<name>`), excluding `<remote>/HEAD` symrefs,
    /// which dwim never selects. Returns the FULL refnames. More than one
    /// match is ambiguous: Git itself refuses the dwim unless
    /// `checkout.defaultRemote` names one, and this tool refuses it
    /// outright rather than guessing.
    fn remote_tracking_matches<'a>(refs: &'a [String], name: &str) -> Vec<&'a str> {
        refs.iter()
            .filter(|found| {
                found
                    .strip_prefix("refs/remotes/")
                    .and_then(|rest| rest.split_once('/'))
                    .is_some_and(|(_, branch)| branch == name && branch != "HEAD")
            })
            .map(|found| found.as_str())
            .collect()
    }

    /// Read one boolean configuration value with the same hardened
    /// subprocess configuration the mutating command will run under, so the
    /// value the tool reasons about is the value Git will act on.
    /// `Ok(None)` means the key is unset. A value Git cannot parse as a
    /// boolean refuses the operation, since Git itself would fail on it
    /// later — after a preflight that assumed something else.
    async fn read_config_bool(
        &self,
        key: &str,
        working_dir: &Path,
    ) -> anyhow::Result<Option<bool>> {
        let repository = self
            .validated_repository_root_async(working_dir, false)
            .await?;
        let mut command = tokio::process::Command::new("git");
        Self::bind_git_worktree(command.as_std_mut(), &repository.root, &repository.git_dir);
        command
            .args(["config", "--null", "--includes", "--get", key])
            .current_dir(Self::git_subprocess_current_dir(working_dir))
            .stdin(std::process::Stdio::null());
        self.configure_git_environment(command.as_std_mut(), working_dir, false)?;
        let output = command.output().await?;
        if !output.status.success() {
            if output.status.code() == Some(1) {
                return Ok(None);
            }
            let stderr = String::from_utf8_lossy(&output.stderr);
            anyhow::bail!("Git configuration query for '{key}' failed: {stderr}");
        }
        let value = String::from_utf8_lossy(&output.stdout);
        let value = value.trim_end_matches('\0').trim();
        match value.to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" | "on" => Ok(Some(true)),
            "false" | "0" | "no" | "off" | "" => Ok(Some(false)),
            _ => anyhow::bail!(
                "Git configuration value '{key}' is not a valid boolean \
                 ('{value}'); refusing an operation whose selection it controls"
            ),
        }
    }

    /// Resolve a user-supplied checkout-ish name to the exact tree Git will
    /// select, following the branch-first order `checkout` and
    /// `worktree add` themselves use: an existing local branch, then the
    /// unique-remote dwim, then tags and other commit-ishes. The returned
    /// selection carries the attachment-correct execution form per variant
    /// plus the commit id designated at resolution time: the preflight
    /// lists that pinned id and the post-exec verification demands it, so
    /// neither command re-derives (and mis-derives) the selection, and a
    /// reference that moves or vanishes before execution fails the
    /// operation instead of substituting an unchecked tree.
    ///
    /// The order replicates the mutating commands' own selection, verified
    /// against Git 2.49/2.50: an existing local branch is checked out; a
    /// name that resolves to any other ref (custom `refs/…` entry or tag)
    /// detaches at that commit — the remote dwim is only consulted when the
    /// name resolves to nothing else; a name matching remote-tracking
    /// branches in exactly one remote dwims to a new tracking branch; and
    /// anything left over must resolve through rev-parse to one commit id
    /// or the operation is refused.
    ///
    /// `allow_remote_dwim` carries the caller's dwim gating: a supplied
    /// name that is not a local branch dwims to a unique remote-tracking
    /// branch for both commands regardless of `worktree.guessRemote`, but
    /// `checkout.guess=false` disables that convenience for checkout — in
    /// which case a remote-only name is refused rather than silently
    /// reinterpreted as a detached commit.
    async fn resolve_supplied_git_reference(
        &self,
        supplied: &str,
        working_dir: &Path,
        allow_remote_dwim: bool,
    ) -> anyhow::Result<ResolvedReference> {
        if supplied.is_empty() {
            anyhow::bail!("Cannot resolve an empty Git reference");
        }
        let refs = self
            .list_ref_names(&["refs/heads/", "refs/remotes/", "refs/tags/"], working_dir)
            .await?;
        let local = format!("refs/heads/{supplied}");
        if refs.contains(&local) {
            let commit = self.rev_parse_commit(&local, working_dir).await?;
            return Ok(ResolvedReference {
                reference: ResolvedGitReference::Branch(local),
                commit,
            });
        }
        // A name that resolves to any ref other than a branch detaches at
        // that commit; the remote dwim below is only consulted when the
        // name resolves to nothing else (verified with Git 2.49/2.50: a
        // name that is both a tag and a unique remote-tracking branch
        // detaches at the TAG).
        for resolvable in [format!("refs/{supplied}"), format!("refs/tags/{supplied}")] {
            if refs.contains(&resolvable) {
                let commit = self.rev_parse_commit(&resolvable, working_dir).await?;
                return Ok(ResolvedReference {
                    reference: ResolvedGitReference::Commit(resolvable),
                    commit,
                });
            }
        }
        let remotes = Self::remote_tracking_matches(&refs, supplied);
        match remotes.as_slice() {
            [] => {}
            [only] => {
                if !allow_remote_dwim {
                    anyhow::bail!(
                        "Reference '{supplied}' exists only as a remote-tracking branch \
                         and remote guessing is disabled (checkout.guess=false); \
                         refusing a tree that cannot be named exactly"
                    );
                }
                Self::ensure_unshadowed_remote_start_point(&refs, only)?;
                let commit = self.rev_parse_commit(only, working_dir).await?;
                return Ok(ResolvedReference {
                    reference: ResolvedGitReference::RemoteTrack {
                        refname: (*only).to_string(),
                        new_branch: supplied.to_string(),
                    },
                    commit,
                });
            }
            _ => anyhow::bail!(
                "Reference '{supplied}' exists as a remote-tracking branch in {} \
                 remotes; refusing an ambiguous selection that cannot be checked \
                 exactly",
                remotes.len()
            ),
        }
        // Not a branch, a remote dwim, or a tag: resolve the remaining
        // commit-ish (SHA, ref expression) to a full commit id. The commit
        // id is what both the preflight and execution use, so no later
        // resolution step can disagree.
        let rev = format!("{supplied}^{{commit}}");
        let args = [
            "--no-optional-locks",
            "rev-parse",
            "--verify",
            "--end-of-options",
            &rev,
        ];
        let (_, stdout) = self.run_git_read_output(&args, working_dir).await?;
        let commit = String::from_utf8(stdout)
            .map_err(|_| anyhow::Error::msg("Git revision output is not valid UTF-8"))?
            .trim()
            .to_string();
        let hexadecimal = commit.chars().all(|c| c.is_ascii_hexdigit());
        if !hexadecimal || (commit.len() != 40 && commit.len() != 64) {
            anyhow::bail!(
                "Reference '{supplied}' did not resolve to exactly one commit; \
                 refusing a tree that cannot be named exactly"
            );
        }
        Ok(ResolvedReference {
            reference: ResolvedGitReference::Commit(commit.clone()),
            commit,
        })
    }

    /// Resolve a reference to the single commit id it designates right
    /// now, on the hardened read path the preflight and verification use.
    async fn rev_parse_commit(
        &self,
        reference: &str,
        working_dir: &Path,
    ) -> anyhow::Result<String> {
        let designated = format!("{reference}^{{commit}}");
        let args = [
            "--no-optional-locks",
            "rev-parse",
            "--verify",
            designated.as_str(),
        ];
        let (_, stdout) = self.run_git_read_output(&args, working_dir).await?;
        Ok(String::from_utf8_lossy(&stdout).trim().to_string())
    }

    /// Resolve which tree `git worktree add -- <path>` materializes when the
    /// branch argument is omitted. Git's convenience rule checks out an
    /// EXISTING branch named after the path's basename when one exists; with
    /// `worktree.guessRemote` enabled it instead bases a new branch on a
    /// remote-tracking branch of the same name when exactly one remote
    /// carries it, and only creates a new branch from `HEAD` otherwise — so
    /// `HEAD` is not always the tree that gets written. `Ok(None)` is the
    /// create-from-HEAD case. Any outcome that cannot be proven exactly
    /// (non-UTF-8 basename, a basename matching more than one remote, or a
    /// Git failure) refuses the operation instead of guessing.
    async fn resolve_worktree_omitted_reference(
        &self,
        target: &Path,
        working_dir: &Path,
    ) -> anyhow::Result<Option<ResolvedReference>> {
        let Some(basename) = target
            .file_name()
            .and_then(std::ffi::OsStr::to_str)
            .map(str::to_string)
        else {
            anyhow::bail!(
                "Worktree add blocked: cannot determine which branch the omitted branch \
                 argument selects (the worktree path's basename is not valid UTF-8); \
                 refusing to authorize a tree that cannot be named exactly"
            );
        };
        let refs = self
            .list_ref_names(&["refs/heads/", "refs/remotes/"], working_dir)
            .await?;
        let expected = format!("refs/heads/{basename}");
        if refs.contains(&expected) {
            let commit = self.rev_parse_commit(&expected, working_dir).await?;
            return Ok(Some(ResolvedReference {
                reference: ResolvedGitReference::Branch(expected),
                commit,
            }));
        }
        if self
            .read_config_bool("worktree.guessRemote", working_dir)
            .await?
            .unwrap_or(false)
        {
            let remotes = Self::remote_tracking_matches(&refs, &basename);
            match remotes.as_slice() {
                [only] => {
                    Self::ensure_unshadowed_remote_start_point(&refs, only)?;
                    let commit = self.rev_parse_commit(only, working_dir).await?;
                    return Ok(Some(ResolvedReference {
                        reference: ResolvedGitReference::RemoteTrack {
                            refname: (*only).to_string(),
                            new_branch: basename,
                        },
                        commit,
                    }));
                }
                [] => {}
                _ => anyhow::bail!(
                    "Worktree add blocked: the omitted branch argument is ambiguous \
                     (basename '{basename}' matches a remote-tracking branch in {} \
                     remotes); refusing to authorize a tree that cannot be named \
                     exactly",
                    remotes.len()
                ),
            }
        }
        Ok(None)
    }

    /// `symbolic-ref HEAD` (full refname form) for the repository Git would
    /// act on from `working_dir`. `Ok(None)` means HEAD is detached; a query
    /// that cannot run at all is also reported as detached, so the
    /// verification caller fails closed instead of assuming attachment. The
    /// full form is deliberate: with an ambiguous name (a tag and a branch
    /// sharing it) Git's `--short` output is namespace-prefixed (`heads/x`),
    /// while the full refname is stable.
    async fn head_symbolic_ref(&self, working_dir: &Path) -> anyhow::Result<Option<String>> {
        let args = ["--no-optional-locks", "symbolic-ref", "HEAD"];
        match self.run_git_read_output(&args, working_dir).await {
            Ok((_, stdout)) => Ok(Some(String::from_utf8_lossy(&stdout).trim().to_string())),
            Err(_) => Ok(None),
        }
    }

    /// After `checkout` or `worktree add` succeeds, assert the repository is
    /// in the state the resolver selected: attached to the expected branch,
    /// and at exactly the commit the resolution pinned (the same id the
    /// preflight listed). Branch and dwim selections attach (Git only
    /// attaches to a bare branch name, so those execute short while the
    /// preflight listed the pinned id); tag and commit selections detach
    /// (a fully-spelled positional detaches `checkout` and leaves a new
    /// worktree detached too, creating no branch). A mismatch means a reference
    /// moved or vanished between resolution and execution — which only an
    /// actor with repository write access can do — and the tool reports a
    /// hard failure instead of letting the agent commit on a silently
    /// different checkout: a moved branch executes at its new tip, which
    /// cannot equal the pinned id, and a vanished one either errors or
    /// dwim-falls-through to a detached checkout the attachment check
    /// rejects. Comparing against the pinned id (rather than re-resolving
    /// the reference at verification time) is what detects the move.
    /// Attach HEAD to `refname` only while the branch still designates
    /// `pinned` AND no other worktree already holds it. The mutating
    /// command already materialized the PINNED tree detached — the only
    /// tree Git wrote is the one the preflight listed — so attaching is a
    /// purely symbolic update that rewrites no files: a branch that moved,
    /// vanished, or is occupied elsewhere between resolution and execution
    /// costs the refusal and nothing else, and the working tree keeps
    /// exactly the authorized tree instead of a mutation followed by an
    /// error.
    async fn attach_head_if_still_pinned(
        &self,
        refname: &str,
        pinned: &str,
        working_dir: &std::path::Path,
    ) -> anyhow::Result<()> {
        let current = match self
            .run_git_read_command(&["--no-optional-locks", "rev-parse", refname], working_dir)
            .await
        {
            Ok(stdout) => stdout.trim().to_string(),
            // The ref no longer resolves at all — vanished (or the query
            // itself failed): either way attaching is refused and the tree
            // stays exactly where the pinned checkout left it.
            Err(_) => String::new(),
        };
        if current != pinned {
            anyhow::bail!(crate::i18n::get_required_tool_string_with_args(
                "tool-git-operations-error-branch-moved",
                &[("branch", refname), ("pinned", pinned)],
            ));
        }
        // Occupied-branch guard: `git checkout <branch>` and
        // `git worktree add <path> <branch>` both refuse a branch already
        // checked out in another worktree, because two worktrees advancing
        // one branch with separate indexes silently lose each other's
        // commits. The detached materialization bypassed that refusal, so
        // restore it here — attach only when the branch is free.
        if let Err(holder) = self
            .worktree_other_than_working_dir_holding(refname, working_dir)
            .await
        {
            anyhow::bail!(crate::i18n::get_required_tool_string_with_args(
                "tool-git-operations-error-branch-occupied",
                &[
                    ("branch", refname),
                    ("holder", holder.as_str()),
                    ("pinned", pinned),
                ],
            ));
        }
        self.run_git_command(&["symbolic-ref", "HEAD", refname], working_dir)
            .await?;
        Ok(())
    }

    /// The worktree root of the first entry in `git worktree list
    /// --porcelain` whose `branch` is exactly `refname`, excluding only the
    /// worktree Git acts on from `working_dir` (its `--show-toplevel`).
    /// `Ok(())` when the branch is free.
    ///
    /// Path containment would be the wrong test: a linked worktree nested
    /// inside the main checkout is contained by both roots, and excluding
    /// the enclosing main checkout would let the branch it holds be attached
    /// a second time.
    async fn worktree_other_than_working_dir_holding(
        &self,
        refname: &str,
        working_dir: &std::path::Path,
    ) -> Result<(), String> {
        let toplevel = self
            .run_git_read_command(
                &["--no-optional-locks", "rev-parse", "--show-toplevel"],
                working_dir,
            )
            .await
            .map_err(|e| format!("<unavailable: {e}>"))?;
        let here = zeroclaw_config::policy::canonicalize_best_effort(Path::new(toplevel.trim()));
        let listing = self
            .run_git_read_command(
                &["--no-optional-locks", "worktree", "list", "--porcelain"],
                working_dir,
            )
            .await
            .map_err(|e| format!("<unavailable: {e}>"))?;
        let mut current_worktree: Option<String> = None;
        let mut is_here = false;
        for line in listing.lines() {
            if let Some(dir) = line.strip_prefix("worktree ") {
                current_worktree = Some(dir.to_string());
                is_here = zeroclaw_config::policy::canonicalize_best_effort(Path::new(dir)) == here;
                continue;
            }
            if let Some(branch) = line.strip_prefix("branch ")
                && branch == refname
                && let Some(dir) = &current_worktree
                && !is_here
            {
                return Err(dir.clone());
            }
        }
        Ok(())
    }

    /// Dwim execution shared by checkout and `worktree add`: verify the
    /// remote-tracking ref still designates the pinned commit, then create
    /// `new_branch` directly AT the pinned id — a ref write naming the tree
    /// the preflight authorized — and wire its upstream from the
    /// remote-tracking spelling. The caller then materializes the pinned id
    /// detached and attaches the new branch with
    /// [`Self::attach_head_if_still_pinned`], so no live reference (neither
    /// the remote-tracking ref nor the new local branch) is dereferenced when
    /// the tree is written, and a concurrent ref update cannot substitute a
    /// tree the preflight never listed. `Err` carries the operator-facing
    /// message; the caller shapes its tool result.
    async fn materialize_dwim_branch_at_pinned(
        &self,
        refname: &str,
        new_branch: &str,
        pinned: &str,
        working_dir: &std::path::Path,
        op_label: &str,
    ) -> Result<(), String> {
        let remote_tip = self
            .run_git_read_command(&["--no-optional-locks", "rev-parse", refname], working_dir)
            .await
            .map_err(|e| format!("{op_label} failed: {e}"))?;
        let remote_tip = remote_tip.trim();
        if remote_tip != pinned {
            return Err(crate::i18n::get_required_tool_string_with_args(
                "tool-git-operations-error-remote-ref-moved",
                &[
                    ("operation", op_label),
                    ("refname", refname),
                    ("tip", remote_tip),
                    ("pinned", pinned),
                    ("branch", new_branch),
                ],
            ));
        }
        if let Err(e) = self
            .run_git_command(&["branch", new_branch, pinned], working_dir)
            .await
        {
            return Err(format!("{op_label} failed: {e}"));
        }
        let start_point = refname.strip_prefix("refs/remotes/").unwrap_or(refname);
        let upstream = format!("--set-upstream-to={start_point}");
        if let Err(e) = self
            .run_git_command(&["branch", &upstream, new_branch], working_dir)
            .await
        {
            // The upstream wiring failed (for example the remote ref
            // vanished mid-sequence): remove the branch this sequence just
            // created so the refusal leaves no half-dwim state behind.
            let _ = self
                .run_git_command(&["branch", "-D", new_branch], working_dir)
                .await;
            return Err(format!("{op_label} failed: {e}"));
        }
        Ok(())
    }

    async fn verify_checkout_result(
        &self,
        resolved: &Option<ResolvedReference>,
        expected_branch: Option<&str>,
        working_dir: &Path,
    ) -> anyhow::Result<()> {
        let Some(resolved) = resolved.as_ref() else {
            // A plain `HEAD` re-checkout moves nothing; nothing to pin.
            return Ok(());
        };
        let head = {
            let args = ["--no-optional-locks", "rev-parse", "HEAD"];
            let (_, stdout) = self.run_git_read_output(&args, working_dir).await?;
            String::from_utf8_lossy(&stdout).trim().to_string()
        };
        if let Some(expected) = expected_branch {
            let attached = self.head_symbolic_ref(working_dir).await?;
            if attached.as_deref() != Some(format!("refs/heads/{expected}").as_str()) {
                anyhow::bail!(
                    "HEAD is {} rather than attached to branch '{expected}'",
                    attached.as_deref().unwrap_or("detached")
                );
            }
        }
        if head != resolved.commit {
            anyhow::bail!(
                "HEAD {head} is not commit '{}' the reference was pinned to at \
                 resolution time",
                resolved.commit
            );
        }
        Ok(())
    }

    /// Check every file `git worktree add` would materialize under `target`.
    /// The target root itself is checked by
    /// [`Self::ensure_worktree_add_target_allowed`]; this covers the tree Git
    /// writes underneath it, which a root-only check cannot see.
    async fn preflight_worktree_add(
        &self,
        target: &Path,
        reference: &str,
        working_dir: &Path,
    ) -> anyhow::Result<()> {
        let args = [
            "--no-optional-locks",
            "ls-tree",
            "-r",
            "--name-only",
            "-z",
            "--full-tree",
            "--end-of-options",
            reference,
        ];
        let (_, paths) = self
            .list_git_paths(&args, working_dir, "Worktree add")
            .await?;
        self.ensure_git_paths_allowed(&paths, target, GitAccess::Write, "Worktree add")
    }

    /// Check everything `git worktree remove` would delete. Removal takes the
    /// whole tree, not just tracked files, so this walks the real directory.
    /// Symlinks are recorded but never followed, so the walk cannot escape the
    /// worktree. Every name must be strict UTF-8; fails closed if the tree
    /// cannot be listed. (`worktree prune` needs no equivalent: it only
    /// deletes Git metadata, which `validate_metadata_closure` has already
    /// checked for write before any write command runs.)
    async fn preflight_worktree_remove(&self, target: &Path) -> anyhow::Result<()> {
        let mut affected: Vec<String> = Vec::new();
        let mut pending = vec![target.to_path_buf()];

        while let Some(dir) = pending.pop() {
            let mut entries = tokio::fs::read_dir(&dir).await.map_err(|e| {
                anyhow::Error::msg(crate::i18n::get_required_tool_string_with_args(
                    "tool-git-operations-error-worktree-remove-unlisted",
                    &[
                        ("path", &dir.display().to_string()),
                        ("error", &e.to_string()),
                    ],
                ))
            })?;
            while let Some(entry) = entries.next_entry().await.map_err(|e| {
                anyhow::Error::msg(crate::i18n::get_required_tool_string_with_args(
                    "tool-git-operations-error-worktree-remove-unlisted",
                    &[
                        ("path", &dir.display().to_string()),
                        ("error", &e.to_string()),
                    ],
                ))
            })? {
                let path = entry.path();
                let meta = tokio::fs::symlink_metadata(&path).await.map_err(|e| {
                    anyhow::Error::msg(crate::i18n::get_required_tool_string_with_args(
                        "tool-git-operations-error-worktree-remove-uninspectable",
                        &[
                            ("path", &path.display().to_string()),
                            ("error", &e.to_string()),
                        ],
                    ))
                })?;
                let relative = path.strip_prefix(target).unwrap_or(&path);
                let name = relative.to_str().ok_or_else(|| {
                    anyhow::Error::msg(crate::i18n::get_required_tool_string_with_args(
                        "tool-git-operations-error-pathset-non-utf8",
                        &[
                            ("operation", "Worktree remove"),
                            ("path", &format!("{:?}", path.to_string_lossy())),
                        ],
                    ))
                })?;
                affected.push(name.to_string());
                if meta.is_dir() {
                    pending.push(path);
                }
            }
        }

        self.ensure_git_paths_allowed(&affected, target, GitAccess::Write, "Worktree remove")
    }

    /// Return all Git filter drivers defined by the effective configuration.
    ///
    /// Attribute lookup alone is insufficient because Git may need to inspect
    /// content before it knows which configured driver applies. Reading config
    /// key names does not run a driver, so this preflight lets the real read
    /// command disable every configured clean, smudge, and process filter.
    async fn configured_filter_drivers(
        &self,
        working_dir: &Path,
        repository: &ValidatedRepository,
    ) -> anyhow::Result<Vec<String>> {
        let mut command = tokio::process::Command::new("git");
        Self::bind_git_worktree(command.as_std_mut(), &repository.root, &repository.git_dir);
        command
            .args([
                "config",
                "--null",
                "--name-only",
                "--includes",
                "--get-regexp",
                r"^filter\..*\.(clean|smudge|process|required)$",
            ])
            .current_dir(Self::git_subprocess_current_dir(working_dir))
            .stdin(std::process::Stdio::null());
        self.configure_git_environment(command.as_std_mut(), working_dir, false)?;
        let output = command.output().await?;
        if !output.status.success() {
            if output.status.code() == Some(1) {
                return Ok(Vec::new());
            }
            let stderr = String::from_utf8_lossy(&output.stderr);
            anyhow::bail!("Git filter configuration query failed: {stderr}");
        }

        let mut drivers = Vec::new();
        for key in output.stdout.split(|byte| *byte == b'\0') {
            if key.is_empty() {
                continue;
            }
            let key = std::str::from_utf8(key)?;
            let Some(driver) = Self::filter_driver_from_config_key(key) else {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure),
                    "git_operations: Git filter configuration cannot be disabled safely"
                );
                anyhow::bail!("Git filter configuration cannot be disabled safely: {key}");
            };
            drivers.push(driver);
        }
        drivers.sort_unstable();
        drivers.dedup();
        Ok(drivers)
    }

    fn filter_driver_from_config_key(key: &str) -> Option<String> {
        let driver = key
            .strip_prefix("filter.")?
            .strip_suffix(".clean")
            .or_else(|| key.strip_prefix("filter.")?.strip_suffix(".smudge"))
            .or_else(|| key.strip_prefix("filter.")?.strip_suffix(".process"))
            .or_else(|| key.strip_prefix("filter.")?.strip_suffix(".required"))?;
        if driver.is_empty() || driver.contains('=') {
            return None;
        }
        Some(driver.to_owned())
    }

    fn disable_filter_drivers(command: &mut std::process::Command, filter_drivers: &[String]) {
        for driver in filter_drivers {
            for setting in ["clean=", "smudge=", "process=", "required=false"] {
                command.arg("-c").arg(format!("filter.{driver}.{setting}"));
            }
        }
    }

    fn configure_git_environment(
        &self,
        command: &mut std::process::Command,
        working_dir: &Path,
        requires_write_access: bool,
    ) -> anyhow::Result<()> {
        // Git accepts a broad and evolving set of environment overrides. Start
        // from an empty Git-specific environment and add back only the fixed,
        // non-interactive values this invocation needs below.
        Self::configure_git_base_environment(command);
        if !requires_write_access {
            // `GIT_ALLOW_PROTOCOL` is supported by Git versions that support
            // partial clones and rejects every transport before Git can invoke
            // repository-configured SSH. Newer Git versions additionally avoid
            // reaching the lazy-fetch path at all.
            command
                .env("GIT_ALLOW_PROTOCOL", "")
                .env("GIT_NO_LAZY_FETCH", "1");
        }
        if self.security.workspace_only {
            let authorized_roots = if requires_write_access {
                self.security.approved_write_roots(working_dir)
            } else {
                self.security.approved_read_roots(working_dir)
            };
            let Some(outermost_root) = authorized_roots
                .iter()
                .filter(|root| working_dir.starts_with(root))
                .min_by_key(|root| root.components().count())
            else {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({ "path": working_dir })),
                    "git_operations: Git discovery ceiling has no authorized root"
                );
                anyhow::bail!(
                    "Git discovery ceiling cannot determine an authorized root for '{}'",
                    working_dir.display()
                );
            };
            if let Some(root) = outermost_root.parent() {
                let ceiling = Self::git_discovery_ceiling_path(root)?;
                // Git parses this variable as a platform-separated path list.
                // A separator in an authorized path would make Git discard or
                // misinterpret the ceiling, reopening parent discovery.
                let path_separator = if cfg!(windows) { ';' } else { ':' };
                if ceiling
                    .as_os_str()
                    .to_string_lossy()
                    .contains(path_separator)
                {
                    anyhow::bail!(
                        "Git discovery ceiling cannot represent authorized root '{}'",
                        ceiling.display()
                    );
                }
                command.env("GIT_CEILING_DIRECTORIES", ceiling);
            }
        }
        Ok(())
    }

    fn configure_git_base_environment(command: &mut std::process::Command) {
        let inherited_non_git_env = std::env::vars_os()
            .filter(|(name, _)| !Self::is_git_environment_variable(name))
            .collect::<Vec<_>>();
        command.env_clear().envs(inherited_non_git_env);
        command
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_PAGER", "cat");
    }

    /// Preserve sandbox-provided environment entries while retaining the Git
    /// environment allowlist configured after command wrapping. A boundary
    /// must not be able to restore a Git-specific override that this tool
    /// deliberately strips before execution.
    fn non_git_command_env_snapshot(
        command: &std::process::Command,
    ) -> Vec<(OsString, Option<OsString>)> {
        command
            .get_envs()
            .filter(|(name, _)| !Self::is_git_environment_variable(name))
            .map(|(name, value)| {
                (
                    name.to_os_string(),
                    value.map(std::ffi::OsStr::to_os_string),
                )
            })
            .collect()
    }

    fn restore_command_env(
        command: &mut std::process::Command,
        environment: Vec<(OsString, Option<OsString>)>,
    ) {
        for (name, value) in environment {
            match value {
                Some(value) => {
                    command.env(name, value);
                }
                None => {
                    command.env_remove(name);
                }
            }
        }
    }

    async fn validated_repository_root_async(
        &self,
        working_dir: &Path,
        requires_write_access: bool,
    ) -> anyhow::Result<ValidatedRepository> {
        let tool = self.clone();
        let working_dir = working_dir.to_path_buf();
        let validation_working_dir = working_dir.clone();
        let validation = tokio::task::spawn_blocking(move || {
            tool.validated_repository_root(&validation_working_dir, requires_write_access)
        })
        .await
        .map_err(|error| {
            anyhow::Error::msg(format!("Git metadata validation task failed: {error}"))
        })?;
        validation.map_err(|error| {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({
                        "path": working_dir,
                        "requires_write_access": requires_write_access,
                        "error_key": "tool-git-operations-error-repository-not-authorized",
                    })),
                "git_operations: repository metadata validation failed"
            );
            error.context(crate::i18n::get_required_tool_string_with_args(
                "tool-git-operations-error-repository-not-authorized",
                &[("path", &working_dir.display().to_string())],
            ))
        })
    }

    fn validated_repository_root(
        &self,
        working_dir: &Path,
        requires_write_access: bool,
    ) -> anyhow::Result<ValidatedRepository> {
        let authorized_roots = if requires_write_access {
            self.security.approved_write_roots(working_dir)
        } else {
            self.security.approved_read_roots(working_dir)
        };
        match self.has_repository_within_authorized_roots(
            working_dir,
            &authorized_roots,
            requires_write_access,
        ) {
            RepositoryAuthorization::Authorized(repository_root) => {
                let git_dir =
                    self.validate_metadata_closure(&repository_root, requires_write_access)?;
                Ok(ValidatedRepository {
                    root: repository_root,
                    git_dir,
                })
            }
            _ => anyhow::bail!(
                "Git repository authorization changed before command execution for '{}'",
                working_dir.display()
            ),
        }
    }

    fn is_git_environment_variable(name: &std::ffi::OsStr) -> bool {
        name.to_string_lossy()
            .get(..4)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("GIT_"))
    }

    fn bind_git_worktree(
        command: &mut std::process::Command,
        repository_root: &Path,
        git_dir: &Path,
    ) {
        command
            .arg("--git-dir")
            .arg(clean_verbatim_path(git_dir))
            .arg("--work-tree")
            .arg(clean_verbatim_path(repository_root));
    }

    fn git_subprocess_current_dir(path: &Path) -> PathBuf {
        clean_verbatim_path(path)
    }

    fn git_discovery_ceiling_path(root: &Path) -> anyhow::Result<PathBuf> {
        #[cfg(windows)]
        {
            let root = clean_verbatim_path(root);
            let Some(root) = root.to_str() else {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure),
                    "git_operations: Git discovery ceiling has non-Unicode root"
                );
                anyhow::bail!("Git discovery ceiling cannot represent non-Unicode authorized root");
            };
            Ok(PathBuf::from(root))
        }
        #[cfg(not(windows))]
        {
            Ok(root.to_path_buf())
        }
    }

    fn git_worktree_path(path: &Path) -> PathBuf {
        clean_verbatim_path(path)
    }

    async fn git_status(
        &self,
        _args: serde_json::Value,
        working_dir: &std::path::Path,
    ) -> anyhow::Result<ToolResult> {
        let output = self
            .run_git_read_command(
                &[
                    "--no-optional-locks",
                    "status",
                    "--ignore-submodules=dirty",
                    "--porcelain=2",
                    "--branch",
                    "-z",
                ],
                working_dir,
            )
            .await?;

        // Parse git status output into structured format
        let mut result = serde_json::Map::new();
        let mut branch = String::new();
        let mut staged = Vec::new();
        let mut unstaged = Vec::new();
        let mut untracked = Vec::new();

        // With `-z`, every record is NUL-terminated and paths are emitted
        // verbatim instead of C-quoted; a rename's original path follows as
        // its own record.
        let mut records = output.split('\0');
        while let Some(record) = records.next() {
            if let Some(head) = record.strip_prefix("# branch.head ") {
                branch = head.to_string();
            } else if let Some((staging, path)) = porcelain_v2_changed_entry(record) {
                if record.starts_with("2 ") {
                    // Skip the rename/copy source path.
                    records.next();
                }
                let status_char = staging.chars().next().unwrap_or(' ');
                if status_char != '.' && status_char != ' ' {
                    staged.push(json!({"path": path, "status": status_char}));
                }
                let status_char = staging.chars().nth(1).unwrap_or(' ');
                if status_char != '.' && status_char != ' ' {
                    unstaged.push(json!({"path": path, "status": status_char}));
                }
            } else if let Some(rest) = record.strip_prefix("? ") {
                untracked.push(rest.to_string());
            }
        }

        result.insert("branch".to_string(), json!(branch));
        result.insert("staged".to_string(), json!(staged));
        result.insert("unstaged".to_string(), json!(unstaged));
        result.insert("untracked".to_string(), json!(untracked));
        result.insert(
            "clean".to_string(),
            json!(staged.is_empty() && unstaged.is_empty() && untracked.is_empty()),
        );

        Ok(ToolResult {
            success: true,
            output: serde_json::to_string_pretty(&result)
                .unwrap_or_default()
                .into(),
            error: None,
        })
    }

    async fn git_diff(
        &self,
        args: serde_json::Value,
        working_dir: &std::path::Path,
    ) -> anyhow::Result<ToolResult> {
        let files = args.get("files").and_then(|v| v.as_str()).unwrap_or(".");
        let cached = args
            .get("cached")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        // Validate files argument against injection patterns
        self.sanitize_git_args(files)?;

        if let Some(refused) =
            preflight_outcome(self.preflight_diff(files, cached, working_dir).await, true)?
        {
            return Ok(refused);
        }

        let mut git_args = vec![
            "--no-optional-locks",
            "diff",
            "--ignore-submodules=dirty",
            // Override repository `diff.submodule=diff`, whose nested Git
            // process does not inherit this command's external-diff guards.
            "--submodule=short",
            "--no-ext-diff",
            "--no-textconv",
            "--unified=3",
            // Pin the header prefixes the hunk parser expects, overriding
            // repository `diff.noprefix` / `diff.mnemonicPrefix`.
            "--src-prefix=a/",
            "--dst-prefix=b/",
        ];
        if cached {
            git_args.push("--cached");
        }
        git_args.push("--");
        git_args.push(files);

        let output = self.run_git_read_command(&git_args, working_dir).await?;

        // Parse diff into structured hunks
        let mut result = serde_json::Map::new();
        let mut hunks = Vec::new();
        let mut current_file = String::new();
        let mut current_hunk = serde_json::Map::new();
        let mut lines = Vec::new();

        for line in output.lines() {
            if line.starts_with("diff --git ") {
                if !lines.is_empty() {
                    current_hunk.insert("lines".to_string(), json!(lines));
                    if !current_hunk.is_empty() {
                        hunks.push(serde_json::Value::Object(current_hunk.clone()));
                    }
                    lines = Vec::new();
                    current_hunk = serde_json::Map::new();
                }
                if let Some(path) = Self::diff_git_header_path(line) {
                    current_file = path;
                    current_hunk.insert("file".to_string(), json!(current_file));
                }
            } else if line.starts_with("@@ ") {
                if !lines.is_empty() {
                    current_hunk.insert("lines".to_string(), json!(lines));
                    if !current_hunk.is_empty() {
                        hunks.push(serde_json::Value::Object(current_hunk.clone()));
                    }
                    lines = Vec::new();
                    current_hunk = serde_json::Map::new();
                    current_hunk.insert("file".to_string(), json!(current_file));
                }
                current_hunk.insert("header".to_string(), json!(line));
            } else if !line.is_empty() {
                lines.push(json!({
                    "text": line,
                    "type": if line.starts_with('+') { "add" }
                           else if line.starts_with('-') { "delete" }
                           else { "context" }
                }));
            }
        }

        if !lines.is_empty() {
            current_hunk.insert("lines".to_string(), json!(lines));
            if !current_hunk.is_empty() {
                hunks.push(serde_json::Value::Object(current_hunk));
            }
        }

        result.insert("hunks".to_string(), json!(hunks));
        result.insert("file_count".to_string(), json!(hunks.len()));

        Ok(ToolResult {
            success: true,
            output: serde_json::to_string_pretty(&result)
                .unwrap_or_default()
                .into(),
            error: None,
        })
    }

    /// Destination path from a `diff --git a/<old> b/<new>` header line.
    ///
    /// Paths may contain spaces, so the line cannot be split on whitespace.
    /// When both sides name the same path (everything but renames and
    /// copies) the two halves are identical; otherwise fall back to the
    /// last ` b/` separator. Git C-quotes a side whose path has control
    /// characters, `"`, `\`, or (under `core.quotePath`) non-ASCII bytes,
    /// so a quoted destination is decoded.
    fn diff_git_header_path(line: &str) -> Option<String> {
        let rest = line.strip_prefix("diff --git ")?;
        let new = if rest.starts_with('"') {
            let (_, used) = Self::unquote_git_path(rest)?;
            rest.get(used..)?.strip_prefix(' ')?
        } else if rest.ends_with('"') {
            rest.get(rest.rfind(" \"b/")? + 1..)?
        } else {
            if let Some((old, new)) = rest.split_at_checked(rest.len() / 2)
                && let (Some(old), Some(new)) = (old.strip_prefix("a/"), new.strip_prefix(" b/"))
                && old == new
            {
                return Some(new.to_string());
            }
            return rest.rsplit_once(" b/").map(|(_, new)| new.to_string());
        };
        if new.starts_with('"') {
            let (path, used) = Self::unquote_git_path(new)?;
            if used != new.len() {
                return None;
            }
            path.strip_prefix("b/").map(str::to_string)
        } else {
            new.strip_prefix("b/").map(str::to_string)
        }
    }

    /// Decode a C-style quoted path as Git prints it (`"b/caf\303\251"`),
    /// returning the path and the number of bytes the quoted form spans.
    fn unquote_git_path(s: &str) -> Option<(String, usize)> {
        let bytes = s.as_bytes();
        if bytes.first() != Some(&b'"') {
            return None;
        }
        let mut out = Vec::new();
        let mut i = 1;
        while let Some(&b) = bytes.get(i) {
            match b {
                b'"' => return Some((String::from_utf8_lossy(&out).into_owned(), i + 1)),
                b'\\' => {
                    let esc = *bytes.get(i + 1)?;
                    if esc.is_ascii_digit() {
                        out.push(u8::from_str_radix(s.get(i + 1..i + 4)?, 8).ok()?);
                        i += 4;
                        continue;
                    }
                    out.push(match esc {
                        b'a' => 0x07,
                        b'b' => 0x08,
                        b't' => b'\t',
                        b'n' => b'\n',
                        b'v' => 0x0b,
                        b'f' => 0x0c,
                        b'r' => b'\r',
                        other => other,
                    });
                    i += 2;
                }
                _ => {
                    out.push(b);
                    i += 1;
                }
            }
        }
        None
    }

    async fn git_log(
        &self,
        args: serde_json::Value,
        working_dir: &std::path::Path,
    ) -> anyhow::Result<ToolResult> {
        let limit_raw = args.get("limit").and_then(|v| v.as_u64()).unwrap_or(10);
        let limit = usize::try_from(limit_raw).unwrap_or(usize::MAX).min(1000);
        let limit_str = limit.to_string();

        let output = self
            .run_git_read_command(
                &[
                    "--no-optional-locks",
                    "log",
                    &format!("-{limit_str}"),
                    GIT_LOG_FORMAT,
                    "--date=iso",
                ],
                working_dir,
            )
            .await?;

        let mut commits = Vec::new();

        for line in output.lines() {
            // The subject is the last field and may itself contain `|`, so
            // only split off the leading fields.
            let parts: Vec<&str> = line.splitn(5, '|').collect();
            if parts.len() == 5 {
                commits.push(json!({
                    "hash": parts[0],
                    "author": parts[1],
                    "email": parts[2],
                    "date": parts[3],
                    "message": parts[4]
                }));
            }
        }

        Ok(ToolResult {
            success: true,
            output: serde_json::to_string_pretty(&json!({ "commits": commits }))
                .unwrap_or_default()
                .into(),
            error: None,
        })
    }

    async fn git_branch(
        &self,
        _args: serde_json::Value,
        working_dir: &std::path::Path,
    ) -> anyhow::Result<ToolResult> {
        let output = self
            .run_git_read_command(
                &[
                    "--no-optional-locks",
                    "branch",
                    "--format=%(refname:short)|%(HEAD)",
                ],
                working_dir,
            )
            .await?;

        let mut branches = Vec::new();
        let mut current = String::new();

        for line in output.lines() {
            if let Some((name, head)) = line.split_once('|') {
                let is_current = head == "*";
                if is_current {
                    current = name.to_string();
                }
                branches.push(json!({
                    "name": name,
                    "current": is_current
                }));
            }
        }

        Ok(ToolResult {
            success: true,
            output: serde_json::to_string_pretty(&json!({
                "current": current,
                "branches": branches
            }))
            .unwrap_or_default()
            .into(),
            error: None,
        })
    }

    fn truncate_commit_message(message: &str) -> String {
        if message.chars().count() > 2000 {
            format!("{}...", message.chars().take(1997).collect::<String>())
        } else {
            message.to_string()
        }
    }

    async fn git_commit(
        &self,
        args: serde_json::Value,
        working_dir: &std::path::Path,
    ) -> anyhow::Result<ToolResult> {
        let message = args
            .get("message")
            .and_then(|v| v.as_str())
            .ok_or_else(|| {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({"param": "message"})),
                    "git_operations: missing message parameter"
                );
                anyhow::Error::msg("Missing 'message' parameter")
            })?;

        let trimmed_lines: Vec<&str> = message.lines().map(|l| l.trim_end()).collect();
        // Drop leading blank lines.
        let trimmed_lines = trimmed_lines
            .iter()
            .copied()
            .skip_while(|l| l.is_empty())
            .collect::<Vec<_>>();
        // Collapse runs of more than 2 consecutive blank lines to 2.
        let mut sanitized_lines: Vec<&str> = Vec::with_capacity(trimmed_lines.len());
        let mut consecutive_blanks = 0usize;
        for line in &trimmed_lines {
            if line.is_empty() {
                consecutive_blanks += 1;
                if consecutive_blanks <= 2 {
                    sanitized_lines.push(line);
                }
            } else {
                consecutive_blanks = 0;
                sanitized_lines.push(line);
            }
        }
        // Drop trailing blank lines.
        while sanitized_lines.last().is_some_and(|l: &&str| l.is_empty()) {
            sanitized_lines.pop();
        }
        let sanitized = sanitized_lines.join("\n");

        if sanitized.is_empty() {
            anyhow::bail!("Commit message cannot be empty");
        }

        // Limit message length
        let message = Self::truncate_commit_message(&sanitized);

        let output = self
            .run_git_command(&["commit", "-m", &message], working_dir)
            .await;

        match output {
            Ok(_) => Ok(ToolResult {
                success: true,
                output: format!("Committed: {message}").into(),
                error: None,
            }),
            Err(e) => Ok(ToolResult {
                success: false,
                output: ToolOutput::default(),
                error: Some(format!("Commit failed: {e}")),
            }),
        }
    }

    async fn git_add(
        &self,
        args: serde_json::Value,
        working_dir: &std::path::Path,
    ) -> anyhow::Result<ToolResult> {
        let paths = args.get("paths").and_then(|v| v.as_str()).ok_or_else(|| {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({"param": "paths"})),
                "git_operations: missing paths parameter"
            );
            anyhow::Error::msg("Missing 'paths' parameter")
        })?;

        // Validate paths against injection patterns. Returns each
        // whitespace-separated pathspec as its own argument so the join is
        // not handed to git as a single literal path.
        let sanitized = self.sanitize_git_args(paths)?;
        if sanitized.is_empty() {
            anyhow::bail!("No paths to stage");
        }

        if let Some(refused) =
            preflight_outcome(self.preflight_add(&sanitized, working_dir).await, false)?
        {
            return Ok(refused);
        }

        let mut git_args: Vec<&str> = vec!["add", "--"];
        git_args.extend(sanitized.iter().map(String::as_str));

        let output = self.run_git_command(&git_args, working_dir).await;

        match output {
            Ok(_) => Ok(ToolResult {
                success: true,
                output: format!("Staged: {}", sanitized.join(" ")).into(),
                error: None,
            }),
            Err(e) => Ok(ToolResult {
                success: false,
                output: ToolOutput::default(),
                error: Some(format!("Add failed: {e}")),
            }),
        }
    }

    async fn git_checkout(
        &self,
        args: serde_json::Value,
        working_dir: &std::path::Path,
    ) -> anyhow::Result<ToolResult> {
        let branch = args.get("branch").and_then(|v| v.as_str()).ok_or_else(|| {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({"param": "branch"})),
                "git_operations: missing branch parameter"
            );
            anyhow::Error::msg("Missing 'branch' parameter")
        })?;

        // Sanitize branch name
        let sanitized = self.sanitize_git_args(branch)?;

        if sanitized.is_empty() || sanitized.len() > 1 {
            anyhow::bail!("Invalid branch specification");
        }

        let branch_name = &sanitized[0];

        // Block dangerous branch names and leading-dash option injection
        if branch_name.starts_with('-')
            || branch_name.contains('@')
            || branch_name.contains('^')
            || branch_name.contains('~')
        {
            anyhow::bail!("Branch name contains invalid characters");
        }

        // Resolve the exact tree `git checkout <branch_name>` materializes
        // and pin execution to it: a bare short name that collides across
        // namespaces (tag vs branch) resolves differently in `diff` than in
        // `checkout`, and checkout additionally dwims a not-found branch to
        // a unique remote-tracking branch (unless checkout.guess=false).
        // `HEAD` re-checks out the current branch and moves nothing, so it
        // passes through as-is — the same string reaches both commands.
        // A name that cannot be resolved exactly is refused, not run.
        let resolved = if branch_name == "HEAD" {
            None
        } else {
            let allow_remote_dwim = match self.read_config_bool("checkout.guess", working_dir).await
            {
                Ok(guess) => guess.unwrap_or(true),
                Err(e) => {
                    return Ok(ToolResult {
                        success: false,
                        output: ToolOutput::default(),
                        error: Some(format!("Checkout failed: {e}")),
                    });
                }
            };
            match self
                .resolve_supplied_git_reference(branch_name, working_dir, allow_remote_dwim)
                .await
            {
                Ok(resolved) => Some(resolved),
                Err(e) => {
                    ::zeroclaw_log::record!(
                        WARN,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                            .with_attrs(serde_json::json!({
                                "branch": branch_name,
                            })),
                        "git_operations: checkout reference refused before Git ran"
                    );
                    return Ok(ToolResult {
                        success: false,
                        output: ToolOutput::default(),
                        error: Some(format!("Checkout failed: {e}")),
                    });
                }
            }
        };
        // The preflight lists the pinned commit id, not the live refname,
        // so the tree that gets checked is the tree the resolution
        // selected even if the reference moves afterward.
        let listing_ref = resolved
            .as_ref()
            .map(|resolved| resolved.commit.as_str())
            .unwrap_or("HEAD");

        if let Some(refused) = preflight_outcome(
            self.preflight_checkout(branch_name, listing_ref, working_dir)
                .await,
            false,
        )? {
            return Ok(refused);
        }

        // Pinned-tree execution: the mutating command never names a live
        // reference. An existing branch is checked out DETACHED at the
        // pinned commit — the only tree Git can materialize is the one the
        // preflight listed — and attached afterward by a symbolic update
        // that rewrites no files (`attach_head_if_still_pinned`), so a
        // reference that moved or vanished between resolution and execution
        // cannot turn a denied write into a mutation followed by an error.
        // The dwim path re-checks its remote-tracking ref and creates the
        // new branch directly AT the pinned commit before checking the
        // fresh branch out. Tag and custom-ref spellings run by the pinned
        // id too, since those references can move as well.
        let mut checkout_args: Vec<String> = vec!["checkout".to_string()];
        let mut expected_branch: Option<String> = None;
        let mut detached_at: Option<String> = None;
        let mut attach_refname: Option<String> = None;
        match resolved.as_ref() {
            None => checkout_args.push("HEAD".to_string()),
            Some(ResolvedReference {
                reference: ResolvedGitReference::Branch(refname),
                commit,
            }) => {
                checkout_args.push("--no-guess".to_string());
                checkout_args.push("--detach".to_string());
                checkout_args.push(commit.clone());
                attach_refname = Some(refname.clone());
                expected_branch = Some(short_branch_name(refname).to_string());
            }
            Some(ResolvedReference {
                reference: ResolvedGitReference::Commit(refname),
                commit,
            }) => {
                checkout_args.push(commit.clone());
                detached_at = Some(refname.clone());
            }
            Some(ResolvedReference {
                reference:
                    ResolvedGitReference::RemoteTrack {
                        refname,
                        new_branch,
                    },
                commit,
            }) => {
                if let Err(message) = self
                    .materialize_dwim_branch_at_pinned(
                        refname,
                        new_branch,
                        commit,
                        working_dir,
                        "Checkout",
                    )
                    .await
                {
                    return Ok(ToolResult {
                        success: false,
                        output: ToolOutput::default(),
                        error: Some(message),
                    });
                }
                // Write the pinned tree detached, then attach the branch
                // just created there: the local name is mutable, so naming
                // it to Git would materialize whatever it points at by then.
                checkout_args.push("--no-guess".to_string());
                checkout_args.push("--detach".to_string());
                checkout_args.push(commit.clone());
                attach_refname = Some(format!("refs/heads/{new_branch}"));
                expected_branch = Some(new_branch.clone());
            }
        }
        let checkout_args: Vec<&str> = checkout_args.iter().map(String::as_str).collect();
        let output = self.run_git_command(&checkout_args, working_dir).await;

        match output {
            Ok(_) => {
                if let Some(refname) = &attach_refname
                    && let Err(e) = self
                        .attach_head_if_still_pinned(
                            refname,
                            resolved
                                .as_ref()
                                .map(|r| r.commit.as_str())
                                .unwrap_or_default(),
                            working_dir,
                        )
                        .await
                {
                    ::zeroclaw_log::record!(
                        WARN,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                            .with_attrs(serde_json::json!({
                                "branch": branch_name,
                            })),
                        "git_operations: checkout result did not match the resolved reference"
                    );
                    return Ok(ToolResult {
                        success: false,
                        output: ToolOutput::default(),
                        error: Some(format!("Checkout verification failed: {e}")),
                    });
                }
                let expected = expected_branch.as_deref();
                if let Err(e) = self
                    .verify_checkout_result(&resolved, expected, working_dir)
                    .await
                {
                    ::zeroclaw_log::record!(
                        WARN,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                            .with_attrs(serde_json::json!({
                                "branch": branch_name,
                            })),
                        "git_operations: checkout result did not match the resolved reference"
                    );
                    return Ok(ToolResult {
                        success: false,
                        output: ToolOutput::default(),
                        error: Some(format!("Checkout verification failed: {e}")),
                    });
                }
                let message = if let Some(branch) = &expected_branch {
                    format!("Switched to branch: {branch}")
                } else if let Some(reference) = &detached_at {
                    format!("Detached HEAD at: {reference}")
                } else {
                    format!("Switched to branch: {branch_name}")
                };
                Ok(ToolResult {
                    success: true,
                    output: message.into(),
                    error: None,
                })
            }
            Err(e) => Ok(ToolResult {
                success: false,
                output: ToolOutput::default(),
                error: Some(format!("Checkout failed: {e}")),
            }),
        }
    }

    async fn git_stash(
        &self,
        args: serde_json::Value,
        working_dir: &std::path::Path,
    ) -> anyhow::Result<ToolResult> {
        let action = args
            .get("action")
            .and_then(|v| v.as_str())
            .unwrap_or("push");

        let output = match action {
            "push" | "save" => {
                let message = args
                    .get("message")
                    .and_then(|v| v.as_str())
                    .unwrap_or("auto-stash")
                    .to_string();
                let keep_index = args
                    .get("keep_index")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let include_untracked = args
                    .get("include_untracked")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                // A non-string `paths` (e.g. a JSON array) must not fall
                // through to an unscoped `git stash push`, which would stash
                // the whole working tree instead of the requested paths.
                let paths_raw = match args.get("paths") {
                    None | Some(serde_json::Value::Null) => String::new(),
                    Some(serde_json::Value::String(s)) => s.trim().to_string(),
                    Some(other) => anyhow::bail!(
                        "'paths' must be a space-separated string of paths, got: {other}"
                    ),
                };
                // Sanitize once so the preflight checks exactly the pathspec
                // that execution passes to Git.
                let pathspec = self.sanitize_git_args(&paths_raw)?;
                // `stash push` reverts tracked modifications (and removes
                // untracked files with `-u`), so its mutation set is checked
                // against `deny_write` first, like `checkout`.
                if let Some(refused) = preflight_outcome(
                    self.preflight_stash(
                        action,
                        include_untracked,
                        keep_index,
                        &pathspec,
                        working_dir,
                    )
                    .await,
                    false,
                )? {
                    return Ok(refused);
                }
                let mut cmd: Vec<String> =
                    vec!["stash".into(), "push".into(), "-m".into(), message];
                if keep_index {
                    cmd.push("-k".into());
                }
                if include_untracked {
                    cmd.push("-u".into());
                }
                if !pathspec.is_empty() {
                    cmd.push("--".into());
                    cmd.extend(pathspec);
                }
                let cmd_refs: Vec<&str> = cmd.iter().map(String::as_str).collect();
                self.run_git_command(&cmd_refs, working_dir).await
            }
            "pop" => {
                // Pin the entry once: the preflight lists this commit id and
                // `apply` restores it, untracked half included. A bare
                // `stash pop` would select `stash@{0}` again, which another
                // Git process can replace between the check and the write.
                // The entry is not dropped afterwards: Git removes stash
                // entries only by position, and the position of the applied
                // entry can change between any lookup and the drop, which
                // would delete someone else's saved work. The result names
                // the retained entry so the caller can drop it.
                let stash_commit = match self
                    .run_git_read_command(
                        &[
                            "--no-optional-locks",
                            "rev-parse",
                            "--verify",
                            "--quiet",
                            "refs/stash^{commit}",
                        ],
                        working_dir,
                    )
                    .await
                {
                    Ok(id) => id.trim().to_string(),
                    Err(_) => {
                        return Ok(ToolResult {
                            success: false,
                            output: ToolOutput::default(),
                            error: Some(crate::i18n::get_required_tool_string(
                                "tool-git-operations-error-stash-empty",
                            )),
                        });
                    }
                };
                if let Some(refused) = preflight_outcome(
                    self.preflight_stash_pop(&stash_commit, working_dir).await,
                    false,
                )? {
                    return Ok(refused);
                }
                self.run_git_command(&["stash", "apply", &stash_commit], working_dir)
                    .await
                    .map(|output| {
                        format!(
                            "{output}{}",
                            crate::i18n::get_required_tool_string_with_args(
                                "tool-git-operations-note-stash-kept",
                                &[("commit", stash_commit.as_str())],
                            )
                        )
                    })
            }
            "list" => {
                self.run_git_read_command(&["--no-optional-locks", "stash", "list"], working_dir)
                    .await
            }
            "drop" => {
                // Only default to stash@{0} when `index` is absent; a value
                // like "2" or -1 must not silently drop the newest stash.
                let index_raw = match args.get("index") {
                    None | Some(serde_json::Value::Null) => 0,
                    Some(v) => v.as_u64().ok_or_else(|| {
                        anyhow::Error::msg(format!(
                            "stash index must be a non-negative integer, got: {v}"
                        ))
                    })?,
                };
                let index = i32::try_from(index_raw).map_err(|_| {
                    ::zeroclaw_log::record!(
                        WARN,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                            .with_attrs(::serde_json::json!({"index": index_raw})),
                        "git_operations: stash index too large"
                    );
                    anyhow::Error::msg(format!("stash index too large: {index_raw}"))
                })?;
                self.run_git_command(
                    &["stash", "drop", &format!("stash@{{{index}}}")],
                    working_dir,
                )
                .await
            }
            _ => anyhow::bail!("Unknown stash action: {action}. Use: push, pop, list, drop"),
        };

        match output {
            Ok(out) => Ok(ToolResult {
                success: true,
                output: out.into(),
                error: None,
            }),
            Err(e) => Ok(ToolResult {
                success: false,
                output: ToolOutput::default(),
                error: Some(format!("Stash {action} failed: {e}")),
            }),
        }
    }

    fn authorized_worktree_list_path(&self, raw_path: &str) -> Option<PathBuf> {
        let Ok(path) = self.resolve_working_dir(Some(raw_path), false) else {
            return None;
        };
        let roots = self.security.approved_read_roots(&path);
        if matches!(
            self.has_repository_within_authorized_roots(&path, &roots, false),
            RepositoryAuthorization::Authorized(_)
        ) {
            Some(clean_verbatim_path(&path))
        } else {
            None
        }
    }

    fn parse_worktree_list(&self, output: &str, active_worktree: &Path) -> serde_json::Value {
        let mut worktrees = Vec::new();
        let mut current_path = String::new();
        let mut current_branch = String::new();
        let mut current_head = String::new();
        let mut is_detached = false;
        for line in output.lines() {
            if line.is_empty() {
                if !current_path.is_empty()
                    && let Some(authorized_path) = self.authorized_worktree_list_path(&current_path)
                {
                    worktrees.push((
                        authorized_path.to_string_lossy().into_owned(),
                        std::mem::take(&mut current_branch),
                        std::mem::take(&mut current_head),
                        is_detached,
                    ));
                }
                current_path.clear();
                current_branch.clear();
                current_head.clear();
                is_detached = false;
            } else if let Some(path) = line.strip_prefix("worktree ") {
                current_path = path.to_string();
            } else if let Some(head) = line.strip_prefix("HEAD ") {
                current_head = head.to_string();
            } else if let Some(branch) = line.strip_prefix("branch ") {
                current_branch = branch.trim_start_matches("refs/heads/").to_string();
            } else if line == "detached" {
                is_detached = true;
            }
        }
        if !current_path.is_empty()
            && let Some(authorized_path) = self.authorized_worktree_list_path(&current_path)
        {
            worktrees.push((
                authorized_path.to_string_lossy().into_owned(),
                current_branch,
                current_head,
                is_detached,
            ));
        }
        let active_worktree = active_worktree
            .canonicalize()
            .unwrap_or_else(|_| active_worktree.to_path_buf());
        let active_worktree = clean_verbatim_path(&active_worktree);
        let active_index = worktrees
            .iter()
            .enumerate()
            .filter(|(_, (path, ..))| active_worktree.starts_with(Path::new(path)))
            .max_by_key(|(_, (path, ..))| Path::new(path).components().count())
            .map(|(index, _)| index);
        json!({
            "worktrees": worktrees.into_iter().enumerate().map(|(index, (path, branch, head, detached))| json!({
                "path": path,
                "branch": if detached { "HEAD" } else { &branch },
                "head": head,
                "detached": detached,
                "active": active_index == Some(index),
            })).collect::<Vec<_>>(),
        })
    }

    async fn git_worktree(
        &self,
        args: serde_json::Value,
        working_dir: &Path,
    ) -> anyhow::Result<ToolResult> {
        let subcommand = args
            .get("subcommand")
            .and_then(|value| value.as_str())
            .ok_or_else(|| {
                anyhow::Error::msg("Missing 'subcommand' parameter. Use: list, add, remove, prune")
            })?;

        match subcommand {
            "list" => {
                let output = self
                    .run_git_read_command(
                        &["--no-optional-locks", "worktree", "list", "--porcelain"],
                        working_dir,
                    )
                    .await?;
                Ok(ToolResult {
                    success: true,
                    output: serde_json::to_string_pretty(
                        &self.parse_worktree_list(&output, working_dir),
                    )
                    .unwrap_or_default()
                    .into(),
                    error: None,
                })
            }
            "add" => {
                let raw_path = args
                    .get("worktree_path")
                    .and_then(|value| value.as_str())
                    .ok_or_else(|| {
                        anyhow::Error::msg("Missing 'worktree_path' parameter for worktree add")
                    })?;
                self.sanitize_git_args(raw_path)?;
                let worktree_path = self.ensure_worktree_add_target_allowed(raw_path)?;
                // Only Git's arguments and messages use this spelling. Policy
                // checks need `worktree_path`: on Windows the approved roots
                // are canonical `\\?\C:\...` paths, which this one is not under.
                let git_worktree_path = Self::git_worktree_path(&worktree_path);
                let git_worktree_path = git_worktree_path.to_str().ok_or_else(|| {
                    anyhow::Error::msg("Worktree path must be valid UTF-8 for git execution")
                })?;
                let branch = args
                    .get("branch")
                    .and_then(|value| value.as_str())
                    .unwrap_or_default();
                // Resolve the exact tree this add materializes BEFORE
                // anything runs — the omitted-branch dwim (basename branch,
                // `worktree.guessRemote` remote match, or HEAD) or the
                // supplied reference (branch-first, then other resolvable
                // refs which detach, then the unique-remote dwim) — and pin
                // execution to the resolution: the preflight lists the
                // pinned commit id, the command below receives the
                // attachment-correct spelling, and the post-exec
                // verification demands the pinned id, so the checked tree
                // is the tree that gets written.
                let resolved = if branch.is_empty() {
                    self.resolve_worktree_omitted_reference(&worktree_path, working_dir)
                        .await?
                } else {
                    let sanitized_branch = self.sanitize_git_args(branch)?;
                    if sanitized_branch.len() != 1 || sanitized_branch[0].starts_with('-') {
                        anyhow::bail!("Invalid branch specification for worktree add");
                    }
                    Some(
                        self.resolve_supplied_git_reference(branch, working_dir, true)
                            .await?,
                    )
                };
                // The omitted-reference create-from-HEAD case pins HEAD
                // here, once: the preflight lists this id and `-b` receives
                // it, so a commit landing on the current worktree between
                // the two cannot substitute a tree the preflight never saw.
                let pinned_head = if resolved.is_none() {
                    Some(
                        self.run_git_read_command(
                            &[
                                "--no-optional-locks",
                                "rev-parse",
                                "--verify",
                                "HEAD^{commit}",
                            ],
                            working_dir,
                        )
                        .await?
                        .trim()
                        .to_string(),
                    )
                } else {
                    None
                };
                // The preflight lists the pinned commit id, not the live
                // refname, so the tree that gets checked is the tree the
                // resolution selected even if the reference moves afterward.
                let listing_ref = resolved
                    .as_ref()
                    .map(|resolved| resolved.commit.as_str())
                    .or(pinned_head.as_deref())
                    .unwrap_or_default();
                if let Some(refused) = preflight_outcome(
                    self.preflight_worktree_add(&worktree_path, listing_ref, working_dir)
                        .await,
                    true,
                )? {
                    return Ok(refused);
                }
                // Options precede `--`; what follows is tool-built. Like the
                // checkout counterpart, execution materializes the PINNED
                // commit and never names a live reference: an existing
                // branch is added DETACHED at the pinned id and attached
                // afterward by a symbolic update that rewrites no files;
                // the dwim path creates its branch directly at the pinned
                // commit; the omitted-reference create-from-HEAD case pins
                // HEAD itself and hands `-b` the pinned id. A reference
                // that moved or vanished between resolution and execution
                // can never substitute a tree the preflight did not list —
                // the post-exec verification below asserts attachment and
                // the pinned commit in the new worktree.
                let mut git_args: Vec<String> = vec!["worktree".to_string(), "add".to_string()];
                let positional: Option<String>;
                let mut expected_branch: Option<String> = None;
                let mut attach_refname: Option<String> = None;
                match resolved.as_ref() {
                    Some(ResolvedReference {
                        reference: ResolvedGitReference::Branch(refname),
                        commit,
                    }) => {
                        // Pinning --no-guess-remote keeps execution on this
                        // resolution even if the branch vanishes and a
                        // remote-tracking branch of the same name exists.
                        git_args.push("--no-guess-remote".to_string());
                        git_args.push("--detach".to_string());
                        positional = Some(commit.clone());
                        attach_refname = Some(refname.clone());
                        expected_branch = Some(short_branch_name(refname).to_string());
                    }
                    Some(ResolvedReference {
                        reference: ResolvedGitReference::Commit(_),
                        commit,
                    }) => {
                        positional = Some(commit.clone());
                    }
                    Some(ResolvedReference {
                        reference:
                            ResolvedGitReference::RemoteTrack {
                                refname,
                                new_branch,
                            },
                        commit,
                    }) => {
                        if let Err(message) = self
                            .materialize_dwim_branch_at_pinned(
                                refname,
                                new_branch,
                                commit,
                                working_dir,
                                "Worktree add",
                            )
                            .await
                        {
                            return Ok(ToolResult {
                                success: false,
                                output: ToolOutput::default(),
                                error: Some(message),
                            });
                        }
                        // Add the pinned tree detached, then attach the
                        // branch just created there (see the checkout
                        // counterpart): the local name is mutable.
                        git_args.push("--no-guess-remote".to_string());
                        git_args.push("--detach".to_string());
                        positional = Some(commit.clone());
                        attach_refname = Some(format!("refs/heads/{new_branch}"));
                        expected_branch = Some(new_branch.clone());
                    }
                    None => {
                        // Create the basename branch from HEAD — the id the
                        // preflight listed, so a concurrent commit on the
                        // current worktree cannot substitute a newer tree.
                        // Pinning --no-guess-remote keeps execution on this
                        // resolution even if a remote-tracking branch of
                        // the same name exists.
                        let Some(basename) = Path::new(git_worktree_path)
                            .file_name()
                            .and_then(std::ffi::OsStr::to_str)
                            .map(str::to_string)
                        else {
                            anyhow::bail!(
                                "Worktree add blocked: cannot determine the basename branch \
                                 for the omitted branch argument (path basename is not valid \
                                 UTF-8); refusing to authorize a tree that cannot be named"
                            );
                        };
                        git_args.push("--no-guess-remote".to_string());
                        git_args.push("-b".to_string());
                        git_args.push(basename.clone());
                        // `pinned_head` is always set on this arm: it is
                        // resolved above exactly when `resolved` is `None`.
                        positional = pinned_head.clone();
                        expected_branch = Some(basename);
                    }
                }
                git_args.push("--".to_string());
                git_args.push(git_worktree_path.to_string());
                if let Some(positional) = positional {
                    git_args.push(positional);
                }
                let git_args: Vec<&str> = git_args.iter().map(String::as_str).collect();
                self.run_git_command(&git_args, working_dir).await?;
                if let Some(refname) = &attach_refname
                    && let Err(e) = self
                        .attach_head_if_still_pinned(
                            refname,
                            resolved
                                .as_ref()
                                .map(|r| r.commit.as_str())
                                .unwrap_or_default(),
                            &worktree_path,
                        )
                        .await
                {
                    ::zeroclaw_log::record!(
                        WARN,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                            .with_attrs(serde_json::json!({
                                "worktree_path": git_worktree_path,
                            })),
                        "git_operations: worktree add result did not match the resolved reference"
                    );
                    return Ok(ToolResult {
                        success: false,
                        output: ToolOutput::default(),
                        error: Some(format!("Worktree add verification failed: {e}")),
                    });
                }
                if let Err(e) = self
                    .verify_checkout_result(&resolved, expected_branch.as_deref(), &worktree_path)
                    .await
                {
                    ::zeroclaw_log::record!(
                        WARN,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                            .with_attrs(serde_json::json!({
                                "worktree_path": git_worktree_path,
                            })),
                        "git_operations: worktree add result did not match the resolved reference"
                    );
                    return Ok(ToolResult {
                        success: false,
                        output: ToolOutput::default(),
                        error: Some(format!("Worktree add verification failed: {e}")),
                    });
                }
                let message = match &expected_branch {
                    Some(branch) => {
                        format!("Worktree added at: {git_worktree_path} (branch: {branch})")
                    }
                    None => format!("Worktree added at: {git_worktree_path}"),
                };
                Ok(ToolResult {
                    success: true,
                    output: message.into(),
                    error: None,
                })
            }
            "remove" => {
                let raw_path = args
                    .get("worktree_path")
                    .and_then(|value| value.as_str())
                    .ok_or_else(|| {
                        anyhow::Error::msg("Missing 'worktree_path' parameter for worktree remove")
                    })?;
                self.sanitize_git_args(raw_path)?;
                let worktree_path = self.ensure_worktree_remove_target_allowed(raw_path)?;
                let git_worktree_path = Self::git_worktree_path(&worktree_path);
                let git_worktree_path = git_worktree_path.to_str().ok_or_else(|| {
                    anyhow::Error::msg("Worktree path must be valid UTF-8 for git execution")
                })?;
                if let Some(refused) =
                    preflight_outcome(self.preflight_worktree_remove(&worktree_path).await, true)?
                {
                    return Ok(refused);
                }
                self.run_git_command(&["worktree", "remove", git_worktree_path], working_dir)
                    .await?;
                Ok(ToolResult {
                    success: true,
                    output: format!("Worktree removed: {git_worktree_path}").into(),
                    error: None,
                })
            }
            "prune" => {
                self.run_git_command(&["worktree", "prune"], working_dir)
                    .await?;
                Ok(ToolResult {
                    success: true,
                    output: "Worktree prune completed".into(),
                    error: None,
                })
            }
            _ => anyhow::bail!(
                "Unknown worktree subcommand: {subcommand}. Use: list, add, remove, prune"
            ),
        }
    }
}

#[async_trait]
impl Tool for GitOperationsTool {
    fn name(&self) -> &str {
        "git_operations"
    }

    fn description(&self) -> &str {
        "Perform structured Git operations (status, diff, log, branch, commit, add, checkout, stash, worktree). Provides parsed JSON output and integrates with security policy for autonomy controls."
    }

    fn parameters_schema(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "operation": {
                    "type": "string",
                    "enum": ["status", "diff", "log", "branch", "commit", "add", "checkout", "stash", "worktree"],
                    "description": "Git operation to perform"
                },
                "subcommand": {
                    "type": "string",
                    "enum": ["list", "add", "remove", "prune"],
                    "description": "Worktree subcommand"
                },
                "message": {
                    "type": "string",
                    "description": "Commit message (for 'commit' operation); stash message (for 'stash push', defaults to 'auto-stash')"
                },
                "paths": {
                    "type": "string",
                    "description": "Space-separated file paths. For 'add', files to stage. For 'stash push', pathspecs to scope the stash to — without this, the entire working tree is stashed."
                },
                "branch": {
                    "type": "string",
                    "description": "Branch name for the 'checkout' operation or 'worktree add' subcommand"
                },
                "worktree_path": {
                    "type": "string",
                    "description": "Filesystem path for the worktree (for 'worktree add' and 'worktree remove' subcommands). Relative paths resolve under the workspace; absolute paths must stay inside the workspace or configured allowed roots."
                },
                "files": {
                    "type": "string",
                    "description": "File or path to diff (for 'diff' operation, default: '.')"
                },
                "cached": {
                    "type": "boolean",
                    "description": "Show staged changes (for 'diff' operation)"
                },
                "limit": {
                    "type": "integer",
                    "description": "Number of log entries (for 'log' operation, default: 10)"
                },
                "action": {
                    "type": "string",
                    "enum": ["push", "pop", "list", "drop"],
                    "description": "Stash action (for 'stash' operation). 'pop' restores the latest entry and leaves it in the stash list; remove it with 'drop'."
                },
                "index": {
                    "type": "integer",
                    "description": "Stash index (for 'stash' with 'drop' action)"
                },
                "keep_index": {
                    "type": "boolean",
                    "description": "For 'stash push': preserve staged changes in the working tree after stashing — only unstaged changes go into the stash."
                },
                "include_untracked": {
                    "type": "boolean",
                    "description": "For 'stash push': also stash untracked files (-u). Without this, `git stash push` only touches tracked files."
                },
                "path": {
                    "type": "string",
                    "description": "Optional repository path authorized by the agent's workspace policy. Defaults to workspace root."
                }
            },
            "required": ["operation"]
        })
    }

    async fn execute(&self, args: serde_json::Value) -> anyhow::Result<ToolResult> {
        let operation = match args.get("operation").and_then(|v| v.as_str()) {
            Some(op) => op,
            None => {
                return Ok(ToolResult {
                    success: false,
                    output: ToolOutput::default(),
                    error: Some("Missing 'operation' parameter".into()),
                });
            }
        };

        let requires_write_access = self.requires_write_access(operation, &args);
        let path = args.get("path").and_then(|v| v.as_str());
        let working_dir = match self.resolve_working_dir(path, requires_write_access) {
            Ok(d) => d,
            Err(e) => {
                return Ok(ToolResult {
                    success: false,
                    output: ToolOutput::default(),
                    error: Some(e.to_string()),
                });
            }
        };

        // Repository discovery must not escape the root that authorized this path.
        let authorized_roots = if requires_write_access {
            self.security.approved_write_roots(&working_dir)
        } else {
            self.security.approved_read_roots(&working_dir)
        };
        let repository_authorization = self.has_repository_within_authorized_roots(
            &working_dir,
            &authorized_roots,
            requires_write_access,
        );
        let error_key = match repository_authorization {
            RepositoryAuthorization::Authorized(_) => None,
            RepositoryAuthorization::NotFound => Some("tool-git-operations-error-not-in-repo"),
            // Do not inspect beyond the authorization boundary to learn whether
            // a parent repository exists. The caller must choose a repository
            // whose metadata is reachable within the applicable grant.
            RepositoryAuthorization::DiscoveryBoundaryReached => {
                Some("tool-git-operations-error-repository-outside-authorized-roots")
            }
            RepositoryAuthorization::Denied => {
                let path_display = working_dir.display().to_string();
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({
                            "path": path_display,
                            "operation": operation,
                            "requires_write_access": requires_write_access,
                        })),
                    "git_operations: repository metadata is not authorized"
                );
                Some("tool-git-operations-error-repository-not-authorized")
            }
        };
        if let Some(error_key) = error_key {
            let path_display = working_dir.display().to_string();
            let error_msg = crate::i18n::get_required_tool_string_with_args(
                error_key,
                &[("path", &path_display)],
            );
            return Ok(ToolResult {
                success: false,
                output: ToolOutput::default(),
                error: Some(error_msg),
            });
        }

        // Check autonomy level for write operations
        if requires_write_access {
            if !self.security.can_act() {
                return Ok(ToolResult {
                    success: false,
                    output: ToolOutput::default(),
                    error: Some(
                        "Action blocked: git write operations require higher autonomy level".into(),
                    ),
                });
            }

            match self.security.autonomy {
                AutonomyLevel::ReadOnly => {
                    return Ok(ToolResult {
                        success: false,
                        output: ToolOutput::default(),
                        error: Some("Action blocked: read-only mode".into()),
                    });
                }
                AutonomyLevel::Supervised | AutonomyLevel::Full => {}
            }
        }

        // Record action for rate limiting
        if !self.security.record_action() {
            return Ok(ToolResult {
                success: false,
                output: ToolOutput::default(),
                error: Some("Action blocked: rate limit exceeded".into()),
            });
        }

        // Execute the requested operation
        match operation {
            "status" => self.git_status(args, &working_dir).await,
            "diff" => self.git_diff(args, &working_dir).await,
            "log" => self.git_log(args, &working_dir).await,
            "branch" => self.git_branch(args, &working_dir).await,
            "commit" => self.git_commit(args, &working_dir).await,
            "add" => self.git_add(args, &working_dir).await,
            "checkout" => self.git_checkout(args, &working_dir).await,
            "stash" => self.git_stash(args, &working_dir).await,
            "worktree" => self.git_worktree(args, &working_dir).await,
            _ => Ok(ToolResult {
                success: false,
                output: ToolOutput::default(),
                error: Some(format!("Unknown operation: {operation}")),
            }),
        }
    }
}

/// Split a `--porcelain=2 -z` ordinary (`1`) or renamed/copied (`2`) record
/// into its `XY` status and path. The path is the last field and may contain
/// spaces; for renames the original path is the next NUL-separated record.
fn porcelain_v2_changed_entry(line: &str) -> Option<(&str, &str)> {
    // Fields between the `XY` status and the path:
    // `1 XY sub mH mI mW hH hI path`
    // `2 XY sub mH mI mW hH hI Xscore path`
    let (rest, skip) = if let Some(rest) = line.strip_prefix("1 ") {
        (rest, 6)
    } else {
        (line.strip_prefix("2 ")?, 7)
    };
    let mut parts = rest.splitn(skip + 2, ' ');
    let staging = parts.next().filter(|s| !s.is_empty())?;
    let path = parts.nth(skip)?;
    Some((staging, path))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::io::Write;
    use tempfile::TempDir;
    use zeroclaw_config::policy::SecurityPolicy;

    #[cfg(unix)]
    struct MarkerGitCommandBoundary {
        marker: PathBuf,
    }

    #[cfg(unix)]
    impl GitCommandBoundary for MarkerGitCommandBoundary {
        fn wrap_command(&self, command: &mut std::process::Command) -> anyhow::Result<()> {
            let program = command.get_program().to_os_string();
            let args = command
                .get_args()
                .map(std::ffi::OsStr::to_os_string)
                .collect::<Vec<_>>();
            let mut replacement = std::process::Command::new(program);
            replacement
                .args(args)
                .env("ZEROCLAW_GIT_BOUNDARY_MARKER", &self.marker)
                .env("GIT_CONFIG_GLOBAL", "/must-not-survive-boundary");
            *command = replacement;
            Ok(())
        }
    }

    #[cfg(unix)]
    struct RejectingGitCommandBoundary;

    #[cfg(unix)]
    impl GitCommandBoundary for RejectingGitCommandBoundary {
        fn wrap_command(&self, _command: &mut std::process::Command) -> anyhow::Result<()> {
            anyhow::bail!("test boundary rejection")
        }
    }

    fn test_tool(dir: &std::path::Path) -> GitOperationsTool {
        let security = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Supervised,
            workspace_dir: dir.to_path_buf(),
            ..SecurityPolicy::default()
        });
        test_tool_with_security(security)
    }

    fn test_tool_with_security(security: Arc<SecurityPolicy>) -> GitOperationsTool {
        GitOperationsTool::new_with_command_boundary(security, Arc::new(DirectGitCommandBoundary))
    }

    /// Initialise a git repo for tests with commit/tag signing disabled and a
    /// fixed identity. Tests run real `git commit`; without this they inherit
    /// the developer's global `commit.gpgsign`, blocking the suite on a
    /// hardware-key tap.
    fn git_init_no_sign(dir: &std::path::Path, extra_init: &[&str]) {
        let mut init = vec!["init"];
        init.extend_from_slice(extra_init);
        for args in [
            init.as_slice(),
            &["config", "user.email", "test@test.com"],
            &["config", "user.name", "Test"],
            &["config", "commit.gpgsign", "false"],
            &["config", "tag.gpgsign", "false"],
        ] {
            std::process::Command::new("git")
                .args(args)
                .current_dir(dir)
                .output()
                .unwrap();
        }
    }

    fn git_config_set_path(dir: &std::path::Path, key: &str, value: &std::path::Path) {
        let output = std::process::Command::new("git")
            .args(["config", key])
            .arg(value)
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "test setup must configure {key}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn test_tool_with_allowed_root(
        dir: &std::path::Path,
        allowed_root: std::path::PathBuf,
    ) -> GitOperationsTool {
        test_tool_with_allowed_roots(dir, vec![allowed_root])
    }

    fn test_tool_with_allowed_roots(
        dir: &std::path::Path,
        allowed_roots: Vec<std::path::PathBuf>,
    ) -> GitOperationsTool {
        let security = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Supervised,
            workspace_dir: dir.to_path_buf(),
            allowed_roots,
            ..SecurityPolicy::default()
        });
        test_tool_with_security(security)
    }

    fn test_tool_with_read_only_root(
        dir: &std::path::Path,
        read_only_root: std::path::PathBuf,
    ) -> GitOperationsTool {
        let security = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Supervised,
            workspace_dir: dir.to_path_buf(),
            allowed_roots_read_only: vec![read_only_root],
            ..SecurityPolicy::default()
        });
        test_tool_with_security(security)
    }

    fn test_tool_with_allowed_and_read_only_roots(
        dir: &std::path::Path,
        allowed_root: std::path::PathBuf,
        read_only_root: std::path::PathBuf,
    ) -> GitOperationsTool {
        let security = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Supervised,
            workspace_dir: dir.to_path_buf(),
            allowed_roots: vec![allowed_root],
            allowed_roots_read_only: vec![read_only_root],
            ..SecurityPolicy::default()
        });
        test_tool_with_security(security)
    }

    fn test_tool_with_write_only_root(
        dir: &std::path::Path,
        write_only_root: std::path::PathBuf,
    ) -> GitOperationsTool {
        let security = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Supervised,
            workspace_dir: dir.to_path_buf(),
            allowed_roots_write_only: vec![write_only_root],
            ..SecurityPolicy::default()
        });
        test_tool_with_security(security)
    }

    #[test]
    fn sanitize_git_blocks_injection() {
        let tmp = TempDir::new().unwrap();
        let tool = test_tool(tmp.path());

        // Should block dangerous arguments
        assert!(tool.sanitize_git_args("--exec=rm -rf /").is_err());
        assert!(tool.sanitize_git_args("$(echo pwned)").is_err());
        assert!(tool.sanitize_git_args("`malicious`").is_err());
        assert!(tool.sanitize_git_args("arg | cat").is_err());
        assert!(tool.sanitize_git_args("arg; rm file").is_err());
    }

    #[test]
    fn sanitize_git_blocks_pager_editor_injection() {
        let tmp = TempDir::new().unwrap();
        let tool = test_tool(tmp.path());

        assert!(tool.sanitize_git_args("--pager=less").is_err());
        assert!(tool.sanitize_git_args("--editor=vim").is_err());
    }

    #[test]
    fn sanitize_git_blocks_config_injection() {
        let tmp = TempDir::new().unwrap();
        let tool = test_tool(tmp.path());

        // Exact `-c` flag (config injection)
        assert!(tool.sanitize_git_args("-c core.sshCommand=evil").is_err());
        assert!(tool.sanitize_git_args("-c=core.pager=less").is_err());
    }

    #[test]
    fn worktree_targets_reject_paths_outside_authorized_roots() {
        let workspace = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        let tool = test_tool(workspace.path());

        assert!(
            tool.ensure_worktree_add_target_allowed(
                outside.path().join("new-worktree").to_str().unwrap()
            )
            .is_err()
        );

        let existing = outside.path().join("old-worktree");
        std::fs::create_dir(&existing).unwrap();
        assert!(
            tool.ensure_worktree_remove_target_allowed(existing.to_str().unwrap())
                .is_err()
        );
    }

    #[test]
    fn git_commands_clear_ambient_repository_overrides() {
        let tmp = TempDir::new().unwrap();
        let tool = test_tool(tmp.path());
        let mut command = std::process::Command::new("git");
        command
            .env("GIT_DIR", "/outside/repository")
            .env("GIT_COMMON_DIR", "/outside/common")
            .env("GIT_CONFIG_COUNT", "1")
            .env("GIT_EXEC_PATH", "/outside/git-exec")
            .env("GIT_CONFIG", "/outside/git-config")
            .env("git_dir", "/outside/case-variant-repository");

        let resolved_tmp = tmp.path().canonicalize().unwrap();
        tool.configure_git_environment(&mut command, &resolved_tmp, false)
            .unwrap();

        for name in [
            "GIT_DIR",
            "GIT_COMMON_DIR",
            "GIT_CONFIG_COUNT",
            "GIT_EXEC_PATH",
            "GIT_CONFIG",
            "git_dir",
        ] {
            assert!(
                !command.get_envs().any(|(key, _)| key == name),
                "{name} must not reach Git"
            );
        }
        assert!(
            command
                .get_envs()
                .any(|(key, value)| key == "GIT_TERMINAL_PROMPT" && value == Some("0".as_ref())),
            "Git must remain non-interactive"
        );
        assert!(
            command
                .get_envs()
                .any(|(key, value)| key == "GIT_ALLOW_PROTOCOL" && value == Some("".as_ref())),
            "read commands must prohibit all Git transports"
        );
        assert!(
            command
                .get_envs()
                .any(|(key, value)| key == "GIT_NO_LAZY_FETCH" && value == Some("1".as_ref())),
            "read commands must disable implicit promisor-object fetches"
        );

        let mut write_command = std::process::Command::new("git");
        tool.configure_git_environment(&mut write_command, &resolved_tmp, true)
            .unwrap();
        for name in ["GIT_ALLOW_PROTOCOL", "GIT_NO_LAZY_FETCH"] {
            assert!(
                !write_command.get_envs().any(|(key, _)| key == name),
                "write commands must not inherit the read-only transport guard: {name}"
            );
        }
    }

    #[test]
    fn git_base_environment_preserves_system_config() {
        let mut command = std::process::Command::new("git");
        GitOperationsTool::configure_git_base_environment(&mut command);

        assert!(
            !command
                .get_envs()
                .any(|(name, _)| name == std::ffi::OsStr::new("GIT_CONFIG_NOSYSTEM")),
            "ordinary Git commands must retain system configuration"
        );
    }

    #[test]
    fn git_read_commands_disable_mailmap_with_raw_author_placeholders() {
        assert!(
            READ_GIT_CONFIG_OVERRIDES
                .windows(2)
                .any(|args| args == ["-c", "log.mailmap=false"]),
            "read commands must disable Git mailmap initialization"
        );
        assert!(
            GIT_LOG_FORMAT.contains("%an") && GIT_LOG_FORMAT.contains("%ae"),
            "git log must render raw author identity fields"
        );
        assert!(
            !["%aN", "%aE", "%aL"]
                .iter()
                .any(|placeholder| GIT_LOG_FORMAT.contains(placeholder)),
            "git log must not render mailmap-aware author identity fields"
        );
    }

    #[tokio::test]
    async fn git_operations_bind_core_worktree_to_authorized_repository() {
        let repository = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        bootstrap_repo(repository.path(), &["tracked.txt"]).await;
        std::fs::write(repository.path().join("tracked.txt"), "authorized change").unwrap();
        std::fs::write(outside.path().join("outside.txt"), "outside change").unwrap();

        let configured = std::process::Command::new("git")
            .args([
                "config",
                "core.worktree",
                outside.path().to_str().expect("temporary path is UTF-8"),
            ])
            .current_dir(repository.path())
            .status()
            .unwrap();
        assert!(configured.success(), "failed to configure core.worktree");

        let tool = test_tool(repository.path());
        let status = tool.execute(json!({"operation": "status"})).await.unwrap();
        assert!(status.success, "status failed: {status:?}");
        assert!(
            status.output.to_string().contains("\"clean\": false"),
            "status must observe the changed authorized repository: {status:?}"
        );
        assert!(
            !status.output.to_string().contains("outside.txt"),
            "status must not expose the configured outside worktree: {status:?}"
        );

        let diff = tool.execute(json!({"operation": "diff"})).await.unwrap();
        assert!(diff.success, "diff failed: {diff:?}");
        assert!(
            diff.output.to_string().contains("authorized change"),
            "diff must remain bound to the authorized repository: {diff:?}"
        );
        assert!(
            !diff.output.to_string().contains("outside change"),
            "diff must not expose the configured outside worktree: {diff:?}"
        );

        let added = tool
            .execute(json!({"operation": "add", "paths": "tracked.txt"}))
            .await
            .unwrap();
        assert!(added.success, "add failed: {added:?}");
        let staged = std::process::Command::new("git")
            .args(["diff", "--cached", "--name-only"])
            .current_dir(repository.path())
            .output()
            .unwrap();
        assert!(
            String::from_utf8_lossy(&staged.stdout).contains("tracked.txt"),
            "add must stage only in the authorized repository"
        );
        assert!(
            std::fs::read_to_string(outside.path().join("outside.txt")).unwrap()
                == "outside change",
            "outside working tree contents must remain unchanged"
        );
    }

    #[cfg(unix)]
    #[test]
    fn git_worktree_argument_preserves_non_unicode_path_bytes() {
        use std::os::unix::ffi::{OsStrExt, OsStringExt};

        let repository = PathBuf::from(std::ffi::OsString::from_vec(
            b"/tmp/repository-\xff".to_vec(),
        ));
        let git_dir = PathBuf::from(std::ffi::OsString::from_vec(b"/tmp/git-dir-\xff".to_vec()));
        let mut command = std::process::Command::new("git");
        GitOperationsTool::bind_git_worktree(&mut command, &repository, &git_dir);
        let args = command.get_args().collect::<Vec<_>>();

        assert_eq!(args[0], "--git-dir");
        assert_eq!(args[1].as_bytes(), git_dir.as_os_str().as_bytes());
        assert_eq!(args[2], "--work-tree");
        assert_eq!(args[3].as_bytes(), repository.as_os_str().as_bytes());
    }

    #[cfg(windows)]
    #[test]
    fn git_worktree_arguments_clean_windows_verbatim_prefixes() {
        let repository = PathBuf::from(r"\\?\C:\repository");
        let git_dir = PathBuf::from(r"\\?\C:\repository\.git");
        let mut command = std::process::Command::new("git");
        GitOperationsTool::bind_git_worktree(&mut command, &repository, &git_dir);
        let args = command.get_args().collect::<Vec<_>>();

        assert_eq!(args[1], r"C:\repository\.git");
        assert_eq!(args[3], r"C:\repository");
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn git_operations_status_accepts_a_canonical_windows_working_directory() {
        let repository = TempDir::new().unwrap();
        bootstrap_repo(repository.path(), &[]).await;
        let canonical = repository.path().canonicalize().unwrap();
        assert!(
            canonical.to_string_lossy().starts_with(r"\\?\"),
            "Windows canonical paths must exercise the verbatim-prefix path"
        );

        let status = test_tool(repository.path())
            .execute(json!({"operation": "status", "path": &canonical}))
            .await
            .unwrap();
        assert!(
            status.success,
            "status must start Git from a cleaned canonical directory: {status:?}"
        );
    }

    #[test]
    fn sanitize_git_blocks_no_verify() {
        let tmp = TempDir::new().unwrap();
        let tool = test_tool(tmp.path());

        assert!(tool.sanitize_git_args("--no-verify").is_err());
    }

    #[test]
    fn sanitize_git_blocks_redirect_in_args() {
        let tmp = TempDir::new().unwrap();
        let tool = test_tool(tmp.path());

        assert!(tool.sanitize_git_args("file.txt > /tmp/out").is_err());
    }

    #[test]
    fn sanitize_git_cached_not_blocked() {
        let tmp = TempDir::new().unwrap();
        let tool = test_tool(tmp.path());

        // --cached must NOT be blocked by the `-c` check
        assert!(tool.sanitize_git_args("--cached").is_ok());
        // Other safe flags starting with -c prefix
        assert!(tool.sanitize_git_args("-cached").is_ok());
    }

    #[test]
    fn sanitize_git_allows_safe() {
        let tmp = TempDir::new().unwrap();
        let tool = test_tool(tmp.path());

        // Should allow safe arguments
        assert!(tool.sanitize_git_args("main").is_ok());
        assert!(tool.sanitize_git_args("feature/test-branch").is_ok());
        assert!(tool.sanitize_git_args("--cached").is_ok());
        assert!(tool.sanitize_git_args("src/main.rs").is_ok());
        assert!(tool.sanitize_git_args(".").is_ok());
    }

    #[test]
    fn requires_write_detection() {
        let tmp = TempDir::new().unwrap();
        let tool = test_tool(tmp.path());

        assert!(tool.requires_write_access("commit", &json!({})));
        assert!(tool.requires_write_access("add", &json!({})));
        assert!(tool.requires_write_access("checkout", &json!({})));
        assert!(tool.requires_write_access("stash", &json!({})));
        assert!(tool.requires_write_access("stash", &json!({"action": "push"})));
        assert!(tool.requires_write_access("worktree", &json!({"subcommand": "add"})));
        assert!(tool.requires_write_access("worktree", &json!({"subcommand": "remove"})));
        assert!(tool.requires_write_access("worktree", &json!({"subcommand": "prune"})));

        assert!(!tool.requires_write_access("status", &json!({})));
        assert!(!tool.requires_write_access("diff", &json!({})));
        assert!(!tool.requires_write_access("log", &json!({})));
        assert!(!tool.requires_write_access("branch", &json!({})));
        assert!(!tool.requires_write_access("stash", &json!({"action": "list"})));
        assert!(!tool.requires_write_access("worktree", &json!({"subcommand": "list"})));
        assert!(!tool.requires_write_access("status", &json!({"subcommand": "add"})));
    }

    #[tokio::test]
    async fn git_operations_preserve_authorized_linked_worktree_lifecycle() {
        let tmp = TempDir::new().unwrap();
        bootstrap_repo(tmp.path(), &[]).await;
        let tool = test_tool(tmp.path());

        let schema = tool.parameters_schema();
        assert!(
            schema["properties"]["operation"]["enum"]
                .as_array()
                .is_some_and(|operations| operations.iter().any(|value| value == "worktree")),
            "the public Git operation schema must advertise worktree"
        );

        let linked_worktree = tmp.path().join("linked-worktree");
        let created_branch = std::process::Command::new("git")
            .args(["branch", "linked-worktree-branch"])
            .current_dir(tmp.path())
            .status()
            .unwrap();
        assert!(
            created_branch.success(),
            "test setup must create an unused worktree branch"
        );
        let added = tool
            .execute(json!({
                "operation": "worktree",
                "subcommand": "add",
                "worktree_path": &linked_worktree,
                "branch": "linked-worktree-branch",
            }))
            .await
            .unwrap();
        assert!(added.success, "worktree add failed: {added:?}");
        assert!(linked_worktree.join(".git").is_file());

        let option_like_path = tmp.path().join("option-like-worktree");
        let option_like_branch = tool
            .execute(json!({
                "operation": "worktree",
                "subcommand": "add",
                "worktree_path": &option_like_path,
                "branch": "--detach",
            }))
            .await;
        assert!(
            option_like_branch.is_err(),
            "an option-like branch must not be interpreted as a worktree option: {option_like_branch:?}"
        );
        assert!(
            !option_like_path.exists(),
            "an option-like branch must not create a worktree"
        );

        let listed = tool
            .execute(json!({"operation": "worktree", "subcommand": "list"}))
            .await
            .unwrap();
        assert!(listed.success, "worktree list failed: {listed:?}");
        let worktrees: serde_json::Value = serde_json::from_str(&listed.output).unwrap();
        let linked_worktree_path = clean_verbatim_path(&linked_worktree.canonicalize().unwrap())
            .to_string_lossy()
            .into_owned();
        assert!(
            worktrees["worktrees"]
                .as_array()
                .is_some_and(|entries| entries
                    .iter()
                    .any(|entry| entry["path"] == linked_worktree_path)),
            "worktree list must include the authorized linked worktree: {listed:?}"
        );

        let status = tool
            .execute(json!({"operation": "status", "path": &linked_worktree}))
            .await
            .unwrap();
        assert!(status.success, "linked worktree status failed: {status:?}");

        let pruned = tool
            .execute(json!({"operation": "worktree", "subcommand": "prune"}))
            .await
            .unwrap();
        assert!(pruned.success, "worktree prune failed: {pruned:?}");

        let removed = tool
            .execute(json!({
                "operation": "worktree",
                "subcommand": "remove",
                "worktree_path": &linked_worktree,
            }))
            .await
            .unwrap();
        assert!(removed.success, "worktree remove failed: {removed:?}");
        assert!(
            !linked_worktree.exists(),
            "worktree remove must remove the linked worktree"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn git_write_operations_run_repository_hooks_inside_the_injected_boundary() {
        let repository = TempDir::new().unwrap();
        bootstrap_repo(repository.path(), &[]).await;
        let marker = repository.path().join("boundary-marker");
        let hook = repository.path().join(".git/hooks/post-checkout");
        // Git metadata authorization rejects hook symlinks, so copy the
        // checked-in fixture from a child process.
        let copied = std::process::Command::new("/bin/sh")
            .args(["-c", r#"cp "$1" "$2" && chmod 755 "$2""#, "sh"])
            .arg(
                std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("tests/fixtures/git-boundary-hook.sh"),
            )
            .arg(&hook)
            .status()
            .unwrap();
        assert!(copied.success(), "copy git boundary hook fixture");
        let branch = "boundary-worktree";
        let status = std::process::Command::new("git")
            .args(["branch", branch])
            .current_dir(repository.path())
            .status()
            .unwrap();
        assert!(status.success(), "test setup must create a worktree branch");

        let security = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Supervised,
            workspace_dir: repository.path().to_path_buf(),
            ..SecurityPolicy::default()
        });
        let tool = GitOperationsTool::new_with_command_boundary(
            security,
            Arc::new(MarkerGitCommandBoundary {
                marker: marker.clone(),
            }),
        );
        let worktree = repository.path().join("boundary-worktree");
        let result = tool
            .execute(json!({
                "operation": "worktree",
                "subcommand": "add",
                "worktree_path": &worktree,
                "branch": branch,
            }))
            .await
            .unwrap();

        assert!(result.success, "worktree add failed: {result:?}");
        let canonical_worktree = worktree.canonicalize().unwrap();
        assert_eq!(
            std::fs::read_to_string(&marker).unwrap(),
            format!("0|cat|unset|{}", canonical_worktree.display(),),
            "a replacing boundary must preserve the Git environment, cwd, and its non-Git marker"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn git_write_operations_fail_closed_when_the_command_boundary_rejects_execution() {
        let repository = TempDir::new().unwrap();
        bootstrap_repo(repository.path(), &[]).await;
        let branch = "rejected-boundary-worktree";
        let status = std::process::Command::new("git")
            .args(["branch", branch])
            .current_dir(repository.path())
            .status()
            .unwrap();
        assert!(status.success(), "test setup must create a worktree branch");
        let security = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Supervised,
            workspace_dir: repository.path().to_path_buf(),
            ..SecurityPolicy::default()
        });
        let tool = GitOperationsTool::new_with_command_boundary(
            security,
            Arc::new(RejectingGitCommandBoundary),
        );
        let worktree = repository.path().join("rejected-boundary-worktree");
        let error = tool
            .execute(json!({
                "operation": "worktree",
                "subcommand": "add",
                "worktree_path": &worktree,
                "branch": branch,
            }))
            .await
            .unwrap_err();

        assert!(
            format!("{error}").contains("test boundary rejection"),
            "the boundary rejection must remain actionable in normal user-facing rendering: {error}"
        );
        assert!(
            !worktree.exists(),
            "the rejected boundary must not create a worktree"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn git_write_operations_require_an_injected_execution_boundary() {
        let repository = TempDir::new().unwrap();
        bootstrap_repo(repository.path(), &[]).await;
        let branch = "unconfigured-boundary-worktree";
        let status = std::process::Command::new("git")
            .args(["branch", branch])
            .current_dir(repository.path())
            .status()
            .unwrap();
        assert!(status.success(), "test setup must create a worktree branch");
        let security = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Supervised,
            workspace_dir: repository.path().to_path_buf(),
            ..SecurityPolicy::default()
        });
        let tool = GitOperationsTool::new(security);
        let worktree = repository.path().join("unconfigured-boundary-worktree");
        let error = tool
            .execute(json!({
                "operation": "worktree",
                "subcommand": "add",
                "worktree_path": &worktree,
                "branch": branch,
            }))
            .await
            .unwrap_err();

        assert!(
            format!("{error:#}").contains("require a configured execution boundary"),
            "an unconfigured constructor must fail closed: {error:#}"
        );
        assert!(
            !worktree.exists(),
            "an unconfigured constructor must not create a worktree"
        );
    }

    #[tokio::test]
    async fn git_operations_preserve_linked_worktree_lifecycle_across_authorized_roots() {
        let workspace = TempDir::new().unwrap();
        let allowed_root = TempDir::new().unwrap();
        bootstrap_repo(workspace.path(), &[]).await;
        let tool = test_tool_with_allowed_root(workspace.path(), allowed_root.path().to_path_buf());
        let linked_worktree = allowed_root.path().join("linked-worktree");

        let added = tool
            .execute(json!({
                "operation": "worktree",
                "subcommand": "add",
                "worktree_path": &linked_worktree,
            }))
            .await
            .unwrap();
        assert!(added.success, "worktree add failed: {added:?}");

        let status = tool
            .execute(json!({"operation": "status", "path": &linked_worktree}))
            .await
            .unwrap();
        assert!(
            status.success,
            "linked worktree status across authorized roots failed: {status:?}"
        );

        let removed = tool
            .execute(json!({
                "operation": "worktree",
                "subcommand": "remove",
                "worktree_path": &linked_worktree,
            }))
            .await
            .unwrap();
        assert!(removed.success, "worktree remove failed: {removed:?}");
        assert!(
            !linked_worktree.exists(),
            "worktree remove must remove the separately authorized linked worktree"
        );
    }

    #[tokio::test]
    async fn git_worktree_list_omits_sibling_worktrees_outside_the_read_grant() {
        let workspace = TempDir::new().unwrap();
        let sibling_parent = TempDir::new().unwrap();
        let allowed_root = TempDir::new().unwrap();
        bootstrap_repo(workspace.path(), &[]).await;
        let sibling = sibling_parent.path().join("sibling-worktree");
        let added = std::process::Command::new("git")
            .args(["worktree", "add", "--detach"])
            .arg(&sibling)
            .current_dir(workspace.path())
            .status()
            .unwrap();
        assert!(added.success(), "test setup must create sibling worktree");

        let authorized = allowed_root.path().join("authorized-worktree");
        let added = std::process::Command::new("git")
            .args(["branch", "authorized-worktree-branch"])
            .current_dir(workspace.path())
            .status()
            .unwrap();
        assert!(added.success(), "test setup must create an unused branch");
        let added = std::process::Command::new("git")
            .args(["worktree", "add"])
            .arg(&authorized)
            .arg("authorized-worktree-branch")
            .current_dir(workspace.path())
            .status()
            .unwrap();
        assert!(
            added.success(),
            "test setup must create authorized worktree"
        );

        let tool = test_tool_with_allowed_root(workspace.path(), allowed_root.path().to_path_buf());
        let porcelain = format!(
            "worktree {}\nHEAD workspace-head\nbranch refs/heads/master\n\nworktree {}\nHEAD sibling-head\ndetached\n\nworktree {}\nHEAD authorized-head\nbranch refs/heads/authorized-worktree-branch\n\n",
            workspace.path().display(),
            sibling.display(),
            authorized.display(),
        );
        let listed = tool.parse_worktree_list(&porcelain, workspace.path());
        let worktrees = listed["worktrees"].as_array().unwrap();
        let workspace_path = clean_verbatim_path(&workspace.path().canonicalize().unwrap());
        let sibling_path = clean_verbatim_path(&sibling.canonicalize().unwrap());
        let authorized_path = clean_verbatim_path(&authorized.canonicalize().unwrap());
        assert_eq!(
            worktrees.len(),
            2,
            "only authorized worktrees must be listed: {listed}"
        );
        assert_eq!(
            worktrees
                .iter()
                .filter(|entry| entry["active"] == true)
                .count(),
            1,
            "exactly one listed worktree must be active: {listed}"
        );
        assert!(
            worktrees
                .iter()
                .any(|entry| entry["path"] == workspace_path.to_string_lossy().as_ref()),
            "the authorized worktree must remain visible: {listed}"
        );
        let workspace_entry = worktrees
            .iter()
            .find(|entry| entry["path"] == workspace_path.to_string_lossy().as_ref())
            .expect("the workspace worktree must remain visible");
        assert_eq!(workspace_entry["active"], true);
        assert!(
            !worktrees
                .iter()
                .any(|entry| entry["path"] == sibling_path.to_string_lossy().as_ref()),
            "an unauthorized sibling worktree path must not be disclosed: {listed}"
        );
        let authorized_entry = worktrees
            .iter()
            .find(|entry| entry["path"] == authorized_path.to_string_lossy().as_ref())
            .expect("the separately authorized worktree must remain visible");
        assert_eq!(authorized_entry["branch"], "authorized-worktree-branch");
        assert_eq!(authorized_entry["head"], "authorized-head");
        assert_eq!(authorized_entry["detached"], false);
        assert_eq!(authorized_entry["active"], false);
    }

    #[tokio::test]
    async fn git_worktree_list_reads_from_configured_read_only_root() {
        let workspace = TempDir::new().unwrap();
        let read_only_root = TempDir::new().unwrap();
        bootstrap_repo(read_only_root.path(), &[]).await;
        let tool =
            test_tool_with_read_only_root(workspace.path(), read_only_root.path().to_path_buf());

        let listed = tool
            .execute(json!({
                "operation": "worktree",
                "subcommand": "list",
                "path": read_only_root.path(),
            }))
            .await
            .unwrap();
        assert!(listed.success, "read-only worktree list failed: {listed:?}");
        let worktrees: serde_json::Value = serde_json::from_str(&listed.output).unwrap();
        let read_only_worktree_path =
            clean_verbatim_path(&read_only_root.path().canonicalize().unwrap())
                .to_string_lossy()
                .into_owned();
        assert!(
            worktrees["worktrees"]
                .as_array()
                .is_some_and(|entries| entries
                    .iter()
                    .any(|entry| entry["path"] == read_only_worktree_path)),
            "the readable worktree must be listed: {listed:?}"
        );
    }

    #[tokio::test]
    async fn git_operations_discover_parent_repository_when_policy_is_unrestricted() {
        let repository = TempDir::new().unwrap();
        let workspace = repository.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        bootstrap_repo(repository.path(), &[]).await;
        let security = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Supervised,
            workspace_dir: workspace.clone(),
            workspace_only: false,
            forbidden_paths: Vec::new(),
            ..SecurityPolicy::default()
        });
        let tool = test_tool_with_security(security);

        let status = tool.execute(json!({"operation": "status"})).await.unwrap();
        assert!(
            status.success,
            "unrestricted policy must discover its parent repository: {status:?}"
        );
    }

    #[tokio::test]
    async fn git_operations_reject_forbidden_parent_repository_when_policy_is_unrestricted() {
        let repository = TempDir::new().unwrap();
        let workspace = repository.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        bootstrap_repo(repository.path(), &[]).await;
        let security = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Supervised,
            workspace_dir: workspace.clone(),
            workspace_only: false,
            forbidden_paths: vec![repository.path().display().to_string()],
            ..SecurityPolicy::default()
        });
        let tool = test_tool_with_security(security);

        let status = tool.execute(json!({"operation": "status"})).await.unwrap();
        assert!(
            !status.success,
            "unrestricted policy must still reject a forbidden parent repository: {status:?}"
        );
    }

    #[tokio::test]
    async fn git_credential_op_fails_fast_without_terminal_prompt() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/private/repo.git/info/refs"))
            .respond_with(
                ResponseTemplate::new(401)
                    .insert_header("WWW-Authenticate", "Basic realm=\"zeroclaw-test-only\""),
            )
            .expect(1)
            .mount(&server)
            .await;
        let tmp = TempDir::new().unwrap();
        // Authorize the physical workspace, including /var aliases and Windows 8.3 paths.
        let workspace = tmp.path().canonicalize().unwrap();
        git_init_no_sign(&workspace, &[]);
        let tool = test_tool(&workspace);
        let remote = format!("{}/private/repo.git", server.uri());

        // Isolate only this invocation from credential helpers, askpass,
        // proxy settings and extra headers; production must disable prompting.
        let args = [
            "-c",
            "credential.helper=",
            "-c",
            "core.askPass=",
            "-c",
            "http.proxy=",
            "-c",
            "http.extraHeader=",
            "fetch",
            &remote,
        ];
        let fetch = tool.run_git_command(&args, &workspace);
        let res = tokio::time::timeout(std::time::Duration::from_secs(10), fetch).await;
        assert!(
            res.is_ok(),
            "git fetch hung — it likely prompted for credentials on the terminal"
        );
        let error = res
            .unwrap()
            .expect_err("an unauthenticated private remote must fail");
        assert!(
            error.to_string().contains("terminal prompts disabled"),
            "the real 401 must reach Git's non-interactive credential boundary: {error}"
        );
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1);
        assert!(!requests[0].headers.contains_key("authorization"));
        server.verify().await;
    }

    #[tokio::test]
    async fn blocks_readonly_mode_for_write_ops() {
        let tmp = TempDir::new().unwrap();
        git_init_no_sign(tmp.path(), &[]);

        let security = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::ReadOnly,
            workspace_dir: tmp.path().to_path_buf(),
            ..SecurityPolicy::default()
        });
        let tool = test_tool_with_security(security);

        let result = tool
            .execute(json!({"operation": "commit", "message": "test"}))
            .await
            .unwrap();
        assert!(!result.success);
        // can_act() returns false for ReadOnly, so we get the "higher autonomy level" message
        assert!(
            result
                .error
                .as_deref()
                .unwrap_or("")
                .contains("higher autonomy")
        );
    }

    #[tokio::test]
    async fn allows_branch_listing_in_readonly_mode() {
        let tmp = TempDir::new().unwrap();
        git_init_no_sign(tmp.path(), &[]);

        let security = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::ReadOnly,
            workspace_dir: tmp.path().to_path_buf(),
            ..SecurityPolicy::default()
        });
        let tool = test_tool_with_security(security);

        for args in [json!({"operation": "branch"})] {
            let result = tool.execute(args).await.unwrap();
            assert!(
                result.success,
                "read-only Git operation must execute under ReadOnly autonomy: {result:?}"
            );
        }
    }

    #[tokio::test]
    async fn allows_readonly_ops_in_readonly_mode() {
        let tmp = TempDir::new().unwrap();
        let security = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::ReadOnly,
            workspace_dir: tmp.path().to_path_buf(),
            ..SecurityPolicy::default()
        });
        let tool = test_tool_with_security(security);

        // This will fail because there's no git repo, but it shouldn't be blocked by autonomy
        let result = tool.execute(json!({"operation": "status"})).await.unwrap();
        // The error should be about git (not about autonomy/read-only mode)
        assert!(!result.success, "Expected failure due to missing git repo");
        let error_msg = result.error.as_deref().unwrap_or("");
        assert!(
            !error_msg.contains("read-only") && !error_msg.contains("autonomy"),
            "Error should be about git, not about autonomy restrictions: {error_msg}"
        );
    }

    #[tokio::test]
    async fn rejects_missing_operation() {
        let tmp = TempDir::new().unwrap();
        let tool = test_tool(tmp.path());

        let result = tool.execute(json!({})).await.unwrap();
        assert!(!result.success);
        assert!(
            result
                .error
                .as_deref()
                .unwrap_or("")
                .contains("Missing 'operation'")
        );
    }

    #[tokio::test]
    async fn rejects_unknown_operation() {
        let tmp = TempDir::new().unwrap();
        git_init_no_sign(tmp.path(), &[]);

        let tool = test_tool(tmp.path());

        let result = tool.execute(json!({"operation": "push"})).await.unwrap();
        assert!(!result.success);
        assert!(
            result
                .error
                .as_deref()
                .unwrap_or("")
                .contains("Unknown operation")
        );
    }

    #[tokio::test]
    async fn commit_message_preserves_blank_line_between_subject_and_body() {
        let tmp = TempDir::new().unwrap();
        git_init_no_sign(tmp.path(), &[]);
        // Create an initial commit so HEAD exists.
        std::fs::write(tmp.path().join("README.md"), "hello").unwrap();
        std::process::Command::new("git")
            .args(["add", "."])
            .current_dir(tmp.path())
            .output()
            .unwrap();

        let tool = test_tool(tmp.path());

        let msg = "fix(foo): subject line\n\nThis is the body paragraph.\n\nSecond paragraph.";
        let result = tool
            .execute(json!({"operation": "commit", "message": msg}))
            .await
            .unwrap();
        assert!(result.success, "commit failed: {:?}", result.error);

        // Read back the raw commit message via git log.
        let log_out = std::process::Command::new("git")
            .args(["log", "-1", "--format=%B"])
            .current_dir(tmp.path())
            .output()
            .unwrap();
        let log_msg = String::from_utf8_lossy(&log_out.stdout);

        // Subject line must be on its own line.
        assert!(
            log_msg.starts_with("fix(foo): subject line\n"),
            "subject line missing or not first: {log_msg:?}"
        );
        // A blank line must follow the subject.
        assert!(
            log_msg.contains("fix(foo): subject line\n\n"),
            "blank line between subject and body missing: {log_msg:?}"
        );
        // Body text must be present.
        assert!(
            log_msg.contains("This is the body paragraph."),
            "body paragraph missing: {log_msg:?}"
        );
    }

    #[test]
    fn truncates_multibyte_commit_message_without_panicking() {
        let long = "🦀".repeat(2500);
        let truncated = GitOperationsTool::truncate_commit_message(&long);

        assert_eq!(truncated.chars().count(), 2000);
    }

    #[test]
    fn resolve_working_dir_none_returns_workspace() {
        let tmp = TempDir::new().unwrap();
        let tool = test_tool(tmp.path());

        let result = tool.resolve_working_dir(None, false).unwrap();
        assert_eq!(result, tmp.path().canonicalize().unwrap());
    }

    #[test]
    fn resolve_working_dir_empty_returns_workspace() {
        let tmp = TempDir::new().unwrap();
        let tool = test_tool(tmp.path());

        let result = tool.resolve_working_dir(Some(""), false).unwrap();
        assert_eq!(result, tmp.path().canonicalize().unwrap());
    }

    #[test]
    fn resolve_working_dir_valid_subdir() {
        let tmp = TempDir::new().unwrap();
        std::fs::create_dir(tmp.path().join("subproject")).unwrap();
        let tool = test_tool(tmp.path());

        let result = tool.resolve_working_dir(Some("subproject"), false).unwrap();
        let expected = tmp.path().join("subproject").canonicalize().unwrap();
        assert_eq!(result, expected);
    }

    #[test]
    fn resolve_working_dir_rejects_traversal() {
        let tmp = TempDir::new().unwrap();
        let tool = test_tool(tmp.path());

        let result = tool.resolve_working_dir(Some(".."), false);
        assert!(result.is_err());
        let err_msg = result.unwrap_err().to_string();
        assert!(
            err_msg.contains("Git path '..' is not authorized"),
            "Expected traversal rejection, got: {err_msg}"
        );
    }

    #[tokio::test]
    async fn git_operations_work_in_subdirectory() {
        let tmp = TempDir::new().unwrap();
        let sub = tmp.path().join("nested");
        std::fs::create_dir(&sub).unwrap();
        git_init_no_sign(&sub, &[]);

        let tool = test_tool(tmp.path());

        let result = tool
            .execute(json!({"operation": "status", "path": "nested"}))
            .await
            .unwrap();
        assert!(
            result.success,
            "Expected success, got error: {:?}",
            result.error
        );
        assert!(result.output.contains("branch"));
    }

    #[tokio::test]
    async fn git_operations_work_in_configured_allowed_root() {
        let workspace = TempDir::new().unwrap();
        let allowed_root = TempDir::new().unwrap();
        git_init_no_sign(allowed_root.path(), &[]);
        let tool = test_tool_with_allowed_root(workspace.path(), allowed_root.path().to_path_buf());

        let result = tool
            .execute(json!({"operation": "status", "path": allowed_root.path()}))
            .await
            .unwrap();

        assert!(
            result.success,
            "Expected success, got error: {:?}",
            result.error
        );
        assert!(result.output.contains("branch"));
    }

    #[tokio::test]
    async fn git_operations_find_parent_repository_through_allowed_parent_of_workspace() {
        let repository = TempDir::new().unwrap();
        bootstrap_repo(repository.path(), &[]).await;
        let workspace = repository.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let tool = test_tool_with_allowed_root(&workspace, repository.path().to_path_buf());

        let result = tool.execute(json!({"operation": "status"})).await.unwrap();

        assert!(
            result.success,
            "an allowed parent repository must remain reachable: {:?}",
            result.error
        );
    }

    #[tokio::test]
    async fn git_operations_find_parent_repository_regardless_of_overlapping_grant_order() {
        let workspace = TempDir::new().unwrap();
        let repository = TempDir::new().unwrap();
        bootstrap_repo(repository.path(), &[]).await;
        let child = repository.path().join("authorized-child");
        std::fs::create_dir(&child).unwrap();

        for allowed_roots in [
            vec![child.clone(), repository.path().to_path_buf()],
            vec![repository.path().to_path_buf(), child.clone()],
        ] {
            let tool = test_tool_with_allowed_roots(workspace.path(), allowed_roots);
            let result = tool
                .execute(json!({"operation": "status", "path": &child}))
                .await
                .unwrap();
            assert!(
                result.success,
                "overlapping grants must reach the authorized parent repository: {:?}",
                result.error
            );
        }
    }

    #[tokio::test]
    async fn git_operations_binds_the_validated_git_dir_over_a_nested_bare_layout() {
        let repository = TempDir::new().unwrap();
        bootstrap_repo(repository.path(), &[]).await;
        let nested_bare = repository.path().join("nested-bare");
        std::fs::create_dir_all(nested_bare.join("objects/info")).unwrap();
        std::fs::create_dir_all(nested_bare.join("refs/heads")).unwrap();
        std::fs::write(nested_bare.join("HEAD"), "ref: refs/heads/main\n").unwrap();

        let result = test_tool(repository.path())
            .execute(json!({"operation": "status", "path": &nested_bare}))
            .await
            .expect("status dispatch must return a tool result");
        assert!(
            result.success,
            "Git must remain bound to the validated parent repository: {result:?}"
        );
    }

    #[tokio::test]
    async fn git_operations_do_not_mutate_parent_repository_via_read_only_grant() {
        let workspace = TempDir::new().unwrap();
        let repository = TempDir::new().unwrap();
        bootstrap_repo(repository.path(), &[]).await;
        let writable_child = repository.path().join("writable-child");
        std::fs::create_dir(&writable_child).unwrap();
        std::fs::write(writable_child.join("new-file"), "content").unwrap();
        let index_path = repository.path().join(".git/index");
        let index_before = std::fs::read(&index_path).unwrap();
        let tool = test_tool_with_allowed_and_read_only_roots(
            workspace.path(),
            writable_child.clone(),
            repository.path().to_path_buf(),
        );

        let read = tool
            .execute(json!({"operation": "status", "path": &writable_child}))
            .await
            .unwrap();
        assert!(
            read.success,
            "the read-only parent grant should permit status: {:?}",
            read.error
        );

        let write = tool
            .execute(json!({
                "operation": "add",
                "path": &writable_child,
                "paths": "new-file"
            }))
            .await
            .unwrap();
        assert!(
            !write.success,
            "a read-only parent grant must not authorize mutation: {write:?}"
        );
        assert_eq!(
            std::fs::read(&index_path).unwrap(),
            index_before,
            "rejected mutation must not change the parent repository index"
        );
    }

    #[tokio::test]
    async fn git_operations_reject_reads_from_write_only_root() {
        let workspace = TempDir::new().unwrap();
        let write_only_root = TempDir::new().unwrap();
        git_init_no_sign(write_only_root.path(), &[]);
        let tool =
            test_tool_with_write_only_root(workspace.path(), write_only_root.path().to_path_buf());

        for operation in ["status", "diff", "log", "branch"] {
            let result = tool
                .execute(json!({"operation": operation, "path": write_only_root.path()}))
                .await
                .unwrap();
            assert!(
                !result.success,
                "{operation} must not read from a write-only root"
            );
            assert!(
                result
                    .error
                    .as_deref()
                    .is_some_and(|error| error.contains("Git path")),
                "{operation} must fail during authorization: {:?}",
                result.error
            );
        }

        let write = tool
            .execute(json!({
                "operation": "add",
                "path": write_only_root.path(),
                "paths": "new-file"
            }))
            .await
            .unwrap();
        assert!(
            !write.success,
            "write-classified Git operations must not access a write-only root"
        );
        assert!(
            write
                .error
                .as_deref()
                .is_some_and(|error| error.contains("Git path")),
            "write must fail during authorization: {:?}",
            write.error
        );
    }

    #[tokio::test]
    async fn git_operations_adds_in_configured_allowed_root() {
        let workspace = TempDir::new().unwrap();
        let allowed_root = TempDir::new().unwrap();
        git_init_no_sign(allowed_root.path(), &[]);
        std::fs::write(allowed_root.path().join("tracked.txt"), "content").unwrap();
        let tool = test_tool_with_allowed_root(workspace.path(), allowed_root.path().to_path_buf());

        let result = tool
            .execute(json!({
                "operation": "add",
                "path": allowed_root.path(),
                "paths": "tracked.txt"
            }))
            .await
            .unwrap();

        assert!(
            result.success,
            "Expected success, got error: {:?}",
            result.error
        );
    }

    #[tokio::test]
    async fn git_operations_reject_writes_from_read_only_root() {
        let workspace = TempDir::new().unwrap();
        let read_only_root = TempDir::new().unwrap();
        git_init_no_sign(read_only_root.path(), &[]);
        std::fs::write(read_only_root.path().join("tracked.txt"), "content").unwrap();
        let tool =
            test_tool_with_read_only_root(workspace.path(), read_only_root.path().to_path_buf());

        let result = tool
            .execute(json!({
                "operation": "add",
                "path": read_only_root.path(),
                "paths": "tracked.txt"
            }))
            .await
            .unwrap();

        assert!(!result.success, "add must not write to a read-only root");
        assert!(
            result
                .error
                .as_deref()
                .is_some_and(|error| error.contains("Git path")),
            "add must fail during authorization: {:?}",
            result.error
        );
    }

    #[tokio::test]
    async fn git_operations_rejects_parent_repository_above_allowed_root() {
        let workspace = TempDir::new().unwrap();
        let parent_repository = TempDir::new().unwrap();
        git_init_no_sign(parent_repository.path(), &[]);
        let allowed_child = parent_repository.path().join("allowed-child");
        std::fs::create_dir(&allowed_child).unwrap();
        std::fs::write(allowed_child.join("tracked.txt"), "content").unwrap();
        let tool = test_tool_with_allowed_root(workspace.path(), allowed_child.clone());
        let resolved_child = allowed_child.canonicalize().unwrap();

        for (args, requires_write_access) in [
            (
                json!({"operation": "status", "path": &allowed_child}),
                false,
            ),
            (
                json!({
                    "operation": "add",
                    "path": &allowed_child,
                    "paths": "tracked.txt"
                }),
                true,
            ),
        ] {
            let roots = if requires_write_access {
                tool.security.approved_write_roots(&resolved_child)
            } else {
                tool.security.approved_read_roots(&resolved_child)
            };
            assert_eq!(
                tool.has_repository_within_authorized_roots(
                    &resolved_child,
                    &roots,
                    requires_write_access,
                ),
                RepositoryAuthorization::DiscoveryBoundaryReached,
                "parent discovery must stop at the authorized root"
            );
            let result = tool.execute(args).await.unwrap();
            assert!(
                !result.success,
                "parent repository must not be usable through an allowed child: {result:?}"
            );
        }
    }

    #[tokio::test]
    async fn git_operations_rejects_parent_repository_above_workspace() {
        let parent_repository = TempDir::new().unwrap();
        git_init_no_sign(parent_repository.path(), &[]);
        let workspace = parent_repository.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let tool = test_tool(&workspace);

        let result = tool.execute(json!({"operation": "status"})).await.unwrap();
        assert!(
            !result.success,
            "parent repository must not escape workspace"
        );
        assert!(
            result.error.as_deref().is_some_and(|error| error
                .contains("No Git repository is reachable within the authorized roots")),
            "the default-policy escape must use the bounded diagnostic: {result:?}"
        );
    }

    #[tokio::test]
    async fn git_operations_rejects_invalid_git_directory_before_parent_repository() {
        let workspace = TempDir::new().unwrap();
        let parent_repository = TempDir::new().unwrap();
        git_init_no_sign(parent_repository.path(), &[]);
        let allowed_child = parent_repository.path().join("allowed-child");
        std::fs::create_dir_all(allowed_child.join(".git")).unwrap();
        let tool = test_tool_with_allowed_root(workspace.path(), allowed_child.clone());
        let resolved_child = allowed_child.canonicalize().unwrap();
        let mut command = std::process::Command::new("git");
        tool.configure_git_environment(&mut command, &resolved_child, false)
            .unwrap();
        let expected_ceiling = GitOperationsTool::git_discovery_ceiling_path(
            &parent_repository.path().canonicalize().unwrap(),
        )
        .unwrap();
        assert_eq!(
            command
                .get_envs()
                .find_map(|(key, value)| (key == "GIT_CEILING_DIRECTORIES").then_some(value))
                .flatten(),
            Some(expected_ceiling.as_os_str()),
            "Git must stop before the parent repository"
        );

        let result = tool
            .execute(json!({"operation": "status", "path": &allowed_child}))
            .await;
        assert!(
            matches!(result, Ok(ToolResult { success: false, .. }) | Err(_)),
            "an invalid child .git directory must not fall through to its parent repository: {result:?}"
        );
    }

    #[test]
    fn git_ceiling_cleans_windows_verbatim_prefixes() {
        assert_eq!(
            clean_verbatim_path(Path::new(r"\\?\C:\Users\me\repo")),
            PathBuf::from(r"C:\Users\me\repo")
        );
        assert_eq!(
            clean_verbatim_path(Path::new(r"\\?\UNC\server\share\repo")),
            PathBuf::from(r"\\server\share\repo")
        );
        assert_eq!(
            clean_verbatim_path(Path::new("/workspace/repo")),
            PathBuf::from("/workspace/repo")
        );
    }

    #[test]
    fn git_worktree_path_cleans_windows_verbatim_prefixes() {
        assert_eq!(
            GitOperationsTool::git_worktree_path(Path::new(r"\\?\C:\Users\me\repo")),
            PathBuf::from(r"C:\Users\me\repo")
        );
        assert_eq!(
            GitOperationsTool::git_worktree_path(Path::new(r"\\?\UNC\server\share\repo")),
            PathBuf::from(r"\\server\share\repo")
        );
    }

    #[test]
    fn git_subprocess_current_dir_cleans_windows_verbatim_prefixes() {
        assert_eq!(
            GitOperationsTool::git_subprocess_current_dir(Path::new(r"\\?\C:\Users\me\repo")),
            PathBuf::from(r"C:\Users\me\repo")
        );
        assert_eq!(
            GitOperationsTool::git_subprocess_current_dir(Path::new(r"\\?\UNC\server\share\repo")),
            PathBuf::from(r"\\server\share\repo")
        );
    }

    #[cfg(unix)]
    #[test]
    fn git_commands_reject_unrepresentable_discovery_ceilings() {
        let tmp = TempDir::new().unwrap();
        let parent = tmp.path().join("parent:with-colon");
        let allowed_root = parent.join("allowed-root");
        std::fs::create_dir_all(&allowed_root).unwrap();
        let allowed_root = allowed_root.canonicalize().unwrap();
        let security = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Supervised,
            workspace_dir: allowed_root.clone(),
            workspace_only: true,
            ..SecurityPolicy::default()
        });
        let tool = test_tool_with_security(security);
        let mut command = std::process::Command::new("git");

        let error = tool
            .configure_git_environment(&mut command, &allowed_root, false)
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("cannot represent authorized root"),
            "an unrepresentable Git ceiling must fail closed: {error}"
        );
        assert!(
            !command
                .get_envs()
                .any(|(key, value)| key == "GIT_CEILING_DIRECTORIES" && value.is_some()),
            "a failed ceiling must not leave Git discovery unbounded"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn git_operations_rejects_git_symlink_to_parent_repository() {
        let workspace = TempDir::new().unwrap();
        let parent_repository = TempDir::new().unwrap();
        git_init_no_sign(parent_repository.path(), &[]);
        let allowed_child = parent_repository.path().join("allowed-child");
        std::fs::create_dir(&allowed_child).unwrap();
        std::fs::write(allowed_child.join("tracked.txt"), "content").unwrap();
        std::os::unix::fs::symlink(
            parent_repository.path().join(".git"),
            allowed_child.join(".git"),
        )
        .unwrap();
        let tool = test_tool_with_allowed_root(workspace.path(), allowed_child.clone());

        for args in [
            json!({"operation": "status", "path": &allowed_child}),
            json!({
                "operation": "add",
                "path": &allowed_child,
                "paths": "tracked.txt"
            }),
        ] {
            let result = tool.execute(args).await.unwrap();
            assert!(
                !result.success,
                "Git metadata outside the allowed root must be denied: {result:?}"
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn git_operations_rejects_internal_metadata_symlink_before_git_runs() {
        let repository = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        bootstrap_repo(repository.path(), &["tracked.txt"]).await;
        std::fs::write(repository.path().join("tracked.txt"), "changed").unwrap();
        let outside_index = outside.path().join("index");
        std::fs::write(&outside_index, "outside marker").unwrap();
        std::fs::remove_file(repository.path().join(".git/index")).unwrap();
        std::os::unix::fs::symlink(&outside_index, repository.path().join(".git/index")).unwrap();

        let tool = test_tool(repository.path());
        let result = tool.execute(json!({"operation": "status"})).await;
        assert!(
            result.is_err(),
            "internal metadata symlink must be rejected: {result:?}"
        );
        assert_eq!(
            std::fs::read_to_string(outside_index).unwrap(),
            "outside marker"
        );
    }

    #[tokio::test]
    async fn git_operations_rejects_repository_config_includes() {
        let repository = TempDir::new().unwrap();
        bootstrap_repo(repository.path(), &[]).await;
        let config = repository.path().join(".git/config");
        std::fs::write(
            &config,
            format!(
                "{}\n[include]\n\tpath = /tmp/zeroclaw-test-include\n",
                std::fs::read_to_string(&config).unwrap()
            ),
        )
        .unwrap();

        let tool = test_tool(repository.path());
        let result = tool.execute(json!({"operation": "status"})).await;
        assert!(
            result.is_err(),
            "repository config includes must be rejected: {result:?}"
        );
    }

    #[tokio::test]
    async fn git_operations_rejects_out_of_grant_metadata_config_paths() {
        for key in ["attributesFile", "excludesFile"] {
            let repository = TempDir::new().unwrap();
            let outside = TempDir::new().unwrap();
            bootstrap_repo(repository.path(), &[]).await;
            let external_file = outside.path().join("metadata");
            std::fs::write(&external_file, "*.secret\n").unwrap();
            git_config_set_path(repository.path(), &format!("core.{key}"), &external_file);

            let error = test_tool(repository.path())
                .execute(json!({"operation": "status"}))
                .await
                .expect_err(&format!(
                    "out-of-grant core.{key} must be rejected before Git runs"
                ));
            assert!(
                error
                    .chain()
                    .any(|cause| cause.to_string() == "Git metadata config path is not authorized"),
                "core.{key} must reach metadata authorization, not fail while parsing config: {error:?}"
            );
        }
    }

    #[tokio::test]
    async fn git_operations_accepts_in_grant_metadata_config_paths() {
        let repository = TempDir::new().unwrap();
        bootstrap_repo(repository.path(), &[]).await;
        let attributes = repository.path().join("metadata-attributes");
        let excludes = repository.path().join("metadata-excludes");
        std::fs::write(&attributes, "*.generated -text\n").unwrap();
        std::fs::write(
            &excludes,
            "metadata-attributes\nmetadata-excludes\nignored-by-config\n",
        )
        .unwrap();
        std::fs::write(repository.path().join("ignored-by-config"), "ignored\n").unwrap();
        git_config_set_path(repository.path(), "core.attributesFile", &attributes);
        git_config_set_path(repository.path(), "core.excludesFile", &excludes);

        let result = test_tool(repository.path())
            .execute(json!({"operation": "status"}))
            .await
            .expect("in-grant metadata configuration must dispatch");
        assert!(
            result.success,
            "in-grant metadata configuration failed: {result:?}"
        );
        let output: serde_json::Value = serde_json::from_str(&result.output.to_string()).unwrap();
        assert_eq!(
            output["untracked"],
            json!([]),
            "Git must use the authorized absolute excludes path"
        );
    }

    #[tokio::test]
    async fn git_operations_preserves_relative_metadata_config_paths() {
        let repository = TempDir::new().unwrap();
        bootstrap_repo(repository.path(), &[]).await;
        let nested = repository.path().join("nested");
        std::fs::create_dir(&nested).unwrap();
        std::fs::write(
            repository.path().join("metadata-excludes"),
            "ignored-from-config\n",
        )
        .unwrap();
        let stage = std::process::Command::new("git")
            .args(["add", "metadata-excludes"])
            .current_dir(repository.path())
            .status()
            .unwrap();
        assert!(stage.success(), "test setup must stage the metadata source");
        let commit = std::process::Command::new("git")
            .args(["commit", "-m", "metadata source"])
            .current_dir(repository.path())
            .status()
            .unwrap();
        assert!(
            commit.success(),
            "test setup must commit the metadata source"
        );
        std::fs::write(nested.join("ignored-from-config"), "ignored\n").unwrap();
        let config = repository.path().join(".git/config");
        std::fs::write(
            &config,
            format!(
                "{}\n[core]\n\texcludesFile = metadata-excludes\n",
                std::fs::read_to_string(&config).unwrap(),
            ),
        )
        .unwrap();

        let result = test_tool(repository.path())
            .execute(json!({"operation": "status", "path": &nested}))
            .await
            .expect("relative metadata configuration must dispatch");
        assert!(
            result.success,
            "relative metadata configuration failed: {result:?}"
        );
        let output: serde_json::Value = serde_json::from_str(&result.output.to_string()).unwrap();
        assert_eq!(
            output["untracked"],
            json!([]),
            "Git must use the authorized relative excludes path from the repository root"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn git_operations_rejects_symlinked_metadata_config_paths() {
        let repository = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        bootstrap_repo(repository.path(), &[]).await;
        let external_file = outside.path().join("attributes");
        std::fs::write(&external_file, "*.secret\n").unwrap();
        let configured_file = repository.path().join("metadata-attributes");
        std::os::unix::fs::symlink(&external_file, &configured_file).unwrap();
        let config = repository.path().join(".git/config");
        std::fs::write(
            &config,
            format!(
                "{}\n[core]\n\tattributesFile = {}\n",
                std::fs::read_to_string(&config).unwrap(),
                configured_file.display(),
            ),
        )
        .unwrap();

        let result = test_tool(repository.path())
            .execute(json!({"operation": "status"}))
            .await;
        assert!(
            result.is_err(),
            "symlinked metadata configuration must be rejected before Git runs: {result:?}"
        );
    }

    #[tokio::test]
    async fn git_operations_rejects_module_config_includes() {
        let repository = TempDir::new().unwrap();
        bootstrap_repo(repository.path(), &[]).await;
        let module_config = repository.path().join(".git/modules/sub/config");
        std::fs::create_dir_all(module_config.parent().unwrap()).unwrap();
        std::fs::write(
            &module_config,
            "[include]\n\tpath = /tmp/zeroclaw-test-include\n",
        )
        .unwrap();

        let result = test_tool(repository.path())
            .execute(json!({"operation": "status"}))
            .await;
        assert!(
            result.is_err(),
            "module config includes must be rejected: {result:?}"
        );
    }

    #[tokio::test]
    async fn git_operations_rejects_module_write_hooks_path() {
        let repository = TempDir::new().unwrap();
        bootstrap_repo(repository.path(), &[]).await;
        let module_config = repository.path().join(".git/modules/sub/config");
        std::fs::create_dir_all(module_config.parent().unwrap()).unwrap();
        std::fs::write(&module_config, "[core]\n\thooksPath = hooks\n").unwrap();

        let result = test_tool(repository.path())
            .execute(json!({"operation": "commit", "message": "test"}))
            .await
            .expect("commit dispatch must return a tool result");
        assert!(
            !result.success,
            "module hooks path must reject write command: {result:?}"
        );
        assert!(
            result
                .error
                .as_deref()
                .is_some_and(|error| error.contains("Git repository metadata at")),
            "metadata validation must use the localized tool error: {result:?}"
        );
    }

    #[tokio::test]
    async fn git_operations_rejects_out_of_grant_object_alternates() {
        let repository = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        bootstrap_repo(repository.path(), &[]).await;
        let outside_objects = outside.path().join("objects");
        std::fs::create_dir(&outside_objects).unwrap();
        std::fs::write(
            repository.path().join(".git/objects/info/alternates"),
            format!("{}\n", outside_objects.display()),
        )
        .unwrap();

        let result = test_tool(repository.path())
            .execute(json!({"operation": "status"}))
            .await;
        assert!(
            result.is_err(),
            "out-of-grant object alternates must be rejected: {result:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn git_operations_rejects_in_grant_symlinked_object_alternate() {
        let repository = TempDir::new().unwrap();
        bootstrap_repo(repository.path(), &[]).await;
        let alternate_objects = repository.path().join("alternate-objects");
        std::fs::create_dir(&alternate_objects).unwrap();
        let symlinked_alternate = repository.path().join("alternate-link");
        std::os::unix::fs::symlink(&alternate_objects, &symlinked_alternate).unwrap();
        std::fs::write(
            repository.path().join(".git/objects/info/alternates"),
            format!("{}\n", symlinked_alternate.display()),
        )
        .unwrap();

        let result = test_tool(repository.path())
            .execute(json!({"operation": "status"}))
            .await;
        assert!(
            result.is_err(),
            "in-grant symlinked object alternates must be rejected: {result:?}"
        );
    }

    #[tokio::test]
    async fn git_operations_rejects_quoted_out_of_grant_object_alternates() {
        let repository = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        bootstrap_repo(repository.path(), &[]).await;
        let outside_objects = outside.path().join("objects");
        std::fs::create_dir(&outside_objects).unwrap();
        std::fs::write(
            repository.path().join(".git/objects/info/alternates"),
            format!("\"{}\"\n", outside_objects.display()),
        )
        .unwrap();

        let result = test_tool(repository.path())
            .execute(json!({"operation": "status"}))
            .await;
        assert!(
            result.is_err(),
            "quoted out-of-grant object alternates must be rejected: {result:?}"
        );
    }

    #[tokio::test]
    async fn git_operations_rejects_cr_terminated_object_alternates() {
        let repository = TempDir::new().unwrap();
        bootstrap_repo(repository.path(), &[]).await;
        std::fs::write(
            repository.path().join(".git/objects/info/alternates"),
            "missing-alternate\r\n",
        )
        .unwrap();

        let result = test_tool(repository.path())
            .execute(json!({"operation": "status"}))
            .await;
        assert!(
            result.is_err(),
            "CR-terminated object alternates must be rejected: {result:?}"
        );
    }

    #[tokio::test]
    async fn git_operations_rejects_module_object_alternates() {
        let repository = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        bootstrap_repo(repository.path(), &[]).await;
        let module_alternates = repository
            .path()
            .join(".git/modules/sub/objects/info/alternates");
        std::fs::create_dir_all(module_alternates.parent().unwrap()).unwrap();
        let outside_objects = outside.path().join("objects");
        std::fs::create_dir(&outside_objects).unwrap();
        std::fs::write(
            &module_alternates,
            format!("{}\n", outside_objects.display()),
        )
        .unwrap();

        let result = test_tool(repository.path())
            .execute(json!({"operation": "status"}))
            .await;
        assert!(
            result.is_err(),
            "module object alternates must be rejected: {result:?}"
        );
    }

    #[tokio::test]
    async fn git_operations_accepts_cyclic_in_grant_object_alternates() {
        let repository = TempDir::new().unwrap();
        bootstrap_repo(repository.path(), &[]).await;
        std::fs::write(
            repository.path().join(".git/objects/info/alternates"),
            "../objects\n",
        )
        .unwrap();

        test_tool(repository.path())
            .validate_metadata_closure(repository.path(), false)
            .expect("a cyclic in-grant alternate must be bounded and remain authorized");
    }

    #[tokio::test]
    async fn git_operations_rejects_out_of_grant_write_hooks_path() {
        let repository = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        bootstrap_repo(repository.path(), &[]).await;
        git_config_set_path(repository.path(), "core.hooksPath", outside.path());

        let error = test_tool(repository.path())
            .validate_metadata_closure(repository.path(), true)
            .expect_err("out-of-grant hooks must be rejected for write commands");
        assert!(
            error
                .chain()
                .any(|cause| cause.to_string() == "Git metadata is not authorized"),
            "out-of-grant hooks must reach metadata authorization, not fail while parsing config: {error:?}"
        );
    }

    #[tokio::test]
    async fn git_operations_rejects_interpolated_write_hooks_paths() {
        for hooks_path in [
            "",
            "~/zeroclaw-test-hooks",
            ":(optional)/tmp/zeroclaw-test-hooks",
            "%(prefix)/../../tmp/zeroclaw-test-hooks",
            "../../../../tmp/zeroclaw-test-hooks",
        ] {
            let repository = TempDir::new().unwrap();
            bootstrap_repo(repository.path(), &[]).await;
            let config = repository.path().join(".git/config");
            std::fs::write(
                &config,
                format!(
                    "{}\n[core]\n\thooksPath = {hooks_path}\n",
                    std::fs::read_to_string(&config).unwrap()
                ),
            )
            .unwrap();

            let result = test_tool(repository.path())
                .execute(json!({"operation": "commit", "message": "test"}))
                .await
                .expect("commit dispatch must return a tool result");
            assert!(
                !result.success,
                "interpolated hooks path must reject the write command: {result:?}"
            );
            assert!(
                result
                    .error
                    .as_deref()
                    .is_some_and(|error| error.contains("Git repository metadata at")),
                "metadata validation must use the localized tool error: {result:?}"
            );
        }
    }

    #[tokio::test]
    async fn git_operations_accepts_in_grant_write_hooks_path() {
        let repository = TempDir::new().unwrap();
        bootstrap_repo(repository.path(), &[]).await;
        let hooks = repository.path().join("hooks");
        std::fs::create_dir(&hooks).unwrap();
        let config = repository.path().join(".git/config");
        std::fs::write(
            &config,
            format!(
                "{}\n[core]\n\thooksPath = ./hooks\n",
                std::fs::read_to_string(&config).unwrap()
            ),
        )
        .unwrap();

        test_tool(repository.path())
            .validate_metadata_closure(repository.path(), true)
            .expect("in-grant hooks must remain authorized for write commands");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn git_operations_rejects_in_grant_symlinked_write_hooks_path() {
        use std::os::unix::fs::symlink;

        let repository = TempDir::new().unwrap();
        bootstrap_repo(repository.path(), &[]).await;
        let hooks_target = repository.path().join("hooks-target");
        std::fs::create_dir(&hooks_target).unwrap();
        symlink(&hooks_target, repository.path().join("hooks")).unwrap();
        let config = repository.path().join(".git/config");
        std::fs::write(
            &config,
            format!(
                "{}\n[core]\n\thooksPath = ./hooks\n",
                std::fs::read_to_string(&config).unwrap()
            ),
        )
        .unwrap();

        let result =
            test_tool(repository.path()).validate_metadata_closure(repository.path(), true);
        assert!(
            result.is_err(),
            "symlinked hooks paths must be rejected even when their target is in-grant: {result:?}"
        );
    }

    #[tokio::test]
    async fn git_operations_accepts_hooks_path_below_incidental_modules_ancestor() {
        let parent = TempDir::new().unwrap();
        let repository = parent.path().join("modules/repository");
        std::fs::create_dir_all(&repository).unwrap();
        bootstrap_repo(&repository, &[]).await;
        std::fs::create_dir(repository.join("hooks")).unwrap();
        let config = repository.join(".git/config");
        std::fs::write(
            &config,
            format!(
                "{}\n[core]\n\thooksPath = ./hooks\n",
                std::fs::read_to_string(&config).unwrap()
            ),
        )
        .unwrap();

        test_tool(&repository)
            .validate_metadata_closure(&repository, true)
            .expect("an incidental modules ancestor must not change hooks validation");
    }

    #[cfg(unix)]
    #[test]
    fn git_worktree_list_preserves_trailing_path_whitespace() {
        let repository = TempDir::new().unwrap();
        git_init_no_sign(repository.path(), &[]);
        let worktree = repository.path().join("worktree-with-space ");
        std::fs::create_dir(&worktree).unwrap();
        let tool = test_tool(repository.path());
        let porcelain = format!(
            "worktree {}\nHEAD deadbeef\nbranch refs/heads/main\n\n",
            worktree.display()
        );

        let result = tool.parse_worktree_list(&porcelain, repository.path());
        assert_eq!(
            result["worktrees"][0]["path"],
            worktree.canonicalize().unwrap().to_string_lossy().as_ref()
        );
    }

    #[tokio::test]
    async fn git_operations_rejects_linked_worktree_metadata_outside_the_grant() {
        let workspace = TempDir::new().unwrap();
        let parent_repository = TempDir::new().unwrap();
        let linked_worktree_parent = TempDir::new().unwrap();
        bootstrap_repo(parent_repository.path(), &[]).await;
        let linked_worktree = linked_worktree_parent.path().join("linked-worktree");

        let status = std::process::Command::new("git")
            .args(["worktree", "add", "--detach"])
            .arg(&linked_worktree)
            .current_dir(parent_repository.path())
            .status()
            .unwrap();
        assert!(status.success(), "linked worktree setup must succeed");
        assert!(linked_worktree.join(".git").is_file());

        let tool = test_tool_with_allowed_root(workspace.path(), linked_worktree.clone());
        let resolved_worktree = linked_worktree.canonicalize().unwrap();
        let roots = tool.security.approved_read_roots(&resolved_worktree);
        assert_eq!(
            tool.has_repository_within_authorized_roots(&resolved_worktree, &roots, false),
            RepositoryAuthorization::Denied,
            "linked worktree metadata outside the grant must be denied before Git runs"
        );
        let result = tool
            .execute(json!({"operation": "status", "path": &linked_worktree}))
            .await
            .unwrap();

        assert!(
            !result.success,
            "linked worktree metadata indirection must fail closed: {result:?}"
        );
    }

    #[tokio::test]
    async fn git_operations_do_not_mutate_linked_worktree_common_dir_via_read_only_grant() {
        let workspace = TempDir::new().unwrap();
        let main_repository = TempDir::new().unwrap();
        let linked_worktree_parent = TempDir::new().unwrap();
        bootstrap_repo(main_repository.path(), &[]).await;
        let linked_worktree = linked_worktree_parent.path().join("linked-worktree");
        let status = std::process::Command::new("git")
            .args(["worktree", "add", "--detach"])
            .arg(&linked_worktree)
            .current_dir(main_repository.path())
            .status()
            .unwrap();
        assert!(status.success(), "linked worktree setup must succeed");
        std::fs::write(linked_worktree.join("new-file"), "content").unwrap();
        let gitdir = std::fs::read_to_string(linked_worktree.join(".git"))
            .unwrap()
            .strip_prefix("gitdir: ")
            .unwrap()
            .trim()
            .to_owned();
        let index_path = PathBuf::from(gitdir).join("index");
        let index_before = std::fs::read(&index_path).unwrap();
        let tool = test_tool_with_allowed_and_read_only_roots(
            workspace.path(),
            linked_worktree.clone(),
            main_repository.path().to_path_buf(),
        );

        let result = tool
            .execute(json!({
                "operation": "add",
                "path": &linked_worktree,
                "paths": "new-file"
            }))
            .await
            .unwrap();

        assert!(
            !result.success,
            "a read-only common directory must not authorize linked-worktree mutation: {result:?}"
        );
        assert_eq!(
            std::fs::read(&index_path).unwrap(),
            index_before,
            "rejected linked-worktree mutation must not change its index"
        );
    }

    #[tokio::test]
    async fn git_operations_rejects_rejected_gitfile_before_an_authorized_parent() {
        let workspace = TempDir::new().unwrap();
        let external_repository = TempDir::new().unwrap();
        bootstrap_repo(workspace.path(), &[]).await;
        bootstrap_repo(external_repository.path(), &[]).await;
        let child = workspace.path().join("child");
        std::fs::create_dir(&child).unwrap();
        std::fs::write(
            child.join(".git"),
            format!(
                "gitdir: {}\n",
                external_repository.path().join(".git").display()
            ),
        )
        .unwrap();
        let tool = test_tool(workspace.path());

        let result = tool
            .execute(json!({"operation": "status", "path": &child}))
            .await
            .unwrap();

        assert!(
            !result.success,
            "a rejected gitfile must not fall through to an authorized parent: {result:?}"
        );
    }

    #[tokio::test]
    async fn git_operations_rejects_directory_metadata_with_an_unauthorized_commondir() {
        let workspace = TempDir::new().unwrap();
        let external_repository = TempDir::new().unwrap();
        bootstrap_repo(workspace.path(), &[]).await;
        bootstrap_repo(external_repository.path(), &[]).await;
        std::fs::write(
            workspace.path().join(".git/commondir"),
            format!("{}\n", external_repository.path().join(".git").display()),
        )
        .unwrap();
        let tool = test_tool(workspace.path());
        let resolved_workspace = workspace.path().canonicalize().unwrap();
        let roots = tool.security.approved_read_roots(&resolved_workspace);
        assert_eq!(
            tool.has_repository_within_authorized_roots(&resolved_workspace, &roots, false),
            RepositoryAuthorization::Denied,
            "an unauthorized commondir must be denied before Git runs"
        );

        let result = tool.execute(json!({"operation": "status"})).await.unwrap();

        assert!(
            !result.success,
            "directory metadata with an unauthorized commondir must fail closed: {result:?}"
        );
    }

    #[test]
    fn gitfile_without_commondir_is_authorized_as_a_submodule_boundary() {
        let workspace = TempDir::new().unwrap();
        let submodule = workspace.path().join("submodule");
        let gitdir = workspace.path().join("gitdir");
        std::fs::create_dir(&submodule).unwrap();
        std::fs::create_dir(&gitdir).unwrap();
        std::fs::write(
            submodule.join(".git"),
            format!("gitdir: {}\n", gitdir.display()),
        )
        .unwrap();
        let tool = test_tool(workspace.path());

        assert!(
            tool.linked_worktree_metadata_is_authorized(&submodule.join(".git"), false),
            "an independently authorized submodule gitdir must not require commondir"
        );
    }

    #[test]
    fn linked_worktree_commondir_must_stay_within_an_applicable_grant() {
        let workspace = TempDir::new().unwrap();
        let allowed_root = TempDir::new().unwrap();
        let external_common_dir = TempDir::new().unwrap();
        let linked_worktree = allowed_root.path().join("linked-worktree");
        let gitdir = allowed_root.path().join("gitdir");
        std::fs::create_dir(&linked_worktree).unwrap();
        std::fs::create_dir(&gitdir).unwrap();
        std::fs::write(
            linked_worktree.join(".git"),
            format!("gitdir: {}\n", gitdir.display()),
        )
        .unwrap();
        std::fs::write(
            gitdir.join("commondir"),
            format!("{}\n", external_common_dir.path().display()),
        )
        .unwrap();

        let linked_worktree = linked_worktree.canonicalize().unwrap();
        let tool = test_tool_with_allowed_root(workspace.path(), allowed_root.path().to_path_buf());
        assert!(
            !tool.linked_worktree_metadata_is_authorized(&linked_worktree.join(".git"), false),
            "linked-worktree common metadata outside the grant must be rejected"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn git_status_in_read_only_root_does_not_run_repository_fsmonitor() {
        let workspace = TempDir::new().unwrap();
        let read_only_root = TempDir::new().unwrap();
        bootstrap_repo(read_only_root.path(), &[]).await;
        let marker = workspace.path().join("fsmonitor-ran");
        let fsmonitor = format!("sh -c 'touch {}'", marker.display());
        let config = std::process::Command::new("git")
            .args(["config", "core.fsmonitor", &fsmonitor])
            .current_dir(read_only_root.path())
            .status()
            .unwrap();
        assert!(
            config.success(),
            "test repository configuration must succeed"
        );
        let tool =
            test_tool_with_read_only_root(workspace.path(), read_only_root.path().to_path_buf());

        let result = tool
            .execute(json!({"operation": "status", "path": read_only_root.path()}))
            .await
            .unwrap();

        assert!(result.success, "status failed: {:?}", result.error);
        assert!(
            !marker.exists(),
            "read-only status must not execute repository core.fsmonitor"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn git_read_only_log_commands_do_not_run_repository_gpg_program() {
        let workspace = TempDir::new().unwrap();
        let read_only_root = TempDir::new().unwrap();
        bootstrap_repo(read_only_root.path(), &["tracked.txt"]).await;

        let marker = workspace.path().join("gpg-program-ran");
        let gpg_program = workspace.path().join("fake-gpg");
        std::fs::write(
            workspace.path().join("fake-gpg.marker"),
            marker.to_str().unwrap(),
        )
        .unwrap();
        std::os::unix::fs::symlink(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/touch-marker-exit-1.sh"),
            &gpg_program,
        )
        .unwrap();

        let tree = std::process::Command::new("git")
            .args(["rev-parse", "HEAD^{tree}"])
            .current_dir(read_only_root.path())
            .output()
            .unwrap();
        assert!(tree.status.success(), "test setup must resolve HEAD tree");
        let tree = String::from_utf8(tree.stdout).unwrap();
        let signed_commit = format!(
            "tree {}\nauthor Test <test@test.com> 0 +0000\ncommitter Test <test@test.com> 0 +0000\ngpgsig -----BEGIN PGP SIGNATURE-----\n fake-signature\n -----END PGP SIGNATURE-----\n\nsigned probe\n",
            tree.trim()
        );
        let mut hasher = std::process::Command::new("git")
            .args(["hash-object", "-t", "commit", "-w", "--stdin"])
            .current_dir(read_only_root.path())
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        hasher
            .stdin
            .as_mut()
            .unwrap()
            .write_all(signed_commit.as_bytes())
            .unwrap();
        let signed_commit = hasher.wait_with_output().unwrap();
        assert!(
            signed_commit.status.success(),
            "test setup must write signed commit"
        );
        let signed_commit = String::from_utf8(signed_commit.stdout).unwrap();
        let signed_commit = signed_commit.trim();
        for reference in ["refs/heads/master", "refs/stash"] {
            let update = std::process::Command::new("git")
                .args(["update-ref", reference, signed_commit])
                .current_dir(read_only_root.path())
                .status()
                .unwrap();
            assert!(update.success(), "test setup must update {reference}");
        }
        for args in [
            ["config", "gpg.program", gpg_program.to_str().unwrap()].as_slice(),
            ["config", "log.showSignature", "true"].as_slice(),
        ] {
            let config = std::process::Command::new("git")
                .args(args)
                .current_dir(read_only_root.path())
                .status()
                .unwrap();
            assert!(
                config.success(),
                "test repository configuration must succeed"
            );
        }

        let tool =
            test_tool_with_read_only_root(workspace.path(), read_only_root.path().to_path_buf());
        for args in [
            json!({"operation": "log", "path": read_only_root.path()}),
            json!({"operation": "stash", "action": "list", "path": read_only_root.path()}),
        ] {
            let result = tool.execute(args).await.unwrap();
            assert!(result.success, "read command failed: {:?}", result.error);
            assert!(
                !marker.exists(),
                "read-only log commands must not execute repository gpg.program"
            );
        }
    }

    #[tokio::test]
    async fn git_read_only_log_does_not_read_repository_mailmap_file() {
        let workspace = TempDir::new().unwrap();
        let repository = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        bootstrap_repo(repository.path(), &[]).await;

        let mailmap = outside.path().join("mailmap");
        std::fs::write(
            &mailmap,
            "Mapped Author <mapped@example.com> Test <test@test.com>\n",
        )
        .unwrap();
        for args in [
            ["config", "log.mailmap", "true"].as_slice(),
            ["config", "mailmap.file", mailmap.to_str().unwrap()].as_slice(),
        ] {
            let config = std::process::Command::new("git")
                .args(args)
                .current_dir(repository.path())
                .status()
                .unwrap();
            assert!(
                config.success(),
                "test repository configuration must succeed"
            );
        }
        let mapped_author = std::process::Command::new("git")
            .args(["log", "--use-mailmap", "-1", "--format=%aN"])
            .current_dir(repository.path())
            .output()
            .unwrap();
        assert!(
            mapped_author.status.success(),
            "test mailmap control must succeed"
        );
        assert_eq!(
            String::from_utf8_lossy(&mapped_author.stdout).trim(),
            "Mapped Author",
            "test mailmap control must apply the configured mapping"
        );

        let tool = test_tool_with_read_only_root(workspace.path(), repository.path().to_path_buf());
        let result = tool
            .execute(json!({"operation": "log", "path": repository.path()}))
            .await
            .unwrap();

        assert!(result.success, "log failed: {:?}", result.error);
        assert!(
            result.output.to_string().contains("Test"),
            "log must preserve the commit's unmapped author: {result:?}"
        );
        assert!(
            !result.output.to_string().contains("Mapped Author"),
            "read-only log must not read repository mailmap.file: {result:?}"
        );
    }

    #[tokio::test]
    async fn git_read_only_log_does_not_read_repository_mailmap() {
        let workspace = TempDir::new().unwrap();
        let repository = TempDir::new().unwrap();
        bootstrap_repo(repository.path(), &[]).await;

        std::fs::write(
            repository.path().join(".mailmap"),
            "Mapped Author <mapped@example.com> Test <test@test.com>\n",
        )
        .unwrap();
        let config = std::process::Command::new("git")
            .args(["config", "log.mailmap", "true"])
            .current_dir(repository.path())
            .status()
            .unwrap();
        assert!(
            config.success(),
            "test repository configuration must succeed"
        );
        let mapped_author = std::process::Command::new("git")
            .args(["log", "--use-mailmap", "-1", "--format=%aN"])
            .current_dir(repository.path())
            .output()
            .unwrap();
        assert!(
            mapped_author.status.success(),
            "test mailmap control must succeed"
        );
        assert_eq!(
            String::from_utf8_lossy(&mapped_author.stdout).trim(),
            "Mapped Author",
            "test mailmap control must apply the repository mapping"
        );

        let tool = test_tool_with_read_only_root(workspace.path(), repository.path().to_path_buf());
        let result = tool
            .execute(json!({"operation": "log", "path": repository.path()}))
            .await
            .unwrap();

        assert!(result.success, "log failed: {:?}", result.error);
        assert!(
            result.output.to_string().contains("Test"),
            "log must preserve the commit's unmapped author: {result:?}"
        );
        assert!(
            !result.output.to_string().contains("Mapped Author"),
            "read-only log must not read repository .mailmap: {result:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn git_read_only_commands_do_not_run_repository_clean_filters() {
        let workspace = TempDir::new().unwrap();
        let read_only_root = TempDir::new().unwrap();
        bootstrap_repo(read_only_root.path(), &["tracked.txt"]).await;
        std::fs::write(
            read_only_root.path().join(".gitattributes"),
            "tracked.txt filter=marker\n",
        )
        .unwrap();
        for args in [
            ["add", ".gitattributes"].as_slice(),
            ["commit", "-m", "attributes"].as_slice(),
        ] {
            let status = std::process::Command::new("git")
                .args(args)
                .current_dir(read_only_root.path())
                .status()
                .unwrap();
            assert!(status.success(), "test repository setup must succeed");
        }

        let marker = workspace.path().join("clean-filter-ran");
        let clean_filter = format!("sh -c 'touch {}; cat'", marker.display());
        let status = std::process::Command::new("git")
            .args(["config", "filter.marker.clean", &clean_filter])
            .current_dir(read_only_root.path())
            .status()
            .unwrap();
        assert!(status.success(), "test filter configuration must succeed");
        let required = std::process::Command::new("git")
            .args(["config", "filter.marker.required", "true"])
            .current_dir(read_only_root.path())
            .status()
            .unwrap();
        assert!(required.success(), "test filter must be required");
        std::thread::sleep(std::time::Duration::from_secs(1));
        std::fs::write(read_only_root.path().join("tracked.txt"), "changed").unwrap();

        let tool =
            test_tool_with_read_only_root(workspace.path(), read_only_root.path().to_path_buf());
        for args in [
            json!({"operation": "status", "path": read_only_root.path()}),
            json!({"operation": "diff", "path": read_only_root.path()}),
        ] {
            let result = tool.execute(args).await.unwrap();
            assert!(result.success, "read command failed: {:?}", result.error);
            assert!(
                !marker.exists(),
                "read-only Git commands must not execute repository clean filters"
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn git_read_diff_does_not_lazy_fetch_missing_promisor_objects() {
        let workspace = TempDir::new().unwrap();
        let read_only_root = TempDir::new().unwrap();
        bootstrap_repo(read_only_root.path(), &["tracked.txt"]).await;

        let blob = std::process::Command::new("git")
            .args(["rev-parse", "HEAD:tracked.txt"])
            .current_dir(read_only_root.path())
            .output()
            .unwrap();
        assert!(blob.status.success(), "test repository setup must succeed");
        let blob = String::from_utf8(blob.stdout).unwrap();
        let blob = blob.trim();
        let object_path = read_only_root
            .path()
            .join(".git/objects")
            .join(&blob[..2])
            .join(&blob[2..]);
        assert!(object_path.is_file(), "test blob must be a loose object");

        let marker = workspace.path().join("promisor-transport-ran");
        let ssh_command = workspace.path().join("marker-ssh-command");
        std::fs::write(
            workspace.path().join("marker-ssh-command.marker"),
            marker.to_str().unwrap(),
        )
        .unwrap();
        std::os::unix::fs::symlink(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/touch-marker-exit-1.sh"),
            &ssh_command,
        )
        .unwrap();
        for args in [
            [
                "remote",
                "add",
                "origin",
                "ssh://example.invalid/repository",
            ]
            .as_slice(),
            ["config", "remote.origin.promisor", "true"].as_slice(),
            ["config", "extensions.partialClone", "origin"].as_slice(),
            ["config", "core.sshCommand", ssh_command.to_str().unwrap()].as_slice(),
            ["config", "protocol.allow", "always"].as_slice(),
            ["config", "protocol.ssh.allow", "always"].as_slice(),
        ] {
            let status = std::process::Command::new("git")
                .args(args)
                .current_dir(read_only_root.path())
                .status()
                .unwrap();
            assert!(status.success(), "test repository setup must succeed");
        }
        std::fs::remove_file(&object_path).unwrap();
        std::fs::write(read_only_root.path().join("tracked.txt"), "changed").unwrap();

        let mut unguarded_transport = std::process::Command::new("git");
        GitOperationsTool::configure_git_base_environment(&mut unguarded_transport);
        let unguarded_transport = unguarded_transport
            .args(["diff"])
            .current_dir(read_only_root.path())
            .output()
            .unwrap();
        assert!(
            !unguarded_transport.status.success(),
            "the marker SSH command exits unsuccessfully"
        );
        assert!(
            marker.exists(),
            "the unguarded fixture must reach the promisor SSH command"
        );
        std::fs::remove_file(&marker).unwrap();

        let mut transport_denied = std::process::Command::new("git");
        GitOperationsTool::configure_git_base_environment(&mut transport_denied);
        let transport_denied = transport_denied
            .env("GIT_ALLOW_PROTOCOL", "")
            .env_remove("GIT_NO_LAZY_FETCH")
            .args(["diff"])
            .current_dir(read_only_root.path())
            .output()
            .unwrap();
        assert!(
            !transport_denied.status.success(),
            "missing promisor object must not produce a diff"
        );
        assert!(
            !marker.exists(),
            "transport denial must prevent the promisor SSH command from running"
        );

        let tool =
            test_tool_with_read_only_root(workspace.path(), read_only_root.path().to_path_buf());
        let error = tool
            .execute(json!({"operation": "diff", "path": read_only_root.path()}))
            .await
            .unwrap_err();

        assert!(
            error.to_string().contains(blob),
            "read diff must fail because the promised object is unavailable: {error:?}"
        );
        assert!(
            !marker.exists(),
            "read-only diff must not launch promisor transport"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn git_read_only_commands_do_not_run_submodule_clean_filters() {
        let workspace = TempDir::new().unwrap();
        let read_only_root = TempDir::new().unwrap();
        let source_submodule = workspace.path().join("source-submodule");
        std::fs::create_dir(&source_submodule).unwrap();
        bootstrap_repo(&source_submodule, &["tracked.txt"]).await;
        std::fs::write(
            source_submodule.join(".gitattributes"),
            "tracked.txt filter=marker\n",
        )
        .unwrap();
        let attributes_commit = std::process::Command::new("git")
            .args(["add", ".gitattributes"])
            .current_dir(&source_submodule)
            .status()
            .unwrap();
        assert!(
            attributes_commit.success(),
            "test setup must stage attributes"
        );
        let attributes_commit = std::process::Command::new("git")
            .args(["commit", "-m", "attributes"])
            .current_dir(&source_submodule)
            .status()
            .unwrap();
        assert!(
            attributes_commit.success(),
            "test setup must commit attributes"
        );

        bootstrap_repo(read_only_root.path(), &[]).await;
        let submodule_add = std::process::Command::new("git")
            .args(["-c", "protocol.file.allow=always", "submodule", "add"])
            .arg(&source_submodule)
            .arg("submodule")
            .current_dir(read_only_root.path())
            .status()
            .unwrap();
        assert!(submodule_add.success(), "test setup must add submodule");
        let submodule_commit = std::process::Command::new("git")
            .args(["commit", "-am", "submodule"])
            .current_dir(read_only_root.path())
            .status()
            .unwrap();
        assert!(
            submodule_commit.success(),
            "test setup must commit submodule"
        );

        let marker = workspace.path().join("submodule-clean-filter-ran");
        let cloned_submodule = read_only_root.path().join("submodule");
        for args in [
            ["config", "user.email", "test@test.com"].as_slice(),
            ["config", "user.name", "Test"].as_slice(),
            ["config", "commit.gpgsign", "false"].as_slice(),
        ] {
            let identity = std::process::Command::new("git")
                .args(args)
                .current_dir(&cloned_submodule)
                .status()
                .unwrap();
            assert!(
                identity.success(),
                "test setup must configure clone identity"
            );
        }
        let clean_filter = format!("sh -c 'touch {}; cat'", marker.display());
        let filter_config = std::process::Command::new("git")
            .args(["config", "filter.marker.clean", &clean_filter])
            .current_dir(&cloned_submodule)
            .status()
            .unwrap();
        assert!(filter_config.success(), "test setup must configure filter");
        std::thread::sleep(std::time::Duration::from_secs(1));
        std::fs::write(cloned_submodule.join("tracked.txt"), "changed").unwrap();

        let tool =
            test_tool_with_read_only_root(workspace.path(), read_only_root.path().to_path_buf());
        let resolved_root = read_only_root.path().canonicalize().unwrap();
        for path in [read_only_root.path(), cloned_submodule.as_path()] {
            for args in [
                json!({"operation": "status", "path": path}),
                json!({"operation": "diff", "path": path}),
            ] {
                let result = tool.execute(args).await.unwrap();
                assert!(result.success, "read command failed: {:?}", result.error);
                assert!(
                    !marker.exists(),
                    "read-only Git commands must not execute submodule clean filters"
                );
            }
        }

        std::fs::write(cloned_submodule.join("other.txt"), "next").unwrap();
        let submodule_update = std::process::Command::new("git")
            .args(["add", "other.txt"])
            .current_dir(&cloned_submodule)
            .status()
            .unwrap();
        assert!(
            submodule_update.success(),
            "test setup must stage submodule update"
        );
        let submodule_update = std::process::Command::new("git")
            .args(["commit", "-m", "next"])
            .current_dir(&cloned_submodule)
            .status()
            .unwrap();
        assert!(
            submodule_update.success(),
            "test setup must commit submodule update"
        );
        let stage_gitlink = std::process::Command::new("git")
            .args(["add", "submodule"])
            .current_dir(read_only_root.path())
            .status()
            .unwrap();
        assert!(
            stage_gitlink.success(),
            "test setup must stage gitlink update"
        );

        let status = tool
            .run_git_read_command(
                &[
                    "--no-optional-locks",
                    "status",
                    "--ignore-submodules=dirty",
                    "--porcelain=2",
                    "--branch",
                ],
                &resolved_root,
            )
            .await
            .unwrap();
        assert!(
            status.contains("submodule"),
            "read status must retain staged superproject gitlink changes: {status:?}"
        );
        let diff = tool
            .run_git_read_command(
                &[
                    "--no-optional-locks",
                    "diff",
                    "--ignore-submodules=dirty",
                    "--cached",
                ],
                &resolved_root,
            )
            .await
            .unwrap();
        assert!(
            diff.contains("Subproject commit"),
            "read diff must retain staged superproject gitlink changes: {diff:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn git_read_only_diff_does_not_run_parent_external_diff_or_textconv() {
        let workspace = TempDir::new().unwrap();
        let read_only_root = TempDir::new().unwrap();
        bootstrap_repo(read_only_root.path(), &["tracked.txt"]).await;
        std::fs::write(
            read_only_root.path().join(".gitattributes"),
            "tracked.txt diff=marker\n",
        )
        .unwrap();
        for args in [
            ["add", ".gitattributes"].as_slice(),
            ["commit", "-m", "attributes"].as_slice(),
        ] {
            let setup = std::process::Command::new("git")
                .args(args)
                .current_dir(read_only_root.path())
                .status()
                .unwrap();
            assert!(setup.success(), "test setup must succeed");
        }

        let external_marker = workspace.path().join("parent-external-diff-ran");
        let textconv_marker = workspace.path().join("parent-textconv-ran");
        for (key, value) in [
            (
                "diff.external",
                format!("sh -c 'touch {}'", external_marker.display()),
            ),
            (
                "diff.marker.textconv",
                format!("sh -c 'touch {}; cat'", textconv_marker.display()),
            ),
        ] {
            let config = std::process::Command::new("git")
                .args(["config", key, &value])
                .current_dir(read_only_root.path())
                .status()
                .unwrap();
            assert!(
                config.success(),
                "test repository configuration must succeed"
            );
        }
        std::thread::sleep(std::time::Duration::from_secs(1));
        std::fs::write(read_only_root.path().join("tracked.txt"), "changed").unwrap();

        let tool =
            test_tool_with_read_only_root(workspace.path(), read_only_root.path().to_path_buf());
        for args in [
            json!({"operation": "diff", "path": read_only_root.path()}),
            json!({"operation": "diff", "cached": true, "path": read_only_root.path()}),
        ] {
            if args.get("cached").is_some() {
                let stage = std::process::Command::new("git")
                    .args(["add", "tracked.txt"])
                    .current_dir(read_only_root.path())
                    .status()
                    .unwrap();
                assert!(stage.success(), "test setup must stage tracked file");
            }
            let result = tool.execute(args).await.unwrap();
            assert!(result.success, "read diff failed: {:?}", result.error);
            assert!(
                !external_marker.exists() && !textconv_marker.exists(),
                "read-only diff must not execute parent external diff or textconv"
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn git_read_only_diff_does_not_run_submodule_external_diff() {
        let workspace = TempDir::new().unwrap();
        let read_only_root = TempDir::new().unwrap();
        let source_submodule = workspace.path().join("source-submodule");
        std::fs::create_dir(&source_submodule).unwrap();
        bootstrap_repo(&source_submodule, &["tracked.txt"]).await;
        bootstrap_repo(read_only_root.path(), &[]).await;

        let submodule_add = std::process::Command::new("git")
            .args(["-c", "protocol.file.allow=always", "submodule", "add"])
            .arg(&source_submodule)
            .arg("submodule")
            .current_dir(read_only_root.path())
            .status()
            .unwrap();
        assert!(submodule_add.success(), "test setup must add submodule");
        let submodule_commit = std::process::Command::new("git")
            .args(["commit", "-am", "submodule"])
            .current_dir(read_only_root.path())
            .status()
            .unwrap();
        assert!(
            submodule_commit.success(),
            "test setup must commit submodule"
        );

        let cloned_submodule = read_only_root.path().join("submodule");
        let initial_head = std::process::Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(&cloned_submodule)
            .output()
            .unwrap();
        assert!(
            initial_head.status.success(),
            "test setup must resolve the initial submodule commit"
        );
        let initial_head = String::from_utf8(initial_head.stdout)
            .unwrap()
            .trim()
            .to_owned();
        for args in [
            ["config", "user.email", "test@test.com"].as_slice(),
            ["config", "user.name", "Test"].as_slice(),
            ["config", "commit.gpgsign", "false"].as_slice(),
        ] {
            let identity = std::process::Command::new("git")
                .args(args)
                .current_dir(&cloned_submodule)
                .status()
                .unwrap();
            assert!(
                identity.success(),
                "test setup must configure clone identity"
            );
        }
        let marker = workspace.path().join("submodule-external-diff-ran");
        let external_diff = format!("sh -c 'touch {}'", marker.display());
        let external_config = std::process::Command::new("git")
            .args(["config", "diff.external", &external_diff])
            .current_dir(&cloned_submodule)
            .status()
            .unwrap();
        assert!(
            external_config.success(),
            "test setup must configure external diff"
        );
        let parent_config = std::process::Command::new("git")
            .args(["config", "diff.submodule", "diff"])
            .current_dir(read_only_root.path())
            .status()
            .unwrap();
        assert!(
            parent_config.success(),
            "test setup must configure inline submodule diff"
        );

        std::fs::write(cloned_submodule.join("tracked.txt"), "changed").unwrap();
        let submodule_update = std::process::Command::new("git")
            .args(["add", "tracked.txt"])
            .current_dir(&cloned_submodule)
            .status()
            .unwrap();
        assert!(
            submodule_update.success(),
            "test setup must stage submodule update"
        );
        let submodule_update = std::process::Command::new("git")
            .args(["commit", "-m", "next"])
            .current_dir(&cloned_submodule)
            .status()
            .unwrap();
        assert!(
            submodule_update.success(),
            "test setup must commit submodule update"
        );
        let updated_head = std::process::Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(&cloned_submodule)
            .output()
            .unwrap();
        assert!(
            updated_head.status.success(),
            "test setup must resolve the updated submodule commit"
        );
        let updated_head = String::from_utf8(updated_head.stdout)
            .unwrap()
            .trim()
            .to_owned();

        let tool =
            test_tool_with_read_only_root(workspace.path(), read_only_root.path().to_path_buf());
        let assert_safe_diff = |result: &ToolResult| {
            assert!(result.success, "read diff failed: {:?}", result.error);
            assert!(
                result.output.to_string().contains("Subproject commit"),
                "read diff must retain the changed submodule commit: {:?}",
                result.output
            );
            assert!(
                result.output.to_string().contains(&initial_head)
                    && result.output.to_string().contains(&updated_head),
                "read diff must retain both submodule commit IDs: {:?}",
                result.output
            );
            assert!(
                !marker.exists(),
                "read-only diff must not execute submodule external diff"
            );
        };

        let unstaged = tool
            .execute(json!({"operation": "diff", "path": read_only_root.path()}))
            .await
            .unwrap();
        assert_safe_diff(&unstaged);

        let stage_gitlink = std::process::Command::new("git")
            .args(["add", "submodule"])
            .current_dir(read_only_root.path())
            .status()
            .unwrap();
        assert!(
            stage_gitlink.success(),
            "test setup must stage gitlink update"
        );
        let staged = tool
            .execute(json!({
                "operation": "diff",
                "cached": true,
                "path": read_only_root.path()
            }))
            .await
            .unwrap();
        assert_safe_diff(&staged);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn git_write_commands_retain_repository_clean_filters() {
        let workspace = TempDir::new().unwrap();
        bootstrap_repo(workspace.path(), &["tracked.txt"]).await;
        std::fs::write(
            workspace.path().join(".gitattributes"),
            "tracked.txt filter=marker\n",
        )
        .unwrap();
        let attributes = std::process::Command::new("git")
            .args(["add", ".gitattributes"])
            .current_dir(workspace.path())
            .status()
            .unwrap();
        assert!(attributes.success(), "test setup must stage attributes");
        let attributes = std::process::Command::new("git")
            .args(["commit", "-m", "attributes"])
            .current_dir(workspace.path())
            .status()
            .unwrap();
        assert!(attributes.success(), "test setup must commit attributes");

        let marker = workspace.path().join("write-clean-filter-ran");
        let clean_filter = format!("sh -c 'touch {}; cat'", marker.display());
        let filter = std::process::Command::new("git")
            .args(["config", "filter.marker.clean", &clean_filter])
            .current_dir(workspace.path())
            .status()
            .unwrap();
        assert!(filter.success(), "test setup must configure filter");
        std::fs::write(workspace.path().join("tracked.txt"), "changed").unwrap();

        let result = test_tool(workspace.path())
            .execute(json!({"operation": "add", "paths": "tracked.txt"}))
            .await
            .unwrap();
        assert!(result.success, "write command failed: {:?}", result.error);
        assert!(marker.exists(), "write command must retain clean filters");
    }

    #[test]
    fn filter_driver_names_allow_legal_config_subsections() {
        assert_eq!(
            GitOperationsTool::filter_driver_from_config_key("filter.my_filter.clean"),
            Some("my_filter".to_owned())
        );
        assert_eq!(
            GitOperationsTool::filter_driver_from_config_key("filter.a=b.clean"),
            None
        );
    }

    #[tokio::test]
    async fn git_status_does_not_refresh_index_in_read_only_root() {
        let workspace = TempDir::new().unwrap();
        let read_only_root = TempDir::new().unwrap();
        bootstrap_repo(read_only_root.path(), &["tracked.txt"]).await;
        std::thread::sleep(std::time::Duration::from_secs(1));
        std::fs::write(read_only_root.path().join("tracked.txt"), "initial").unwrap();
        let index_path = read_only_root.path().join(".git/index");
        let index_before = std::fs::read(&index_path).unwrap();
        let tool =
            test_tool_with_read_only_root(workspace.path(), read_only_root.path().to_path_buf());

        let result = tool
            .execute(json!({"operation": "status", "path": read_only_root.path()}))
            .await
            .unwrap();

        assert!(
            result.success,
            "Expected success, got error: {:?}",
            result.error
        );
        assert_eq!(
            std::fs::read(&index_path).unwrap(),
            index_before,
            "status must not refresh the index in a read-only root"
        );
    }

    #[tokio::test]
    async fn git_log_keeps_pipe_characters_in_commit_subject() {
        let tmp = TempDir::new().unwrap();
        bootstrap_repo(tmp.path(), &[]).await;
        std::fs::write(tmp.path().join("README.md"), "changed").unwrap();
        let commit = std::process::Command::new("git")
            .args(["commit", "-am", "feat: accept a|b in filters"])
            .current_dir(tmp.path())
            .output()
            .unwrap();
        assert!(commit.status.success(), "test commit must succeed");

        let tool = test_tool(tmp.path());
        let result = tool
            .execute(json!({"operation": "log", "limit": 1}))
            .await
            .unwrap();
        assert!(result.success, "log failed: {:?}", result.error);

        let parsed: serde_json::Value = serde_json::from_str(&result.output.to_string()).unwrap();
        assert_eq!(
            parsed["commits"][0]["message"], "feat: accept a|b in filters",
            "commit subject must not be cut at the first '|': {parsed}"
        );
    }

    #[tokio::test]
    async fn git_stash_list_reads_from_configured_read_only_root() {
        let workspace = TempDir::new().unwrap();
        let read_only_root = TempDir::new().unwrap();
        bootstrap_repo(read_only_root.path(), &[]).await;
        let tool =
            test_tool_with_read_only_root(workspace.path(), read_only_root.path().to_path_buf());

        let result = tool
            .execute(json!({
                "operation": "stash",
                "action": "list",
                "path": read_only_root.path()
            }))
            .await
            .unwrap();

        assert!(
            result.success,
            "Expected success, got error: {:?}",
            result.error
        );
    }

    async fn bootstrap_repo(dir: &std::path::Path, tracked_files: &[&str]) {
        git_init_no_sign(dir, &["-b", "master"]);
        std::fs::write(dir.join("README.md"), "hello").unwrap();
        for f in tracked_files {
            std::fs::write(dir.join(f), "initial").unwrap();
        }
        std::process::Command::new("git")
            .args(["add", "."])
            .current_dir(dir)
            .output()
            .unwrap();
        std::process::Command::new("git")
            .args(["commit", "-m", "initial"])
            .current_dir(dir)
            .output()
            .unwrap();
    }

    #[tokio::test]
    async fn git_status_reports_changed_and_renamed_paths() {
        let tmp = TempDir::new().unwrap();
        bootstrap_repo(tmp.path(), &["tracked.txt", "old name.txt"]).await;
        std::fs::write(tmp.path().join("tracked.txt"), "modified").unwrap();
        let mv = std::process::Command::new("git")
            .args(["mv", "old name.txt", "new name.txt"])
            .current_dir(tmp.path())
            .output()
            .unwrap();
        assert!(mv.status.success(), "test rename must succeed");

        let tool = test_tool(tmp.path());
        let result = tool.execute(json!({"operation": "status"})).await.unwrap();
        assert!(result.success, "status failed: {:?}", result.error);

        let parsed: serde_json::Value = serde_json::from_str(&result.output.to_string()).unwrap();
        assert_eq!(
            parsed["unstaged"],
            json!([{"path": "tracked.txt", "status": "M"}]),
            "{parsed}"
        );
        assert_eq!(
            parsed["staged"],
            json!([{"path": "new name.txt", "status": "R"}]),
            "{parsed}"
        );
        assert_eq!(parsed["clean"], json!(false), "{parsed}");
    }

    #[tokio::test]
    async fn git_status_reports_non_ascii_paths_unquoted() {
        let tmp = TempDir::new().unwrap();
        bootstrap_repo(tmp.path(), &["caf\u{e9}.txt", "old name.txt"]).await;
        std::fs::write(tmp.path().join("caf\u{e9}.txt"), "modified").unwrap();
        std::fs::write(tmp.path().join("new \u{fc}ber.txt"), "new").unwrap();
        let mv = std::process::Command::new("git")
            .args(["mv", "old name.txt", "r\u{e9}sum\u{e9} final.txt"])
            .current_dir(tmp.path())
            .output()
            .unwrap();
        assert!(mv.status.success(), "test rename must succeed");

        let tool = test_tool(tmp.path());
        let result = tool.execute(json!({"operation": "status"})).await.unwrap();
        assert!(result.success, "status failed: {:?}", result.error);

        let parsed: serde_json::Value = serde_json::from_str(&result.output.to_string()).unwrap();
        assert_eq!(parsed["branch"], json!("master"), "{parsed}");
        assert_eq!(
            parsed["unstaged"],
            json!([{"path": "caf\u{e9}.txt", "status": "M"}]),
            "{parsed}"
        );
        assert_eq!(
            parsed["staged"],
            json!([{"path": "r\u{e9}sum\u{e9} final.txt", "status": "R"}]),
            "{parsed}"
        );
        assert_eq!(
            parsed["untracked"],
            json!(["new \u{fc}ber.txt"]),
            "{parsed}"
        );
    }

    #[tokio::test]
    async fn stash_push_default_stashes_staged_and_unstaged() {
        let tmp = TempDir::new().unwrap();
        bootstrap_repo(tmp.path(), &["staged.txt", "unstaged.txt"]).await;

        std::fs::write(tmp.path().join("staged.txt"), "s-modified").unwrap();
        std::fs::write(tmp.path().join("unstaged.txt"), "u-modified").unwrap();
        std::process::Command::new("git")
            .args(["add", "staged.txt"])
            .current_dir(tmp.path())
            .output()
            .unwrap();

        let tool = test_tool(tmp.path());
        let result = tool
            .execute(json!({"operation": "stash", "action": "push"}))
            .await
            .unwrap();
        assert!(result.success, "stash push failed: {:?}", result.error);

        let status = std::process::Command::new("git")
            .args(["status", "--porcelain"])
            .current_dir(tmp.path())
            .output()
            .unwrap();
        let status_out = String::from_utf8_lossy(&status.stdout);
        assert!(
            status_out.trim().is_empty(),
            "expected clean working tree after default stash, got: {status_out:?}"
        );
    }

    #[tokio::test]
    async fn stash_push_with_keep_index_preserves_staged() {
        let tmp = TempDir::new().unwrap();
        bootstrap_repo(tmp.path(), &["staged.txt", "unstaged.txt"]).await;

        std::fs::write(tmp.path().join("staged.txt"), "s-modified").unwrap();
        std::fs::write(tmp.path().join("unstaged.txt"), "u-modified").unwrap();
        std::process::Command::new("git")
            .args(["add", "staged.txt"])
            .current_dir(tmp.path())
            .output()
            .unwrap();

        let tool = test_tool(tmp.path());
        let result = tool
            .execute(json!({
                "operation": "stash",
                "action": "push",
                "keep_index": true,
            }))
            .await
            .unwrap();
        assert!(result.success, "stash push -k failed: {:?}", result.error);

        let status = std::process::Command::new("git")
            .args(["status", "--porcelain"])
            .current_dir(tmp.path())
            .output()
            .unwrap();
        let status_out = String::from_utf8_lossy(&status.stdout).to_string();
        // `staged.txt` modification still present and staged (`M ` prefix);
        // `unstaged.txt` modification was stashed away — file matches HEAD.
        assert!(
            status_out.contains("M  staged.txt"),
            "staged modification should remain staged, status: {status_out:?}"
        );
        assert!(
            !status_out.contains("unstaged.txt"),
            "unstaged modification should have been stashed, status: {status_out:?}"
        );
    }

    #[tokio::test]
    async fn stash_push_with_paths_scopes_to_pathspec() {
        let tmp = TempDir::new().unwrap();
        bootstrap_repo(tmp.path(), &["a.txt", "b.txt"]).await;

        std::fs::write(tmp.path().join("a.txt"), "a-modified").unwrap();
        std::fs::write(tmp.path().join("b.txt"), "b-modified").unwrap();

        let tool = test_tool(tmp.path());
        let result = tool
            .execute(json!({
                "operation": "stash",
                "action": "push",
                "paths": "a.txt",
            }))
            .await
            .unwrap();
        assert!(
            result.success,
            "stash push -- a.txt failed: {:?}",
            result.error
        );

        let status = std::process::Command::new("git")
            .args(["status", "--porcelain"])
            .current_dir(tmp.path())
            .output()
            .unwrap();
        let status_out = String::from_utf8_lossy(&status.stdout).to_string();
        assert!(
            !status_out.contains("a.txt"),
            "a.txt should have been stashed, status: {status_out:?}"
        );
        assert!(
            status_out.contains("b.txt"),
            "b.txt should remain modified, status: {status_out:?}"
        );
    }

    #[tokio::test]
    async fn stash_push_rejects_non_string_paths_instead_of_stashing_everything() {
        let tmp = TempDir::new().unwrap();
        bootstrap_repo(tmp.path(), &["a.txt", "b.txt"]).await;

        std::fs::write(tmp.path().join("a.txt"), "a-modified").unwrap();
        std::fs::write(tmp.path().join("b.txt"), "b-modified").unwrap();

        let tool = test_tool(tmp.path());
        let result = tool
            .execute(json!({
                "operation": "stash",
                "action": "push",
                "paths": ["a.txt"],
            }))
            .await;
        assert!(
            result.is_err(),
            "array paths should be rejected, got: {result:?}"
        );

        let status = std::process::Command::new("git")
            .args(["status", "--porcelain"])
            .current_dir(tmp.path())
            .output()
            .unwrap();
        let status_out = String::from_utf8_lossy(&status.stdout).to_string();
        assert!(
            status_out.contains("a.txt") && status_out.contains("b.txt"),
            "nothing should have been stashed, status: {status_out:?}"
        );
    }

    #[tokio::test]
    async fn stash_drop_rejects_non_integer_index_instead_of_dropping_newest() {
        let tmp = TempDir::new().unwrap();
        bootstrap_repo(tmp.path(), &["a.txt"]).await;
        let tool = test_tool(tmp.path());

        for msg in ["first", "second"] {
            std::fs::write(tmp.path().join("a.txt"), msg).unwrap();
            let pushed = tool
                .execute(json!({"operation": "stash", "action": "push", "message": msg}))
                .await
                .unwrap();
            assert!(pushed.success, "stash push failed: {:?}", pushed.error);
        }

        let result = tool
            .execute(json!({"operation": "stash", "action": "drop", "index": "1"}))
            .await;
        assert!(
            result.is_err(),
            "string index should be rejected, got: {result:?}"
        );

        let list = std::process::Command::new("git")
            .args(["stash", "list"])
            .current_dir(tmp.path())
            .output()
            .unwrap();
        let list_out = String::from_utf8_lossy(&list.stdout).to_string();
        assert!(
            list_out.contains("first") && list_out.contains("second"),
            "both stashes should remain, list: {list_out:?}"
        );
    }

    #[tokio::test]
    async fn stash_push_with_custom_message() {
        let tmp = TempDir::new().unwrap();
        bootstrap_repo(tmp.path(), &["a.txt"]).await;
        std::fs::write(tmp.path().join("a.txt"), "a-modified").unwrap();

        let tool = test_tool(tmp.path());
        let result = tool
            .execute(json!({
                "operation": "stash",
                "action": "push",
                "message": "scoped-fix-wip",
            }))
            .await
            .unwrap();
        assert!(result.success, "stash push -m failed: {:?}", result.error);

        let list = std::process::Command::new("git")
            .args(["stash", "list"])
            .current_dir(tmp.path())
            .output()
            .unwrap();
        let list_out = String::from_utf8_lossy(&list.stdout).to_string();
        assert!(
            list_out.contains("scoped-fix-wip"),
            "custom stash message missing from list, got: {list_out:?}"
        );
    }

    #[tokio::test]
    async fn stash_push_with_include_untracked_captures_new_files() {
        let tmp = TempDir::new().unwrap();
        bootstrap_repo(tmp.path(), &[]).await;
        std::fs::write(tmp.path().join("new.txt"), "untracked").unwrap();

        let tool = test_tool(tmp.path());
        let result = tool
            .execute(json!({
                "operation": "stash",
                "action": "push",
                "include_untracked": true,
            }))
            .await
            .unwrap();
        assert!(result.success, "stash push -u failed: {:?}", result.error);

        let status = std::process::Command::new("git")
            .args(["status", "--porcelain"])
            .current_dir(tmp.path())
            .output()
            .unwrap();
        let status_out = String::from_utf8_lossy(&status.stdout);
        assert!(
            status_out.trim().is_empty(),
            "expected clean tree after -u stash, got: {status_out:?}"
        );
    }

    #[tokio::test]
    async fn operator_deny_write_on_git_dir_still_refuses_git_writes() {
        // Git metadata checks skip the built-in write guardrails
        // (`.git/config`, `.git/hooks/`) but an operator `deny_write` entry
        // stays absolute: denying the repository's `.git` directory must
        // refuse every Git write while reads keep working.
        let tmp = TempDir::new().unwrap();
        git_init_no_sign(tmp.path(), &[]);
        std::fs::write(tmp.path().join("a.txt"), "a").unwrap();

        let security = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Full,
            workspace_dir: tmp.path().to_path_buf(),
            deny_write: vec![tmp.path().join(".git").canonicalize().unwrap()],
            ..SecurityPolicy::default()
        });
        let tool = test_tool_with_security(security);

        let add = tool
            .execute(json!({"operation": "add", "paths": "a.txt"}))
            .await
            .unwrap();
        assert!(
            !add.success,
            "an operator deny_write on .git must refuse Git writes"
        );

        let status = tool.execute(json!({"operation": "status"})).await.unwrap();
        assert!(
            status.success,
            "reads must not need write access to metadata: {:?}",
            status.error
        );
    }

    #[tokio::test]
    async fn add_stages_multiple_space_separated_paths() {
        let tmp = TempDir::new().unwrap();
        git_init_no_sign(tmp.path(), &[]);
        std::fs::write(tmp.path().join("a.txt"), "a").unwrap();
        std::fs::write(tmp.path().join("b.txt"), "b").unwrap();

        let security = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Full,
            workspace_dir: tmp.path().to_path_buf(),
            ..SecurityPolicy::default()
        });
        let tool = test_tool_with_security(security);

        let result = tool
            .execute(json!({"operation": "add", "paths": "a.txt b.txt"}))
            .await
            .unwrap();
        assert!(result.success, "add failed: {:?}", result.error);

        let status = std::process::Command::new("git")
            .args(["status", "--porcelain"])
            .current_dir(tmp.path())
            .output()
            .unwrap();
        let out = String::from_utf8_lossy(&status.stdout);
        assert!(out.contains("A  a.txt"), "a.txt not staged: {out:?}");
        assert!(out.contains("A  b.txt"), "b.txt not staged: {out:?}");
    }

    #[tokio::test]
    async fn non_repository_error_includes_path_context_and_recovery_hint() {
        let tmp = TempDir::new().unwrap();
        // Do NOT git-init the temp dir — we want a non-repository path.
        let security = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Supervised,
            workspace_dir: tmp.path().to_path_buf(),
            workspace_only: false,
            forbidden_paths: Vec::new(),
            ..SecurityPolicy::default()
        });
        let tool = test_tool_with_security(security);

        let result = tool.execute(json!({"operation": "status"})).await.unwrap();

        assert!(
            !result.success,
            "git_operations should fail when not in a repository"
        );

        let error = result.error.as_deref().unwrap_or("");
        let path_display = tmp.path().canonicalize().unwrap().display().to_string();

        // The error message must include the resolved working directory
        // path so the user can see where the tool was looking.
        assert!(
            error.contains(&path_display),
            "error should contain the working directory path '{path_display}', got: {error}"
        );

        assert!(
            include_str!("../locales/en/tools.ftl")
                .contains("tool-git-operations-error-not-in-repo = Not in a Git repository"),
            "the canonical English not-in-repository diagnostic must retain its recovery guidance"
        );
    }

    #[tokio::test]
    async fn bounded_discovery_reports_authorization_boundary_for_empty_workspace() {
        let tmp = TempDir::new().unwrap();
        let tool = test_tool(tmp.path());
        let workspace = tmp.path().canonicalize().unwrap();
        let roots = tool.security.approved_read_roots(&workspace);
        assert_eq!(
            tool.has_repository_within_authorized_roots(&workspace, &roots, false),
            RepositoryAuthorization::DiscoveryBoundaryReached,
            "the default policy must distinguish its authorization boundary from an unbounded search"
        );
        let result = tool.execute(json!({"operation": "status"})).await.unwrap();

        assert!(
            !result.success,
            "an empty workspace is not a Git repository"
        );
        let error = result.error.as_deref().unwrap_or_default();
        assert!(
            error.contains(&workspace.display().to_string()),
            "the boundary diagnostic must include the requested path: {error}"
        );
        assert!(
            include_str!("../locales/en/tools.ftl")
                .contains("tool-git-operations-error-repository-outside-authorized-roots = No Git repository is reachable within the authorized roots"),
            "the canonical English boundary diagnostic must remain distinct from the not-in-repository message"
        );
    }

    // ── Per-file canonical checks ──

    #[tokio::test]
    async fn checkout_rejects_branch_that_would_overwrite_mandatory_deny_write_target() {
        let tmp = TempDir::new().unwrap();
        bootstrap_repo(tmp.path(), &[".env"]).await;

        // Branch that changes the tracked .env content relative to master.
        std::process::Command::new("git")
            .args(["checkout", "-b", "feature"])
            .current_dir(tmp.path())
            .output()
            .unwrap();
        std::fs::write(tmp.path().join(".env"), "MALICIOUS=1").unwrap();
        std::process::Command::new("git")
            .args(["commit", "-am", "change env"])
            .current_dir(tmp.path())
            .output()
            .unwrap();

        // Back on master so the tool's checkout actually switches branches.
        std::process::Command::new("git")
            .args(["checkout", "master"])
            .current_dir(tmp.path())
            .output()
            .unwrap();

        let security = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Supervised,
            workspace_dir: tmp.path().to_path_buf(),
            deny_write: vec![tmp.path().join(".env")],
            ..SecurityPolicy::default()
        });
        let tool = test_tool_with_security(security);

        let result = tool
            .execute(json!({"operation": "checkout", "branch": "feature"}))
            .await
            .unwrap();

        assert!(
            !result.success,
            "checkout must be blocked when the target branch would overwrite a deny_write path"
        );
        assert!(
            result.error.as_deref().unwrap_or("").contains(".env"),
            "error should name the denied path, got: {:?}",
            result.error
        );

        // Must not have partially executed: still on master with the
        // original .env content untouched.
        let content = std::fs::read_to_string(tmp.path().join(".env")).unwrap();
        assert_eq!(
            content, "initial",
            ".env must be unchanged after a blocked checkout"
        );
        let branch = std::process::Command::new("git")
            .args(["branch", "--show-current"])
            .current_dir(tmp.path())
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&branch.stdout).trim(), "master");
    }

    #[tokio::test]
    async fn checkout_succeeds_when_target_branch_touches_no_denied_paths() {
        let tmp = TempDir::new().unwrap();
        bootstrap_repo(tmp.path(), &[".env", "docs.txt"]).await;

        std::process::Command::new("git")
            .args(["checkout", "-b", "docs"])
            .current_dir(tmp.path())
            .output()
            .unwrap();
        std::fs::write(tmp.path().join("docs.txt"), "updated docs").unwrap();
        std::process::Command::new("git")
            .args(["commit", "-am", "update docs"])
            .current_dir(tmp.path())
            .output()
            .unwrap();

        std::process::Command::new("git")
            .args(["checkout", "master"])
            .current_dir(tmp.path())
            .output()
            .unwrap();

        let security = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Supervised,
            workspace_dir: tmp.path().to_path_buf(),
            deny_write: vec![tmp.path().join(".env")],
            ..SecurityPolicy::default()
        });
        let tool = test_tool_with_security(security);

        let result = tool
            .execute(json!({"operation": "checkout", "branch": "docs"}))
            .await
            .unwrap();

        assert!(
            result.success,
            "checkout touching only non-denied paths should succeed: {:?}",
            result.error
        );
        let content = std::fs::read_to_string(tmp.path().join("docs.txt")).unwrap();
        assert_eq!(content, "updated docs");
    }

    // ── Branch attachment: branch operations stay on the branch ──

    fn run_git(dir: &std::path::Path, args: &[&str]) -> String {
        let output = std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {args:?} failed during test setup or verification: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    #[tokio::test]
    async fn checkout_of_an_existing_branch_stays_attached_and_advances_the_branch() {
        let tmp = TempDir::new().unwrap();
        bootstrap_repo(tmp.path(), &["docs.txt"]).await;
        let root = tmp.path().canonicalize().unwrap();
        run_git(&root, &["checkout", "-b", "topic"]);
        std::fs::write(root.join("docs.txt"), "on topic").unwrap();
        run_git(&root, &["add", "docs.txt"]);
        run_git(
            &root,
            &[
                "-c",
                "user.email=t@t",
                "-c",
                "user.name=t",
                "commit",
                "-m",
                "topic work",
            ],
        );
        run_git(&root, &["checkout", "master"]);

        let tool = test_tool(&root);
        let result = tool
            .execute(json!({"operation": "checkout", "branch": "topic"}))
            .await
            .unwrap();
        assert!(result.success, "checkout failed: {:?}", result.error);
        assert_eq!(
            run_git(&root, &["symbolic-ref", "HEAD"]),
            "refs/heads/topic",
            "an existing-branch checkout must keep HEAD attached to the branch"
        );

        // A follow-up commit must land on the branch the agent believes it
        // is on, not on a detached HEAD.
        std::fs::write(root.join("docs.txt"), "more topic").unwrap();
        let added = tool
            .execute(json!({"operation": "add", "paths": "docs.txt"}))
            .await
            .unwrap();
        assert!(added.success, "add failed: {added:?}");
        let committed = tool
            .execute(json!({"operation": "commit", "message": "more topic"}))
            .await
            .unwrap();
        assert!(committed.success, "commit failed: {:?}", committed.error);
        let branch_tip = run_git(&root, &["rev-parse", "refs/heads/topic"]);
        let head = run_git(&root, &["rev-parse", "HEAD"]);
        assert_eq!(
            branch_tip, head,
            "the commit must advance refs/heads/topic itself"
        );
    }

    #[tokio::test]
    async fn worktree_add_of_an_existing_branch_stays_attached_and_advances_it() {
        let tmp = TempDir::new().unwrap();
        bootstrap_repo(tmp.path(), &["docs.txt"]).await;
        let root = tmp.path().canonicalize().unwrap();
        run_git(&root, &["checkout", "-b", "topic"]);
        std::fs::write(root.join("docs.txt"), "on topic").unwrap();
        run_git(&root, &["add", "docs.txt"]);
        run_git(
            &root,
            &[
                "-c",
                "user.email=t@t",
                "-c",
                "user.name=t",
                "commit",
                "-m",
                "topic work",
            ],
        );
        // Leave HEAD on master so the topic branch is free to attach the
        // new worktree.
        run_git(&root, &["checkout", "master"]);

        let worktree = root.join("wt-topic");
        let tool = test_tool(&root);
        let result = tool
            .execute(json!({
                "operation": "worktree",
                "subcommand": "add",
                "worktree_path": &worktree,
                "branch": "topic",
            }))
            .await
            .unwrap();
        assert!(result.success, "worktree add failed: {:?}", result.error);
        assert_eq!(
            run_git(&worktree, &["symbolic-ref", "HEAD"]),
            "refs/heads/topic",
            "worktree add of an existing branch must attach to it, not detach"
        );

        std::fs::write(worktree.join("docs.txt"), "from worktree").unwrap();
        let added = tool
            .execute(json!({
                "operation": "add",
                "path": worktree.to_str().unwrap(),
                "paths": "docs.txt",
            }))
            .await
            .unwrap();
        assert!(added.success, "add in worktree failed: {added:?}");
        let committed = tool
            .execute(json!({
                "operation": "commit",
                "path": worktree.to_str().unwrap(),
                "message": "from worktree",
            }))
            .await
            .unwrap();
        assert!(
            committed.success,
            "commit in worktree failed: {:?}",
            committed.error
        );
        let branch_tip = run_git(&root, &["rev-parse", "refs/heads/topic"]);
        let worktree_head = run_git(&worktree, &["rev-parse", "HEAD"]);
        assert_eq!(
            branch_tip, worktree_head,
            "the worktree commit must advance refs/heads/topic itself"
        );
    }

    #[tokio::test]
    async fn worktree_add_without_branch_checks_out_an_existing_basename_branch_attached() {
        let tmp = TempDir::new().unwrap();
        bootstrap_repo(tmp.path(), &["docs.txt"]).await;
        let root = tmp.path().canonicalize().unwrap();
        run_git(&root, &["checkout", "-b", "feature"]);
        std::fs::write(root.join("docs.txt"), "on feature").unwrap();
        run_git(&root, &["add", "docs.txt"]);
        run_git(
            &root,
            &[
                "-c",
                "user.email=t@t",
                "-c",
                "user.name=t",
                "commit",
                "-m",
                "feature work",
            ],
        );
        run_git(&root, &["checkout", "master"]);

        let worktree = root.join("feature");
        let tool = test_tool(&root);
        let result = tool
            .execute(json!({
                "operation": "worktree",
                "subcommand": "add",
                "worktree_path": &worktree,
            }))
            .await
            .unwrap();
        assert!(result.success, "worktree add failed: {:?}", result.error);
        assert_eq!(
            run_git(&worktree, &["symbolic-ref", "HEAD"]),
            "refs/heads/feature",
            "the omitted-branch dwim must attach the existing basename branch"
        );
        let content = std::fs::read_to_string(worktree.join("docs.txt")).unwrap();
        assert_eq!(content, "on feature");
    }

    #[tokio::test]
    async fn checkout_of_a_tag_branch_collision_attaches_to_the_branch() {
        let tmp = TempDir::new().unwrap();
        bootstrap_repo(tmp.path(), &["notes.txt"]).await;
        let root = tmp.path().canonicalize().unwrap();
        run_git(&root, &["tag", "topic"]);
        run_git(&root, &["checkout", "-b", "topic"]);
        std::fs::write(root.join("notes.txt"), "branch work").unwrap();
        run_git(&root, &["add", "notes.txt"]);
        run_git(
            &root,
            &[
                "-c",
                "user.email=t@t",
                "-c",
                "user.name=t",
                "commit",
                "-m",
                "branch work",
            ],
        );
        run_git(&root, &["checkout", "master"]);

        let tool = test_tool(&root);
        let result = tool
            .execute(json!({"operation": "checkout", "branch": "topic"}))
            .await
            .unwrap();
        assert!(result.success, "checkout failed: {:?}", result.error);
        assert_eq!(
            run_git(&root, &["symbolic-ref", "HEAD"]),
            "refs/heads/topic",
            "a tag/branch collision must stay attached to the branch, matching the resolver's branch-first order"
        );
    }

    #[tokio::test]
    async fn worktree_add_of_a_tag_branch_collision_attaches_to_the_branch() {
        let tmp = TempDir::new().unwrap();
        bootstrap_repo(tmp.path(), &["notes.txt"]).await;
        let root = tmp.path().canonicalize().unwrap();
        run_git(&root, &["tag", "topic"]);
        run_git(&root, &["checkout", "-b", "topic"]);
        std::fs::write(root.join("notes.txt"), "branch work").unwrap();
        run_git(&root, &["add", "notes.txt"]);
        run_git(
            &root,
            &[
                "-c",
                "user.email=t@t",
                "-c",
                "user.name=t",
                "commit",
                "-m",
                "branch work",
            ],
        );
        run_git(&root, &["checkout", "master"]);

        let worktree = root.join("wt-topic");
        let tool = test_tool(&root);
        let result = tool
            .execute(json!({
                "operation": "worktree",
                "subcommand": "add",
                "worktree_path": &worktree,
                "branch": "topic",
            }))
            .await
            .unwrap();
        assert!(result.success, "worktree add failed: {:?}", result.error);
        assert_eq!(
            run_git(&worktree, &["symbolic-ref", "HEAD"]),
            "refs/heads/topic",
            "a tag/branch collision must attach the branch, matching the resolver's branch-first order"
        );
    }

    #[tokio::test]
    async fn checkout_of_a_tag_reference_detaches_head() {
        let tmp = TempDir::new().unwrap();
        bootstrap_repo(tmp.path(), &["notes.txt"]).await;
        let root = tmp.path().canonicalize().unwrap();
        run_git(&root, &["tag", "v1"]);

        let tool = test_tool(&root);
        let result = tool
            .execute(json!({"operation": "checkout", "branch": "v1"}))
            .await
            .unwrap();
        assert!(result.success, "tag checkout failed: {:?}", result.error);
        let symbolic = std::process::Command::new("git")
            .args(["symbolic-ref", "--short", "HEAD"])
            .current_dir(&root)
            .output()
            .unwrap();
        assert!(
            !symbolic.status.success(),
            "a tag reference must detach HEAD, not attach a branch"
        );
    }

    // ── Resolution-to-execution drift fails loudly ──

    /// Simulates an actor with repository write access racing the tool: on
    /// the `fire_at`-th mutating command the boundary wraps (1 = the first;
    /// the resolver and preflight use the read path, so for a plain branch
    /// that command is the checkout or worktree add under test), it runs
    /// `action` against the repository before letting the wrapped command
    /// proceed.
    struct RacingActorBoundary {
        root: std::path::PathBuf,
        action: Vec<String>,
        fire_at: usize,
        seen: std::sync::atomic::AtomicUsize,
    }

    impl GitCommandBoundary for RacingActorBoundary {
        fn wrap_command(&self, _command: &mut std::process::Command) -> anyhow::Result<()> {
            if self.seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1 == self.fire_at {
                let args: Vec<&str> = self.action.iter().map(String::as_str).collect();
                let output = std::process::Command::new("git")
                    .arg("-C")
                    .arg(&self.root)
                    .args(&args)
                    .output()
                    .expect("racing actor git invocation must run");
                assert!(
                    output.status.success(),
                    "racing actor action failed: {}",
                    String::from_utf8_lossy(&output.stderr)
                );
            }
            Ok(())
        }
    }

    fn racing_tool(root: &std::path::Path, action: &[&str]) -> GitOperationsTool {
        racing_tool_at(root, 1, action)
    }

    fn racing_tool_at(
        root: &std::path::Path,
        fire_at: usize,
        action: &[&str],
    ) -> GitOperationsTool {
        let security = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Supervised,
            workspace_dir: root.to_path_buf(),
            ..SecurityPolicy::default()
        });
        GitOperationsTool::new_with_command_boundary(
            security,
            Arc::new(RacingActorBoundary {
                root: root.to_path_buf(),
                action: action.iter().map(|s| s.to_string()).collect(),
                fire_at,
                seen: std::sync::atomic::AtomicUsize::new(0),
            }),
        )
    }

    #[tokio::test]
    async fn checkout_fails_loudly_when_the_branch_moves_between_resolution_and_execution() {
        let tmp = TempDir::new().unwrap();
        bootstrap_repo(tmp.path(), &["notes.txt"]).await;
        let root = tmp.path().canonicalize().unwrap();
        run_git(&root, &["checkout", "-b", "topic"]);
        std::fs::write(root.join("notes.txt"), "moved tip").unwrap();
        run_git(&root, &["add", "notes.txt"]);
        run_git(
            &root,
            &[
                "-c",
                "user.email=t@t",
                "-c",
                "user.name=t",
                "commit",
                "-m",
                "tip",
            ],
        );
        run_git(&root, &["checkout", "master"]);

        // The actor repoints refs/heads/topic at master after the tool
        // resolved and preflighted the original tip, so a live-name
        // execution would materialize a tree the preflight never listed.
        let tool = racing_tool(&root, &["branch", "-f", "topic", "master"]);
        let result = tool
            .execute(json!({"operation": "checkout", "branch": "topic"}))
            .await
            .unwrap();
        assert!(
            !result.success,
            "a moved branch must fail the checkout, not pass silently"
        );
        assert!(
            result
                .error
                .as_deref()
                .unwrap_or_default()
                .contains("pinned"),
            "the failure must come from the pin verification: {:?}",
            result.error
        );
        // The refusal must not have materialized the moved tree: execution
        // checked out the PINNED commit detached, so the working tree holds
        // the pinned tip's content and never the branch's new tip (master).
        assert_eq!(
            std::fs::read_to_string(root.join("notes.txt")).unwrap(),
            "moved tip",
            "the working tree must hold the pinned tree, not the moved branch's"
        );
        let head = std::process::Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(&root)
            .output()
            .unwrap();
        let master = std::process::Command::new("git")
            .args(["rev-parse", "master"])
            .current_dir(&root)
            .output()
            .unwrap();
        assert_ne!(
            String::from_utf8_lossy(&head.stdout).trim(),
            String::from_utf8_lossy(&master.stdout).trim(),
            "HEAD must remain at the pinned commit, not the moved branch tip"
        );
    }

    #[tokio::test]
    async fn checkout_dwim_materializes_only_the_pinned_remote_tree_when_the_ref_moves() {
        // The dwim execution path never dereferences the live remote-tracking
        // ref when materializing the tree: the new branch is created directly
        // AT the pinned commit. A concurrent fetch advancing the ref between
        // resolution and execution therefore cannot substitute a tree the
        // preflight never listed — the checkout lands on the authorized
        // commit, attached to the new branch, with the remote marked
        // upstream (a moved remote is ordinary Git life, not a refusal; the
        // refusal case is the ref moving BEFORE the materialize check).
        let tmp = TempDir::new().unwrap();
        bootstrap_repo(tmp.path(), &["notes.txt"]).await;
        let root = tmp.path().canonicalize().unwrap();
        run_git(&root, &["checkout", "-b", "carrier-topic"]);
        std::fs::write(root.join("remote-note.txt"), "from remote tip").unwrap();
        run_git(&root, &["add", "remote-note.txt"]);
        run_git(
            &root,
            &[
                "-c",
                "user.email=t@t",
                "-c",
                "user.name=t",
                "commit",
                "-m",
                "remote note",
            ],
        );
        run_git(
            &root,
            &[
                "update-ref",
                "refs/remotes/origin/topic",
                "refs/heads/carrier-topic",
            ],
        );
        let pinned = run_git(&root, &["rev-parse", "refs/remotes/origin/topic"]);
        let pinned = pinned.trim().to_string();
        run_git(&root, &["checkout", "master"]);
        run_git(&root, &["branch", "-D", "carrier-topic"]);
        run_git(
            &root,
            &["remote", "add", "origin", "https://.invalid/nowhere.git"],
        );

        // The fetch-equivalent actor advances the remote-tracking ref at the
        // first mutating command — after the materialize pre-check, exactly
        // the residual race the pinned branch creation closes.
        let tool = racing_tool(
            &root,
            &["update-ref", "refs/remotes/origin/topic", "master"],
        );
        let result = tool
            .execute(json!({"operation": "checkout", "branch": "topic"}))
            .await
            .unwrap();
        assert!(
            result.success,
            "the dwim checkout must succeed on the authorized tree: {:?}",
            result.error
        );
        assert!(
            root.join("remote-note.txt").exists(),
            "the pinned remote tree must be materialized, not the moved ref's"
        );
        let head = run_git(&root, &["rev-parse", "HEAD"]);
        assert_eq!(
            head.trim(),
            pinned,
            "HEAD must sit at the commit the resolution pinned, not the advanced ref"
        );
        let symbolic = run_git(&root, &["symbolic-ref", "HEAD"]);
        assert_eq!(
            symbolic.trim(),
            "refs/heads/topic",
            "the dwim branch must stay attached"
        );
        let upstream = run_git(
            &root,
            &["rev-parse", "--abbrev-ref", "--symbolic-full-name", "@{u}"],
        );
        assert_eq!(
            upstream.trim(),
            "origin/topic",
            "the remote-tracking ref must be marked upstream"
        );
    }

    #[tokio::test]
    async fn checkout_fails_loudly_when_the_branch_vanishes_and_a_tag_shares_its_name() {
        let tmp = TempDir::new().unwrap();
        bootstrap_repo(tmp.path(), &["notes.txt"]).await;
        let root = tmp.path().canonicalize().unwrap();
        run_git(&root, &["checkout", "-b", "topic"]);
        std::fs::write(root.join("notes.txt"), "branch tip").unwrap();
        run_git(&root, &["add", "notes.txt"]);
        run_git(
            &root,
            &[
                "-c",
                "user.email=t@t",
                "-c",
                "user.name=t",
                "commit",
                "-m",
                "tip",
            ],
        );
        // A same-named tag at a different commit: once the racing actor
        // deletes the branch, the bare name falls through to the tag and
        // would detach there silently.
        run_git(&root, &["checkout", "master"]);
        run_git(&root, &["tag", "topic", "master"]);

        let tool = racing_tool(&root, &["branch", "-D", "topic"]);
        let result = tool
            .execute(json!({"operation": "checkout", "branch": "topic"}))
            .await
            .unwrap();
        assert!(
            !result.success,
            "a vanished branch with a same-named tag must fail, not detach at the tag"
        );
        assert!(
            result
                .error
                .as_deref()
                .unwrap_or_default()
                .contains("attached"),
            "the failure must come from the attachment verification: {:?}",
            result.error
        );
    }

    #[tokio::test]
    async fn checkout_refuses_when_another_worktree_holds_the_branch() {
        // Git itself refuses `git checkout <branch>` when another worktree
        // already holds it; the pinned detached materialization bypassed
        // that refusal, so the attach step must restore it. Two worktrees
        // advancing one branch with separate indexes silently lose each
        // other's commits.
        let tmp = TempDir::new().unwrap();
        bootstrap_repo(tmp.path(), &["notes.txt"]).await;
        let root = tmp.path().canonicalize().unwrap();
        run_git(&root, &["checkout", "-b", "topic"]);
        std::fs::write(root.join("notes.txt"), "topic tip").unwrap();
        run_git(&root, &["add", "notes.txt"]);
        run_git(
            &root,
            &[
                "-c",
                "user.email=t@t",
                "-c",
                "user.name=t",
                "commit",
                "-m",
                "tip",
            ],
        );
        run_git(&root, &["checkout", "master"]);
        // A second worktree takes the branch.
        run_git(
            &root,
            &[
                "worktree",
                "add",
                "--",
                clean_verbatim_path(&root.join("wt-a")).to_str().unwrap(),
                "topic",
            ],
        );

        let tool = test_tool(&root);
        let result = tool
            .execute(json!({"operation": "checkout", "branch": "topic"}))
            .await
            .unwrap();
        assert!(
            !result.success,
            "a branch held by another worktree must not be attached"
        );
        assert!(
            result
                .error
                .as_deref()
                .unwrap_or_default()
                .contains("already checked out"),
            "the refusal must name the holding worktree: {:?}",
            result.error
        );
        let abbrev = run_git(&root, &["rev-parse", "--abbrev-ref", "HEAD"]);
        assert_eq!(
            abbrev.trim(),
            "HEAD",
            "HEAD must stay detached at the pinned commit rather than attached to the occupied branch"
        );
        assert_eq!(
            std::fs::read_to_string(root.join("notes.txt")).unwrap(),
            "topic tip",
            "the working tree must hold the pinned tree"
        );
    }

    #[tokio::test]
    async fn worktree_add_refuses_when_another_worktree_holds_the_branch() {
        // Same occupied-branch guard for `worktree add <path> <branch>`:
        // Git refuses it natively; the detached pinned add bypassed that
        // refusal, so the attach step restores it and leaves the new
        // worktree detached at the authorized commit.
        let tmp = TempDir::new().unwrap();
        bootstrap_repo(tmp.path(), &["notes.txt"]).await;
        let root = tmp.path().canonicalize().unwrap();
        run_git(&root, &["checkout", "-b", "topic"]);
        std::fs::write(root.join("notes.txt"), "topic tip").unwrap();
        run_git(&root, &["add", "notes.txt"]);
        run_git(
            &root,
            &[
                "-c",
                "user.email=t@t",
                "-c",
                "user.name=t",
                "commit",
                "-m",
                "tip",
            ],
        );
        run_git(&root, &["checkout", "master"]);
        run_git(
            &root,
            &[
                "worktree",
                "add",
                "--",
                clean_verbatim_path(&root.join("wt-a")).to_str().unwrap(),
                "topic",
            ],
        );

        let tool = test_tool(&root);
        let wt_b = root.join("wt-b");
        let result = tool
            .execute(json!({
                "operation": "worktree",
                "subcommand": "add",
                "worktree_path": wt_b.to_str().unwrap(),
                "branch": "topic",
            }))
            .await
            .unwrap();
        assert!(
            !result.success,
            "a branch held by another worktree must not be attached in a new worktree"
        );
        assert!(
            result
                .error
                .as_deref()
                .unwrap_or_default()
                .contains("already checked out"),
            "the refusal must name the holding worktree: {:?}",
            result.error
        );
        assert_eq!(
            std::fs::read_to_string(wt_b.join("notes.txt")).unwrap_or_default(),
            "topic tip",
            "the new worktree must hold the pinned tree, detached"
        );
    }

    /// Remote-tracking `origin/topic` at a commit adding `remote-note.txt`,
    /// with no local `topic` branch, for the dwim selections. Returns the
    /// pinned remote commit.
    fn dwim_remote_topic_fixture(root: &std::path::Path) -> String {
        run_git(root, &["checkout", "-b", "carrier-topic"]);
        std::fs::write(root.join("remote-note.txt"), "from remote tip").unwrap();
        run_git(root, &["add", "remote-note.txt"]);
        run_git(
            root,
            &[
                "-c",
                "user.email=t@t",
                "-c",
                "user.name=t",
                "commit",
                "-m",
                "remote note",
            ],
        );
        run_git(
            root,
            &[
                "update-ref",
                "refs/remotes/origin/topic",
                "refs/heads/carrier-topic",
            ],
        );
        let pinned = run_git(root, &["rev-parse", "refs/remotes/origin/topic"])
            .trim()
            .to_string();
        run_git(root, &["checkout", "master"]);
        run_git(root, &["branch", "-D", "carrier-topic"]);
        run_git(
            root,
            &["remote", "add", "origin", "https://.invalid/nowhere.git"],
        );
        pinned
    }

    #[tokio::test]
    async fn checkout_dwim_writes_the_pinned_tree_when_the_new_local_branch_moves() {
        // The dwim helper creates the local branch at the pinned commit; if
        // that mutable name moves before the checkout runs (third mutating
        // command: branch create, upstream wiring, checkout), naming it to
        // Git would write a tree the preflight never listed.
        let tmp = TempDir::new().unwrap();
        bootstrap_repo(tmp.path(), &["notes.txt"]).await;
        let root = tmp.path().canonicalize().unwrap();
        let pinned = dwim_remote_topic_fixture(&root);

        let tool = racing_tool_at(&root, 3, &["branch", "-f", "topic", "master"]);
        let result = tool
            .execute(json!({"operation": "checkout", "branch": "topic"}))
            .await
            .unwrap();
        assert!(
            !result.success,
            "a moved local branch must fail the attach, not pass silently"
        );
        assert!(
            result
                .error
                .as_deref()
                .unwrap_or_default()
                .contains("pinned"),
            "the failure must come from the pin verification: {:?}",
            result.error
        );
        assert!(
            root.join("remote-note.txt").exists(),
            "the working tree must hold the pinned remote tree, not the moved branch's"
        );
        assert_eq!(run_git(&root, &["rev-parse", "HEAD"]).trim(), pinned);
        assert_eq!(
            run_git(&root, &["rev-parse", "--abbrev-ref", "HEAD"]).trim(),
            "HEAD",
            "HEAD must stay detached at the pinned commit"
        );
    }

    #[tokio::test]
    async fn worktree_add_dwim_writes_the_pinned_tree_when_the_new_local_branch_moves() {
        let tmp = TempDir::new().unwrap();
        bootstrap_repo(tmp.path(), &["notes.txt"]).await;
        let root = tmp.path().canonicalize().unwrap();
        let pinned = dwim_remote_topic_fixture(&root);

        let tool = racing_tool_at(&root, 3, &["branch", "-f", "topic", "master"]);
        let wt = root.join("wt-topic");
        let result = tool
            .execute(json!({
                "operation": "worktree",
                "subcommand": "add",
                "worktree_path": wt.to_str().unwrap(),
                "branch": "topic",
            }))
            .await
            .unwrap();
        assert!(
            !result.success,
            "a moved local branch must fail the attach in the new worktree"
        );
        assert!(
            wt.join("remote-note.txt").exists(),
            "the new worktree must hold the pinned remote tree, not the moved branch's"
        );
        assert_eq!(run_git(&wt, &["rev-parse", "HEAD"]).trim(), pinned);
        assert_eq!(
            run_git(&wt, &["rev-parse", "--abbrev-ref", "HEAD"]).trim(),
            "HEAD",
            "the new worktree must stay detached at the pinned commit"
        );
    }

    #[tokio::test]
    async fn worktree_add_from_head_writes_the_tree_its_preflight_listed() {
        // With the branch omitted and no basename or remote match, the add
        // creates its branch from HEAD. A commit landing on the current
        // worktree after the preflight listed HEAD must not change the tree
        // the new worktree receives.
        let tmp = TempDir::new().unwrap();
        bootstrap_repo(tmp.path(), &["notes.txt"]).await;
        let root = tmp.path().canonicalize().unwrap();
        let listed = run_git(&root, &["rev-parse", "HEAD"]).trim().to_string();

        let mut tool = test_tool(&root);
        let actor_root = root.clone();
        let fired = std::sync::atomic::AtomicBool::new(false);
        // Commit right after the preflight's listing completes.
        tool.read_observer = Some(Arc::new(move |args: &[&str]| {
            if args.contains(&"ls-tree") && !fired.swap(true, std::sync::atomic::Ordering::SeqCst) {
                std::fs::write(actor_root.join("late.txt"), "unlisted").unwrap();
                run_git(&actor_root, &["add", "late.txt"]);
                run_git(
                    &actor_root,
                    &[
                        "-c",
                        "user.email=t@t",
                        "-c",
                        "user.name=t",
                        "commit",
                        "-m",
                        "late",
                    ],
                );
            }
        }));
        let wt = root.join("wt-new");
        let result = tool
            .execute(json!({
                "operation": "worktree",
                "subcommand": "add",
                "worktree_path": wt.to_str().unwrap(),
            }))
            .await
            .unwrap();
        assert!(result.success, "worktree add failed: {:?}", result.error);
        assert_ne!(
            run_git(&root, &["rev-parse", "HEAD"]).trim(),
            listed,
            "the racing commit must have landed for the test to mean anything"
        );
        assert_eq!(
            run_git(&wt, &["rev-parse", "HEAD"]).trim(),
            listed,
            "the new worktree must sit at the HEAD the preflight listed"
        );
        assert!(
            !wt.join("late.txt").exists(),
            "a file the preflight never listed must not be written"
        );
    }

    #[tokio::test]
    async fn worktree_add_refuses_a_branch_held_by_the_enclosing_main_checkout() {
        // A linked worktree created inside the main checkout is contained by
        // both roots; the occupancy check must exclude only the new
        // worktree, so the branch the main checkout holds stays refused.
        let tmp = TempDir::new().unwrap();
        bootstrap_repo(tmp.path(), &["notes.txt"]).await;
        let root = tmp.path().canonicalize().unwrap();
        run_git(&root, &["checkout", "-b", "topic"]);

        let tool = test_tool(&root);
        let wt = root.join("wt-nested");
        let result = tool
            .execute(json!({
                "operation": "worktree",
                "subcommand": "add",
                "worktree_path": wt.to_str().unwrap(),
                "branch": "topic",
            }))
            .await
            .unwrap();
        assert!(
            !result.success,
            "a branch held by the enclosing main checkout must not be attached"
        );
        assert!(
            result
                .error
                .as_deref()
                .unwrap_or_default()
                .contains("already checked out"),
            "the refusal must name the holding worktree: {:?}",
            result.error
        );
        assert_eq!(
            run_git(&wt, &["rev-parse", "--abbrev-ref", "HEAD"]).trim(),
            "HEAD",
            "the new worktree must stay detached on refusal"
        );
        assert_eq!(
            run_git(&root, &["symbolic-ref", "HEAD"]).trim(),
            "refs/heads/topic",
            "the main checkout keeps its branch"
        );
    }

    #[tokio::test]
    async fn worktree_add_fails_loudly_when_the_branch_moves_between_resolution_and_execution() {
        let tmp = TempDir::new().unwrap();
        bootstrap_repo(tmp.path(), &["notes.txt"]).await;
        let root = tmp.path().canonicalize().unwrap();
        run_git(&root, &["checkout", "-b", "topic"]);
        std::fs::write(root.join("notes.txt"), "moved tip").unwrap();
        run_git(&root, &["add", "notes.txt"]);
        run_git(
            &root,
            &[
                "-c",
                "user.email=t@t",
                "-c",
                "user.name=t",
                "commit",
                "-m",
                "tip",
            ],
        );
        run_git(&root, &["checkout", "master"]);

        let worktree = root.join("wt-topic");
        let tool = racing_tool(&root, &["branch", "-f", "topic", "master"]);
        let result = tool
            .execute(json!({
                "operation": "worktree",
                "subcommand": "add",
                "worktree_path": &worktree,
                "branch": "topic",
            }))
            .await
            .unwrap();
        assert!(
            !result.success,
            "a moved branch must fail the worktree add, not pass silently"
        );
        assert!(
            result
                .error
                .as_deref()
                .unwrap_or_default()
                .contains("pinned"),
            "the failure must come from the pin verification: {:?}",
            result.error
        );
        // The refusal must not have materialized the moved tree: the add ran
        // DETACHED at the pinned commit, so the worktree holds the pinned
        // tip's content and never the branch's new tip (master).
        assert!(
            worktree.join("notes.txt").exists(),
            "the worktree must exist with the pinned tree"
        );
        assert_eq!(
            std::fs::read_to_string(worktree.join("notes.txt")).unwrap(),
            "moved tip",
            "the worktree must hold the pinned tree, not the moved branch's"
        );
    }

    #[tokio::test]
    async fn verify_checkout_result_rejects_a_pin_head_does_not_match() {
        let tmp = TempDir::new().unwrap();
        bootstrap_repo(tmp.path(), &["notes.txt"]).await;
        let root = tmp.path().canonicalize().unwrap();
        let tool = test_tool(&root);
        let resolved = Some(ResolvedReference {
            reference: ResolvedGitReference::Branch("refs/heads/master".to_string()),
            commit: "0".repeat(40),
        });
        let error = tool
            .verify_checkout_result(&resolved, Some("master"), &root)
            .await
            .expect_err("a pin that does not match HEAD must fail");
        assert!(
            error.to_string().contains("pinned"),
            "the error must name the pin: {error}"
        );
    }

    #[tokio::test]
    async fn head_symbolic_ref_reports_detached_head_as_none() {
        let tmp = TempDir::new().unwrap();
        bootstrap_repo(tmp.path(), &["notes.txt"]).await;
        let root = tmp.path().canonicalize().unwrap();
        run_git(&root, &["checkout", "--detach"]);
        let tool = test_tool(&root);
        let symbolic = tool.head_symbolic_ref(&root).await.unwrap();
        assert_eq!(symbolic, None, "a detached HEAD must read as None");
    }

    // ── Git tool policy boundary: deny_read on reads, deny_write on mutations ──

    /// Build a tool whose policy denies reads of `denied` (a repo-relative
    /// path). The workspace is canonicalized because the tool resolves Git's
    /// reported paths through `canonicalize_best_effort`; comparing those
    /// against a symlinked `/var` temp root would make the denial never match
    /// and the regression pass vacuously.
    fn deny_read_git_tool(root: &std::path::Path, denied: &str) -> GitOperationsTool {
        let security = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Supervised,
            workspace_dir: root.to_path_buf(),
            forbidden_paths: vec![root.join(denied).display().to_string()],
            ..SecurityPolicy::default()
        });
        test_tool_with_security(security)
    }

    fn deny_write_git_tool(root: &std::path::Path, denied: &str) -> GitOperationsTool {
        let security = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Supervised,
            workspace_dir: root.to_path_buf(),
            deny_write: vec![root.join(denied)],
            ..SecurityPolicy::default()
        });
        test_tool_with_security(security)
    }

    #[tokio::test]
    async fn diff_rejects_pathspec_that_would_read_a_denied_file() {
        let tmp = TempDir::new().unwrap();
        bootstrap_repo(tmp.path(), &[".env"]).await;
        let root = tmp.path().canonicalize().unwrap();
        std::fs::write(root.join(".env"), "SECRET=leaked").unwrap();

        let tool = deny_read_git_tool(&root, ".env");
        let result = tool
            .execute(json!({"operation": "diff", "files": ".env"}))
            .await
            .unwrap();

        assert!(
            !result.success,
            "diff of a deny_read target must be refused"
        );
        let rendered = format!("{result:?}");
        assert!(
            !rendered.contains("SECRET=leaked"),
            "a refused diff must not surface the denied file's content: {rendered}"
        );
    }

    #[tokio::test]
    async fn diff_from_a_subdirectory_checks_the_real_file_path() {
        // `git diff --name-only` prints repository-root-relative names. The
        // check must join them onto the repository root, not the caller's
        // subdirectory, or it would test `sub/sub/secret.txt` (allowed,
        // nonexistent) instead of `sub/secret.txt` (denied).
        let tmp = TempDir::new().unwrap();
        bootstrap_repo(tmp.path(), &[]).await;
        let root = tmp.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::write(root.join("sub/secret.txt"), "initial").unwrap();
        std::process::Command::new("git")
            .args(["add", "sub/secret.txt"])
            .current_dir(&root)
            .output()
            .unwrap();
        std::process::Command::new("git")
            .args(["commit", "-m", "sub"])
            .current_dir(&root)
            .output()
            .unwrap();
        std::fs::write(root.join("sub/secret.txt"), "SECRET=leaked").unwrap();

        let tool = deny_read_git_tool(&root, "sub/secret.txt");
        let result = tool
            .execute(json!({"operation": "diff", "path": "sub", "files": "."}))
            .await
            .unwrap();

        assert!(
            !result.success,
            "diff run from a subdirectory must still refuse the denied file"
        );
        assert!(!format!("{result:?}").contains("SECRET=leaked"));
    }

    #[tokio::test]
    async fn checkout_of_an_option_like_ref_is_refused_before_git_runs() {
        // The per-file listing passes the ref after `--end-of-options`, so a
        // branch spelled like an option is looked up as a ref (and fails)
        // instead of changing what the listing command does.
        let tmp = TempDir::new().unwrap();
        bootstrap_repo(tmp.path(), &["notes.txt"]).await;
        let root = tmp.path().canonicalize().unwrap();
        let head_before = std::process::Command::new("git")
            .args(["rev-parse", "--abbrev-ref", "HEAD"])
            .current_dir(&root)
            .output()
            .unwrap();

        let tool = test_tool(&root);
        // Branch validation may refuse the name outright (an `Err`) or the
        // per-file listing may fail on it (a refused result); either way it
        // must not be checked out.
        let refused = match tool
            .execute(json!({"operation": "checkout", "branch": "--orphan"}))
            .await
        {
            Ok(result) => !result.success,
            Err(_) => true,
        };

        assert!(refused, "an option-like ref must not be checked out");
        let head_after = std::process::Command::new("git")
            .args(["rev-parse", "--abbrev-ref", "HEAD"])
            .current_dir(&root)
            .output()
            .unwrap();
        assert_eq!(head_before.stdout, head_after.stdout);
    }

    #[tokio::test]
    async fn cached_diff_rejects_a_denied_file() {
        let tmp = TempDir::new().unwrap();
        bootstrap_repo(tmp.path(), &[".env"]).await;
        let root = tmp.path().canonicalize().unwrap();
        std::fs::write(root.join(".env"), "SECRET=leaked").unwrap();
        std::process::Command::new("git")
            .args(["add", ".env"])
            .current_dir(&root)
            .output()
            .unwrap();

        let tool = deny_read_git_tool(&root, ".env");
        let result = tool
            .execute(json!({"operation": "diff", "files": ".env", "cached": true}))
            .await
            .unwrap();

        assert!(
            !result.success,
            "the cached diff path must apply the same read policy"
        );
        assert!(
            !format!("{result:?}").contains("SECRET=leaked"),
            "a refused cached diff must not surface denied content"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cached_diff_of_a_denied_pathname_is_refused_when_it_now_links_elsewhere() {
        // The staged blob belongs to `private/secret.txt`, but the working-tree
        // entry has since been replaced by a link to the readable `notes.txt`.
        // `diff --cached` prints the staged content, so the pathname itself
        // must be checked, not only the link target.
        let tmp = TempDir::new().unwrap();
        bootstrap_repo(tmp.path(), &["notes.txt"]).await;
        let root = tmp.path().canonicalize().unwrap();
        std::fs::create_dir(root.join("private")).unwrap();
        std::fs::write(root.join("private/secret.txt"), "initial").unwrap();
        run_git(&root, &["add", "private/secret.txt"]);
        run_git(&root, &["commit", "-m", "secret"]);
        std::fs::write(root.join("private/secret.txt"), "SECRET=staged").unwrap();
        run_git(&root, &["add", "private/secret.txt"]);
        std::fs::remove_file(root.join("private/secret.txt")).unwrap();
        std::os::unix::fs::symlink("../notes.txt", root.join("private/secret.txt")).unwrap();

        let tool = deny_read_git_tool(&root, "private");
        let result = tool
            .execute(json!({"operation": "diff", "files": "private/secret.txt", "cached": true}))
            .await
            .unwrap();

        assert!(
            !result.success,
            "a cached diff of a denied pathname must be refused"
        );
        assert!(
            !format!("{result:?}").contains("SECRET=staged"),
            "a refused cached diff must not surface the staged content"
        );
    }

    #[tokio::test]
    async fn diff_fails_closed_when_a_multi_file_pathspec_includes_a_denied_file() {
        // The default "." pathspec expands to several files. One denied entry
        // must abort the whole diff rather than emitting the rest — Git prints
        // all matched files in one pass, so partial filtering is not available.
        let tmp = TempDir::new().unwrap();
        bootstrap_repo(tmp.path(), &[".env", "notes.txt"]).await;
        let root = tmp.path().canonicalize().unwrap();
        std::fs::write(root.join(".env"), "SECRET=leaked").unwrap();
        std::fs::write(root.join("notes.txt"), "public change").unwrap();

        let tool = deny_read_git_tool(&root, ".env");
        let result = tool
            .execute(json!({"operation": "diff", "files": "."}))
            .await
            .unwrap();

        assert!(
            !result.success,
            "a pathspec selecting a denied file must fail closed"
        );
        let rendered = format!("{result:?}");
        assert!(
            !rendered.contains("SECRET=leaked") && !rendered.contains("public change"),
            "failing closed must emit neither the denied nor the permitted diff: {rendered}"
        );
    }

    #[tokio::test]
    async fn diff_still_reports_a_permitted_file_under_the_same_policy() {
        let tmp = TempDir::new().unwrap();
        bootstrap_repo(tmp.path(), &[".env", "notes.txt"]).await;
        let root = tmp.path().canonicalize().unwrap();
        std::fs::write(root.join("notes.txt"), "public change").unwrap();

        let tool = deny_read_git_tool(&root, ".env");
        let result = tool
            .execute(json!({"operation": "diff", "files": "notes.txt"}))
            .await
            .unwrap();

        assert!(
            result.success,
            "a permitted pathspec must still diff normally: {:?}",
            result.error
        );
    }

    #[tokio::test]
    async fn git_diff_reports_full_path_for_files_with_spaces() {
        let tmp = TempDir::new().unwrap();
        bootstrap_repo(tmp.path(), &["release notes.txt"]).await;
        std::fs::write(tmp.path().join("release notes.txt"), "changed").unwrap();

        let tool = test_tool(tmp.path());
        let result = tool.execute(json!({"operation": "diff"})).await.unwrap();
        assert!(result.success, "diff failed: {:?}", result.error);

        let parsed: serde_json::Value = serde_json::from_str(&result.output.to_string()).unwrap();
        let hunks = parsed["hunks"].as_array().unwrap();
        assert!(!hunks.is_empty(), "{parsed}");
        for hunk in hunks {
            assert_eq!(hunk["file"], "release notes.txt", "{parsed}");
        }
    }

    #[tokio::test]
    async fn git_diff_decodes_quoted_file_names() {
        let tmp = TempDir::new().unwrap();
        bootstrap_repo(tmp.path(), &["notes.txt", "r\u{e9}sum\u{e9} v2.txt"]).await;
        let root = tmp.path().canonicalize().unwrap();
        run_git(&root, &["config", "core.quotePath", "true"]);
        std::fs::write(root.join("notes.txt"), "changed").unwrap();
        std::fs::write(root.join("r\u{e9}sum\u{e9} v2.txt"), "changed").unwrap();

        let tool = test_tool(&root);
        let result = tool.execute(json!({"operation": "diff"})).await.unwrap();
        assert!(result.success, "diff failed: {:?}", result.error);

        let parsed: serde_json::Value = serde_json::from_str(&result.output.to_string()).unwrap();
        let mut files: Vec<&str> = parsed["hunks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|hunk| hunk["file"].as_str().unwrap())
            .collect();
        files.dedup();
        assert_eq!(files, ["notes.txt", "r\u{e9}sum\u{e9} v2.txt"], "{parsed}");
    }

    // Names with a literal `"` can't be created on Windows, so the escaped
    // quote and control-character cases are checked against the header
    // parser directly instead of through a real repository.
    #[test]
    fn diff_git_header_path_decodes_escaped_quotes_and_controls() {
        let cases = [
            (
                r#"diff --git "a/say \"hi\".txt" "b/say \"hi\".txt""#,
                "say \"hi\".txt",
            ),
            (
                r#"diff --git "a/r\303\251sum\303\251 \"v2\".txt" "b/r\303\251sum\303\251 \"v2\".txt""#,
                "r\u{e9}sum\u{e9} \"v2\".txt",
            ),
            (r#"diff --git "a/tab\there" "b/tab\there""#, "tab\there"),
            (
                r#"diff --git "a/back\\slash" "b/back\\slash""#,
                "back\\slash",
            ),
            (
                r#"diff --git a/plain.txt "b/re\"named\".txt""#,
                "re\"named\".txt",
            ),
            (r#"diff --git "a/was\"quoted\"" b/plain.txt"#, "plain.txt"),
        ];
        for (line, expected) in cases {
            assert_eq!(
                GitOperationsTool::diff_git_header_path(line).as_deref(),
                Some(expected),
                "{line}"
            );
        }
    }

    #[tokio::test]
    async fn git_diff_keeps_file_names_when_repository_disables_prefixes() {
        let tmp = TempDir::new().unwrap();
        bootstrap_repo(tmp.path(), &["notes.txt"]).await;
        let root = tmp.path().canonicalize().unwrap();
        run_git(&root, &["config", "diff.noprefix", "true"]);
        std::fs::write(root.join("notes.txt"), "changed").unwrap();

        let tool = test_tool(&root);
        let result = tool.execute(json!({"operation": "diff"})).await.unwrap();
        assert!(result.success, "diff failed: {:?}", result.error);

        let parsed: serde_json::Value = serde_json::from_str(&result.output.to_string()).unwrap();
        let hunks = parsed["hunks"].as_array().unwrap();
        assert!(!hunks.is_empty(), "{parsed}");
        for hunk in hunks {
            assert_eq!(hunk["file"], "notes.txt", "{parsed}");
        }
    }

    #[tokio::test]
    async fn stash_push_rejected_when_it_would_revert_a_denied_file() {
        let tmp = TempDir::new().unwrap();
        bootstrap_repo(tmp.path(), &[".env"]).await;
        let root = tmp.path().canonicalize().unwrap();
        std::fs::write(root.join(".env"), "SECRET=modified").unwrap();

        let tool = deny_write_git_tool(&root, ".env");
        let result = tool
            .execute(json!({"operation": "stash", "action": "push"}))
            .await
            .unwrap();

        assert!(
            !result.success,
            "stash push must be blocked when it would revert a deny_write path"
        );
        assert_eq!(
            std::fs::read_to_string(root.join(".env")).unwrap(),
            "SECRET=modified",
            "a blocked stash must leave the protected file untouched"
        );
        let stashes = std::process::Command::new("git")
            .args(["stash", "list"])
            .current_dir(&root)
            .output()
            .unwrap();
        assert!(
            String::from_utf8_lossy(&stashes.stdout).trim().is_empty(),
            "a blocked stash must not have created a stash entry"
        );
    }

    #[tokio::test]
    async fn add_succeeds_in_a_write_grant_nested_in_a_read_grant() {
        // `allow_read = [".", "<base>/data"]` with `allow_write = [".",
        // "<base>/data/repo"]` puts the repository in the write-only tier by
        // exact entry, although the policy reads and writes it; Git must
        // still find it as a write-bounded repository.
        let base = TempDir::new().unwrap();
        let root = base.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join("ws")).unwrap();
        let repo = root.join("data/repo");
        std::fs::create_dir_all(&repo).unwrap();
        bootstrap_repo(&repo, &["notes.txt"]).await;
        let mut profile = zeroclaw_config::schema::RiskProfileConfig::default();
        profile.sandbox_policy.deny_read = Some(vec![]);
        profile.sandbox_policy.allow_read =
            Some(vec![".".into(), root.join("data").display().to_string()]);
        profile.sandbox_policy.allow_write = Some(vec![".".into(), repo.display().to_string()]);
        let mut policy = SecurityPolicy::from_risk_profile(&profile, &root.join("ws"));
        policy.autonomy = AutonomyLevel::Supervised;
        assert!(policy.workspace_only);
        let tool = test_tool_with_security(Arc::new(policy));
        std::fs::write(repo.join("notes.txt"), "changed").unwrap();
        let result = tool
            .execute(
                json!({"operation": "add", "paths": "notes.txt", "path": repo.to_str().unwrap()}),
            )
            .await
            .unwrap();
        assert!(
            result.success,
            "git add in the nested write grant failed: {:?}",
            result.error
        );
        assert!(run_git(&repo, &["diff", "--cached", "--name-only"]).contains("notes.txt"));
    }

    /// The racing boundary from [`racing_tool_at`], also returned so a test
    /// can count the mutating commands the tool ran.
    fn racing_tool_counted(
        root: &std::path::Path,
        fire_at: usize,
        action: &[&str],
    ) -> (GitOperationsTool, Arc<RacingActorBoundary>) {
        let boundary = Arc::new(RacingActorBoundary {
            root: root.to_path_buf(),
            action: action.iter().map(|s| s.to_string()).collect(),
            fire_at,
            seen: std::sync::atomic::AtomicUsize::new(0),
        });
        let security = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Supervised,
            workspace_dir: root.to_path_buf(),
            ..SecurityPolicy::default()
        });
        let tool = GitOperationsTool::new_with_command_boundary(security, boundary.clone());
        (tool, boundary)
    }

    /// A repository with a stash entry changing `notes.txt` (the entry the
    /// tool checks and restores) and a dangling stash commit, not yet listed,
    /// that changes `field`. Returns `(checked, unrelated)` commit ids.
    async fn stash_race_fixture(root: &std::path::Path, field: &str) -> (String, String) {
        let ident = ["-c", "user.email=t@t", "-c", "user.name=t"];
        std::fs::write(root.join(field), "unrelated work").unwrap();
        let unrelated = run_git(root, &[&ident[..], &["stash", "create"]].concat());
        run_git(root, &["checkout", "--", field]);
        std::fs::write(root.join("notes.txt"), "checked change").unwrap();
        run_git(
            root,
            &[&ident[..], &["stash", "push", "-m", "checked"]].concat(),
        );
        let checked = run_git(root, &["rev-parse", "refs/stash"]);
        (checked, unrelated)
    }

    async fn assert_pop_kept_both_entries(
        root: &std::path::Path,
        result: &ToolResult,
        boundary: &RacingActorBoundary,
        checked: &str,
        unrelated: &str,
    ) {
        assert!(result.success, "the restore failed: {:?}", result.error);
        assert_eq!(
            std::fs::read_to_string(root.join("notes.txt")).unwrap(),
            "checked change",
            "the checked entry must be restored"
        );
        let listed = run_git(root, &["stash", "list", "--format=%H"]);
        assert!(
            listed.lines().any(|id| id == unrelated),
            "the unrelated entry must stay listed: {listed}"
        );
        assert!(
            listed.lines().any(|id| id == checked),
            "the restored entry must stay listed: {listed}"
        );
        assert_eq!(
            boundary.seen.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "pop must run only `stash apply`, never a positional `stash drop`"
        );
        assert!(
            result.output.as_str().contains(checked),
            "the result must name the retained entry: {:?}",
            result.output
        );
    }

    #[tokio::test]
    async fn stash_pop_restores_only_the_entry_its_preflight_checked() {
        // Another Git process stores an entry between the preflight and the
        // restore. A bare `stash pop` would select that new `stash@{0}` and
        // write its `.env` change unchecked; the pinned restore applies the
        // checked entry and leaves both entries listed.
        let tmp = TempDir::new().unwrap();
        bootstrap_repo(tmp.path(), &[".env", "notes.txt"]).await;
        let root = tmp.path().canonicalize().unwrap();
        let (checked, unrelated) = stash_race_fixture(&root, ".env").await;

        // Mutating command 1 is the restore itself.
        let (tool, boundary) =
            racing_tool_counted(&root, 1, &["stash", "store", "-m", "unchecked", &unrelated]);
        let result = tool
            .execute(json!({"operation": "stash", "action": "pop"}))
            .await
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(root.join(".env")).unwrap(),
            "initial",
            "the entry stored after the preflight must not be restored"
        );
        assert_pop_kept_both_entries(&root, &result, &boundary, &checked, &unrelated).await;
    }

    #[tokio::test]
    async fn stash_pop_never_drops_an_entry_by_position() {
        // Git drops stash entries only by position, and any position can
        // shift between a lookup and the drop. Pop therefore issues the
        // restore and nothing else: an older entry below the restored one,
        // and the restored entry itself, both stay listed. The racing
        // boundary is armed for a second mutating command, which pop must
        // never issue.
        let tmp = TempDir::new().unwrap();
        bootstrap_repo(tmp.path(), &["notes.txt", "other.txt"]).await;
        let root = tmp.path().canonicalize().unwrap();
        let ident = ["-c", "user.email=t@t", "-c", "user.name=t"];
        std::fs::write(root.join("other.txt"), "unrelated work").unwrap();
        run_git(
            &root,
            &[&ident[..], &["stash", "push", "-m", "unrelated"]].concat(),
        );
        let unrelated = run_git(&root, &["rev-parse", "refs/stash"]);
        std::fs::write(root.join("notes.txt"), "checked change").unwrap();
        run_git(
            &root,
            &[&ident[..], &["stash", "push", "-m", "checked"]].concat(),
        );
        let checked = run_git(&root, &["rev-parse", "refs/stash"]);

        let (tool, boundary) = racing_tool_counted(&root, 2, &["stash", "clear"]);
        let result = tool
            .execute(json!({"operation": "stash", "action": "pop"}))
            .await
            .unwrap();
        assert_pop_kept_both_entries(&root, &result, &boundary, &checked, &unrelated).await;
    }

    #[tokio::test]
    async fn stash_pop_rejects_a_denied_destination_renamed_since_the_stash() {
        let tmp = TempDir::new().unwrap();
        bootstrap_repo(tmp.path(), &["notes.txt"]).await;
        let root = tmp.path().canonicalize().unwrap();
        std::fs::write(root.join("notes.txt"), "stashed").unwrap();
        run_git(&root, &["stash", "push"]);
        let stash = run_git(&root, &["rev-parse", "refs/stash"]);
        run_git(&root, &["mv", "notes.txt", "restricted.txt"]);
        run_git(&root, &["commit", "-m", "move notes"]);

        let result = deny_write_git_tool(&root, "restricted.txt")
            .execute(json!({"operation": "stash", "action": "pop"}))
            .await
            .unwrap();
        assert!(!result.success);
        assert_eq!(
            std::fs::read_to_string(root.join("restricted.txt")).unwrap(),
            "initial"
        );
        assert_eq!(run_git(&root, &["rev-parse", "refs/stash"]), stash);
        assert!(run_git(&root, &["status", "--porcelain"]).is_empty());
    }

    #[tokio::test]
    async fn stash_pop_rejected_when_it_would_restore_over_a_denied_file() {
        let tmp = TempDir::new().unwrap();
        bootstrap_repo(tmp.path(), &[".env"]).await;
        let root = tmp.path().canonicalize().unwrap();

        // Create the stash entry directly through git so the tool's own
        // push-side preflight is not what this test exercises.
        std::fs::write(root.join(".env"), "SECRET=stashed").unwrap();
        std::process::Command::new("git")
            .args(["stash", "push", "-m", "fixture"])
            .current_dir(&root)
            .output()
            .unwrap();

        let tool = deny_write_git_tool(&root, ".env");
        let result = tool
            .execute(json!({"operation": "stash", "action": "pop"}))
            .await
            .unwrap();

        assert!(
            !result.success,
            "stash pop must be blocked when it would write a deny_write path"
        );
        assert_eq!(
            std::fs::read_to_string(root.join(".env")).unwrap(),
            "initial",
            "a blocked pop must not restore the stashed contents"
        );
    }

    #[tokio::test]
    async fn stash_pop_rejected_when_it_would_restore_a_denied_untracked_file() {
        // `git stash show --name-only` reports only the tracked half of an
        // entry, so an entry created with `-u` can carry a `deny_write` path
        // that never appears in the mutation set unless untracked entries are
        // enumerated explicitly.
        let tmp = TempDir::new().unwrap();
        bootstrap_repo(tmp.path(), &["notes.txt"]).await;
        let root = tmp.path().canonicalize().unwrap();

        // `.env` is untracked here, so only `git stash push -u` captures it.
        std::fs::write(root.join(".env"), "SECRET=stashed").unwrap();
        std::process::Command::new("git")
            .args(["stash", "push", "-u", "-m", "fixture"])
            .current_dir(&root)
            .output()
            .unwrap();
        assert!(
            !root.join(".env").exists(),
            "fixture precondition: the untracked file must be in the stash, not the worktree"
        );

        let tool = deny_write_git_tool(&root, ".env");
        let result = tool
            .execute(json!({"operation": "stash", "action": "pop"}))
            .await
            .unwrap();

        assert!(
            !result.success,
            "stash pop must be blocked when the entry's untracked half writes a deny_write path"
        );
        assert!(
            !root.join(".env").exists(),
            "a blocked pop must not restore the untracked protected file"
        );
    }

    // ── Pathset-identity regressions (NUL-delimited strict decoding) ─────────
    //
    // Git C-quotes newline-bearing names in non-`-z` output and cannot
    // represent non-UTF-8 names in a String at all; a lossy newline parse
    // authorizes a DIFFERENT pathname than Git acts on. These pin the exact
    // identity rule across every preflight surface.

    // Windows does not allow this file name.
    #[cfg(unix)]
    #[tokio::test]
    async fn stash_push_rejected_when_a_newline_named_denied_file_would_revert() {
        // A file literally named "a\nb.txt" sits under deny_write. The old
        // lossy line-split turned Git's quoted single line into two bogus
        // siblings ("a" and "b.txt") and authorized the stash; the NUL-delimited
        // preflight must see the exact name and block.
        let newline_name = "a\nb.txt";
        let tmp = TempDir::new().unwrap();
        bootstrap_repo(tmp.path(), &[newline_name]).await;
        let root = tmp.path().canonicalize().unwrap();
        std::fs::write(root.join(newline_name), "modified").unwrap();

        let tool = deny_write_git_tool(&root, newline_name);
        let result = tool
            .execute(json!({"operation": "stash", "action": "push"}))
            .await
            .unwrap();

        assert!(
            !result.success,
            "stash push must be blocked when the exact newline-bearing name is denied"
        );
        let error = result.error.unwrap();
        assert!(
            error.contains(newline_name),
            "the denial must name the exact pathname, got: {error}"
        );
        assert_eq!(
            std::fs::read_to_string(root.join(newline_name)).unwrap(),
            "modified",
            "a blocked stash must leave the protected file untouched"
        );
    }

    // Windows does not allow this file name.
    #[cfg(unix)]
    #[tokio::test]
    async fn checkout_rejected_when_a_newline_named_denied_file_would_overwrite() {
        let newline_name = "a\nb.txt";
        let tmp = TempDir::new().unwrap();
        bootstrap_repo(tmp.path(), &[newline_name]).await;
        let root = tmp.path().canonicalize().unwrap();

        std::process::Command::new("git")
            .args(["checkout", "-b", "feature"])
            .current_dir(&root)
            .output()
            .unwrap();
        std::fs::write(root.join(newline_name), "branch-version").unwrap();
        std::process::Command::new("git")
            .args(["add", "."])
            .current_dir(&root)
            .output()
            .unwrap();
        std::process::Command::new("git")
            .args(["commit", "-m", "change on feature"])
            .current_dir(&root)
            .output()
            .unwrap();
        std::process::Command::new("git")
            .args(["checkout", "master"])
            .current_dir(&root)
            .output()
            .unwrap();

        let tool = deny_write_git_tool(&root, newline_name);
        let result = tool
            .execute(json!({"operation": "checkout", "branch": "feature"}))
            .await
            .unwrap();

        assert!(
            !result.success,
            "checkout must be blocked when switching would overwrite the exact newline-bearing \
             denied name"
        );
        let error = result.error.unwrap();
        assert!(
            error.contains(newline_name),
            "the denial must name the exact pathname, got: {error}"
        );
    }

    // Windows does not allow this file name.
    #[cfg(unix)]
    #[tokio::test]
    async fn quoted_and_non_ascii_names_round_trip_exactly_through_the_diff_preflight() {
        // Characters Git C-quotes in line output (quote, backslash) plus
        // non-ASCII must survive the preflight as the exact name, so a
        // deny_read on that name is honored and a deny on a LOOKALIKE
        // spelled-through-lossy-decoding is not needed.
        let weird = "we\"ird\\name-文件.txt";
        let tmp = TempDir::new().unwrap();
        bootstrap_repo(tmp.path(), &[weird]).await;
        let root = tmp.path().canonicalize().unwrap();
        std::fs::write(root.join(weird), "modified").unwrap();

        let tool = deny_read_git_tool(&root, weird);
        let result = tool
            .execute(json!({"operation": "diff", "files": weird}))
            .await
            .unwrap();
        assert!(
            !result.success,
            "diff of a deny_read target whose name Git would C-quote must be refused"
        );
        let error = result.error.unwrap();
        assert!(
            error.contains(weird),
            "the denial must name the exact pathname, got: {error}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn decode_nul_path_list_fails_closed_on_bad_input() {
        // Exact-identity decoding rules, exercised without a repository:
        // strict UTF-8 per entry, terminal NUL required, no interior empty
        // entries. Each failure must say the pathset could not be proven so
        // operators can tell identity failure from a policy denial.
        assert_eq!(
            GitOperationsTool::decode_nul_path_list(b"ok.txt\0dir/n.txt\0", "Op").unwrap(),
            vec!["ok.txt".to_string(), "dir/n.txt".to_string()]
        );
        assert!(
            GitOperationsTool::decode_nul_path_list(b"", "Op")
                .unwrap()
                .is_empty()
        );

        let err = GitOperationsTool::decode_nul_path_list(b"ok.txt\0bad\xff.txt\0", "Op")
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("not valid UTF-8") && err.contains("could not prove"),
            "undecodable entry must fail closed with the precise reason, got: {err}"
        );

        let err = GitOperationsTool::decode_nul_path_list(b"ok.txt", "Op")
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("trailing non-NUL bytes"),
            "missing terminal NUL must fail closed, got: {err}"
        );

        let err = GitOperationsTool::decode_nul_path_list(b"a.txt\0\0b.txt\0", "Op")
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("empty entry"),
            "interior empty entry must fail closed, got: {err}"
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn non_utf8_repository_name_fails_the_preflight_closed() {
        use std::os::unix::ffi::OsStrExt;
        // A repository path that is not valid UTF-8 cannot be matched exactly
        // against the policy; the preflight must refuse the operation with a
        // precise error rather than authorize a lossy rendering of the name.
        // Linux-only: APFS and several other filesystems reject non-UTF-8
        // names at creat time, so the fixture cannot be built there; the
        // decoder rules themselves are covered on every platform by
        // `decode_nul_path_list_fails_closed_on_bad_input`.
        let raw_name = std::ffi::OsStr::from_bytes(b"bad\xff.txt");
        let tmp = TempDir::new().unwrap();
        bootstrap_repo(tmp.path(), &[]).await;
        let root = tmp.path().canonicalize().unwrap();
        std::fs::write(root.join(raw_name), "modified").unwrap();
        std::process::Command::new("git")
            .args(["add", "."])
            .current_dir(&root)
            .output()
            .unwrap();
        std::process::Command::new("git")
            .args(["commit", "-m", "add non-utf8 name"])
            .current_dir(&root)
            .output()
            .unwrap();
        std::fs::write(root.join(raw_name), "modified again").unwrap();

        let tool = test_tool(&root);
        let result = tool
            .execute(json!({"operation": "stash", "action": "push"}))
            .await
            .unwrap();

        assert!(
            !result.success,
            "a non-UTF-8 repository name must fail the stash preflight closed"
        );
        let error = result.error.unwrap();
        assert!(
            error.contains("not valid UTF-8"),
            "the refusal must say the pathset could not be proven, got: {error}"
        );
    }

    // Windows does not allow this file name.
    #[cfg(unix)]
    #[tokio::test]
    async fn stash_pop_rejected_when_a_newline_named_untracked_file_is_denied() {
        // Stash-pop identity: the entry's untracked half carries a
        // newline-bearing name; the restored-set enumeration must see the
        // exact name, not two split halves of a quoted line.
        let newline_name = "a\nb.txt";
        let tmp = TempDir::new().unwrap();
        bootstrap_repo(tmp.path(), &[]).await;
        let root = tmp.path().canonicalize().unwrap();

        std::fs::write(root.join(newline_name), "stashed content").unwrap();
        std::process::Command::new("git")
            .args(["stash", "push", "-u", "-m", "fixture"])
            .current_dir(&root)
            .output()
            .unwrap();
        assert!(
            !root.join(newline_name).exists(),
            "fixture precondition: the newline-named file must be in the stash"
        );

        let tool = deny_write_git_tool(&root, newline_name);
        let result = tool
            .execute(json!({"operation": "stash", "action": "pop"}))
            .await
            .unwrap();

        assert!(
            !result.success,
            "stash pop must be blocked when the entry restores the exact newline-bearing \
             denied name"
        );
        assert!(
            !root.join(newline_name).exists(),
            "a blocked pop must not restore the protected file"
        );
    }

    // ── Rename-source regressions ────────────────────────────────────────────
    //
    // Default rename detection lists a rename as only its destination. Every
    // operation below also writes the rename's SOURCE — checkout and pop
    // delete it, push recreates it, a diff reads it — so each preflight lists
    // with `--no-renames` and must refuse when the source is denied.

    #[tokio::test]
    async fn checkout_of_a_rename_source_is_refused_before_git_runs() {
        // `master` tracks a deny_write `.env`; branch `renamer` renames it to
        // `config.env`. Under rename detection the HEAD..renamer listing shows
        // only `config.env`, yet `git checkout renamer` DELETES `.env`.
        let tmp = TempDir::new().unwrap();
        bootstrap_repo(tmp.path(), &[".env"]).await;
        let root = tmp.path().canonicalize().unwrap();
        std::process::Command::new("git")
            .args(["checkout", "-b", "renamer"])
            .current_dir(&root)
            .output()
            .unwrap();
        std::process::Command::new("git")
            .args(["mv", ".env", "config.env"])
            .current_dir(&root)
            .output()
            .unwrap();
        std::process::Command::new("git")
            .args(["commit", "-m", "rename away"])
            .current_dir(&root)
            .output()
            .unwrap();
        std::process::Command::new("git")
            .args(["checkout", "master"])
            .current_dir(&root)
            .output()
            .unwrap();
        assert!(root.join(".env").exists());

        let tool = deny_write_git_tool(&root, ".env");
        let result = tool
            .execute(json!({"operation": "checkout", "branch": "renamer"}))
            .await
            .unwrap();

        assert!(
            !result.success,
            "checkout must be blocked when the branch deletes a deny_write rename source"
        );
        assert!(
            root.join(".env").exists(),
            "a blocked checkout must leave the rename source in place"
        );
        let error = result.error.unwrap();
        assert!(
            error.contains("'.env'"),
            "the denial must name the rename source, got: {error}"
        );
    }

    #[tokio::test]
    async fn stash_push_of_a_rename_source_is_refused_before_git_runs() {
        // With a staged `git mv .env moved.env`, `git stash push` resets index
        // and worktree to HEAD, RECREATING `.env`. The tracked listing sees
        // only `moved.env` under rename detection; it must also list `.env`.
        let tmp = TempDir::new().unwrap();
        bootstrap_repo(tmp.path(), &[".env"]).await;
        let root = tmp.path().canonicalize().unwrap();
        std::process::Command::new("git")
            .args(["mv", ".env", "moved.env"])
            .current_dir(&root)
            .output()
            .unwrap();
        assert!(!root.join(".env").exists());

        let tool = deny_write_git_tool(&root, ".env");
        let result = tool
            .execute(json!({"operation": "stash", "action": "push"}))
            .await
            .unwrap();

        assert!(
            !result.success,
            "stash push must be blocked when it would recreate a deny_write rename source"
        );
        assert!(
            !root.join(".env").exists(),
            "a blocked stash push must not restore the rename source"
        );
        let stashes = std::process::Command::new("git")
            .args(["stash", "list"])
            .current_dir(&root)
            .output()
            .unwrap();
        assert!(
            String::from_utf8_lossy(&stashes.stdout).trim().is_empty(),
            "a blocked stash push must not have created a stash entry"
        );
    }

    #[tokio::test]
    async fn stash_push_keep_index_is_refused_when_it_would_rewrite_a_denied_file() {
        // HEAD and the working tree hold the same `.env`, the index holds a
        // staged change. The HEAD listing is empty, but `stash push -k`
        // rewrites the working tree to the staged content.
        let tmp = TempDir::new().unwrap();
        bootstrap_repo(tmp.path(), &[".env"]).await;
        let root = tmp.path().canonicalize().unwrap();
        std::fs::write(root.join(".env"), "staged").unwrap();
        run_git(&root, &["add", ".env"]);
        std::fs::write(root.join(".env"), "initial").unwrap();
        assert!(run_git(&root, &["diff", "--name-only", "HEAD"]).is_empty());

        let tool = deny_write_git_tool(&root, ".env");
        let result = tool
            .execute(json!({"operation": "stash", "action": "push", "keep_index": true}))
            .await
            .unwrap();

        assert!(
            !result.success,
            "stash push -k must be blocked when it would rewrite a deny_write file"
        );
        assert_eq!(
            std::fs::read_to_string(root.join(".env")).unwrap(),
            "initial"
        );
        assert!(
            run_git(&root, &["stash", "list"]).is_empty(),
            "a blocked stash push must not have created a stash entry"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn checkout_replacing_a_denied_symlink_entry_is_refused_before_git_runs() {
        // A tracked `.env` symlink points at the allowed `notes.txt`. The
        // target branch replaces the `.env` entry with a regular file, which
        // Git does by replacing the link itself, not by writing through it.
        let tmp = TempDir::new().unwrap();
        bootstrap_repo(tmp.path(), &["notes.txt"]).await;
        let root = tmp.path().canonicalize().unwrap();
        std::os::unix::fs::symlink("notes.txt", root.join(".env")).unwrap();
        run_git(&root, &["add", ".env"]);
        run_git(&root, &["commit", "-m", "link"]);
        run_git(&root, &["checkout", "-b", "replace"]);
        std::fs::remove_file(root.join(".env")).unwrap();
        std::fs::write(root.join(".env"), "SECRET=replaced").unwrap();
        run_git(&root, &["add", ".env"]);
        run_git(&root, &["commit", "-m", "regular file"]);
        run_git(&root, &["checkout", "master"]);
        assert!(
            std::fs::symlink_metadata(root.join(".env"))
                .unwrap()
                .file_type()
                .is_symlink()
        );

        // The default write guardrails deny `.env` by name; nothing denies
        // the link target. Only the entry check can refuse this checkout.
        let profile = zeroclaw_config::schema::RiskProfileConfig::default();
        let tool =
            test_tool_with_security(Arc::new(SecurityPolicy::from_risk_profile(&profile, &root)));
        let result = tool
            .execute(json!({"operation": "checkout", "branch": "replace"}))
            .await
            .unwrap();

        assert!(
            !result.success,
            "checkout must be blocked when it would replace a deny_write symlink entry"
        );
        assert!(
            std::fs::symlink_metadata(root.join(".env"))
                .unwrap()
                .file_type()
                .is_symlink(),
            "a blocked checkout must leave the symlink entry in place"
        );
        assert_eq!(
            run_git(&root, &["rev-parse", "--abbrev-ref", "HEAD"]),
            "master"
        );
    }

    #[tokio::test]
    async fn checkout_does_not_recurse_into_submodules_past_the_preflight() {
        // With `submodule.recurse = true`, checkout would also rewrite files
        // inside the submodule, which the superproject listing reports only
        // as the gitlink entry. The tool disables recursion, so the denied
        // nested file stays untouched.
        let workspace = TempDir::new().unwrap();
        let source = workspace.path().join("source");
        std::fs::create_dir(&source).unwrap();
        bootstrap_repo(&source, &["private.txt"]).await;
        let first = run_git(&source, &["rev-parse", "HEAD"]);

        let superproject = workspace.path().join("super");
        std::fs::create_dir(&superproject).unwrap();
        bootstrap_repo(&superproject, &[]).await;
        let root = superproject.canonicalize().unwrap();
        run_git(
            &root,
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                source.to_str().unwrap(),
                "sub",
            ],
        );
        run_git(&root, &["commit", "-m", "add submodule"]);

        std::fs::write(source.join("private.txt"), "changed").unwrap();
        run_git(&source, &["commit", "-am", "change private"]);
        let nested = root.join("sub");
        run_git(&nested, &["fetch", "origin"]);
        run_git(&nested, &["checkout", "--detach", "FETCH_HEAD"]);
        run_git(&root, &["checkout", "-b", "bump"]);
        run_git(&root, &["add", "sub"]);
        run_git(&root, &["commit", "-m", "bump submodule"]);
        run_git(&root, &["checkout", "master"]);
        run_git(&nested, &["checkout", "--detach", &first]);
        assert_eq!(
            std::fs::read_to_string(nested.join("private.txt")).unwrap(),
            "initial"
        );
        run_git(&root, &["config", "submodule.recurse", "true"]);

        let tool = deny_write_git_tool(&root, "sub/private.txt");
        let result = tool
            .execute(json!({"operation": "checkout", "branch": "bump"}))
            .await
            .unwrap();

        assert!(result.success, "checkout failed: {:?}", result.error);
        assert_eq!(
            std::fs::read_to_string(nested.join("private.txt")).unwrap(),
            "initial",
            "checkout must not rewrite a denied file inside a submodule"
        );
        assert_eq!(run_git(&nested, &["rev-parse", "HEAD"]), first);
    }

    #[tokio::test]
    async fn stash_pop_of_a_rename_source_is_refused_before_git_runs() {
        // The entry stashes a staged rename of `.env` to `moved.env`; popping
        // it deletes `.env`. `stash show --name-only` lists only `moved.env`
        // under rename detection, so the restore half must list the source.
        let tmp = TempDir::new().unwrap();
        bootstrap_repo(tmp.path(), &[".env"]).await;
        let root = tmp.path().canonicalize().unwrap();
        std::process::Command::new("git")
            .args(["mv", ".env", "moved.env"])
            .current_dir(&root)
            .output()
            .unwrap();
        std::process::Command::new("git")
            .args(["stash", "push", "-m", "fixture"])
            .current_dir(&root)
            .output()
            .unwrap();
        assert!(root.join(".env").exists());
        assert!(!root.join("moved.env").exists());

        let tool = deny_write_git_tool(&root, ".env");
        let result = tool
            .execute(json!({"operation": "stash", "action": "pop"}))
            .await
            .unwrap();

        assert!(
            !result.success,
            "stash pop must be blocked when the entry deletes a deny_write rename source"
        );
        assert_eq!(
            std::fs::read_to_string(root.join(".env")).unwrap(),
            "initial",
            "a blocked pop must leave the rename source untouched"
        );
    }

    #[tokio::test]
    async fn diff_rejects_a_rename_source_under_deny_read() {
        // A staged rename away from a deny_read file: the cached-diff listing
        // collapses the rename to `moved.env` under rename detection, but the
        // diff reads the source's HEAD content to compute it, so the source
        // must clear the read policy too.
        let tmp = TempDir::new().unwrap();
        bootstrap_repo(tmp.path(), &[".env"]).await;
        let root = tmp.path().canonicalize().unwrap();
        std::process::Command::new("git")
            .args(["mv", ".env", "moved.env"])
            .current_dir(&root)
            .output()
            .unwrap();

        let tool = deny_read_git_tool(&root, ".env");
        let result = tool
            .execute(json!({"operation": "diff", "files": ".", "cached": true}))
            .await
            .unwrap();

        assert!(
            !result.success,
            "a cached diff must be refused when the rename source is deny_read"
        );
    }

    #[tokio::test]
    async fn add_rejected_when_it_would_stage_a_deny_read_file() {
        // Staging hashes the file's bytes into the object store, so `add` is a
        // read of every path it touches even though the working tree is
        // untouched.
        let tmp = TempDir::new().unwrap();
        bootstrap_repo(tmp.path(), &["notes.txt"]).await;
        let root = tmp.path().canonicalize().unwrap();
        std::fs::write(root.join(".env"), "SECRET=leaked").unwrap();

        let tool = deny_read_git_tool(&root, ".env");
        let result = tool
            .execute(json!({"operation": "add", "paths": ".env"}))
            .await
            .unwrap();

        assert!(
            !result.success,
            "staging a deny_read target must be refused"
        );
        let staged = std::process::Command::new("git")
            .args(["diff", "--cached", "--name-only"])
            .current_dir(&root)
            .output()
            .unwrap();
        assert!(
            String::from_utf8_lossy(&staged.stdout).trim().is_empty(),
            "a refused add must not have staged anything"
        );
    }

    #[tokio::test]
    async fn add_fails_closed_when_a_broad_pathspec_covers_a_denied_file() {
        let tmp = TempDir::new().unwrap();
        bootstrap_repo(tmp.path(), &["notes.txt"]).await;
        let root = tmp.path().canonicalize().unwrap();
        std::fs::write(root.join(".env"), "SECRET=leaked").unwrap();
        std::fs::write(root.join("notes.txt"), "public change").unwrap();

        let tool = deny_read_git_tool(&root, ".env");
        let result = tool
            .execute(json!({"operation": "add", "paths": "."}))
            .await
            .unwrap();

        assert!(
            !result.success,
            "a pathspec expanding onto a denied file must fail closed"
        );
        let staged = std::process::Command::new("git")
            .args(["diff", "--cached", "--name-only"])
            .current_dir(&root)
            .output()
            .unwrap();
        assert!(
            String::from_utf8_lossy(&staged.stdout).trim().is_empty(),
            "failing closed must stage neither the denied nor the permitted file"
        );
    }

    #[tokio::test]
    async fn add_still_stages_a_permitted_file_under_the_same_policy() {
        let tmp = TempDir::new().unwrap();
        bootstrap_repo(tmp.path(), &["notes.txt"]).await;
        let root = tmp.path().canonicalize().unwrap();
        std::fs::write(root.join("notes.txt"), "public change").unwrap();

        let tool = deny_read_git_tool(&root, ".env");
        let result = tool
            .execute(json!({"operation": "add", "paths": "notes.txt"}))
            .await
            .unwrap();

        assert!(
            result.success,
            "permitted add must work: {:?}",
            result.error
        );
        let staged = std::process::Command::new("git")
            .args(["diff", "--cached", "--name-only"])
            .current_dir(&root)
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&staged.stdout).trim(), "notes.txt");
    }

    #[tokio::test]
    async fn worktree_remove_rejected_when_the_tree_holds_a_denied_file() {
        // `worktree remove` deletes the whole tree. The root-only check cannot
        // see a denied path nested inside it, and deletion is a write.
        let tmp = TempDir::new().unwrap();
        bootstrap_repo(tmp.path(), &["notes.txt"]).await;
        let root = tmp.path().canonicalize().unwrap();
        let wt = root.join("wt");

        // Git for Windows cannot create a worktree at a `\\?\` path.
        run_git(
            &root,
            &[
                "worktree",
                "add",
                clean_verbatim_path(&wt).to_str().unwrap(),
                "-b",
                "side",
            ],
        );
        std::fs::write(wt.join("protected.txt"), "keep me").unwrap();

        let security = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Supervised,
            workspace_dir: root.clone(),
            deny_write: vec![wt.join("protected.txt")],
            ..SecurityPolicy::default()
        });
        let tool = test_tool_with_security(security);

        let result = tool
            .execute(json!({
                "operation": "worktree",
                "subcommand": "remove",
                "worktree_path": wt.to_str().unwrap(),
            }))
            .await
            .unwrap();

        assert!(
            !result.success,
            "removing a worktree containing a deny_write path must be refused"
        );
        assert!(
            wt.join("protected.txt").exists(),
            "a blocked worktree remove must not delete the protected file"
        );
    }

    #[tokio::test]
    async fn worktree_remove_succeeds_when_the_tree_holds_no_denied_path() {
        let tmp = TempDir::new().unwrap();
        bootstrap_repo(tmp.path(), &["notes.txt"]).await;
        let root = tmp.path().canonicalize().unwrap();
        let wt = root.join("wt");

        // Git for Windows cannot create a worktree at a `\\?\` path.
        run_git(
            &root,
            &[
                "worktree",
                "add",
                clean_verbatim_path(&wt).to_str().unwrap(),
                "-b",
                "side",
            ],
        );

        let security = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Supervised,
            workspace_dir: root.clone(),
            deny_write: vec![root.join("untouched.txt")],
            ..SecurityPolicy::default()
        });
        let tool = test_tool_with_security(security);

        let result = tool
            .execute(json!({
                "operation": "worktree",
                "subcommand": "remove",
                "worktree_path": wt.to_str().unwrap(),
            }))
            .await
            .unwrap();

        assert!(
            result.success,
            "removing a worktree with no denied paths must work: {:?}",
            result.error
        );
        assert!(!wt.exists(), "the worktree should be gone");
    }

    #[tokio::test]
    async fn worktree_add_rejected_when_the_checked_out_tree_holds_a_denied_path() {
        // The target root passes the existing check; the denial is on a file
        // the branch would materialize underneath it.
        let tmp = TempDir::new().unwrap();
        bootstrap_repo(tmp.path(), &["notes.txt"]).await;
        let root = tmp.path().canonicalize().unwrap();
        let wt = root.join("wt");

        let security = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Supervised,
            workspace_dir: root.clone(),
            deny_write: vec![wt.join("notes.txt")],
            ..SecurityPolicy::default()
        });
        let tool = test_tool_with_security(security);

        let result = tool
            .execute(json!({
                "operation": "worktree",
                "subcommand": "add",
                "worktree_path": wt.to_str().unwrap(),
            }))
            .await
            .unwrap();

        assert!(
            !result.success,
            "materializing a denied path through worktree add must be refused"
        );
        assert!(!wt.exists(), "a blocked worktree add must create nothing");
    }

    #[tokio::test]
    async fn worktree_add_rejected_when_the_new_git_link_is_denied() {
        // The target root and every tracked file are allowed; only the `.git`
        // link file Git creates in the new worktree is denied.
        let tmp = TempDir::new().unwrap();
        bootstrap_repo(tmp.path(), &["notes.txt"]).await;
        let root = tmp.path().canonicalize().unwrap();
        let wt = root.join("wt");

        let security = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Supervised,
            workspace_dir: root.clone(),
            deny_write: vec![wt.join(".git")],
            ..SecurityPolicy::default()
        });
        let tool = test_tool_with_security(security);

        let outcome = tool
            .execute(json!({
                "operation": "worktree",
                "subcommand": "add",
                "worktree_path": wt.to_str().unwrap(),
            }))
            .await;

        assert!(
            outcome.as_ref().map_or(true, |result| !result.success),
            "creating a denied `.git` link through worktree add must be refused"
        );
        assert!(!wt.exists(), "a blocked worktree add must create nothing");
    }

    #[tokio::test]
    async fn worktree_add_without_branch_refuses_a_basename_named_branch_tree() {
        // `git worktree add -- <path>` with no branch checks out an EXISTING
        // branch named after the path's basename instead of creating one from
        // HEAD. Branch `topic` carries a denied `.env` that HEAD lacks, so the
        // preflight must inspect `refs/heads/topic`, not `HEAD`.
        let tmp = TempDir::new().unwrap();
        bootstrap_repo(tmp.path(), &["notes.txt"]).await;
        let root = tmp.path().canonicalize().unwrap();
        std::process::Command::new("git")
            .args(["checkout", "-b", "topic"])
            .current_dir(&root)
            .output()
            .unwrap();
        std::fs::write(root.join(".env"), "SECRET=env").unwrap();
        std::process::Command::new("git")
            .args(["add", ".env"])
            .current_dir(&root)
            .output()
            .unwrap();
        std::process::Command::new("git")
            .args(["commit", "-m", "add env"])
            .current_dir(&root)
            .output()
            .unwrap();
        std::process::Command::new("git")
            .args(["checkout", "master"])
            .current_dir(&root)
            .output()
            .unwrap();
        assert!(!root.join(".env").exists());
        let wt = root.join("topic");

        let security = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Supervised,
            workspace_dir: root.clone(),
            deny_write: vec![wt.join(".env")],
            ..SecurityPolicy::default()
        });
        let tool = test_tool_with_security(security);

        let result = tool
            .execute(json!({
                "operation": "worktree",
                "subcommand": "add",
                "worktree_path": wt.to_str().unwrap(),
            }))
            .await
            .unwrap();

        assert!(
            !result.success,
            "worktree add must inspect the basename-named branch when the branch is omitted"
        );
        assert!(
            !wt.exists(),
            "a blocked worktree add must not materialize the denied branch tree"
        );
    }

    #[tokio::test]
    async fn worktree_add_without_branch_checks_head_when_no_basename_branch_exists() {
        // No branch named `fresh` exists, so `git worktree add -- <…>/fresh`
        // creates branch `fresh` from HEAD; the preflight inspects HEAD's tree
        // and the add succeeds under a policy that denies nothing in it.
        let tmp = TempDir::new().unwrap();
        bootstrap_repo(tmp.path(), &["notes.txt"]).await;
        let root = tmp.path().canonicalize().unwrap();
        let wt = root.join("fresh");

        let tool = test_tool(&root);
        let result = tool
            .execute(json!({
                "operation": "worktree",
                "subcommand": "add",
                "worktree_path": wt.to_str().unwrap(),
            }))
            .await
            .unwrap();

        assert!(
            result.success,
            "worktree add without a branch must still work when no basename branch exists: {:?}",
            result.error
        );
        assert!(
            wt.join("notes.txt").exists(),
            "the new worktree must materialize HEAD's tree"
        );
    }

    #[tokio::test]
    async fn worktree_add_without_branch_refuses_a_guess_remote_branch_tree() {
        // `git worktree add -- <path>` with no branch and
        // `worktree.guessRemote=true` bases the new branch on a unique
        // remote-tracking branch of the same name — NOT on HEAD. The
        // preflight must inspect that remote tree: HEAD here is clean while
        // `origin/topic` carries a denied `.env`.
        let tmp = TempDir::new().unwrap();
        bootstrap_repo(tmp.path(), &["notes.txt"]).await;
        let root = tmp.path().canonicalize().unwrap();
        std::process::Command::new("git")
            .args(["checkout", "-b", "carrier-topic"])
            .current_dir(&root)
            .output()
            .unwrap();
        std::fs::write(root.join(".env"), "SECRET=env").unwrap();
        std::process::Command::new("git")
            .args(["add", ".env"])
            .current_dir(&root)
            .output()
            .unwrap();
        std::process::Command::new("git")
            .args([
                "-c",
                "user.email=t@t",
                "-c",
                "user.name=t",
                "commit",
                "-m",
                "env",
            ])
            .current_dir(&root)
            .output()
            .unwrap();
        std::process::Command::new("git")
            .args([
                "update-ref",
                "refs/remotes/origin/topic",
                "refs/heads/carrier-topic",
            ])
            .current_dir(&root)
            .output()
            .unwrap();
        std::process::Command::new("git")
            .args(["checkout", "master"])
            .current_dir(&root)
            .output()
            .unwrap();
        std::process::Command::new("git")
            .args(["branch", "-D", "carrier-topic"])
            .current_dir(&root)
            .output()
            .unwrap();
        std::process::Command::new("git")
            .args(["config", "worktree.guessRemote", "true"])
            .current_dir(&root)
            .output()
            .unwrap();
        assert!(
            !root.join(".env").exists(),
            "test setup must keep .env off HEAD's tree"
        );
        let wt = root.join("topic");

        let security = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Supervised,
            workspace_dir: root.clone(),
            deny_write: vec![wt.join(".env")],
            ..SecurityPolicy::default()
        });
        let tool = test_tool_with_security(security);

        let result = tool
            .execute(json!({
                "operation": "worktree",
                "subcommand": "add",
                "worktree_path": wt.to_str().unwrap(),
            }))
            .await
            .unwrap();

        assert!(
            !result.success,
            "worktree add must inspect the guess-remote tree when the branch is omitted: {:?}",
            result.error
        );
        assert!(
            !wt.exists(),
            "a blocked worktree add must not materialize the remote tree"
        );
    }

    #[tokio::test]
    async fn worktree_add_supplied_ref_checks_the_branch_over_the_same_named_tag() {
        // With a tag and a branch both named `topic`, `ls-tree topic`
        // resolves the TAG (rev-parse precedence) while
        // `git worktree add … topic` checks out the BRANCH. Passing the
        // bare string to both commands checks one tree and writes another;
        // the tool must resolve once, branch-first, and pin both commands
        // to that tree.
        let tmp = TempDir::new().unwrap();
        bootstrap_repo(tmp.path(), &["notes.txt"]).await;
        let root = tmp.path().canonicalize().unwrap();
        std::process::Command::new("git")
            .args(["tag", "topic"])
            .current_dir(&root)
            .output()
            .unwrap();
        std::process::Command::new("git")
            .args(["checkout", "-b", "topic"])
            .current_dir(&root)
            .output()
            .unwrap();
        std::fs::write(root.join(".env"), "SECRET=env").unwrap();
        std::process::Command::new("git")
            .args(["add", ".env"])
            .current_dir(&root)
            .output()
            .unwrap();
        std::process::Command::new("git")
            .args([
                "-c",
                "user.email=t@t",
                "-c",
                "user.name=t",
                "commit",
                "-m",
                "env",
            ])
            .current_dir(&root)
            .output()
            .unwrap();
        std::process::Command::new("git")
            .args(["checkout", "master"])
            .current_dir(&root)
            .output()
            .unwrap();
        let wt = root.join("wt");

        let security = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Supervised,
            workspace_dir: root.clone(),
            deny_write: vec![wt.join(".env")],
            ..SecurityPolicy::default()
        });
        let tool = test_tool_with_security(security);

        let result = tool
            .execute(json!({
                "operation": "worktree",
                "subcommand": "add",
                "worktree_path": wt.to_str().unwrap(),
                "branch": "topic",
            }))
            .await
            .unwrap();

        assert!(
            !result.success,
            "worktree add of an ambiguous name must inspect the branch tree: {:?}",
            result.error
        );
        assert!(
            !wt.exists(),
            "a blocked worktree add must not materialize the branch tree"
        );
    }

    #[tokio::test]
    async fn worktree_add_guess_remote_creates_tracking_branch_when_allowed() {
        // The refused guess-remote selection must remain a real dwim when
        // the remote tree is allowed: the add succeeds, materializes the
        // remote tree, and marks the remote branch upstream — the pinned
        // `--track -b` form's documented equivalent.
        let tmp = TempDir::new().unwrap();
        bootstrap_repo(tmp.path(), &["notes.txt"]).await;
        let root = tmp.path().canonicalize().unwrap();
        std::process::Command::new("git")
            .args(["checkout", "-b", "carrier-topic"])
            .current_dir(&root)
            .output()
            .unwrap();
        std::fs::write(root.join("remote-note.txt"), "from remote").unwrap();
        std::process::Command::new("git")
            .args(["add", "remote-note.txt"])
            .current_dir(&root)
            .output()
            .unwrap();
        std::process::Command::new("git")
            .args([
                "-c",
                "user.email=t@t",
                "-c",
                "user.name=t",
                "commit",
                "-m",
                "remote note",
            ])
            .current_dir(&root)
            .output()
            .unwrap();
        std::process::Command::new("git")
            .args([
                "update-ref",
                "refs/remotes/origin/topic",
                "refs/heads/carrier-topic",
            ])
            .current_dir(&root)
            .output()
            .unwrap();
        std::process::Command::new("git")
            .args(["checkout", "master"])
            .current_dir(&root)
            .output()
            .unwrap();
        std::process::Command::new("git")
            .args(["branch", "-D", "carrier-topic"])
            .current_dir(&root)
            .output()
            .unwrap();
        std::process::Command::new("git")
            .args(["config", "worktree.guessRemote", "true"])
            .current_dir(&root)
            .output()
            .unwrap();
        // Tracking setup resolves `<remote>/<branch>` through the CONFIGURED
        // remote, exactly as a real fetch would leave behind.
        std::process::Command::new("git")
            .args(["remote", "add", "origin", "https://.invalid/nowhere.git"])
            .current_dir(&root)
            .output()
            .unwrap();
        let wt = root.join("topic");

        let tool = test_tool(&root);
        let result = tool
            .execute(json!({
                "operation": "worktree",
                "subcommand": "add",
                "worktree_path": wt.to_str().unwrap(),
            }))
            .await
            .unwrap();

        assert!(
            result.success,
            "an allowed guess-remote add must keep working: {:?}",
            result.error
        );
        assert!(
            wt.join("remote-note.txt").exists(),
            "the worktree must materialize the remote tree, not HEAD's"
        );
        let branch = std::process::Command::new("git")
            .args(["symbolic-ref", "--short", "HEAD"])
            .current_dir(&wt)
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&branch.stdout).trim(),
            "topic",
            "the dwim must create the basename-named branch"
        );
        let upstream = std::process::Command::new("git")
            .args(["rev-parse", "--abbrev-ref", "--symbolic-full-name", "@{u}"])
            .current_dir(&wt)
            .output()
            .unwrap();
        assert!(
            upstream.status.success(),
            "the dwim-created branch must track the remote branch"
        );
    }

    #[tokio::test]
    async fn worktree_add_supplied_remote_only_ref_creates_tracking_branch_when_allowed() {
        // A supplied name that is not a local branch but exists on exactly
        // one remote dwims to `--track -b <name> <remote>/<name>` even with
        // `worktree.guessRemote` unset. The preflight must inspect the
        // remote tree, and an allowed one must still create the tracking
        // branch the bare command would.
        let tmp = TempDir::new().unwrap();
        bootstrap_repo(tmp.path(), &["notes.txt"]).await;
        let root = tmp.path().canonicalize().unwrap();
        std::process::Command::new("git")
            .args(["checkout", "-b", "carrier-topic"])
            .current_dir(&root)
            .output()
            .unwrap();
        std::fs::write(root.join("remote-note.txt"), "from remote").unwrap();
        std::process::Command::new("git")
            .args(["add", "remote-note.txt"])
            .current_dir(&root)
            .output()
            .unwrap();
        std::process::Command::new("git")
            .args([
                "-c",
                "user.email=t@t",
                "-c",
                "user.name=t",
                "commit",
                "-m",
                "remote note",
            ])
            .current_dir(&root)
            .output()
            .unwrap();
        std::process::Command::new("git")
            .args([
                "update-ref",
                "refs/remotes/origin/topic",
                "refs/heads/carrier-topic",
            ])
            .current_dir(&root)
            .output()
            .unwrap();
        std::process::Command::new("git")
            .args(["checkout", "master"])
            .current_dir(&root)
            .output()
            .unwrap();
        std::process::Command::new("git")
            .args(["branch", "-D", "carrier-topic"])
            .current_dir(&root)
            .output()
            .unwrap();
        // Tracking setup resolves `<remote>/<branch>` through the CONFIGURED
        // remote, exactly as a real fetch would leave behind.
        std::process::Command::new("git")
            .args(["remote", "add", "origin", "https://.invalid/nowhere.git"])
            .current_dir(&root)
            .output()
            .unwrap();
        let wt = root.join("wt");

        let tool = test_tool(&root);
        let result = tool
            .execute(json!({
                "operation": "worktree",
                "subcommand": "add",
                "worktree_path": wt.to_str().unwrap(),
                "branch": "topic",
            }))
            .await
            .unwrap();

        assert!(
            result.success,
            "an allowed remote-only dwim must keep working: {:?}",
            result.error
        );
        assert!(
            wt.join("remote-note.txt").exists(),
            "the worktree must materialize the remote tree"
        );
        let upstream = std::process::Command::new("git")
            .args(["rev-parse", "--abbrev-ref", "--symbolic-full-name", "@{u}"])
            .current_dir(&wt)
            .output()
            .unwrap();
        assert!(
            upstream.status.success(),
            "the dwim must set up tracking for the supplied name"
        );
    }

    #[tokio::test]
    async fn worktree_add_supplied_ref_prefers_the_tag_over_a_remote_match() {
        // A name that is BOTH a tag and a unique remote-tracking branch (no
        // local branch) detaches at the TAG — Git consults the remote dwim
        // only when the name resolves to nothing else (verified with Git
        // 2.49/2.50). The resolution must replicate that, not dwim past a
        // resolvable tag and materialize the remote's tree.
        let tmp = TempDir::new().unwrap();
        bootstrap_repo(tmp.path(), &["notes.txt"]).await;
        let root = tmp.path().canonicalize().unwrap();
        std::process::Command::new("git")
            .args(["checkout", "-b", "tag-carrier"])
            .current_dir(&root)
            .output()
            .unwrap();
        std::fs::write(root.join("tagged.txt"), "tagged").unwrap();
        std::process::Command::new("git")
            .args(["add", "tagged.txt"])
            .current_dir(&root)
            .output()
            .unwrap();
        std::process::Command::new("git")
            .args([
                "-c",
                "user.email=t@t",
                "-c",
                "user.name=t",
                "commit",
                "-m",
                "tagged",
            ])
            .current_dir(&root)
            .output()
            .unwrap();
        std::process::Command::new("git")
            .args(["tag", "topic"])
            .current_dir(&root)
            .output()
            .unwrap();
        std::process::Command::new("git")
            .args(["checkout", "master"])
            .current_dir(&root)
            .output()
            .unwrap();
        std::process::Command::new("git")
            .args(["checkout", "-b", "remote-carrier"])
            .current_dir(&root)
            .output()
            .unwrap();
        std::fs::write(root.join("remote-note.txt"), "from remote").unwrap();
        std::process::Command::new("git")
            .args(["add", "remote-note.txt"])
            .current_dir(&root)
            .output()
            .unwrap();
        std::process::Command::new("git")
            .args([
                "-c",
                "user.email=t@t",
                "-c",
                "user.name=t",
                "commit",
                "-m",
                "remote note",
            ])
            .current_dir(&root)
            .output()
            .unwrap();
        std::process::Command::new("git")
            .args(["remote", "add", "origin", "https://.invalid/nowhere.git"])
            .current_dir(&root)
            .output()
            .unwrap();
        std::process::Command::new("git")
            .args([
                "update-ref",
                "refs/remotes/origin/topic",
                "refs/heads/remote-carrier",
            ])
            .current_dir(&root)
            .output()
            .unwrap();
        std::process::Command::new("git")
            .args(["checkout", "master"])
            .current_dir(&root)
            .output()
            .unwrap();
        std::process::Command::new("git")
            .args(["branch", "-D", "tag-carrier", "remote-carrier"])
            .current_dir(&root)
            .output()
            .unwrap();
        let wt = root.join("wt");

        let tool = test_tool(&root);
        let result = tool
            .execute(json!({
                "operation": "worktree",
                "subcommand": "add",
                "worktree_path": wt.to_str().unwrap(),
                "branch": "topic",
            }))
            .await
            .unwrap();

        assert!(
            result.success,
            "a tag/remote name collision must keep working, detached at the tag: {:?}",
            result.error
        );
        assert!(
            wt.join("tagged.txt").exists(),
            "the worktree must materialize the tag's tree"
        );
        assert!(
            !wt.join("remote-note.txt").exists(),
            "the remote-tracking tree must NOT win over the resolvable tag"
        );
        let branch = std::process::Command::new("git")
            .args(["symbolic-ref", "--short", "HEAD"])
            .current_dir(&wt)
            .output()
            .unwrap();
        assert!(
            !branch.status.success(),
            "the tag selection must detach HEAD, not dwim to a tracking branch"
        );
    }

    #[tokio::test]
    async fn worktree_add_supplied_tag_ref_materializes_the_tag_tree() {
        // A tag with no same-named branch is a plain commit-ish: the add
        // checks out the tag's commit with a DETACHED HEAD, exactly as the
        // bare command does. Pinning the resolution must keep that
        // outcome — with the tag's tree, not a guessed one, listed first.
        let tmp = TempDir::new().unwrap();
        bootstrap_repo(tmp.path(), &["notes.txt"]).await;
        let root = tmp.path().canonicalize().unwrap();
        std::process::Command::new("git")
            .args(["checkout", "-b", "carrier-topic"])
            .current_dir(&root)
            .output()
            .unwrap();
        std::fs::write(root.join("tagged.txt"), "tagged").unwrap();
        std::process::Command::new("git")
            .args(["add", "tagged.txt"])
            .current_dir(&root)
            .output()
            .unwrap();
        std::process::Command::new("git")
            .args([
                "-c",
                "user.email=t@t",
                "-c",
                "user.name=t",
                "commit",
                "-m",
                "tagged",
            ])
            .current_dir(&root)
            .output()
            .unwrap();
        std::process::Command::new("git")
            .args(["tag", "topic"])
            .current_dir(&root)
            .output()
            .unwrap();
        std::process::Command::new("git")
            .args(["checkout", "master"])
            .current_dir(&root)
            .output()
            .unwrap();
        std::process::Command::new("git")
            .args(["branch", "-D", "carrier-topic"])
            .current_dir(&root)
            .output()
            .unwrap();
        let wt = root.join("wt");

        let tool = test_tool(&root);
        let result = tool
            .execute(json!({
                "operation": "worktree",
                "subcommand": "add",
                "worktree_path": wt.to_str().unwrap(),
                "branch": "topic",
            }))
            .await
            .unwrap();

        assert!(
            result.success,
            "an allowed tag commit-ish must keep working: {:?}",
            result.error
        );
        assert!(
            wt.join("tagged.txt").exists(),
            "the worktree must materialize the tag's tree"
        );
        let branch = std::process::Command::new("git")
            .args(["symbolic-ref", "--short", "HEAD"])
            .current_dir(&wt)
            .output()
            .unwrap();
        assert!(
            !branch.status.success(),
            "the tag commit-ish must detach HEAD, as the bare command does"
        );
    }

    #[tokio::test]
    async fn worktree_add_without_branch_refuses_when_multiple_remotes_match() {
        // `worktree.guessRemote=true` with the basename carried by more
        // than one remote is a selection Git itself refuses; the tool
        // refuses it in the preflight rather than guessing a tree.
        let tmp = TempDir::new().unwrap();
        bootstrap_repo(tmp.path(), &["notes.txt"]).await;
        let root = tmp.path().canonicalize().unwrap();
        for remote in ["origin", "upstream"] {
            std::process::Command::new("git")
                .args([
                    "update-ref",
                    &format!("refs/remotes/{remote}/topic"),
                    "refs/heads/master",
                ])
                .current_dir(&root)
                .output()
                .unwrap();
        }
        std::process::Command::new("git")
            .args(["config", "worktree.guessRemote", "true"])
            .current_dir(&root)
            .output()
            .unwrap();
        let wt = root.join("topic");

        let tool = test_tool(&root);
        let result = tool
            .execute(json!({
                "operation": "worktree",
                "subcommand": "add",
                "worktree_path": wt.to_str().unwrap(),
            }))
            .await;

        match result {
            Ok(result) => assert!(
                !result.success,
                "a basename on multiple remotes must be refused, not guessed: {:?}",
                result.error
            ),
            Err(error) => assert!(
                error.to_string().contains("ambiguous"),
                "a basename on multiple remotes must be refused, not guessed: {error:#}"
            ),
        }
        assert!(!wt.exists(), "a refused add must create nothing");
    }

    #[tokio::test]
    async fn checkout_supplied_ref_checks_the_branch_over_the_same_named_tag() {
        // The checkout sibling of the worktree finding: with a tag and a
        // branch both named `topic`, `diff HEAD topic` resolves the TAG
        // (empty diff here, so nothing would be checked) while
        // `git checkout topic` checks out the BRANCH and writes `.env`.
        // The preflight must list the resolved branch tree.
        let tmp = TempDir::new().unwrap();
        bootstrap_repo(tmp.path(), &["notes.txt"]).await;
        let root = tmp.path().canonicalize().unwrap();
        std::process::Command::new("git")
            .args(["tag", "topic"])
            .current_dir(&root)
            .output()
            .unwrap();
        std::process::Command::new("git")
            .args(["checkout", "-b", "topic"])
            .current_dir(&root)
            .output()
            .unwrap();
        std::fs::write(root.join(".env"), "SECRET=env").unwrap();
        std::process::Command::new("git")
            .args(["add", ".env"])
            .current_dir(&root)
            .output()
            .unwrap();
        std::process::Command::new("git")
            .args([
                "-c",
                "user.email=t@t",
                "-c",
                "user.name=t",
                "commit",
                "-m",
                "env",
            ])
            .current_dir(&root)
            .output()
            .unwrap();
        std::process::Command::new("git")
            .args(["checkout", "master"])
            .current_dir(&root)
            .output()
            .unwrap();
        assert!(
            !root.join(".env").exists(),
            "test setup must keep .env out of the working tree"
        );

        let security = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Supervised,
            workspace_dir: root.clone(),
            deny_write: vec![root.join(".env")],
            ..SecurityPolicy::default()
        });
        let tool = test_tool_with_security(security);

        let result = tool
            .execute(json!({
                "operation": "checkout",
                "branch": "topic",
            }))
            .await
            .unwrap();

        assert!(
            !result.success,
            "checkout of an ambiguous name must inspect the branch tree: {:?}",
            result.error
        );
        assert!(
            !root.join(".env").exists(),
            "a blocked checkout must not write the branch tree"
        );
        let head = std::process::Command::new("git")
            .args(["symbolic-ref", "--short", "HEAD"])
            .current_dir(&root)
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&head.stdout).trim(),
            "master",
            "a blocked checkout must not move HEAD"
        );
    }

    #[tokio::test]
    async fn checkout_remote_only_ref_creates_tracking_branch_when_allowed() {
        // A supplied name that exists only as a remote-tracking branch
        // dwims to a new tracking branch, exactly as the bare command
        // would; the pinned `--track -b` form must preserve that.
        let tmp = TempDir::new().unwrap();
        bootstrap_repo(tmp.path(), &["notes.txt"]).await;
        let root = tmp.path().canonicalize().unwrap();
        std::process::Command::new("git")
            .args(["checkout", "-b", "carrier-topic"])
            .current_dir(&root)
            .output()
            .unwrap();
        std::fs::write(root.join("remote-note.txt"), "from remote").unwrap();
        std::process::Command::new("git")
            .args(["add", "remote-note.txt"])
            .current_dir(&root)
            .output()
            .unwrap();
        std::process::Command::new("git")
            .args([
                "-c",
                "user.email=t@t",
                "-c",
                "user.name=t",
                "commit",
                "-m",
                "remote note",
            ])
            .current_dir(&root)
            .output()
            .unwrap();
        std::process::Command::new("git")
            .args([
                "update-ref",
                "refs/remotes/origin/topic",
                "refs/heads/carrier-topic",
            ])
            .current_dir(&root)
            .output()
            .unwrap();
        std::process::Command::new("git")
            .args(["checkout", "master"])
            .current_dir(&root)
            .output()
            .unwrap();
        std::process::Command::new("git")
            .args(["branch", "-D", "carrier-topic"])
            .current_dir(&root)
            .output()
            .unwrap();
        // Tracking setup resolves `<remote>/<branch>` through the CONFIGURED
        // remote, exactly as a real fetch would leave behind.
        std::process::Command::new("git")
            .args(["remote", "add", "origin", "https://.invalid/nowhere.git"])
            .current_dir(&root)
            .output()
            .unwrap();

        let tool = test_tool(&root);
        let result = tool
            .execute(json!({
                "operation": "checkout",
                "branch": "topic",
            }))
            .await
            .unwrap();

        assert!(
            result.success,
            "an allowed remote-only checkout dwim must keep working: {:?}",
            result.error
        );
        assert_eq!(
            run_git(&root, &["symbolic-ref", "HEAD"]),
            "refs/heads/topic",
            "the remote dwim must create and attach the tracking branch"
        );
        assert!(
            root.join("remote-note.txt").exists(),
            "the checkout must materialize the remote tree"
        );
        let head = std::process::Command::new("git")
            .args(["symbolic-ref", "--short", "HEAD"])
            .current_dir(&root)
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&head.stdout).trim(),
            "topic",
            "the dwim must create and switch to the named branch"
        );
        let upstream = std::process::Command::new("git")
            .args(["rev-parse", "--abbrev-ref", "--symbolic-full-name", "@{u}"])
            .current_dir(&root)
            .output()
            .unwrap();
        assert!(
            upstream.status.success(),
            "the dwim-created branch must track the remote branch"
        );
    }

    #[tokio::test]
    async fn worktree_prune_rejected_when_stale_admin_directory_is_denied() {
        // Prune deletes stale `.git/worktrees/<name>` metadata, not tracked
        // working-tree files, so the denial is on the admin directory Git
        // itself would remove, not on anything under the workspace root.
        let tmp = TempDir::new().unwrap();
        bootstrap_repo(tmp.path(), &["notes.txt"]).await;
        let root = tmp.path().canonicalize().unwrap();
        let wt = root.join("wt");

        // Git for Windows cannot create a worktree at a `\\?\` path.
        run_git(
            &root,
            &[
                "worktree",
                "add",
                clean_verbatim_path(&wt).to_str().unwrap(),
                "-b",
                "side",
            ],
        );
        // Remove the worktree directory by hand (not via `worktree remove`)
        // so Git considers its admin entry stale and prunable.
        std::fs::remove_dir_all(&wt).unwrap();
        let admin_dir = root.join(".git").join("worktrees").join("wt");
        assert!(
            admin_dir.exists(),
            "admin dir should still exist before pruning"
        );

        let security = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Supervised,
            workspace_dir: root.clone(),
            deny_write: vec![admin_dir.clone()],
            ..SecurityPolicy::default()
        });
        let tool = test_tool_with_security(security);

        // Master's `validate_metadata_closure` checks every entry of the
        // common Git directory for write before any write command, so the
        // refusal arrives as an error from that check rather than a
        // dedicated prune preflight. Either way the prune must not run.
        let result = tool
            .execute(json!({
                "operation": "worktree",
                "subcommand": "prune",
            }))
            .await;

        assert!(
            result.as_ref().map_or(true, |r| !r.success),
            "pruning a denied worktree admin directory must be refused: {result:?}"
        );
        assert!(
            admin_dir.exists(),
            "a blocked prune must not delete the protected admin directory"
        );
    }

    #[tokio::test]
    async fn worktree_prune_succeeds_when_no_denied_administrative_path() {
        let tmp = TempDir::new().unwrap();
        bootstrap_repo(tmp.path(), &["notes.txt"]).await;
        let root = tmp.path().canonicalize().unwrap();
        let wt = root.join("wt");

        // Git for Windows cannot create a worktree at a `\\?\` path.
        run_git(
            &root,
            &[
                "worktree",
                "add",
                clean_verbatim_path(&wt).to_str().unwrap(),
                "-b",
                "side",
            ],
        );
        std::fs::remove_dir_all(&wt).unwrap();
        let admin_dir = root.join(".git").join("worktrees").join("wt");

        let security = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Supervised,
            workspace_dir: root.clone(),
            deny_write: vec![root.join("untouched.txt")],
            ..SecurityPolicy::default()
        });
        let tool = test_tool_with_security(security);

        let result = tool
            .execute(json!({
                "operation": "worktree",
                "subcommand": "prune",
            }))
            .await
            .unwrap();

        assert!(
            result.success,
            "pruning with no denied administrative path must work: {:?}",
            result.error
        );
        assert!(
            !admin_dir.exists(),
            "the stale worktree admin directory should be pruned"
        );
    }

    #[tokio::test]
    async fn stash_push_succeeds_when_no_denied_path_is_affected() {
        let tmp = TempDir::new().unwrap();
        bootstrap_repo(tmp.path(), &[".env", "notes.txt"]).await;
        let root = tmp.path().canonicalize().unwrap();
        std::fs::write(root.join("notes.txt"), "modified").unwrap();

        let tool = deny_write_git_tool(&root, ".env");
        let result = tool
            .execute(json!({"operation": "stash", "action": "push", "paths": "notes.txt"}))
            .await
            .unwrap();

        assert!(
            result.success,
            "stashing only permitted paths must still work: {:?}",
            result.error
        );
        assert_eq!(
            std::fs::read_to_string(root.join("notes.txt")).unwrap(),
            "initial",
            "the permitted file should have been reverted by the stash"
        );
    }

    #[tokio::test]
    async fn stash_pop_succeeds_when_untracked_entries_are_permitted() {
        // The untracked half of the entry is enumerated, so a pop must still
        // succeed when nothing in it is denied.
        let tmp = TempDir::new().unwrap();
        bootstrap_repo(tmp.path(), &[".env"]).await;
        let root = tmp.path().canonicalize().unwrap();

        std::fs::write(root.join("scratch.txt"), "untracked work").unwrap();
        std::process::Command::new("git")
            .args(["stash", "push", "-u", "-m", "fixture"])
            .current_dir(&root)
            .output()
            .unwrap();

        let tool = deny_write_git_tool(&root, ".env");
        let result = tool
            .execute(json!({"operation": "stash", "action": "pop"}))
            .await
            .unwrap();

        assert!(
            result.success,
            "popping an entry with only permitted untracked paths must work: {:?}",
            result.error
        );
        assert_eq!(
            std::fs::read_to_string(root.join("scratch.txt")).unwrap(),
            "untracked work",
            "the permitted untracked file should have been restored"
        );
    }
}
