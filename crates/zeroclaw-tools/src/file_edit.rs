use crate::helpers::filesystem_boundary::{
    FilesystemBoundaryError, open_absolute_dir_nofollow, open_file_nofollow, write_file_atomic,
};
use async_trait::async_trait;
use serde_json::json;
use std::io::Read;
use std::path::Path;
use std::sync::Arc;
use zeroclaw_api::tool::{Tool, ToolOutput, ToolResult, with_ephemeral_workspace_warning};
use zeroclaw_config::policy::SecurityPolicy;

pub struct FileEditTool {
    security: Arc<SecurityPolicy>,
    persistent_writes: bool,
}

impl FileEditTool {
    pub fn new(security: Arc<SecurityPolicy>) -> Self {
        Self {
            security,
            persistent_writes: true,
        }
    }

    /// Construct with an explicit persistence flag derived from the active
    /// runtime adapter's `has_filesystem_access()`. Mirrors
    /// [`super::file_write::FileWriteTool::new_with_persistence`].
    pub fn new_with_persistence(security: Arc<SecurityPolicy>, persistent_writes: bool) -> Self {
        Self {
            security,
            persistent_writes,
        }
    }
}

#[async_trait]
impl Tool for FileEditTool {
    fn name(&self) -> &str {
        "file_edit"
    }

    fn description(&self) -> &str {
        "Edit a file by replacing an exact string match with new content"
    }

    fn parameters_schema(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "Path to the file. Relative paths resolve from workspace; outside paths require policy allowlist."
                },
                "old_string": {
                    "type": "string",
                    "description": "The exact text to find and replace (must appear exactly once in the file)"
                },
                "new_string": {
                    "type": "string",
                    "description": "The replacement text (empty string to delete the matched text)"
                }
            },
            "required": ["path", "old_string", "new_string"]
        })
    }

    async fn execute(&self, args: serde_json::Value) -> anyhow::Result<ToolResult> {
        let mut result = self.edit_file(args).await?;
        // A successful edit on an ephemeral runtime rewrites a file that never
        // reaches the host and is lost at session end; warn loudly
        if !self.persistent_writes && result.success {
            result.output.map_text(with_ephemeral_workspace_warning);
        }
        Ok(result)
    }
}

