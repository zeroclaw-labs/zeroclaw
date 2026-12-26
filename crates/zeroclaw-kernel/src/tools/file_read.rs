use crate::security::SecurityPolicy;
use async_trait::async_trait;
use serde_json::json;
use std::sync::Arc;
use zeroclaw_api::tool::{Tool, ToolOutput, ToolResult, with_ephemeral_workspace_warning};

const MAX_FILE_SIZE_BYTES: u64 = 10 * 1024 * 1024;

/// Read file contents with workspace sandboxing.
pub struct FileReadTool {
    security: Arc<SecurityPolicy>,
    persistent_writes: bool,
}

impl FileReadTool {
    pub fn new(security: Arc<SecurityPolicy>) -> Self {
        Self {
            security,
            persistent_writes: true,
        }
    }

    /// Construct with an explicit persistence flag derived from the active
    /// runtime adapter's `has_filesystem_access()`. Mirrors
    /// [`super::FileWriteTool::new_with_persistence`].
    pub fn new_with_persistence(security: Arc<SecurityPolicy>, persistent_writes: bool) -> Self {
        Self {
            security,
            persistent_writes,
        }
    }

    fn resolve_candidate(&self, path: &str) -> anyhow::Result<std::path::PathBuf> {
        if path.contains('\0') {
            anyhow::bail!("Path not allowed: contains null byte");
        }
        if std::path::Path::new(path)
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            anyhow::bail!("Path not allowed by security policy: {path}");
        }

        Ok(self.security.resolve_tool_path(path))
    }
}

#[async_trait]
impl Tool for FileReadTool {
    fn name(&self) -> &str {
        "file_read"
    }

    fn description(&self) -> &str {
        "Read file contents with line numbers. Supports partial reading via offset and limit. Binary and image files are rejected (use the read_image tool to view png, jpeg, webp, gif, and tiff, or image_info for metadata). Set encoding=\"base64\" to return raw bytes base64-encoded (for binary files such as .pdf/.xlsx/.docx); offset/limit are ignored in that mode."
    }

    fn parameters_schema(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "Path to the file. Relative paths resolve from workspace root; absolute paths must be within the workspace."
                },
                "offset": {
                    "type": "integer",
                    "description": "Starting line number (1-based, default: 1). Ignored when encoding is 'base64'."
                },
                "limit": {
                    "type": "integer",
                    "description": "Maximum number of lines to return (default: all). Ignored when encoding is 'base64'."
                },
                "encoding": {
                    "type": "string",
                    "enum": ["utf8", "base64"],
                    "description": "Output encoding (default: 'utf8'). Use 'base64' to read binary files as base64-encoded bytes."
                }
            },
            "required": ["path"]
        })
    }

    async fn execute(&self, args: serde_json::Value) -> anyhow::Result<ToolResult> {
        // Base64 reads return a verbatim payload the caller decodes, so they
        // must NOT be annotated — a prepended banner would corrupt decoding.
        // Text reads on an ephemeral runtime may return stale/empty data, so
        // they carry the loud warning instead
        let is_base64 = args.get("encoding").and_then(|v| v.as_str()) == Some("base64");
        let mut result = self.read_path(args).await?;
        if !self.persistent_writes && result.success && !is_base64 {
            result.output.map_text(with_ephemeral_workspace_warning);
        }
        Ok(result)
    }
}

