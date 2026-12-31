use async_trait::async_trait;
use serde_json::json;
use std::sync::Arc;
use zeroclaw_api::tool::{Tool, ToolOutput, ToolResult};
use zeroclaw_config::policy::SecurityPolicy;

const MAX_RESULTS: usize = 1000;

/// Search for files by glob pattern within the workspace.
pub struct GlobSearchTool {
    security: Arc<SecurityPolicy>,
}

impl GlobSearchTool {
    pub fn new(security: Arc<SecurityPolicy>) -> Self {
        Self { security }
    }
}

#[async_trait]
impl Tool for GlobSearchTool {
    fn name(&self) -> &str {
        "glob_search"
    }

    fn description(&self) -> &str {
        "Search for files matching a glob pattern within the workspace, or under an \
         allowed root with an absolute pattern. Returns a sorted list of matching file \
         paths: relative to the workspace root, absolute for files outside it. \
         Examples: '**/*.rs' (all Rust files), 'src/**/mod.rs' (all mod.rs in src)."
    }

    fn parameters_schema(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "pattern": {
                    "type": "string",
                    "description": "Glob pattern to match files, e.g. '**/*.rs', 'src/**/mod.rs'"
                }
            },
            "required": ["pattern"]
        })
    }

    async fn execute(&self, args: serde_json::Value) -> anyhow::Result<ToolResult> {
        let pattern = args
            .get("pattern")
            .and_then(|v| v.as_str())
            .ok_or_else(|| {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({"param": "pattern"})),
                    "glob_search: missing pattern parameter"
                );
                anyhow::Error::msg("Missing 'pattern' parameter")
            })?;

        // Rate limiting and path-allowlist checks are applied by the
        // RateLimitedTool + PathGuardedTool wrappers at registration time
        // (see zeroclaw-runtime::tools::mod).

        // Security: reject patterns that leave the workspace unless the resolved
        // target is under a readable allowed root (read-write or read-only); each
        // match is still checked for readability. Patterns that do not start
        // with a separator are judged by the path they resolve to: `~/x`
        // (expanded to the home directory) and a Windows drive prefix (`C:\x`,
        // `C:x`) lead outside the workspace. Patterns that start with `/` or `\`
        // stay gated whatever they resolve to. The comparison is lexical
        // (`starts_with`), so `..` segments are not resolved here; the traversal
        // check below rejects them before the glob walks anything.
        let resolved_pattern = self.security.resolve_tool_path(pattern);
        let escapes_workspace = !resolved_pattern.starts_with(&self.security.workspace_dir);
        let looks_absolute = pattern.starts_with('/') || pattern.starts_with('\\');
        if (looks_absolute || escapes_workspace)
            && !self
                .security
                .is_under_any_allowed_root(&resolved_pattern.to_string_lossy())
        {
            let error = if looks_absolute {
                "Absolute paths are not allowed. Use a relative glob pattern."
            } else {
                "Pattern resolves outside the workspace and the allowed roots. \
                 Use a relative glob pattern or one under an allowed root."
            };
            return Ok(ToolResult {
                success: false,
                output: ToolOutput::default(),
                error: Some(error.into()),
            });
        }

        // Security: reject path traversal
        if pattern.contains("../") || pattern.contains("..\\") || pattern == ".." {
            return Ok(ToolResult {
                success: false,
                output: ToolOutput::default(),
                error: Some("Path traversal ('..') is not allowed in glob patterns.".into()),
            });
        }

        // Build full pattern from the path resolved above (tilde expansion and
        // absolute paths handled by resolve_tool_path).
        let full_pattern = resolved_pattern.to_string_lossy().to_string();

        let entries = match glob::glob(&full_pattern) {
            Ok(paths) => paths,
            Err(e) => {
                return Ok(ToolResult {
                    success: false,
                    output: ToolOutput::default(),
                    error: Some(format!("Invalid glob pattern: {e}")),
                });
            }
        };

        let workspace = &self.security.workspace_dir;
        let workspace_canon = match std::fs::canonicalize(workspace) {
            Ok(p) => p,
            Err(e) => {
                return Ok(ToolResult {
                    success: false,
                    output: ToolOutput::default(),
                    error: Some(format!("Cannot resolve workspace directory: {e}")),
                });
            }
        };

        let mut results = Vec::new();
        let mut truncated = false;

        for entry in entries {
            let path = match entry {
                Ok(p) => p,
                Err(_) => continue, // skip unreadable entries
            };

            // Canonicalize to resolve symlinks, then verify still inside workspace
            let resolved = match std::fs::canonicalize(&path) {
                Ok(p) => p,
                Err(_) => continue, // skip broken symlinks / unresolvable paths
            };

            if !self.security.is_resolved_path_readable(&resolved) {
                continue;
            }

            // Only include files, not directories
            if resolved.is_dir() {
                continue;
            }

            // Workspace files are reported relative to it; files under another
            // readable root (an absolute pattern accepted above) keep their
            // absolute path instead of being dropped.
            match resolved.strip_prefix(&workspace_canon) {
                Ok(rel) => results.push(rel.to_string_lossy().to_string()),
                Err(_) => results.push(resolved.to_string_lossy().to_string()),
            }

            if results.len() >= MAX_RESULTS {
                truncated = true;
                break;
            }
        }

        results.sort();

        let output = if results.is_empty() {
            format!("No files matching pattern '{pattern}' found in workspace.")
        } else {
            use std::fmt::Write;
            let mut buf = results.join("\n");
            if truncated {
                let _ = write!(
                    buf,
                    "\n\n[Results truncated: showing first {MAX_RESULTS} of more matches]"
                );
            }
            let _ = write!(buf, "\n\nTotal: {} files", results.len());
            buf
        };

        Ok(ToolResult {
            success: true,
            output: output.into(),
            error: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use tempfile::TempDir;
    use zeroclaw_config::autonomy::AutonomyLevel;
    use zeroclaw_config::policy::SecurityPolicy;

    fn test_security(workspace: PathBuf) -> Arc<SecurityPolicy> {
        Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Supervised,
            workspace_dir: workspace,
            ..SecurityPolicy::default()
        })
    }

    fn test_security_with(
        workspace: PathBuf,
        autonomy: AutonomyLevel,
        max_actions_per_hour: u32,
    ) -> Arc<SecurityPolicy> {
        Arc::new(SecurityPolicy {
            autonomy,
            workspace_dir: workspace,
            max_actions_per_hour,
            ..SecurityPolicy::default()
        })
    }

    #[test]
    fn glob_search_name_and_schema() {
        let tool = GlobSearchTool::new(test_security(std::env::temp_dir()));
        assert_eq!(tool.name(), "glob_search");

        let schema = tool.parameters_schema();
        assert!(schema["properties"]["pattern"].is_object());
        assert!(
            schema["required"]
                .as_array()
                .unwrap()
                .contains(&json!("pattern"))
        );
    }

    #[tokio::test]
    async fn glob_search_single_file() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("hello.txt"), "content").unwrap();

        let tool = GlobSearchTool::new(test_security(dir.path().to_path_buf()));
        let result = tool.execute(json!({"pattern": "hello.txt"})).await.unwrap();

        assert!(result.success);
        assert!(result.output.contains("hello.txt"));
    }

    #[tokio::test]
    async fn glob_search_preserves_unicode_paths_and_escaped_literal_brackets() {
        let dir = TempDir::new().unwrap();
        let nested = dir.path().join("资料 space");
        std::fs::create_dir_all(nested.join("directory.txt")).unwrap();
        for name in ["[draft]🦀.txt", "中.txt", "excluded.md"] {
            std::fs::write(nested.join(name), "fixture").unwrap();
        }
        let tool = GlobSearchTool::new(test_security(dir.path().to_path_buf()));
        let bracket_path = PathBuf::from("资料 space").join("[draft]🦀.txt");
        let other_path = PathBuf::from("资料 space").join("中.txt");

        let result = tool
            .execute(json!({"pattern": "资料 space/*.txt"}))
            .await
            .unwrap();
        assert!(result.success, "{:?}", result.error);
        assert_eq!(
            result.output.as_str(),
            format!(
                "{}\n{}\n\nTotal: 2 files",
                bracket_path.display(),
                other_path.display()
            )
        );

        let literal = tool
            .execute(json!({"pattern": "资料 space/[[]draft[]]🦀.txt"}))
            .await
            .unwrap();
        assert!(literal.success, "{:?}", literal.error);
        assert_eq!(
            literal.output.as_str(),
            format!("{}\n\nTotal: 1 files", bracket_path.display())
        );
    }

    #[tokio::test]
    async fn glob_search_multiple_files() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("a.txt"), "").unwrap();
        std::fs::write(dir.path().join("b.txt"), "").unwrap();
        std::fs::write(dir.path().join("c.rs"), "").unwrap();

        let tool = GlobSearchTool::new(test_security(dir.path().to_path_buf()));
        let result = tool.execute(json!({"pattern": "*.txt"})).await.unwrap();

        assert!(result.success);
        assert!(result.output.contains("a.txt"));
        assert!(result.output.contains("b.txt"));
        assert!(!result.output.contains("c.rs"));
    }

    #[tokio::test]
    async fn glob_search_recursive() {
        let dir = TempDir::new().unwrap();
        std::fs::create_dir_all(dir.path().join("sub/deep")).unwrap();
        std::fs::write(dir.path().join("root.txt"), "").unwrap();
        std::fs::write(dir.path().join("sub/mid.txt"), "").unwrap();
        std::fs::write(dir.path().join("sub/deep/leaf.txt"), "").unwrap();

        let tool = GlobSearchTool::new(test_security(dir.path().to_path_buf()));
        let result = tool.execute(json!({"pattern": "**/*.txt"})).await.unwrap();

        assert!(result.success);
        assert!(result.output.contains("root.txt"));
        assert!(result.output.contains("mid.txt"));
        assert!(result.output.contains("leaf.txt"));
    }

    #[tokio::test]
    async fn glob_search_no_matches() {
        let dir = TempDir::new().unwrap();

        let tool = GlobSearchTool::new(test_security(dir.path().to_path_buf()));
        let result = tool
            .execute(json!({"pattern": "*.nonexistent"}))
            .await
            .unwrap();

        assert!(result.success);
        assert!(result.output.contains("No files matching pattern"));
    }

    #[tokio::test]
    async fn glob_search_missing_param() {
        let tool = GlobSearchTool::new(test_security(std::env::temp_dir()));
        let result = tool.execute(json!({})).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn glob_search_rejects_absolute_path() {
        let tool = GlobSearchTool::new(test_security(std::env::temp_dir()));
        let result = tool.execute(json!({"pattern": "/etc/**/*"})).await.unwrap();

        assert!(!result.success);
        assert!(result.error.as_ref().unwrap().contains("Absolute paths"));
    }

    #[tokio::test]
    async fn glob_search_rejects_path_traversal() {
        let tool = GlobSearchTool::new(test_security(std::env::temp_dir()));
        let result = tool
            .execute(json!({"pattern": "../../../etc/passwd"}))
            .await
            .unwrap();

        assert!(!result.success);
        assert!(result.error.as_ref().unwrap().contains("Path traversal"));
    }

    #[tokio::test]
    async fn glob_search_rejects_dotdot_only() {
        let tool = GlobSearchTool::new(test_security(std::env::temp_dir()));
        let result = tool.execute(json!({"pattern": ".."})).await.unwrap();

        assert!(!result.success);
        assert!(result.error.as_ref().unwrap().contains("Path traversal"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn glob_search_filters_symlink_escape() {
        use std::os::unix::fs::symlink;

        let root = TempDir::new().unwrap();
        let workspace = root.path().join("workspace");
        let outside = root.path().join("outside");

        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("secret.txt"), "leaked").unwrap();

        // Symlink inside workspace pointing outside
        symlink(outside.join("secret.txt"), workspace.join("escape.txt")).unwrap();
        // Also add a legitimate file
        std::fs::write(workspace.join("legit.txt"), "ok").unwrap();

        let tool = GlobSearchTool::new(test_security(workspace.clone()));
        let result = tool.execute(json!({"pattern": "*.txt"})).await.unwrap();

        assert!(result.success);
        assert!(result.output.contains("legit.txt"));
        assert!(!result.output.contains("escape.txt"));
        assert!(!result.output.contains("secret.txt"));
    }

    #[tokio::test]
    async fn glob_search_readonly_mode() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("file.txt"), "").unwrap();

        let tool = GlobSearchTool::new(test_security_with(
            dir.path().to_path_buf(),
            AutonomyLevel::ReadOnly,
            20,
        ));
        let result = tool.execute(json!({"pattern": "*.txt"})).await.unwrap();

        assert!(result.success);
        assert!(result.output.contains("file.txt"));
    }

    // Rate-limit behavior is covered by RateLimitedTool's own tests in
    // zeroclaw-tools::wrappers; this tool delegates the concern to the wrapper
    // at registration time.

    #[tokio::test]
    async fn glob_search_results_sorted() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("c.txt"), "").unwrap();
        std::fs::write(dir.path().join("a.txt"), "").unwrap();
        std::fs::write(dir.path().join("b.txt"), "").unwrap();

        let tool = GlobSearchTool::new(test_security(dir.path().to_path_buf()));
        let result = tool.execute(json!({"pattern": "*.txt"})).await.unwrap();

        assert!(result.success);
        let lines: Vec<&str> = result.output.lines().collect();
        // First 3 lines should be the sorted file names
        assert!(lines.len() >= 3);
        assert_eq!(lines[0], "a.txt");
        assert_eq!(lines[1], "b.txt");
        assert_eq!(lines[2], "c.txt");
    }

    #[tokio::test]
    async fn glob_search_excludes_directories() {
        let dir = TempDir::new().unwrap();
        std::fs::create_dir(dir.path().join("subdir")).unwrap();
        std::fs::write(dir.path().join("file.txt"), "").unwrap();

        let tool = GlobSearchTool::new(test_security(dir.path().to_path_buf()));
        let result = tool.execute(json!({"pattern": "*"})).await.unwrap();

        assert!(result.success);
        assert!(result.output.contains("file.txt"));
        assert!(!result.output.contains("subdir"));
    }

    #[tokio::test]
    async fn glob_search_invalid_pattern() {
        let dir = TempDir::new().unwrap();

        let tool = GlobSearchTool::new(test_security(dir.path().to_path_buf()));
        let result = tool.execute(json!({"pattern": "[invalid"})).await.unwrap();

        assert!(!result.success);
        assert!(
            result
                .error
                .as_ref()
                .unwrap()
                .contains("Invalid glob pattern")
        );
    }

    #[tokio::test]
    async fn glob_search_lists_files_under_an_allowed_root_outside_the_workspace() {
        let workspace = TempDir::new().unwrap();
        let project = TempDir::new().unwrap();
        std::fs::create_dir(project.path().join("docs")).unwrap();
        std::fs::write(project.path().join("docs/offer.md"), "offer").unwrap();
        let project_canon = std::fs::canonicalize(project.path()).unwrap();

        let security = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Supervised,
            workspace_dir: workspace.path().to_path_buf(),
            allowed_roots: vec![project_canon.clone()],
            workspace_only: false,
            ..SecurityPolicy::default()
        });
        let tool = GlobSearchTool::new(security);

        let pattern = project_canon
            .join("docs")
            .join("*.md")
            .display()
            .to_string();
        let result = tool.execute(json!({ "pattern": pattern })).await.unwrap();

        assert!(result.success, "{:?}", result.error);
        let expected = project_canon.join("docs/offer.md");
        assert!(
            result.output.contains(&*expected.to_string_lossy()),
            "allowed-root match must be listed with its absolute path; got: {}",
            result.output
        );
    }

    #[tokio::test]
    async fn glob_search_lists_files_under_a_read_only_root() {
        let workspace = TempDir::new().unwrap();
        let shared = TempDir::new().unwrap();
        std::fs::write(shared.path().join("index.md"), "index").unwrap();
        let shared_canon = std::fs::canonicalize(shared.path()).unwrap();

        let security = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Supervised,
            workspace_dir: workspace.path().to_path_buf(),
            allowed_roots_read_only: vec![shared_canon.clone()],
            workspace_only: false,
            ..SecurityPolicy::default()
        });
        let tool = GlobSearchTool::new(security);

        let pattern = shared_canon.join("*.md").display().to_string();
        let result = tool.execute(json!({ "pattern": pattern })).await.unwrap();

        assert!(result.success, "{:?}", result.error);
        assert!(
            result
                .output
                .contains(&*shared_canon.join("index.md").to_string_lossy()),
            "read-only root match must be listed; got: {}",
            result.output
        );
    }

    #[tokio::test]
    async fn glob_search_never_lists_files_under_a_write_only_root() {
        let workspace = TempDir::new().unwrap();
        let drop_box = TempDir::new().unwrap();
        std::fs::write(drop_box.path().join("secret.txt"), "secret").unwrap();
        let drop_canon = std::fs::canonicalize(drop_box.path()).unwrap();

        let security = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Supervised,
            workspace_dir: workspace.path().to_path_buf(),
            allowed_roots_write_only: vec![drop_canon.clone()],
            workspace_only: false,
            ..SecurityPolicy::default()
        });
        let tool = GlobSearchTool::new(security);

        let pattern = drop_canon.join("*").display().to_string();
        let result = tool.execute(json!({ "pattern": pattern })).await.unwrap();

        assert!(
            !result.output.contains("secret.txt"),
            "write-only root must not be listed; got: {}",
            result.output
        );
    }

    // A workspace-relative pattern that reaches a read-write root through a
    // workspace symlink must list the file with its absolute path, not drop it.
    // With `workspace_only` set, the root is what makes the file readable, and
    // the same symlink without the root must list nothing. Unix-only because
    // it uses `std::os::unix::fs::symlink`.
    #[cfg(unix)]
    #[tokio::test]
    async fn glob_search_lists_files_through_workspace_symlink_into_allowed_root() {
        let workspace = TempDir::new().unwrap();
        let allowed = TempDir::new().unwrap();
        std::fs::write(allowed.path().join("allowed.txt"), "content").unwrap();
        let allowed_canon = std::fs::canonicalize(allowed.path()).unwrap();

        std::os::unix::fs::symlink(&allowed_canon, workspace.path().join("link")).unwrap();

        let policy_with = |allowed_roots: Vec<std::path::PathBuf>| {
            Arc::new(SecurityPolicy {
                autonomy: AutonomyLevel::Supervised,
                workspace_dir: workspace.path().to_path_buf(),
                allowed_roots,
                workspace_only: true,
                ..SecurityPolicy::default()
            })
        };

        let tool = GlobSearchTool::new(policy_with(vec![allowed_canon.clone()]));
        let result = tool
            .execute(json!({ "pattern": "link/*.txt" }))
            .await
            .unwrap();

        assert!(result.success, "{:?}", result.error);
        let expected = allowed_canon.join("allowed.txt");
        assert_eq!(
            result.output.as_str(),
            format!("{}\n\nTotal: 1 files", expected.display()),
            "match behind a workspace symlink into an allowed root must be listed once, with its absolute path"
        );

        let tool = GlobSearchTool::new(policy_with(Vec::new()));
        let result = tool
            .execute(json!({ "pattern": "link/*.txt" }))
            .await
            .unwrap();

        assert!(result.success, "{:?}", result.error);
        assert_eq!(
            result.output.as_str(),
            "No files matching pattern 'link/*.txt' found in workspace.",
            "without the allowed root the symlink target must be filtered out by policy"
        );
    }

    // Symlink escape is a Unix-only concern; `std::os::unix::fs::symlink`
    // and the threat it exercises don't exist on Windows.
    #[cfg(unix)]
    #[tokio::test]
    async fn glob_search_filters_symlink_into_write_only_root() {
        let workspace = TempDir::new().unwrap();
        let sibling = TempDir::new().unwrap();
        std::fs::write(sibling.path().join("secret.txt"), "secret").unwrap();

        let symlink_path = workspace.path().join("siblings");
        std::os::unix::fs::symlink(sibling.path(), &symlink_path).unwrap();

        let security = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Supervised,
            workspace_dir: workspace.path().to_path_buf(),
            allowed_roots_write_only: vec![sibling.path().to_path_buf()],
            workspace_only: false,
            ..SecurityPolicy::default()
        });
        let tool = GlobSearchTool::new(security);

        let result = tool
            .execute(json!({"pattern": "siblings/*"}))
            .await
            .unwrap();

        assert!(result.success);
        assert!(
            !result.output.contains("secret.txt"),
            "write-only root must not surface through glob_search even via a workspace symlink; got: {}",
            result.output
        );
    }

    // ── Patterns that leave the workspace without starting with '/' or '\' ──

    /// Policy for an agent that may read outside the workspace (`workspace_only
    /// = false`, nothing forbidden), so only the pattern gate keeps a search
    /// inside the allowed roots.
    fn open_filesystem_policy(
        workspace: PathBuf,
        read_only_roots: Vec<PathBuf>,
    ) -> Arc<SecurityPolicy> {
        Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Supervised,
            workspace_dir: workspace,
            workspace_only: false,
            forbidden_paths: Vec::new(),
            allowed_roots_read_only: read_only_roots,
            ..SecurityPolicy::default()
        })
    }

    /// The tool as registered in production: rate limit and path guard around it.
    fn production_stack(security: &Arc<SecurityPolicy>) -> impl Tool {
        crate::wrappers::RateLimitedTool::new(
            crate::wrappers::PathGuardedTool::new(
                GlobSearchTool::new(security.clone()),
                security.clone(),
                crate::wrappers::PathAccessMode::Legacy,
            ),
            security.clone(),
        )
    }

    /// Same lookup `~` uses in `zeroclaw_config::policy` (`HOME`; on Windows
    /// `USERPROFILE` first).
    fn home_for_tilde() -> Option<PathBuf> {
        #[cfg(windows)]
        let home = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME"));
        #[cfg(not(windows))]
        let home = std::env::var_os("HOME");
        home.map(PathBuf::from)
    }

    /// A temporary directory under the home directory, or `None` (with a note
    /// on stderr) where there is no writable home: the `~` tests need one.
    fn home_tempdir() -> Option<TempDir> {
        let dir = home_for_tilde().and_then(|home| TempDir::new_in(home).ok());
        if dir.is_none() {
            eprintln!("skipped: no writable home directory for `~` expansion");
        }
        dir
    }

    /// A directory under the home directory holding `secret.txt`, and the
    /// `~/<dir>/*.txt` pattern that reaches it.
    fn tilde_target() -> Option<(TempDir, String)> {
        let dir = home_tempdir()?;
        std::fs::write(dir.path().join("secret.txt"), "s").unwrap();
        let name = dir
            .path()
            .file_name()
            .unwrap()
            .to_string_lossy()
            .to_string();
        let pattern = format!("~/{name}/*.txt");
        Some((dir, pattern))
    }

    /// Error for a pattern that does not start with a separator but resolves
    /// outside the workspace and every allowed root.
    const OUTSIDE_ROOTS_ERROR: &str = "resolves outside the workspace and the allowed roots";
    /// Error for a pattern that starts with `/` or `\` outside every allowed root.
    const ABSOLUTE_ERROR: &str = "Absolute paths are not allowed";

    fn assert_rejected(result: &ToolResult, expected_error: &str) {
        assert!(
            !result.success,
            "must be rejected: {:?}",
            result.output.as_str()
        );
        assert!(
            result
                .error
                .as_deref()
                .unwrap_or_default()
                .contains(expected_error),
            "unexpected error: {:?}",
            result.error
        );
        assert!(!result.output.contains("secret.txt"));
    }

    #[tokio::test]
    async fn glob_search_rejects_tilde_pattern_outside_allowed_roots() {
        let workspace = TempDir::new().unwrap();
        let Some((_dir, pattern)) = tilde_target() else {
            return;
        };
        let security = open_filesystem_policy(workspace.path().to_path_buf(), Vec::new());

        let result = GlobSearchTool::new(security)
            .execute(json!({ "pattern": pattern }))
            .await
            .unwrap();

        assert_rejected(&result, OUTSIDE_ROOTS_ERROR);
    }

    #[tokio::test]
    async fn glob_search_rejects_tilde_pattern_for_full_autonomy_profile_in_production_stack() {
        let workspace = TempDir::new().unwrap();
        let Some((_dir, pattern)) = tilde_target() else {
            return;
        };
        // `level = Full` turns `workspace_only` off whatever the profile says.
        let risk = zeroclaw_config::schema::RiskProfileConfig {
            level: AutonomyLevel::Full,
            workspace_only: true,
            forbidden_paths: Vec::new(),
            ..Default::default()
        };
        let security = Arc::new(SecurityPolicy::from_profiles(&risk, None, workspace.path()));
        assert!(!security.workspace_only);

        let result = production_stack(&security)
            .execute(json!({ "pattern": pattern }))
            .await
            .unwrap();

        assert_rejected(&result, OUTSIDE_ROOTS_ERROR);
    }

    #[tokio::test]
    async fn glob_search_lists_tilde_pattern_under_an_allowed_root() {
        let workspace = TempDir::new().unwrap();
        let Some((dir, pattern)) = tilde_target() else {
            return;
        };
        let security = open_filesystem_policy(
            workspace.path().to_path_buf(),
            vec![dir.path().to_path_buf()],
        );

        let result = production_stack(&security)
            .execute(json!({ "pattern": pattern }))
            .await
            .unwrap();

        assert!(result.success, "{:?}", result.error);
        assert!(
            result.output.contains("secret.txt"),
            "a `~/` pattern under an allowed root must still be listed; got: {}",
            result.output
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn glob_search_keeps_the_absolute_path_error_for_patterns_starting_with_a_slash() {
        let workspace = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        std::fs::write(outside.path().join("secret.txt"), "s").unwrap();
        let pattern = outside.path().join("*.txt").display().to_string();
        assert!(pattern.starts_with('/'), "{pattern}");
        let security = open_filesystem_policy(workspace.path().to_path_buf(), Vec::new());

        let result = GlobSearchTool::new(security)
            .execute(json!({ "pattern": pattern }))
            .await
            .unwrap();

        assert_rejected(&result, ABSOLUTE_ERROR);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn glob_search_treats_drive_letter_pattern_as_a_relative_name_on_unix() {
        let workspace = TempDir::new().unwrap();
        std::fs::write(workspace.path().join("C:\\x\\a.txt"), "literal").unwrap();
        let security = test_security(workspace.path().to_path_buf());

        let result = GlobSearchTool::new(security)
            .execute(json!({ "pattern": "C:\\x\\*.txt" }))
            .await
            .unwrap();

        assert!(result.success, "{:?}", result.error);
        assert!(result.output.contains("C:\\x\\a.txt"), "{}", result.output);
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn glob_search_rejects_drive_letter_patterns_outside_allowed_roots() {
        let workspace = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        std::fs::write(outside.path().join("secret.txt"), "s").unwrap();
        let backslash = outside.path().join("*.txt").display().to_string();
        let slash = backslash.replace('\\', "/");
        assert!(
            backslash.as_bytes()[1] == b':' && backslash.as_bytes()[2] == b'\\',
            "fixture must be a plain drive-letter path: {backslash}"
        );
        let security = open_filesystem_policy(workspace.path().to_path_buf(), Vec::new());

        for pattern in [backslash, slash] {
            let direct = GlobSearchTool::new(security.clone())
                .execute(json!({ "pattern": pattern }))
                .await
                .unwrap();
            assert_rejected(&direct, OUTSIDE_ROOTS_ERROR);
            let guarded = production_stack(&security)
                .execute(json!({ "pattern": pattern }))
                .await
                .unwrap();
            assert_rejected(&guarded, OUTSIDE_ROOTS_ERROR);
        }
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn glob_search_rejects_drive_relative_pattern_outside_allowed_roots() {
        // `C:name\*.txt` has no separator after the colon: Windows resolves it
        // against the current directory of that drive, not the workspace.
        let workspace = TempDir::new().unwrap();
        let cwd = std::env::current_dir().unwrap();
        let Ok(outside) = tempfile::Builder::new().tempdir_in(&cwd) else {
            eprintln!("skipped: working directory is not writable");
            return;
        };
        std::fs::write(outside.path().join("secret.txt"), "s").unwrap();
        let name = outside
            .path()
            .file_name()
            .unwrap()
            .to_string_lossy()
            .to_string();
        let drive = cwd.display().to_string().chars().next().unwrap();
        assert!(
            drive.is_ascii_alphabetic(),
            "fixture needs a drive-letter working directory: {cwd:?}"
        );
        let pattern = format!("{drive}:{name}\\*.txt");
        let security = open_filesystem_policy(workspace.path().to_path_buf(), Vec::new());

        let direct = GlobSearchTool::new(security.clone())
            .execute(json!({ "pattern": pattern }))
            .await
            .unwrap();
        assert_rejected(&direct, OUTSIDE_ROOTS_ERROR);
        let guarded = production_stack(&security)
            .execute(json!({ "pattern": pattern }))
            .await
            .unwrap();
        assert_rejected(&guarded, OUTSIDE_ROOTS_ERROR);
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn glob_search_lists_drive_letter_pattern_under_an_allowed_root() {
        let workspace = TempDir::new().unwrap();
        let shared = TempDir::new().unwrap();
        std::fs::write(shared.path().join("index.txt"), "i").unwrap();
        let pattern = shared.path().join("*.txt").display().to_string();
        let security = open_filesystem_policy(
            workspace.path().to_path_buf(),
            vec![shared.path().to_path_buf()],
        );

        let result = production_stack(&security)
            .execute(json!({ "pattern": pattern }))
            .await
            .unwrap();

        assert!(result.success, "{:?}", result.error);
        assert!(result.output.contains("index.txt"), "{}", result.output);
    }

    #[tokio::test]
    async fn glob_search_lists_tilde_pattern_into_the_workspace_itself() {
        let Some(workspace) = home_tempdir() else {
            return;
        };
        std::fs::write(workspace.path().join("secret.txt"), "s").unwrap();
        let name = workspace
            .path()
            .file_name()
            .unwrap()
            .to_string_lossy()
            .to_string();
        let security = open_filesystem_policy(workspace.path().to_path_buf(), Vec::new());

        let result = GlobSearchTool::new(security)
            .execute(json!({ "pattern": format!("~/{name}/*.txt") }))
            .await
            .unwrap();

        assert!(result.success, "{:?}", result.error);
        assert!(result.output.contains("secret.txt"), "{}", result.output);
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn glob_search_resolves_a_rooted_pattern_without_drive_against_the_workspace_drive() {
        // `\dir\*.txt` has a root but no drive: Windows reads it as `<drive>:\dir`,
        // where the drive is the workspace's.
        let workspace = TempDir::new().unwrap();
        let shared = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        std::fs::write(shared.path().join("index.txt"), "i").unwrap();
        std::fs::write(outside.path().join("secret.txt"), "s").unwrap();
        let rooted = |dir: &std::path::Path| {
            let full = dir.join("*.txt").display().to_string();
            assert_eq!(
                &full[1..3],
                ":\\",
                "fixture must be a plain drive path: {full}"
            );
            full[2..].to_string()
        };
        let security = open_filesystem_policy(
            workspace.path().to_path_buf(),
            vec![shared.path().to_path_buf()],
        );

        let under_root = GlobSearchTool::new(security.clone())
            .execute(json!({ "pattern": rooted(shared.path()) }))
            .await
            .unwrap();
        assert!(under_root.success, "{:?}", under_root.error);
        assert!(
            under_root.output.contains("index.txt"),
            "{}",
            under_root.output
        );

        let elsewhere = GlobSearchTool::new(security)
            .execute(json!({ "pattern": rooted(outside.path()) }))
            .await
            .unwrap();
        assert_rejected(&elsewhere, ABSOLUTE_ERROR);
    }
}