impl FileEditTool {
    /// Perform the exact-string replacement edit. The ephemeral workspace
    /// warning is applied by the `Tool::execute` wrapper above.
    async fn edit_file(&self, args: serde_json::Value) -> anyhow::Result<ToolResult> {
        // ── 1. Extract parameters ──────────────────────────────────
        let path = args.get("path").and_then(|v| v.as_str()).ok_or_else(|| {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({"param": "path"})),
                "file_edit: missing path parameter"
            );
            anyhow::Error::msg("Missing 'path' parameter")
        })?;

        let old_string = args
            .get("old_string")
            .and_then(|v| v.as_str())
            .ok_or_else(|| {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({"param": "old_string"})),
                    "file_edit: missing old_string parameter"
                );
                anyhow::Error::msg("Missing 'old_string' parameter")
            })?;

        let new_string = args
            .get("new_string")
            .and_then(|v| v.as_str())
            .ok_or_else(|| {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({"param": "new_string"})),
                    "file_edit: missing new_string parameter"
                );
                anyhow::Error::msg("Missing 'new_string' parameter")
            })?;

        if old_string.is_empty() {
            return Ok(ToolResult {
                success: false,
                output: ToolOutput::default(),
                error: Some("old_string must not be empty".into()),
            });
        }

        // ── 2. Autonomy check ──────────────────────────────────────
        if !self.security.can_act() {
            return Ok(ToolResult {
                success: false,
                output: ToolOutput::default(),
                error: Some("Action blocked: autonomy is read-only".into()),
            });
        }

        // Rate limiting and path-allowlist checks are applied by the
        // RateLimitedTool + PathGuardedTool wrappers at registration time
        // (see zeroclaw-runtime::tools::mod).

        // This tool can also be constructed directly, so reject lexical
        // traversal before resolving any part of the target path.
        if !self.security.is_path_allowed(path) {
            return Ok(ToolResult {
                success: false,
                output: ToolOutput::default(),
                error: Some(format!("Path not allowed by security policy: {path}")),
            });
        }

        let full_path = self.security.resolve_tool_path(path);

        // ── 5. Canonicalise parent ─────────────────────────────────
        let Some(parent) = full_path.parent() else {
            return Ok(ToolResult {
                success: false,
                output: ToolOutput::default(),
                error: Some("Invalid path: missing parent directory".into()),
            });
        };

        let resolved_parent = match tokio::fs::canonicalize(parent).await {
            Ok(p) => p,
            Err(e) => {
                return Ok(ToolResult {
                    success: false,
                    output: ToolOutput::default(),
                    error: Some(format!("Failed to resolve file path: {e}")),
                });
            }
        };

        // ── 6. Resolved path post-validation ───────────────────────
        // The parent directory itself needs no separate write grant: an edit
        // never mutates the directory entry, and requiring parent write
        // permission would defeat a file-specific guardrail exception such
        // as `.vscode/settings.json` — the guardrails keep `.vscode/` denied
        // while the exception re-permits exactly that file. Admission is
        // decided on the TARGET below; the parent is canonicalized only to
        // place the target in resolved namespace.
        let Some(file_name) = full_path.file_name() else {
            return Ok(ToolResult {
                success: false,
                output: ToolOutput::default(),
                error: Some("Invalid path: missing file name".into()),
            });
        };

        let resolved_target = resolved_parent.join(file_name);

        if self.security.is_runtime_config_path(&full_path)
            || self.security.is_runtime_config_path(&resolved_target)
        {
            return Ok(ToolResult {
                success: false,
                output: ToolOutput::default(),
                error: Some(
                    self.security
                        .runtime_config_violation_message(&resolved_target),
                ),
            });
        }

        // ── 7. Bind parent handle and perform no-follow read + atomic replace ──
        let security = Arc::clone(&self.security);
        let file_name = file_name.to_os_string();
        let display_path = path.to_owned();
        let old_string = old_string.to_owned();
        let new_string = new_string.to_owned();
        let history_read = self.persistent_writes && crate::identity_history::admitted();
        tokio::task::spawn_blocking(move || {
            let parent_dir = match open_absolute_dir_nofollow(&resolved_parent) {
                Ok(dir) => dir,
                Err(error) if error.is_denied() => {
                    return Ok(ToolResult {
                        success: false,
                        output: ToolOutput::default(),
                        error: Some(localize_filesystem_boundary(&error)),
                    });
                }
                Err(error) => {
                    return Ok(ToolResult {
                        success: false,
                        output: ToolOutput::default(),
                        error: Some(format!("Failed to resolve file path: {error}")),
                    });
                }
            };

            // Explicit symlink check on the bound handle before readability/target
            // checks so symlink targets get a consistent, actionable refusal and
            // are never followed to probe out-of-scope targets. Missing/non-symlink
            // leaves fall through to the policy checks first so a denied root does
            // not act as an existence oracle before policy refusal.
            if let Ok(meta) = parent_dir.symlink_metadata(&file_name)
                && meta.is_symlink()
            {
                return Ok(ToolResult {
                    success: false,
                    output: ToolOutput::default(),
                    error: Some(format!(
                        "Refusing to edit through symlink: {}",
                        resolved_target.display()
                    )),
                });
            }

            if !security.is_resolved_path_allowed(&resolved_target) {
                return Ok(ToolResult {
                    success: false,
                    output: ToolOutput::default(),
                    error: Some(security.resolved_path_violation_message(&resolved_target)),
                });
            }

            // Editing reads existing content, including when only a match diagnostic
            // is returned. A write-only grant must not expose that content.
            if !security.is_resolved_path_readable(&resolved_target) {
                return Ok(ToolResult {
                    success: false,
                    output: ToolOutput::default(),
                    error: Some(security.resolved_path_violation_message(&resolved_target)),
                });
            }

            let mut capture = crate::identity_history::Capture::begin(
                &security,
                &parent_dir,
                &resolved_target,
                history_read,
            )
            .map_err(crate::identity_history::capture_error)?;
            let mut file = match open_file_nofollow(&parent_dir, Path::new(&file_name)) {
                Ok(file) => file,
                Err(error) if error.is_denied() => {
                    return Ok(ToolResult {
                        success: false,
                        output: ToolOutput::default(),
                        error: Some(format!(
                            "Refusing to edit through symlink or non-regular file: {}",
                            resolved_target.display()
                        )),
                    });
                }
                Err(error) => {
                    return Ok(ToolResult {
                        success: false,
                        output: ToolOutput::default(),
                        error: Some(format!("Failed to read file: {error}")),
                    });
                }
            };

            let mut content = String::new();
            if let Err(e) = file.read_to_string(&mut content) {
                return Ok(ToolResult {
                    success: false,
                    output: ToolOutput::default(),
                    error: Some(format!("Failed to read file: {e}")),
                });
            }
            drop(file);

            let match_count = content.matches(old_string.as_str()).count();

            if match_count == 0 {
                return Ok(ToolResult {
                    success: false,
                    output: ToolOutput::default(),
                    error: Some(no_match_diagnostic(&content, &old_string)),
                });
            }

            if match_count > 1 {
                return Ok(ToolResult {
                    success: false,
                    output: ToolOutput::default(),
                    error: Some(format!(
                        "old_string matches {match_count} times; must match exactly once"
                    )),
                });
            }

            let new_content = content.replacen(old_string.as_str(), new_string.as_str(), 1);

            if let Some(history) = &mut capture {
                history
                    .before(
                        &parent_dir,
                        Some(content.as_bytes()),
                        new_content.as_bytes(),
                    )
                    .map_err(crate::identity_history::capture_error)?;
            }
            match write_file_atomic(&parent_dir, Path::new(&file_name), new_content.as_bytes()) {
                Ok(()) => Ok(ToolResult {
                    success: true,
                    output: format!(
                        "Edited {display_path}: replaced 1 occurrence ({} bytes)",
                        new_content.len()
                    )
                    .into(),
                    error: None,
                }),
                Err(error) if error.is_denied() => Ok(ToolResult {
                    success: false,
                    output: ToolOutput::default(),
                    error: Some(localize_filesystem_boundary(&error)),
                }),
                Err(error) => Ok(ToolResult {
                    success: false,
                    output: ToolOutput::default(),
                    error: Some(format!("Failed to write file: {error}")),
                }),
            }
        })
        .await?
    }
}

fn localize_filesystem_boundary(error: &FilesystemBoundaryError) -> String {
    match error.localization() {
        Some((key, path)) => {
            crate::i18n::get_required_tool_string_with_args(key, &[("path", &path)])
        }
        None => error.to_string(),
    }
}