impl FileReadTool {
    /// Resolve, sandbox-check, and read the requested path. The ephemeral
    /// workspace warning is applied by the `Tool::execute` wrapper above.
    async fn read_path(&self, args: serde_json::Value) -> anyhow::Result<ToolResult> {
        let path = args.get("path").and_then(|v| v.as_str()).ok_or_else(|| {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({"param": "path"})),
                "tool argument validation failed"
            );

            anyhow::Error::msg("Missing 'path' parameter")
        })?;

        // Validate and build candidate path using workspace_dir directly.
        let full_path = match self.resolve_candidate(path) {
            Ok(p) => p,
            Err(e) => {
                return Ok(ToolResult {
                    success: false,
                    output: ToolOutput::default(),
                    error: Some(e.to_string()),
                });
            }
        };

        // Canonicalize to resolve symlinks, then enforce workspace boundary.
        let resolved_path = match tokio::fs::canonicalize(&full_path).await {
            Ok(p) => p,
            Err(e) => {
                return Ok(ToolResult {
                    success: false,
                    output: ToolOutput::default(),
                    error: Some(format!("Failed to resolve file path: {e}")),
                });
            }
        };

        // Check the named entry as well as the exact target used below,
        // even if the link changes between resolution and authorization.
        if !self.security.is_resolved_path_readable(&full_path)
            || (full_path != resolved_path
                && !self.security.is_resolved_path_readable(&resolved_path))
        {
            return Ok(ToolResult {
                success: false,
                output: ToolOutput::default(),
                error: Some(format!("Path escapes workspace directory: {path}")),
            });
        }

        // Second-stage glob check: restrict to configured patterns
        // (e.g. only SKILL.md + references/*.md inside skill bundles).
        // Returns `success: false` without charging an extra budget slot,
        // leaving the outer `RateLimitedTool` / `PathGuardedTool` wrappers
        // to enforce the per-sender rate limit.
        if !self.security.is_file_read_pattern_allowed(&resolved_path) {
            return Ok(ToolResult {
                success: false,
                output: ToolOutput::default(),
                error: Some(crate::i18n::get_required_cli_string_with_args(
                    "tool-file-read-error-pattern-not-allowed",
                    &[("path", path)],
                )),
            });
        }

        // Check file size AFTER canonicalization to prevent TOCTOU symlink bypass
        match tokio::fs::metadata(&resolved_path).await {
            Ok(meta) => {
                if meta.is_dir() {
                    return Ok(ToolResult {
                        success: false,
                        output: ToolOutput::default(),
                        error: Some(crate::i18n::get_required_cli_string(
                            "cli-tool-file-read-directory",
                        )),
                    });
                }
                if meta.len() > MAX_FILE_SIZE_BYTES {
                    return Ok(ToolResult {
                        success: false,
                        output: ToolOutput::default(),
                        error: Some(format!(
                            "File too large: {} bytes (limit: {MAX_FILE_SIZE_BYTES} bytes)",
                            meta.len()
                        )),
                    });
                }
            }
            Err(e) => {
                return Ok(ToolResult {
                    success: false,
                    output: ToolOutput::default(),
                    error: Some(format!("Failed to read file metadata: {e}")),
                });
            }
        }

        let encoding = args
            .get("encoding")
            .and_then(|v| v.as_str())
            .unwrap_or("utf8");

        if !matches!(encoding, "utf8" | "base64") {
            return Ok(ToolResult {
                success: false,
                output: ToolOutput::default(),
                error: Some(format!(
                    "Unsupported encoding '{encoding}' (expected 'utf8' or 'base64')"
                )),
            });
        }

        // Read once so decoding failures cannot be confused with I/O failures,
        // or cause a second read of a file that may have changed in between.
        let bytes = match tokio::fs::read(&resolved_path).await {
            Ok(bytes) => bytes,
            Err(error) => {
                return Ok(ToolResult {
                    success: false,
                    output: ToolOutput::default(),
                    error: Some(crate::i18n::get_required_cli_string_with_args(
                        "cli-tool-file-read-failed",
                        &[("error", &error.to_string())],
                    )),
                });
            }
        };

        if encoding == "base64" {
            // Binary read: return raw bytes base64-encoded. Line numbering and
            // offset/limit are text concepts and do not apply here.
            use base64::Engine;
            let encoded = base64::engine::general_purpose::STANDARD.encode(&bytes);
            return Ok(ToolResult {
                success: true,
                output: encoded.into(),
                error: None,
            });
        }

        match std::str::from_utf8(&bytes) {
            Ok(contents) => {
                let lines: Vec<&str> = contents.lines().collect();
                let total = lines.len();

                if total == 0 {
                    return Ok(ToolResult {
                        success: true,
                        output: ToolOutput::default(),
                        error: None,
                    });
                }

                let offset = args
                    .get("offset")
                    .and_then(|v| v.as_u64())
                    .map(|v| {
                        usize::try_from(v.max(1))
                            .unwrap_or(usize::MAX)
                            .saturating_sub(1)
                    })
                    .unwrap_or(0);
                let start = offset.min(total);

                let end = match args.get("limit").and_then(|v| v.as_u64()) {
                    Some(l) => {
                        let limit = usize::try_from(l).unwrap_or(usize::MAX);
                        (start.saturating_add(limit)).min(total)
                    }
                    None => total,
                };

                if start >= end {
                    return Ok(ToolResult {
                        success: true,
                        output: format!("[No lines in range, file has {total} lines]").into(),
                        error: None,
                    });
                }

                let numbered: String = lines[start..end]
                    .iter()
                    .enumerate()
                    .map(|(i, line)| format!("{}: {}", start + i + 1, line))
                    .collect::<Vec<_>>()
                    .join("\n");

                let partial = start > 0 || end < total;
                let summary = if partial {
                    format!("\n[Lines {}-{} of {total}]", start + 1, end)
                } else {
                    format!("\n[{total} lines total]")
                };

                Ok(ToolResult {
                    success: true,
                    output: format!("{numbered}{summary}").into(),
                    error: None,
                })
            }
            Err(_) => {
                // PDF text extraction was removed with the `rag-pdf` feature.
                // Bytes still flow to the binary detection below.

                // Reject confident binary instead of returning lossy garbage.
                // Known image formats: point the agent at read_image, which
                // enters a vision-loadable file into context. image_info is
                // metadata only.
                if let Some(kind) = detect_image_format(&bytes) {
                    return Ok(ToolResult {
                        success: false,
                        output: ToolOutput::default(),
                        error: Some(crate::i18n::get_required_cli_string_with_args(
                            "tool-file-read-error-image",
                            &[
                                ("kind", kind),
                                ("path", &resolved_path.display().to_string()),
                            ],
                        )),
                    });
                }

                // Other confident binary (NUL byte or a glut of control bytes).
                if looks_binary(&bytes) {
                    return Ok(ToolResult {
                        success: false,
                        output: ToolOutput::default(),
                        error: Some(format!(
                            "Binary file detected: {}. Use encoding=\"base64\" to read the \
                             raw bytes.",
                            resolved_path.display()
                        )),
                    });
                }

                // Not confidently binary — most likely text in a non-UTF-8 encoding
                // (e.g. Windows-1251, Latin-1). Decode leniently for now; proper
                // charset detection/transcoding is tracked as a follow-up.
                let lossy = String::from_utf8_lossy(&bytes).into_owned();
                Ok(ToolResult {
                    success: true,
                    output: lossy.into(),
                    error: None,
                })
            }
        }
    }
}

fn detect_image_format(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("png")
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("jpeg")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("gif")
    } else if bytes.len() >= 12 && bytes.starts_with(b"RIFF") && &bytes[8..12] == b"WEBP" {
        Some("webp")
    } else if is_bmp_header(bytes) {
        Some("bmp")
    } else {
        None
    }
}

fn is_bmp_header(bytes: &[u8]) -> bool {
    if bytes.len() < 14 || !bytes.starts_with(b"BM") {
        return false;
    }
    if bytes[6..10] != [0, 0, 0, 0] {
        return false;
    }
    let off_bits = u32::from_le_bytes([bytes[10], bytes[11], bytes[12], bytes[13]]);
    (14..=bytes.len() as u32).contains(&off_bits)
}