fn no_match_diagnostic(content: &str, old_string: &str) -> String {
    fn strip_leading_ws(s: &str) -> String {
        s.lines()
            .map(str::trim_start)
            .collect::<Vec<_>>()
            .join("\n")
    }

    // A CRLF file searched with an LF old_string: `lines()` below hides the
    // `\r`, so without this check the mismatch would be blamed on indentation.
    if content.contains("\r\n") && old_string.contains('\n') && !old_string.contains('\r') {
        let lf_matches = content.replace("\r\n", "\n").matches(old_string).count();
        if lf_matches > 0 {
            return format!(
                "old_string not found exactly: the file uses CRLF (\\r\\n) line endings \
                 but old_string uses LF (\\n), and with LF line endings it would match \
                 {lf_matches} time(s). Write each line break in old_string and new_string \
                 as \\r\\n, then retry."
            );
        }
    }

    let needle_norm = strip_leading_ws(old_string);
    let haystack_norm = strip_leading_ws(content);
    let near = haystack_norm.matches(needle_norm.as_str()).count();

    match near {
        0 => "old_string not found in file".to_string(),
        1 => "old_string not found exactly: a block matching it ignoring leading \
              whitespace exists exactly once. The difference is indentation \
              (width, or tabs vs spaces). Re-read the target region and copy its \
              leading whitespace exactly, then retry."
            .to_string(),
        n => format!(
            "old_string not found exactly: {n} blocks match it when leading \
             whitespace is ignored. Indentation differs and the target is \
             ambiguous. Re-read the region, copy exact indentation, and include \
             enough surrounding lines to make the match unique."
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wrappers::{PathAccessMode, PathGuardedTool, RateLimitedTool};
    use zeroclaw_config::autonomy::AutonomyLevel;
    use zeroclaw_config::policy::SecurityPolicy;

    fn test_tool(workspace: std::path::PathBuf) -> FileEditTool {
        let security = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Supervised,
            workspace_dir: workspace,
            ..SecurityPolicy::default()
        });
        FileEditTool::new(security)
    }

    #[cfg(target_os = "windows")]
    fn absolute_path_outside_workspace() -> &'static str {
        r"C:\Windows\win.ini"
    }

    #[cfg(not(target_os = "windows"))]
    fn absolute_path_outside_workspace() -> &'static str {
        "/etc/passwd"
    }

    /// Wraps `FileEditTool` with the production `PathGuardedTool` + `RateLimitedTool`
    /// stack, mirroring the registration in `zeroclaw-runtime::tools::mod`. Use this
    /// in tests that exercise path-allowlist or rate-limit behavior.
    fn wrapped_tool(workspace: std::path::PathBuf) -> Box<dyn Tool> {
        let security = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Supervised,
            workspace_dir: workspace,
            ..SecurityPolicy::default()
        });
        Box::new(RateLimitedTool::new(
            PathGuardedTool::new(
                FileEditTool::new(security.clone()),
                security.clone(),
                PathAccessMode::Write,
            ),
            security,
        ))
    }

    fn test_tool_with(
        workspace: std::path::PathBuf,
        autonomy: AutonomyLevel,
        max_actions_per_hour: u32,
    ) -> FileEditTool {
        let security = Arc::new(SecurityPolicy {
            autonomy,
            workspace_dir: workspace,
            max_actions_per_hour,
            ..SecurityPolicy::default()
        });
        FileEditTool::new(security)
    }

    fn ephemeral_tool(workspace: std::path::PathBuf) -> FileEditTool {
        let security = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Supervised,
            workspace_dir: workspace,
            ..SecurityPolicy::default()
        });
        FileEditTool::new_with_persistence(security, false)
    }

    #[test]
    fn file_edit_name() {
        let tool = test_tool(std::env::temp_dir());
        assert_eq!(tool.name(), "file_edit");
    }

    #[tokio::test]
    async fn file_edit_matches_unicode_exactly_and_preserves_surrounding_bytes() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("document.txt");
        let original = "  café 🦀\r\n  cafe\u{301} 中文\r\ncafé tail\r\n";
        std::fs::write(&path, original).unwrap();
        let tool = test_tool(dir.path().to_path_buf());

        let ambiguous = tool
            .execute(json!({"path": "document.txt", "old_string": "café", "new_string": "changed"}))
            .await
            .unwrap();
        assert!(!ambiguous.success);
        assert!(
            ambiguous
                .error
                .as_deref()
                .unwrap()
                .contains("matches 2 times")
        );
        assert_eq!(std::fs::read(&path).unwrap(), original.as_bytes());

        let edited = tool
            .execute(json!({"path": "document.txt", "old_string": "cafe\u{301}", "new_string": "修正 🦀"}))
            .await
            .unwrap();
        assert!(edited.success, "{:?}", edited.error);
        assert_eq!(
            std::fs::read(&path).unwrap(),
            "  café 🦀\r\n  修正 🦀 中文\r\ncafé tail\r\n".as_bytes()
        );
    }

    // ── Ephemeral-workspace warning────────────────

    #[tokio::test]
    async fn file_edit_warns_on_ephemeral_workspace() {
        let dir = std::env::temp_dir().join("zeroclaw_test_file_edit_ephemeral");
        let _ = tokio::fs::remove_dir_all(&dir).await;
        tokio::fs::create_dir_all(&dir).await.unwrap();
        tokio::fs::write(dir.join("doc.txt"), "hello world")
            .await
            .unwrap();

        let tool = ephemeral_tool(dir.clone());
        let result = tool
            .execute(json!({"path": "doc.txt", "old_string": "world", "new_string": "there"}))
            .await
            .unwrap();
        assert!(result.success, "error: {:?}", result.error);
        assert!(
            result.output.contains("EPHEMERAL WORKSPACE"),
            "ephemeral warning must be present, got: {}",
            result.output
        );
        assert!(result.output.contains("mount_workspace"));
        assert!(
            result.output.contains("Edited"),
            "original edit status must be preserved, got: {}",
            result.output
        );

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn file_edit_failure_not_warned_on_ephemeral_workspace() {
        let dir = std::env::temp_dir().join("zeroclaw_test_file_edit_ephemeral_fail");
        let _ = tokio::fs::remove_dir_all(&dir).await;
        tokio::fs::create_dir_all(&dir).await.unwrap();
        tokio::fs::write(dir.join("doc.txt"), "hello world")
            .await
            .unwrap();

        let tool = ephemeral_tool(dir.clone());
        let result = tool
            .execute(json!({"path": "doc.txt", "old_string": "absent", "new_string": "x"}))
            .await
            .unwrap();
        assert!(!result.success);
        assert!(!result.output.contains("EPHEMERAL WORKSPACE"));
        assert!(
            !result
                .error
                .as_deref()
                .unwrap_or("")
                .contains("EPHEMERAL WORKSPACE")
        );

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn file_edit_no_warning_when_persistent() {
        let dir = std::env::temp_dir().join("zeroclaw_test_file_edit_persistent");
        let _ = tokio::fs::remove_dir_all(&dir).await;
        tokio::fs::create_dir_all(&dir).await.unwrap();
        tokio::fs::write(dir.join("doc.txt"), "hello world")
            .await
            .unwrap();

        let tool = test_tool(dir.clone());
        let result = tool
            .execute(json!({"path": "doc.txt", "old_string": "world", "new_string": "there"}))
            .await
            .unwrap();
        assert!(result.success, "error: {:?}", result.error);
        assert!(
            !result.output.contains("EPHEMERAL WORKSPACE"),
            "no ephemeral warning expected on a persistent runtime, got: {}",
            result.output
        );

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[test]
    fn no_match_diagnostic_flags_unique_whitespace_only_difference() {
        // File uses 4-space indent; old_string uses 5-space. Same content
        // otherwise — the diagnostic must point at indentation, not say "not found".
        let content = "fn main() {\n    let x = 1;\n}\n";
        let old = "     let x = 1;";
        let msg = no_match_diagnostic(content, old);
        assert!(msg.contains("ignoring leading whitespace"), "got: {msg}");
        assert!(msg.contains("indentation"), "got: {msg}");
    }

    #[tokio::test]
    async fn file_edit_reports_line_endings_not_indentation_for_crlf_file() {
        // A CRLF file edited with an LF old_string: indentation is identical,
        // only the line breaks differ, so the hint must not blame indentation.
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("notes.txt");
        let original = "fn main() {\r\n    let x = 1;\r\n}\r\n";
        std::fs::write(&path, original).unwrap();
        let tool = test_tool(dir.path().to_path_buf());

        let result = tool
            .execute(json!({
                "path": "notes.txt",
                "old_string": "fn main() {\n    let x = 1;",
                "new_string": "fn main() {\n    let x = 2;"
            }))
            .await
            .unwrap();
        assert!(!result.success);
        let error = result.error.as_deref().unwrap();
        assert!(error.contains("CRLF"), "got: {error}");
        assert!(!error.contains("indentation"), "got: {error}");
        assert_eq!(std::fs::read(&path).unwrap(), original.as_bytes());
    }

    #[test]
    fn no_match_diagnostic_plain_not_found_when_no_near_match() {
        let content = "fn main() {}\n";
        let msg = no_match_diagnostic(content, "totally unrelated text");
        assert_eq!(msg, "old_string not found in file");
    }

    #[test]
    fn no_match_diagnostic_flags_ambiguous_whitespace_matches() {
        let content = "    a = 1;\n        a = 1;\n";
        let msg = no_match_diagnostic(content, "a = 1;");
        assert!(msg.contains("blocks match"), "got: {msg}");
        assert!(msg.contains("ambiguous"), "got: {msg}");
    }

    #[test]
    fn file_edit_schema_has_required_params() {
        let tool = test_tool(std::env::temp_dir());
        let schema = tool.parameters_schema();
        assert!(schema["properties"]["path"].is_object());
        assert!(schema["properties"]["old_string"].is_object());
        assert!(schema["properties"]["new_string"].is_object());
        let required = schema["required"].as_array().unwrap();
        assert!(required.contains(&json!("path")));
        assert!(required.contains(&json!("old_string")));
        assert!(required.contains(&json!("new_string")));
    }

    #[tokio::test]
    async fn file_edit_replaces_single_match() {
        let dir = std::env::temp_dir().join("zeroclaw_test_file_edit_single");
        let _ = tokio::fs::remove_dir_all(&dir).await;
        tokio::fs::create_dir_all(&dir).await.unwrap();
        tokio::fs::write(dir.join("test.txt"), "hello world")
            .await
            .unwrap();

        let tool = test_tool(dir.clone());
        let result = tool
            .execute(json!({
                "path": "test.txt",
                "old_string": "hello",
                "new_string": "goodbye"
            }))
            .await
            .unwrap();

        assert!(result.success, "edit should succeed: {:?}", result.error);
        assert!(result.output.contains("replaced 1 occurrence"));

        let content = tokio::fs::read_to_string(dir.join("test.txt"))
            .await
            .unwrap();
        assert_eq!(content, "goodbye world");

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn file_edit_not_found() {
        let dir = std::env::temp_dir().join("zeroclaw_test_file_edit_notfound");
        let _ = tokio::fs::remove_dir_all(&dir).await;
        tokio::fs::create_dir_all(&dir).await.unwrap();
        tokio::fs::write(dir.join("test.txt"), "hello world")
            .await
            .unwrap();

        let tool = test_tool(dir.clone());
        let result = tool
            .execute(json!({
                "path": "test.txt",
                "old_string": "nonexistent",
                "new_string": "replacement"
            }))
            .await
            .unwrap();

        assert!(!result.success);
        assert!(result.error.as_deref().unwrap_or("").contains("not found"));

        let content = tokio::fs::read_to_string(dir.join("test.txt"))
            .await
            .unwrap();
        assert_eq!(content, "hello world");

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn file_edit_multiple_matches() {
        let dir = std::env::temp_dir().join("zeroclaw_test_file_edit_multi");
        let _ = tokio::fs::remove_dir_all(&dir).await;
        tokio::fs::create_dir_all(&dir).await.unwrap();
        tokio::fs::write(dir.join("test.txt"), "aaa bbb aaa")
            .await
            .unwrap();

        let tool = test_tool(dir.clone());
        let result = tool
            .execute(json!({
                "path": "test.txt",
                "old_string": "aaa",
                "new_string": "ccc"
            }))
            .await
            .unwrap();

        assert!(!result.success);
        assert!(
            result
                .error
                .as_deref()
                .unwrap_or("")
                .contains("matches 2 times")
        );

        let content = tokio::fs::read_to_string(dir.join("test.txt"))
            .await
            .unwrap();
        assert_eq!(content, "aaa bbb aaa");

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn file_edit_delete_via_empty_new_string() {
        let dir = std::env::temp_dir().join("zeroclaw_test_file_edit_delete");
        let _ = tokio::fs::remove_dir_all(&dir).await;
        tokio::fs::create_dir_all(&dir).await.unwrap();
        tokio::fs::write(dir.join("test.txt"), "keep remove keep")
            .await
            .unwrap();

        let tool = test_tool(dir.clone());
        let result = tool
            .execute(json!({
                "path": "test.txt",
                "old_string": " remove",
                "new_string": ""
            }))
            .await
            .unwrap();

        assert!(
            result.success,
            "delete edit should succeed: {:?}",
            result.error
        );

        let content = tokio::fs::read_to_string(dir.join("test.txt"))
            .await
            .unwrap();
        assert_eq!(content, "keep keep");

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn file_edit_missing_path_param() {
        let tool = test_tool(std::env::temp_dir());
        let result = tool
            .execute(json!({"old_string": "a", "new_string": "b"}))
            .await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn file_edit_missing_old_string_param() {
        let tool = test_tool(std::env::temp_dir());
        let result = tool
            .execute(json!({"path": "f.txt", "new_string": "b"}))
            .await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn file_edit_missing_new_string_param() {
        let tool = test_tool(std::env::temp_dir());
        let result = tool
            .execute(json!({"path": "f.txt", "old_string": "a"}))
            .await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn file_edit_rejects_empty_old_string() {
        let dir = std::env::temp_dir().join("zeroclaw_test_file_edit_empty_old_string");
        let _ = tokio::fs::remove_dir_all(&dir).await;
        tokio::fs::create_dir_all(&dir).await.unwrap();
        tokio::fs::write(dir.join("test.txt"), "hello")
            .await
            .unwrap();

        let tool = test_tool(dir.clone());
        let result = tool
            .execute(json!({
                "path": "test.txt",
                "old_string": "",
                "new_string": "x"
            }))
            .await
            .unwrap();

        assert!(!result.success);
        assert!(
            result
                .error
                .as_deref()
                .unwrap_or("")
                .contains("must not be empty")
        );

        let content = tokio::fs::read_to_string(dir.join("test.txt"))
            .await
            .unwrap();
        assert_eq!(content, "hello");

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn file_edit_blocks_path_traversal() {
        let dir = std::env::temp_dir().join("zeroclaw_test_file_edit_traversal");
        let _ = tokio::fs::remove_dir_all(&dir).await;
        tokio::fs::create_dir_all(&dir).await.unwrap();

        let tool = wrapped_tool(dir.clone());
        let result = tool
            .execute(json!({
                "path": "../../etc/passwd",
                "old_string": "root",
                "new_string": "hacked"
            }))
            .await
            .unwrap();

        assert!(!result.success);
        assert!(
            result.error.as_ref().unwrap().contains("Path blocked"),
            "expected 'Path blocked' error, got: {:?}",
            result.error
        );

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn file_edit_file_specific_guardrail_exception_enables_single_file() {
        // Same contract as file_write: the exception names one file inside
        // the guardrail-denied `.vscode/` directory, so the edit boundary
        // must decide on the TARGET's effective permission instead of first
        // demanding write access to the parent directory.
        let dir = tempfile::TempDir::new().unwrap();
        tokio::fs::create_dir_all(dir.path().join(".vscode"))
            .await
            .unwrap();
        tokio::fs::write(
            dir.path().join(".vscode/settings.json"),
            "{\"editor.fontSize\": 12}",
        )
        .await
        .unwrap();

        let mut profile = zeroclaw_config::schema::RiskProfileConfig::default();
        profile.sandbox_policy.guardrail_exceptions = vec![".vscode/settings.json".to_string()];
        let security = Arc::new(SecurityPolicy::from_risk_profile(&profile, dir.path()));
        let tool = FileEditTool::new(security);

        let edited = tool
            .execute(json!({
                "path": ".vscode/settings.json",
                "old_string": "12",
                "new_string": "14"
            }))
            .await
            .unwrap();
        assert!(
            edited.success,
            "the named exception must enable editing the single file: {:?}",
            edited.error
        );
        assert_eq!(
            tokio::fs::read_to_string(dir.path().join(".vscode/settings.json"))
                .await
                .unwrap(),
            "{\"editor.fontSize\": 14}"
        );

        tokio::fs::write(dir.path().join(".vscode/tasks.json"), "legacy")
            .await
            .unwrap();
        let refused = tool
            .execute(json!({
                "path": ".vscode/tasks.json",
                "old_string": "legacy",
                "new_string": "changed"
            }))
            .await
            .unwrap();
        assert!(
            !refused.success,
            "a sibling inside the denied directory stays denied"
        );
    }

    #[tokio::test]
    async fn file_edit_blocks_absolute_path() {
        let tool = wrapped_tool(std::env::temp_dir());
        let result = tool
            .execute(json!({
                "path": absolute_path_outside_workspace(),
                "old_string": "root",
                "new_string": "hacked"
            }))
            .await
            .unwrap();

        assert!(!result.success);
        assert!(
            result.error.as_ref().unwrap().contains("Path blocked"),
            "expected 'Path blocked' error, got: {:?}",
            result.error
        );
    }

    #[tokio::test]
    async fn file_edit_normalizes_workspace_prefixed_relative_path() {
        let root = std::env::temp_dir().join("zeroclaw_test_file_edit_workspace_prefixed");
        let workspace = root.join("workspace");
        let _ = tokio::fs::remove_dir_all(&root).await;
        tokio::fs::create_dir_all(workspace.join("nested"))
            .await
            .unwrap();
        tokio::fs::write(workspace.join("nested/target.txt"), "hello world")
            .await
            .unwrap();

        let tool = test_tool(workspace.clone());
        let workspace_prefixed =
            crate::util_helpers::workspace_prefixed_relative_path_for_test(&workspace)
                .join("nested/target.txt");
        let result = tool
            .execute(json!({
                "path": workspace_prefixed.to_string_lossy(),
                "old_string": "world",
                "new_string": "zeroclaw"
            }))
            .await
            .unwrap();

        assert!(result.success);
        let content = tokio::fs::read_to_string(workspace.join("nested/target.txt"))
            .await
            .unwrap();
        assert_eq!(content, "hello zeroclaw");
        assert!(!workspace.join(workspace_prefixed).exists());

        let _ = tokio::fs::remove_dir_all(&root).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn file_edit_blocks_symlink_escape() {
        use std::os::unix::fs::symlink;

        let root = std::env::temp_dir().join("zeroclaw_test_file_edit_symlink_escape");
        let workspace = root.join("workspace");
        let outside = root.join("outside");

        let _ = tokio::fs::remove_dir_all(&root).await;
        tokio::fs::create_dir_all(&workspace).await.unwrap();
        tokio::fs::create_dir_all(&outside).await.unwrap();

        symlink(&outside, workspace.join("escape_dir")).unwrap();

        let tool = test_tool(workspace.clone());
        let result = tool
            .execute(json!({
                "path": "escape_dir/target.txt",
                "old_string": "a",
                "new_string": "b"
            }))
            .await
            .unwrap();

        assert!(!result.success);
        assert!(
            result
                .error
                .as_deref()
                .unwrap_or("")
                .contains("escapes workspace")
        );

        let _ = tokio::fs::remove_dir_all(&root).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn file_edit_blocks_symlink_target_file() {
        use std::os::unix::fs::symlink;

        let root = std::env::temp_dir().join("zeroclaw_test_file_edit_symlink_target");
        let workspace = root.join("workspace");
        let outside = root.join("outside");

        let _ = tokio::fs::remove_dir_all(&root).await;
        tokio::fs::create_dir_all(&workspace).await.unwrap();
        tokio::fs::create_dir_all(&outside).await.unwrap();

        tokio::fs::write(outside.join("target.txt"), "original")
            .await
            .unwrap();
        symlink(outside.join("target.txt"), workspace.join("linked.txt")).unwrap();

        let tool = test_tool(workspace.clone());
        let result = tool
            .execute(json!({
                "path": "linked.txt",
                "old_string": "original",
                "new_string": "hacked"
            }))
            .await
            .unwrap();

        assert!(!result.success, "editing through symlink must be blocked");
        assert!(
            result.error.as_deref().unwrap_or("").contains("symlink"),
            "error should mention symlink"
        );

        let content = tokio::fs::read_to_string(outside.join("target.txt"))
            .await
            .unwrap();
        assert_eq!(content, "original", "original file must not be modified");

        let _ = tokio::fs::remove_dir_all(&root).await;
    }

    #[tokio::test]
    async fn file_edit_blocks_readonly_mode() {
        let dir = std::env::temp_dir().join("zeroclaw_test_file_edit_readonly");
        let _ = tokio::fs::remove_dir_all(&dir).await;
        tokio::fs::create_dir_all(&dir).await.unwrap();
        tokio::fs::write(dir.join("test.txt"), "hello")
            .await
            .unwrap();

        let tool = test_tool_with(dir.clone(), AutonomyLevel::ReadOnly, 20);
        let result = tool
            .execute(json!({
                "path": "test.txt",
                "old_string": "hello",
                "new_string": "world"
            }))
            .await
            .unwrap();

        assert!(!result.success);
        assert!(result.error.as_deref().unwrap_or("").contains("read-only"));

        let content = tokio::fs::read_to_string(dir.join("test.txt"))
            .await
            .unwrap();
        assert_eq!(content, "hello");

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn file_edit_nonexistent_file() {
        let dir = std::env::temp_dir().join("zeroclaw_test_file_edit_nofile");
        let _ = tokio::fs::remove_dir_all(&dir).await;
        tokio::fs::create_dir_all(&dir).await.unwrap();

        let tool = test_tool(dir.clone());
        let result = tool
            .execute(json!({
                "path": "missing.txt",
                "old_string": "a",
                "new_string": "b"
            }))
            .await
            .unwrap();

        assert!(!result.success);
        assert!(
            result
                .error
                .as_deref()
                .unwrap_or("")
                .contains("Failed to read file")
        );

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn file_edit_absolute_path_in_workspace() {
        let dir = std::env::temp_dir().join("zeroclaw_test_file_edit_abs_path");
        let _ = tokio::fs::remove_dir_all(&dir).await;
        tokio::fs::create_dir_all(&dir).await.unwrap();

        // Canonicalize so the workspace dir matches resolved paths on macOS (/private/var/…)
        let dir = tokio::fs::canonicalize(&dir).await.unwrap();

        tokio::fs::write(dir.join("target.txt"), "old content")
            .await
            .unwrap();

        let tool = test_tool(dir.clone());

        let abs_path = dir.join("target.txt");
        let result = tool
            .execute(json!({
                "path": abs_path.to_string_lossy().to_string(),
                "old_string": "old content",
                "new_string": "new content"
            }))
            .await
            .unwrap();

        assert!(
            result.success,
            "editing via absolute workspace path should succeed, error: {:?}",
            result.error
        );

        let content = tokio::fs::read_to_string(dir.join("target.txt"))
            .await
            .unwrap();
        assert_eq!(content, "new content");

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn file_edit_blocks_null_byte_in_path() {
        let dir = std::env::temp_dir().join("zeroclaw_test_file_edit_null_byte");
        let _ = tokio::fs::remove_dir_all(&dir).await;
        tokio::fs::create_dir_all(&dir).await.unwrap();

        let tool = wrapped_tool(dir.clone());
        let result = tool
            .execute(json!({
                "path": "test\0evil.txt",
                "old_string": "old",
                "new_string": "new"
            }))
            .await
            .unwrap();
        assert!(!result.success);
        assert!(
            result.error.as_ref().unwrap().contains("Path blocked"),
            "expected 'Path blocked' error, got: {:?}",
            result.error
        );

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn file_edit_blocks_path_outside_workspace() {
        let root = std::env::temp_dir().join("zeroclaw_test_file_edit_outside_workspace");
        let workspace = root.join("workspace");
        let outside = root.join("outside.txt");
        let _ = tokio::fs::remove_dir_all(&root).await;
        tokio::fs::create_dir_all(&workspace).await.unwrap();
        tokio::fs::write(&outside, "original").await.unwrap();

        let tool = test_tool(workspace.clone());
        let result = tool
            .execute(json!({
                "path": outside.to_string_lossy(),
                "old_string": "original",
                "new_string": "hacked"
            }))
            .await
            .unwrap();

        assert!(!result.success);
        let content = tokio::fs::read_to_string(&outside).await.unwrap();
        assert_eq!(
            content, "original",
            "file outside workspace must not be modified"
        );

        let _ = tokio::fs::remove_dir_all(&root).await;
    }

    fn deny_write_guardrail_tool(workspace: std::path::PathBuf) -> FileEditTool {
        let profile = zeroclaw_config::schema::RiskProfileConfig::default();
        let security = Arc::new(SecurityPolicy::from_risk_profile(&profile, &workspace));
        FileEditTool::new(security)
    }

    #[tokio::test]
    async fn file_edit_blocks_mandatory_deny_write_target() {
        let dir = std::env::temp_dir().join("zeroclaw_test_file_edit_deny_write_env");
        let _ = tokio::fs::remove_dir_all(&dir).await;
        tokio::fs::create_dir_all(&dir).await.unwrap();
        tokio::fs::write(dir.join(".env"), "SECRET=old")
            .await
            .unwrap();

        let tool = deny_write_guardrail_tool(dir.clone());
        let result = tool
            .execute(json!({"path": ".env", "old_string": "old", "new_string": "new"}))
            .await
            .unwrap();

        assert!(!result.success, "edit of .env must be denied");
        let content = tokio::fs::read_to_string(dir.join(".env")).await.unwrap();
        assert_eq!(
            content, "SECRET=old",
            "denied edit must not mutate the file"
        );

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn file_edit_blocks_nested_git_config_deny_write_target() {
        let dir = std::env::temp_dir().join("zeroclaw_test_file_edit_deny_write_git_config");
        let _ = tokio::fs::remove_dir_all(&dir).await;
        tokio::fs::create_dir_all(&dir.join(".git")).await.unwrap();
        tokio::fs::write(dir.join(".git/config"), "[core]\nbare = false")
            .await
            .unwrap();

        let tool = deny_write_guardrail_tool(dir.clone());
        let result = tool
            .execute(json!({"path": ".git/config", "old_string": "false", "new_string": "true"}))
            .await
            .unwrap();

        assert!(!result.success, "edit of .git/config must be denied");
        let content = tokio::fs::read_to_string(dir.join(".git/config"))
            .await
            .unwrap();
        assert_eq!(content, "[core]\nbare = false");

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    /// Production registration shape (`RateLimitedTool<PathGuardedTool<..>>`)
    /// over a policy whose canonical `deny_read` names a workspace-relative
    /// file. The wrapper's legacy path check admits an absolute path already
    /// under the workspace, so only the tool's own canonical read check can
    /// stop this.
    fn deny_read_wrapped_tool(workspace: &std::path::Path, denied: &str) -> Box<dyn Tool> {
        // The workspace MUST be the canonical form. With a symlinked temp root
        // (`/var` -> `/private/var` on macOS) the canonicalized target would not
        // compare as being under a non-canonical `workspace_dir`, the wrapper's
        // absolute-path branch would reject it for a reason unrelated to
        // `deny_read`, and this regression would pass vacuously.
        let workspace = workspace.canonicalize().expect("workspace exists");
        let mut profile = zeroclaw_config::schema::RiskProfileConfig::default();
        profile.sandbox_policy.deny_read = Some(vec![denied.to_string()]);
        let security = Arc::new(SecurityPolicy::from_risk_profile(&profile, &workspace));
        Box::new(RateLimitedTool::new(
            PathGuardedTool::new(
                FileEditTool::new(security.clone()),
                security.clone(),
                PathAccessMode::Write,
            ),
            security,
        ))
    }

    #[tokio::test]
    async fn file_edit_blocks_deny_read_target_via_absolute_workspace_path() {
        // `secret.txt` is deliberately NOT a mandatory deny_write guardrail
        // entry, so the write-side guardrail cannot be what fails this — the
        // canonical read policy has to.
        let dir = std::env::temp_dir().join("zeroclaw_test_file_edit_deny_read_absolute");
        let _ = tokio::fs::remove_dir_all(&dir).await;
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let target = dir.join("secret.txt");
        tokio::fs::write(&target, "TOKEN=old").await.unwrap();

        let tool = deny_read_wrapped_tool(&dir, "secret.txt");
        let absolute = tokio::fs::canonicalize(&target).await.unwrap();
        let result = tool
            .execute(json!({
                "path": absolute.to_string_lossy(),
                "old_string": "old",
                "new_string": "new",
            }))
            .await
            .unwrap();

        assert!(
            !result.success,
            "an absolute workspace path covered by deny_read must be refused, got {result:?}"
        );
        let content = tokio::fs::read_to_string(&target).await.unwrap();
        assert_eq!(
            content, "TOKEN=old",
            "a denied edit must leave the file untouched"
        );

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn file_edit_still_edits_a_readable_sibling_under_the_same_policy() {
        // Companion to the deny_read regression: the read gate must reject the
        // denied target only, not every file under a policy that has any
        // deny_read entry.
        let dir = std::env::temp_dir().join("zeroclaw_test_file_edit_deny_read_sibling");
        let _ = tokio::fs::remove_dir_all(&dir).await;
        tokio::fs::create_dir_all(&dir).await.unwrap();
        tokio::fs::write(dir.join("secret.txt"), "TOKEN=old")
            .await
            .unwrap();
        tokio::fs::write(dir.join("notes.txt"), "hello old")
            .await
            .unwrap();

        let tool = deny_read_wrapped_tool(&dir, "secret.txt");
        let result = tool
            .execute(json!({"path": "notes.txt", "old_string": "old", "new_string": "new"}))
            .await
            .unwrap();

        assert!(
            result.success,
            "unrelated file must remain editable: {result:?}"
        );
        let content = tokio::fs::read_to_string(dir.join("notes.txt"))
            .await
            .unwrap();
        assert_eq!(content, "hello new");

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn file_edit_rejects_fifo_and_preserves_permissions_on_atomic_replace() {
        use std::os::unix::fs::PermissionsExt;

        let root = tempfile::tempdir().unwrap();
        let workspace = root.path().join("workspace");
        tokio::fs::create_dir_all(&workspace).await.unwrap();
        let workspace = tokio::fs::canonicalize(&workspace).await.unwrap();

        let target = workspace.join("script.sh");
        tokio::fs::write(&target, "#!/bin/sh\necho old\n")
            .await
            .unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o750)).unwrap();

        assert!(
            std::process::Command::new("mkfifo")
                .arg(workspace.join("pipe.txt"))
                .status()
                .unwrap()
                .success()
        );

        let tool = test_tool(workspace.clone());

        let fifo_result = tool
            .execute(json!({
                "path": "pipe.txt",
                "old_string": "a",
                "new_string": "b"
            }))
            .await
            .unwrap();
        assert!(!fifo_result.success, "FIFO must be rejected");
        assert!(
            fifo_result
                .error
                .as_deref()
                .unwrap_or("")
                .contains("non-regular"),
            "unexpected FIFO error: {:?}",
            fifo_result.error
        );

        let edit_result = tool
            .execute(json!({
                "path": "script.sh",
                "old_string": "echo old",
                "new_string": "echo new"
            }))
            .await
            .unwrap();
        assert!(
            edit_result.success,
            "regular file edit failed: {:?}",
            edit_result.error
        );
        let mode = std::fs::metadata(&target).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            mode, 0o750,
            "atomic replacement must preserve existing file permissions"
        );
        let entries: Vec<_> = std::fs::read_dir(&workspace)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(entries.len(), 2, "no temp staging files should remain");
    }

    #[tokio::test]
    async fn file_edit_blocks_direct_lexical_traversal() {
        let root = tempfile::tempdir().unwrap();
        let workspace = root.path().join("workspace");
        let outside = root.path().join("outside.txt");
        tokio::fs::create_dir_all(&workspace).await.unwrap();
        tokio::fs::write(&outside, "secret").await.unwrap();

        // Direct FileEditTool without PathGuardedTool wrapper must still reject
        // lexical traversal before canonicalizing/opening anything.
        let tool = test_tool(workspace);
        let result = tool
            .execute(json!({
                "path": "../outside.txt",
                "old_string": "secret",
                "new_string": "pwned"
            }))
            .await
            .unwrap();
        assert!(!result.success);
        assert_eq!(tokio::fs::read_to_string(&outside).await.unwrap(), "secret");
    }

    #[tokio::test]
    async fn file_edit_write_only_missing_file_returns_policy_violation_not_not_found() {
        let root = tempfile::tempdir().unwrap();
        let workspace = root.path().join("workspace");
        let write_only = root.path().join("write_only");
        tokio::fs::create_dir_all(&workspace).await.unwrap();
        tokio::fs::create_dir_all(&write_only).await.unwrap();
        let workspace = tokio::fs::canonicalize(&workspace).await.unwrap();
        let write_only = tokio::fs::canonicalize(&write_only).await.unwrap();

        let existing = write_only.join("existing.txt");
        tokio::fs::write(&existing, "hello").await.unwrap();
        let missing = write_only.join("missing.txt");

        let security = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Supervised,
            workspace_dir: workspace,
            allowed_roots_write_only: vec![write_only],
            ..SecurityPolicy::default()
        });
        let tool = FileEditTool::new(security);

        let existing_res = tool
            .execute(json!({
                "path": existing.to_string_lossy(),
                "old_string": "hello",
                "new_string": "world"
            }))
            .await
            .unwrap();
        let missing_res = tool
            .execute(json!({
                "path": missing.to_string_lossy(),
                "old_string": "hello",
                "new_string": "world"
            }))
            .await
            .unwrap();

        assert!(!existing_res.success);
        assert!(!missing_res.success);
        let existing_err = existing_res.error.unwrap_or_default();
        let missing_err = missing_res.error.unwrap_or_default();
        assert!(
            !missing_err.contains("Failed to read file"),
            "missing file in write-only root must fail with policy violation, got: {missing_err}"
        );
        assert!(
            existing_err.contains("escapes")
                || existing_err.contains("blocked")
                || existing_err.contains("not allowed")
                || existing_err.contains("read"),
            "unexpected write-only existing error: {existing_err}"
        );
        assert!(
            missing_err.contains("escapes")
                || missing_err.contains("blocked")
                || missing_err.contains("not allowed")
                || missing_err.contains("read"),
            "unexpected write-only missing error: {missing_err}"
        );
    }
}