fn looks_binary(bytes: &[u8]) -> bool {
    // Sample a prefix so very large files stay cheap.
    let sample = &bytes[..bytes.len().min(8192)];
    if sample.is_empty() {
        return false;
    }
    if sample.contains(&0) {
        return true;
    }
    let is_control = |b: u8| b < 0x20 && b != b'\t' && b != b'\n' && b != b'\r';
    let controls = sample.iter().filter(|&&b| is_control(b)).count();
    controls * 100 / sample.len() > 30
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::security::{AutonomyLevel, SecurityPolicy};
    use zeroclaw_tools::wrappers::{PathAccessMode, PathGuardedTool, RateLimitedTool};

    fn test_tool(workspace: std::path::PathBuf) -> FileReadTool {
        let security = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Supervised,
            workspace_dir: workspace,
            ..SecurityPolicy::default()
        });
        FileReadTool::new(security)
    }

    fn test_tool_with(
        workspace: std::path::PathBuf,
        autonomy: AutonomyLevel,
        max_actions_per_hour: u32,
    ) -> FileReadTool {
        let security = Arc::new(SecurityPolicy {
            autonomy,
            workspace_dir: workspace,
            max_actions_per_hour,
            ..SecurityPolicy::default()
        });
        FileReadTool::new(security)
    }

    fn ephemeral_tool(workspace: std::path::PathBuf) -> FileReadTool {
        let security = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Supervised,
            workspace_dir: workspace,
            ..SecurityPolicy::default()
        });
        FileReadTool::new_with_persistence(security, false)
    }

    fn workspace_prefixed_relative_path_for_test(
        workspace: &std::path::Path,
    ) -> std::path::PathBuf {
        let mut relative = std::path::PathBuf::new();
        for component in workspace.components() {
            match component {
                std::path::Component::Prefix(_)
                | std::path::Component::RootDir
                | std::path::Component::CurDir => {}
                std::path::Component::ParentDir => {
                    panic!("test workspace path must not contain parent components")
                }
                std::path::Component::Normal(part) => relative.push(part),
            }
        }
        relative
    }

    #[test]
    fn file_read_name() {
        let tool = test_tool(std::env::temp_dir());
        assert_eq!(tool.name(), "file_read");
    }

    #[test]
    fn file_read_schema_has_path() {
        let tool = test_tool(std::env::temp_dir());
        let schema = tool.parameters_schema();
        assert!(schema["properties"]["path"].is_object());
        assert!(schema["properties"]["offset"].is_object());
        assert!(schema["properties"]["limit"].is_object());
        assert!(
            schema["required"]
                .as_array()
                .unwrap()
                .contains(&json!("path"))
        );
        // offset and limit are optional
        assert!(
            !schema["required"]
                .as_array()
                .unwrap()
                .contains(&json!("offset"))
        );
    }

    #[tokio::test]
    async fn file_read_existing_file() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path().to_path_buf();
        tokio::fs::write(dir.join("test.txt"), "hello world")
            .await
            .unwrap();

        let tool = test_tool(dir.clone());
        let result = tool.execute(json!({"path": "test.txt"})).await.unwrap();
        assert!(result.success);
        assert!(result.output.contains("1: hello world"));
        assert!(result.output.contains("[1 lines total]"));
        assert!(result.error.is_none());
    }

    #[tokio::test]
    async fn file_read_nonexistent_file() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path().to_path_buf();

        let tool = test_tool(dir.clone());
        let result = tool.execute(json!({"path": "nope.txt"})).await.unwrap();
        assert!(!result.success);
        assert!(result.error.as_ref().unwrap().contains("Failed to resolve"));
    }

    #[tokio::test]
    async fn file_read_directory_is_recoverable() {
        let workspace = tempfile::tempdir().unwrap();
        tokio::fs::create_dir(workspace.path().join("identity"))
            .await
            .unwrap();
        let tool = test_tool(workspace.path().to_path_buf());

        for encoding in ["utf8", "base64"] {
            for path in ["identity/", "."] {
                let result = tool
                    .execute(json!({"path": path, "encoding": encoding}))
                    .await
                    .expect("a directory must produce a recoverable tool result");
                assert!(!result.success);
                assert!(result.output.is_empty());
                assert!(result.error.as_deref().unwrap().contains("directory"));
            }
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn file_read_io_error_is_recoverable() {
        let workspace = tempfile::tempdir().unwrap();
        // A socket passes canonicalization and metadata checks, but cannot be
        // read as a file. Unlike mode bits, this also fails when tests run as root.
        let _socket =
            std::os::unix::net::UnixListener::bind(workspace.path().join("socket")).unwrap();
        let tool = test_tool(workspace.path().to_path_buf());

        for encoding in ["utf8", "base64"] {
            let result = tool
                .execute(json!({"path": "socket", "encoding": encoding}))
                .await
                .expect("an I/O failure must produce a recoverable tool result");
            assert!(!result.success);
            assert!(result.output.is_empty());
            assert!(
                result
                    .error
                    .as_deref()
                    .unwrap()
                    .contains("Failed to read file")
            );
        }
    }

    #[tokio::test]
    async fn file_read_blocks_path_traversal() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path().to_path_buf();

        let tool = test_tool(dir.clone());
        let result = tool
            .execute(json!({"path": "../../../etc/passwd"}))
            .await
            .unwrap();
        assert!(!result.success);
        assert!(result.error.as_ref().unwrap().contains("not allowed"));
    }

    #[tokio::test]
    async fn file_read_blocks_absolute_path() {
        let tool = test_tool(std::env::temp_dir());

        #[cfg(unix)]
        let target = "/etc/passwd";
        #[cfg(windows)]
        let target = {
            let sysroot = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".to_string());
            std::path::PathBuf::from(sysroot).join(r"System32\drivers\etc\hosts")
        };

        let result = tool.execute(json!({"path": target})).await.unwrap();
        assert!(!result.success);
        assert!(result.error.as_ref().unwrap().contains("escapes workspace"));
    }

    #[tokio::test]
    async fn file_read_allows_readonly_mode() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path().to_path_buf();
        tokio::fs::write(dir.join("test.txt"), "readonly ok")
            .await
            .unwrap();

        let tool = test_tool_with(dir.clone(), AutonomyLevel::ReadOnly, 20);
        let result = tool.execute(json!({"path": "test.txt"})).await.unwrap();

        assert!(result.success);
        assert!(result.output.contains("1: readonly ok"));
    }

    #[tokio::test]
    async fn file_read_missing_path_param() {
        let tool = test_tool(std::env::temp_dir());
        let result = tool.execute(json!({})).await;
        assert!(result.is_err());
    }

    #[test]
    fn file_read_schema_has_encoding() {
        let tool = test_tool(std::env::temp_dir());
        let schema = tool.parameters_schema();
        assert!(schema["properties"]["encoding"].is_object());
    }

    #[tokio::test]
    async fn file_read_base64_returns_encoded_bytes() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path().to_path_buf();

        // Non-UTF-8 bytes — proves we return raw bytes, not lossy text.
        let raw: Vec<u8> = vec![0x00, 0x80, 0xFF, 0xFE, b'P', b'K', 0x03, 0x04];
        tokio::fs::write(dir.join("data.bin"), &raw).await.unwrap();

        let tool = test_tool(dir.clone());
        let result = tool
            .execute(json!({"path": "data.bin", "encoding": "base64"}))
            .await
            .unwrap();
        assert!(result.success, "error: {:?}", result.error);

        use base64::Engine;
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(result.output.trim())
            .expect("output must be valid base64");
        assert_eq!(decoded, raw, "base64 read must round-trip exact bytes");
    }

    // ── Ephemeral-workspace warning────────────────

    #[tokio::test]
    async fn file_read_warns_on_ephemeral_workspace() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path().to_path_buf();
        tokio::fs::write(dir.join("notes.txt"), "host content?")
            .await
            .unwrap();

        let tool = ephemeral_tool(dir.clone());
        let result = tool.execute(json!({"path": "notes.txt"})).await.unwrap();
        assert!(result.success);
        assert!(
            result.output.contains("EPHEMERAL WORKSPACE"),
            "ephemeral warning must be present, got: {}",
            result.output
        );
        assert!(result.output.contains("mount_workspace"));
        assert!(
            result.output.contains("host content?"),
            "original read content must be preserved, got: {}",
            result.output
        );
    }

    #[tokio::test]
    async fn file_read_base64_not_warned_on_ephemeral_workspace() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path().to_path_buf();
        let raw: Vec<u8> = vec![0x00, 0x80, 0xFF, 0xFE, b'P', b'K'];
        tokio::fs::write(dir.join("data.bin"), &raw).await.unwrap();

        let tool = ephemeral_tool(dir.clone());
        let result = tool
            .execute(json!({"path": "data.bin", "encoding": "base64"}))
            .await
            .unwrap();
        assert!(result.success, "error: {:?}", result.error);
        assert!(
            !result.output.contains("EPHEMERAL WORKSPACE"),
            "base64 payload must not be annotated, got: {}",
            result.output
        );
        use base64::Engine;
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(result.output.trim())
            .expect("base64 output must still decode");
        assert_eq!(decoded, raw, "base64 read must round-trip exact bytes");
    }

    #[tokio::test]
    async fn file_read_failure_not_warned_on_ephemeral_workspace() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path().to_path_buf();

        let tool = ephemeral_tool(dir.clone());
        let result = tool.execute(json!({"path": "missing.txt"})).await.unwrap();
        assert!(!result.success);
        assert!(!result.output.contains("EPHEMERAL WORKSPACE"));
        assert!(
            !result
                .error
                .as_deref()
                .unwrap_or("")
                .contains("EPHEMERAL WORKSPACE")
        );
    }

    #[tokio::test]
    async fn file_read_no_warning_when_persistent() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path().to_path_buf();
        tokio::fs::write(dir.join("notes.txt"), "ok").await.unwrap();

        let tool = test_tool(dir.clone());
        let result = tool.execute(json!({"path": "notes.txt"})).await.unwrap();
        assert!(result.success);
        assert!(
            !result.output.contains("EPHEMERAL WORKSPACE"),
            "no ephemeral warning expected on a persistent runtime, got: {}",
            result.output
        );
    }

    #[tokio::test]
    async fn file_read_unsupported_encoding_errors() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path().to_path_buf();
        tokio::fs::write(dir.join("f.txt"), "hi").await.unwrap();

        let tool = test_tool(dir.clone());
        let result = tool
            .execute(json!({"path": "f.txt", "encoding": "hex"}))
            .await
            .unwrap();
        assert!(!result.success);
        assert!(
            result
                .error
                .as_deref()
                .unwrap_or("")
                .contains("Unsupported encoding")
        );
    }

    #[tokio::test]
    async fn file_read_empty_file() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path().to_path_buf();
        tokio::fs::write(dir.join("empty.txt"), "").await.unwrap();

        let tool = test_tool(dir.clone());
        let result = tool.execute(json!({"path": "empty.txt"})).await.unwrap();
        assert!(result.success);
        assert_eq!(result.output, "");
    }

    #[tokio::test]
    async fn file_read_nested_path() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path().to_path_buf();
        tokio::fs::create_dir_all(dir.join("sub/dir"))
            .await
            .unwrap();
        tokio::fs::write(dir.join("sub/dir/deep.txt"), "deep content")
            .await
            .unwrap();

        let tool = test_tool(dir.clone());
        let result = tool
            .execute(json!({"path": "sub/dir/deep.txt"}))
            .await
            .unwrap();
        assert!(result.success);
        assert!(result.output.contains("1: deep content"));
    }

    #[tokio::test]
    async fn file_read_normalizes_workspace_prefixed_relative_path() {
        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path();
        let workspace = root.join("workspace");
        let nested = workspace.join("nested");

        tokio::fs::create_dir_all(&nested).await.unwrap();
        tokio::fs::write(nested.join("notes.txt"), "prefixed content")
            .await
            .unwrap();

        let tool = test_tool(workspace.clone());
        let workspace_prefixed =
            workspace_prefixed_relative_path_for_test(&workspace).join("nested/notes.txt");
        let result = tool
            .execute(json!({"path": workspace_prefixed.to_string_lossy()}))
            .await
            .unwrap();

        assert!(
            result.success,
            "workspace-prefixed file_read path should resolve, error: {:?}",
            result.error
        );
        assert!(result.output.contains("1: prefixed content"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn file_read_blocks_unix_backslash_sibling_and_reads_literal_child() {
        let root = tempfile::tempdir().unwrap();
        let workspace = root.path().join("project");
        tokio::fs::create_dir(&workspace).await.unwrap();
        let sibling = root.path().join(r"project\secret.txt");
        tokio::fs::write(&sibling, "outside secret").await.unwrap();
        tokio::fs::write(workspace.join(r"literal\name.txt"), "inside control")
            .await
            .unwrap();
        let tool = test_tool(workspace);
        let denied = tool.execute(json!({"path": sibling})).await.unwrap();
        assert!(!denied.success);
        assert!(denied.output.is_empty());
        assert!(
            denied
                .error
                .as_deref()
                .unwrap()
                .contains("escapes workspace")
        );
        let allowed = tool
            .execute(json!({"path": r"literal\name.txt"}))
            .await
            .unwrap();
        assert!(allowed.success, "{:?}", allowed.error);
        assert!(allowed.output.contains("inside control"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn file_read_refuses_denied_symlink_even_with_a_readable_target() {
        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path();
        std::fs::create_dir(root.join("private")).unwrap();
        std::fs::write(root.join("public.txt"), "public").unwrap();
        std::os::unix::fs::symlink("../public.txt", root.join("private/link")).unwrap();
        let mut profile = zeroclaw_config::schema::RiskProfileConfig::default();
        profile.sandbox_policy.deny_read = Some(vec!["private".into()]);
        let tool = FileReadTool::new(Arc::new(SecurityPolicy::from_risk_profile(&profile, root)));
        let direct = tool.execute(json!({"path": "public.txt"})).await.unwrap();
        assert!(direct.success);
        let denied = tool.execute(json!({"path": "private/link"})).await.unwrap();
        assert!(!denied.success);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn file_read_blocks_symlink_escape() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path();
        let workspace = root.join("workspace");
        let outside = root.join("outside");

        tokio::fs::create_dir_all(&workspace).await.unwrap();
        tokio::fs::create_dir_all(&outside).await.unwrap();

        tokio::fs::write(outside.join("secret.txt"), "outside workspace")
            .await
            .unwrap();

        symlink(outside.join("secret.txt"), workspace.join("escape.txt")).unwrap();

        let tool = test_tool(workspace.clone());
        let result = tool.execute(json!({"path": "escape.txt"})).await.unwrap();

        assert!(!result.success);
        assert!(
            result
                .error
                .as_deref()
                .unwrap_or("")
                .contains("escapes workspace")
        );
    }

    #[tokio::test]
    async fn file_read_blocks_outside_workspace_regardless_of_policy() {
        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path();
        let workspace = root.join("workspace");
        let outside = root.join("outside");
        let outside_file = outside.join("notes.txt");

        tokio::fs::create_dir_all(&workspace).await.unwrap();
        tokio::fs::create_dir_all(&outside).await.unwrap();
        tokio::fs::write(&outside_file, "outside").await.unwrap();

        let tool = test_tool(workspace.clone());

        let result = tool
            .execute(json!({"path": outside_file.to_string_lossy().to_string()}))
            .await
            .unwrap();

        assert!(!result.success);
        assert!(result.error.as_ref().unwrap().contains("escapes workspace"));
    }

    #[tokio::test]
    async fn file_read_pattern_denial_renders_localized_message() {
        let root = std::env::temp_dir().join("zeroclaw_test_file_read_pattern_denial");
        let workspace = root.join("workspace");
        let file = workspace.join("skills").join("foo").join("notes.txt");

        let _ = tokio::fs::remove_dir_all(&root).await;
        tokio::fs::create_dir_all(file.parent().unwrap())
            .await
            .unwrap();
        tokio::fs::write(&file, "secret").await.unwrap();

        let security = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Supervised,
            workspace_dir: workspace.clone(),
            file_read_allowed_patterns: vec!["**/SKILL.md".into()],
            ..SecurityPolicy::default()
        });
        let tool = FileReadTool::new(security);

        let result = tool
            .execute(json!({"path": file.to_string_lossy().to_string()}))
            .await
            .unwrap();

        assert!(!result.success);
        let error = result.error.unwrap_or_default();
        assert!(
            !error.contains("tool-file-read-error-pattern-not-allowed") && !error.contains('{'),
            "missing Fluent key fell back to a raw placeholder: {error}"
        );
        assert!(error.contains("file_read allowed patterns"));

        let _ = tokio::fs::remove_dir_all(&root).await;
    }

    #[tokio::test]
    async fn file_read_admits_absolute_path_under_read_only_root() {
        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path();
        let workspace = root.join("workspace");
        let ro_root = root.join("shared");
        let ro_file = ro_root.join("notes.txt");

        tokio::fs::create_dir_all(&workspace).await.unwrap();
        tokio::fs::create_dir_all(&ro_root).await.unwrap();
        tokio::fs::write(&ro_file, "cross-agent read")
            .await
            .unwrap();

        let security = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Supervised,
            workspace_dir: workspace,
            allowed_roots_read_only: vec![ro_root.clone()],
            ..SecurityPolicy::default()
        });
        let tool = FileReadTool::new(security);

        let result = tool
            .execute(json!({"path": ro_file.to_string_lossy().to_string()}))
            .await
            .unwrap();

        assert!(
            result.success,
            "absolute path under read-only root must read: {result:?}"
        );
        assert!(result.output.contains("cross-agent read"));
    }

    #[tokio::test]
    async fn file_read_with_offset_and_limit() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path().to_path_buf();
        tokio::fs::write(dir.join("lines.txt"), "aaa\nbbb\nccc\nddd\neee")
            .await
            .unwrap();

        let tool = test_tool(dir.clone());

        // Read lines 2-3
        let result = tool
            .execute(json!({"path": "lines.txt", "offset": 2, "limit": 2}))
            .await
            .unwrap();
        assert!(result.success);
        assert!(result.output.contains("2: bbb"));
        assert!(result.output.contains("3: ccc"));
        assert!(!result.output.contains("1: aaa"));
        assert!(!result.output.contains("4: ddd"));
        assert!(result.output.contains("[Lines 2-3 of 5]"));

        // Read from offset 4 to end
        let result = tool
            .execute(json!({"path": "lines.txt", "offset": 4}))
            .await
            .unwrap();
        assert!(result.success);
        assert!(result.output.contains("4: ddd"));
        assert!(result.output.contains("5: eee"));
        assert!(result.output.contains("[Lines 4-5 of 5]"));

        // Limit only (first 2 lines)
        let result = tool
            .execute(json!({"path": "lines.txt", "limit": 2}))
            .await
            .unwrap();
        assert!(result.success);
        assert!(result.output.contains("1: aaa"));
        assert!(result.output.contains("2: bbb"));
        assert!(!result.output.contains("3: ccc"));
        assert!(result.output.contains("[Lines 1-2 of 5]"));

        // Full read (no offset/limit) shows all lines
        let result = tool.execute(json!({"path": "lines.txt"})).await.unwrap();
        assert!(result.success);
        assert!(result.output.contains("1: aaa"));
        assert!(result.output.contains("5: eee"));
        assert!(result.output.contains("[5 lines total]"));
    }

    #[tokio::test]
    async fn file_read_large_ranges_preserve_unicode_lines_and_clamp_at_eof() {
        let workspace = tempfile::tempdir().unwrap();
        tokio::fs::write(
            workspace.path().join("lines.txt"),
            "first 中文\r\nsecond 🦀\r\nthird e\u{301}\r\n",
        )
        .await
        .unwrap();
        let tool = test_tool(workspace.path().to_path_buf());
        for (offset, expected) in [
            (
                1,
                "1: first 中文\n2: second 🦀\n3: third e\u{301}\n[3 lines total]",
            ),
            (2, "2: second 🦀\n3: third e\u{301}\n[Lines 2-3 of 3]"),
            (u64::MAX, "[No lines in range, file has 3 lines]"),
        ] {
            let result = tool
                .execute(json!({"path": "lines.txt", "offset": offset, "limit": u64::MAX}))
                .await
                .unwrap();
            assert!(result.success, "offset={offset}: {result:?}");
            assert_eq!(result.output.as_str(), expected, "offset={offset}");
        }
    }

    #[tokio::test]
    async fn file_read_offset_beyond_end() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path().to_path_buf();
        tokio::fs::write(dir.join("short.txt"), "one\ntwo")
            .await
            .unwrap();

        let tool = test_tool(dir.clone());
        let result = tool
            .execute(json!({"path": "short.txt", "offset": 100}))
            .await
            .unwrap();
        assert!(result.success);
        assert!(
            result
                .output
                .contains("[No lines in range, file has 2 lines]")
        );
    }

    #[tokio::test]
    async fn file_read_rejects_oversized_file() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path().to_path_buf();

        // Create a file just over 10 MB
        let big = vec![b'x'; 10 * 1024 * 1024 + 1];
        tokio::fs::write(dir.join("huge.bin"), &big).await.unwrap();

        let tool = test_tool(dir.clone());
        let result = tool.execute(json!({"path": "huge.bin"})).await.unwrap();
        assert!(!result.success);
        assert!(result.error.as_ref().unwrap().contains("File too large"));
    }

    #[tokio::test]
    async fn file_read_rejects_binary_file() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path().to_path_buf();

        // Non-UTF-8 bytes containing a NUL — the classic binary signal.
        let binary_data: Vec<u8> = vec![0x00, 0x80, 0xFF, 0xFE, b'h', b'i', 0x80];
        tokio::fs::write(dir.join("data.bin"), &binary_data)
            .await
            .unwrap();

        let tool = test_tool(dir.clone());
        let result = tool.execute(json!({"path": "data.bin"})).await.unwrap();

        assert!(
            !result.success,
            "binary read must fail, got output: {:?}",
            result.output
        );
        assert!(
            result
                .error
                .as_deref()
                .unwrap_or_default()
                .contains("Binary file detected"),
            "error must indicate binary rejection, got: {:?}",
            result.error
        );
        assert!(
            !result.output.contains('\u{FFFD}'),
            "must not return lossy replacement output, got: {:?}",
            result.output
        );
    }

    #[tokio::test]
    async fn file_read_rejects_pdf_without_rag_pdf() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path().to_path_buf();

        // Minimal PDF-looking bytes: valid header followed by invalid UTF-8 and
        // a NUL byte so the non-UTF-8 path triggers the binary heuristic now
        // that pdf-extract is gone.
        let pdf: Vec<u8> =
            b"%PDF-1.4\n\x80\x00\xFF\xFE\n1 0 obj\n<< /Type /Catalog >>\nendobj\n".to_vec();
        tokio::fs::write(dir.join("doc.pdf"), &pdf).await.unwrap();

        let tool = test_tool(dir.clone());
        let result = tool.execute(json!({"path": "doc.pdf"})).await.unwrap();

        assert!(
            !result.success,
            "pdf read must fail without rag-pdf, got output: {:?}",
            result.output
        );
        let err = result.error.as_deref().unwrap_or_default();
        assert!(
            err.contains("Binary file detected"),
            "error must indicate binary rejection, got: {:?}",
            result.error
        );

        // Base64 path still works.
        let result = tool
            .execute(json!({"path": "doc.pdf", "encoding": "base64"}))
            .await
            .unwrap();
        assert!(
            result.success,
            "base64 pdf read must succeed: {:?}",
            result.error
        );
    }

    #[tokio::test]
    async fn file_read_rejects_png_image() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path().to_path_buf();

        // PNG magic (0x89 makes it invalid UTF-8) + a few header bytes.
        let png: Vec<u8> = vec![
            0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D,
        ];
        tokio::fs::write(dir.join("pic.png"), &png).await.unwrap();

        let tool = test_tool(dir.clone());
        let result = tool.execute(json!({"path": "pic.png"})).await.unwrap();

        assert!(
            !result.success,
            "image read must fail, got output: {:?}",
            result.output
        );
        let err = result.error.as_deref().unwrap_or_default();
        assert!(
            err.contains("image") && err.contains("read_image"),
            "error must point at read_image, got: {:?}",
            result.error
        );
    }

    #[tokio::test]
    async fn file_read_rejects_jpeg_image() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path().to_path_buf();

        let jpeg: Vec<u8> = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, b'J', b'F', b'I', b'F'];
        tokio::fs::write(dir.join("pic.jpg"), &jpeg).await.unwrap();

        let tool = test_tool(dir.clone());
        let result = tool.execute(json!({"path": "pic.jpg"})).await.unwrap();

        assert!(!result.success, "jpeg read must fail");
        assert!(
            result
                .error
                .as_deref()
                .unwrap_or_default()
                .contains("image"),
            "error must indicate image rejection, got: {:?}",
            result.error
        );
    }

    #[tokio::test]
    async fn file_read_rejects_bmp_image() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path().to_path_buf();

        // BMP: "BM", bfSize, reserved=0, bfOffBits=54, a 40-byte DIB header,
        // then pixel bytes. The 0xFF pixel byte makes the file invalid UTF-8 (a
        // header of only sub-0x80 bytes would be valid UTF-8 and take the fast
        // path), so it reaches the non-UTF-8 branch where detect_image_format runs.
        let mut bmp: Vec<u8> = vec![
            b'B', b'M', // magic
            0x3A, 0x00, 0x00, 0x00, // bfSize = 58
            0x00, 0x00, 0x00, 0x00, // reserved
            0x36, 0x00, 0x00, 0x00, // bfOffBits = 54
        ];
        bmp.resize(54, 0); // DIB header
        bmp.extend_from_slice(&[0xFF, 0x00, 0xFF, 0x00]); // pixel array
        tokio::fs::write(dir.join("pic.bmp"), &bmp).await.unwrap();

        let tool = test_tool(dir.clone());
        let result = tool.execute(json!({"path": "pic.bmp"})).await.unwrap();

        assert!(!result.success, "bmp read must fail");
        let err = result.error.as_deref().unwrap_or_default();
        assert!(
            err.contains("image") && err.contains("read_image"),
            "error must point at read_image, got: {:?}",
            result.error
        );
    }

    #[tokio::test]
    async fn file_read_reads_non_utf8_bm_text_lossy() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path().to_path_buf();

        // "BM" followed by cp1251 high bytes (a Cyrillic phrase): >14 bytes, the
        // reserved field (offset 6..10) holds printable text, no NUL / control.
        let mut data: Vec<u8> = vec![b'B', b'M'];
        data.extend_from_slice(&[
            0xCF, 0xF0, 0xE0, 0xE9, 0xF1, 0x20, 0xEA, 0xEE, 0xEC, 0xEF, 0xE0, 0xED, 0xE8, 0xE8,
        ]);
        tokio::fs::write(dir.join("note.txt"), &data).await.unwrap();

        let tool = test_tool(dir.clone());
        let result = tool.execute(json!({"path": "note.txt"})).await.unwrap();

        assert!(
            result.success,
            "non-UTF-8 text starting with BM must not be rejected as an image, error: {:?}",
            result.error
        );
    }

    #[tokio::test]
    async fn file_read_reads_non_utf8_text_lossy() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path().to_path_buf();

        // "Privet" (Cyrillic) in Windows-1251: all high bytes, but no NUL / control / magic.
        let cp1251: Vec<u8> = vec![0xCF, 0xF0, 0xE8, 0xE2, 0xE5, 0xF2];
        tokio::fs::write(dir.join("note.txt"), &cp1251)
            .await
            .unwrap();

        let tool = test_tool(dir.clone());
        let result = tool.execute(json!({"path": "note.txt"})).await.unwrap();

        assert!(
            result.success,
            "non-UTF-8 text must not be rejected as binary, error: {:?}",
            result.error
        );
    }

    // ── E2E: full agent pipeline with real FileReadTool + PDF extraction ──

    mod e2e_helpers {
        use crate::observability::{NoopObserver, Observer};
        use std::sync::{Arc, Mutex};
        use zeroclaw_config::schema::MemoryConfig;
        use zeroclaw_memory::{self, Memory};
        use zeroclaw_providers::{ChatMessage, ChatRequest, ChatResponse, ModelProvider};

        pub type SharedRequests = Arc<Mutex<Vec<Vec<ChatMessage>>>>;

        pub struct RecordingModelProvider {
            responses: Mutex<Vec<ChatResponse>>,
            pub requests: SharedRequests,
        }

        impl RecordingModelProvider {
            pub fn new(responses: Vec<ChatResponse>) -> (Self, SharedRequests) {
                let requests: SharedRequests = Arc::new(Mutex::new(Vec::new()));
                let model_provider = Self {
                    responses: Mutex::new(responses),
                    requests: requests.clone(),
                };
                (model_provider, requests)
            }
        }

        #[async_trait::async_trait]
        impl ModelProvider for RecordingModelProvider {
            fn supports_native_tools(&self) -> bool {
                true
            }

            async fn chat_with_system(
                &self,
                _system_prompt: Option<&str>,
                _message: &str,
                _model: &str,
                _temperature: Option<f64>,
            ) -> anyhow::Result<String> {
                Ok("fallback".into())
            }

            async fn chat(
                &self,
                request: ChatRequest<'_>,
                _model: &str,
                _temperature: Option<f64>,
            ) -> anyhow::Result<ChatResponse> {
                self.requests
                    .lock()
                    .unwrap()
                    .push(request.messages.to_vec());

                let mut guard = self.responses.lock().unwrap();
                if guard.is_empty() {
                    return Ok(ChatResponse {
                        output_blocks: Vec::new(),
                        text: Some("done".into()),
                        tool_calls: vec![],
                        usage: None,
                        reasoning_content: None,
                    });
                }
                Ok(guard.remove(0))
            }
        }
        impl ::zeroclaw_api::attribution::Attributable for RecordingModelProvider {
            fn role(&self) -> ::zeroclaw_api::attribution::Role {
                ::zeroclaw_api::attribution::Role::Provider(
                    ::zeroclaw_api::attribution::ProviderKind::Model(
                        ::zeroclaw_api::attribution::ModelProviderKind::Custom,
                    ),
                )
            }
            fn alias(&self) -> &str {
                "RecordingModelProvider"
            }
        }

        pub fn make_memory() -> Arc<dyn Memory> {
            let cfg = MemoryConfig {
                backend: "none".into(),
                ..MemoryConfig::default()
            };
            Arc::from(zeroclaw_memory::create_memory(&cfg, &std::env::temp_dir(), None).unwrap())
        }

        pub fn make_observer() -> Arc<dyn Observer> {
            Arc::from(NoopObserver {})
        }
    }

    #[tokio::test]
    async fn e2e_agent_file_read_recovers_after_directory_error() {
        use crate::agent::agent::Agent;
        use crate::agent::dispatcher::NativeToolDispatcher;
        use e2e_helpers::*;
        use zeroclaw_providers::{ChatResponse, ToolCall};

        let workspace = tempfile::tempdir().unwrap();
        tokio::fs::create_dir(workspace.path().join("identity"))
            .await
            .unwrap();
        tokio::fs::write(workspace.path().join("identity/notes.md"), "Fixture notes")
            .await
            .unwrap();

        let responses = ["identity/", "identity/notes.md"]
            .into_iter()
            .enumerate()
            .map(|(index, path)| ChatResponse {
                output_blocks: Vec::new(),
                text: None,
                tool_calls: vec![ToolCall {
                    id: format!("read-{index}"),
                    name: "file_read".into(),
                    arguments: json!({"path": path}).to_string(),
                    extra_content: None,
                }],
                usage: None,
                reasoning_content: None,
            })
            .chain(std::iter::once(ChatResponse {
                output_blocks: Vec::new(),
                text: Some("Recovered and read the notes.".into()),
                tool_calls: vec![],
                usage: None,
                reasoning_content: None,
            }))
            .collect();
        let (provider, requests) = RecordingModelProvider::new(responses);
        let mut agent = Agent::builder()
            .model_provider(Box::new(provider))
            .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                vec![Box::new(test_tool(workspace.path().to_path_buf()))],
            ))
            .memory(make_memory())
            .observer(make_observer())
            .tool_dispatcher(Box::new(NativeToolDispatcher))
            .workspace_dir(workspace.path().to_path_buf())
            .build()
            .unwrap();

        assert_eq!(
            agent.turn("Read the identity notes").await.unwrap(),
            "Recovered and read the notes."
        );
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 3);
        assert!(
            requests[1]
                .iter()
                .any(|message| { message.role == "tool" && message.content.contains("directory") })
        );
        assert!(requests[2].iter().any(|message| {
            message.role == "tool" && message.content.contains("1: Fixture notes")
        }));
    }

    #[tokio::test]
    async fn e2e_agent_file_read_rejects_binary() {
        use crate::agent::agent::Agent;
        use crate::agent::dispatcher::NativeToolDispatcher;
        use e2e_helpers::*;
        use zeroclaw_providers::{ChatResponse, ModelProvider, ToolCall};

        // ── Set up workspace with binary file ──
        let tmp = tempfile::TempDir::new().unwrap();
        let workspace = tmp.path().to_path_buf();

        let binary_data: Vec<u8> = vec![0x00, 0x80, 0xFF, 0xFE, b'v', b'a', b'l', b'i', b'd', 0x80];
        tokio::fs::write(workspace.join("data.bin"), &binary_data)
            .await
            .unwrap();

        let security = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Supervised,
            workspace_dir: workspace.clone(),
            ..SecurityPolicy::default()
        });
        let file_read_tool: Box<dyn Tool> = Box::new(FileReadTool::new(security));

        let (model_provider, recorded) = RecordingModelProvider::new(vec![
            ChatResponse {
                output_blocks: Vec::new(),
                text: Some(String::new()),
                tool_calls: vec![ToolCall {
                    id: "tc1".into(),
                    name: "file_read".into(),
                    arguments: r#"{"path": "data.bin"}"#.into(),
                    extra_content: None,
                }],
                usage: None,
                reasoning_content: None,
            },
            ChatResponse {
                output_blocks: Vec::new(),
                text: Some("The file appears to be binary data.".into()),
                tool_calls: vec![],
                usage: None,
                reasoning_content: None,
            },
        ]);

        let mut agent = Agent::builder()
            .model_provider(Box::new(model_provider) as Box<dyn ModelProvider>)
            .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                vec![file_read_tool],
            ))
            .memory(make_memory())
            .observer(make_observer())
            .tool_dispatcher(Box::new(NativeToolDispatcher))
            .workspace_dir(workspace.clone())
            .build()
            .unwrap();

        let response = agent.turn("Read data.bin").await.unwrap();

        assert!(
            response.contains("binary"),
            "agent response must mention binary, got: {response}",
        );

        // Verify the tool result carries the binary-rejection error, not lossy output
        {
            let all_requests = recorded.lock().unwrap();
            assert!(
                all_requests.len() >= 2,
                "expected at least 2 model_provider requests, got {}",
                all_requests.len(),
            );

            let tool_result_msg = all_requests[1]
                .iter()
                .find(|m| m.role == "tool")
                .expect("second request must contain a tool result message");

            assert!(
                tool_result_msg.content.contains("Binary file detected"),
                "tool result must contain the binary-rejection error, got: {}",
                tool_result_msg.content,
            );
            assert!(
                !tool_result_msg.content.contains('\u{FFFD}'),
                "tool result must NOT contain lossy replacement characters, got: {}",
                tool_result_msg.content,
            );
        }
    }

    #[tokio::test]
    async fn file_read_blocks_null_byte_in_path() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path().to_path_buf();

        let tool = test_tool(dir.clone());
        let result = tool
            .execute(json!({"path": "test\0evil.txt"}))
            .await
            .unwrap();
        assert!(!result.success);
        assert!(result.error.as_ref().unwrap().contains("not allowed"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn file_read_allows_dev_null() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path().to_path_buf();

        let tool = test_tool(dir.clone());
        let result = tool.execute(json!({"path": "/dev/null"})).await.unwrap();

        assert!(
            result.success,
            "file_read of /dev/null must succeed, error: {:?}",
            result.error
        );
        assert_eq!(result.output, "", "/dev/null must read as empty");
    }

    #[tokio::test]
    async fn file_read_allowed_root_with_workspace_only() {
        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path();
        let workspace = root.join("workspace");
        let allowed = root.join("allowed_dir");

        tokio::fs::create_dir_all(&workspace).await.unwrap();
        tokio::fs::create_dir_all(&allowed).await.unwrap();
        tokio::fs::write(allowed.join("data.txt"), "allowed content")
            .await
            .unwrap();

        let security = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Supervised,
            workspace_dir: workspace.clone(),
            workspace_only: true,
            allowed_roots: vec![allowed.clone()],
            ..SecurityPolicy::default()
        });
        let tool = FileReadTool::new(security);

        // Absolute path under allowed_root should succeed
        let abs_path = allowed.join("data.txt").to_string_lossy().to_string();
        let result = tool.execute(json!({"path": &abs_path})).await.unwrap();

        assert!(
            result.success,
            "file_read with allowed_root path should succeed, error: {:?}",
            result.error
        );
        assert!(result.output.contains("allowed content"));

        // Path outside both workspace and allowed_roots should still fail
        let outside = root.join("outside");
        tokio::fs::create_dir_all(&outside).await.unwrap();
        tokio::fs::write(outside.join("secret.txt"), "secret")
            .await
            .unwrap();
        let outside_path = outside.join("secret.txt").to_string_lossy().to_string();
        let result = tool.execute(json!({"path": &outside_path})).await.unwrap();
        assert!(!result.success);
    }

    #[tokio::test]
    async fn wrapped_file_read_failure_preserves_rate_limit_budget() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path().to_path_buf();

        let inner = test_tool_with(dir.clone(), AutonomyLevel::Supervised, 2);
        let security = inner.security.clone();
        let tool = RateLimitedTool::new(
            PathGuardedTool::new(inner, security.clone(), PathAccessMode::Read),
            security.clone(),
        );

        // Failed production-wrapped reads release their reservations.
        let r1 = tool.execute(json!({"path": "nope1.txt"})).await.unwrap();
        assert!(!r1.success);
        assert!(
            r1.error
                .as_deref()
                .unwrap_or("")
                .contains("Failed to resolve")
        );

        let r2 = tool.execute(json!({"path": "nope2.txt"})).await.unwrap();
        assert!(!r2.success);
        assert!(
            r2.error
                .as_deref()
                .unwrap_or("")
                .contains("Failed to resolve")
        );

        let r3 = tool.execute(json!({"path": "nope3.txt"})).await.unwrap();
        assert!(!r3.success);

        assert!(security.record_action(), "first slot remains available");
        assert!(security.record_action(), "second slot remains available");
        assert!(
            !security.record_action(),
            "successful debits exhaust the budget"
        );
    }
}
