use async_trait::async_trait;
use serde_json::json;
use std::sync::Arc;
use zeroclaw_api::media::{
    MarkerKind, RenderedMarker, image_mime_from_magic, is_provider_image_mime,
    provider_loadable_image_mime_for,
};
use zeroclaw_api::tool::{Tool, ToolOutput, ToolResult};
use zeroclaw_config::policy::SecurityPolicy;

use crate::i18n::{get_required_tool_string, get_required_tool_string_with_args};

/// Cap source reads independently of the provider's encoded attachment limit;
/// a TIFF of this size can still transcode to a smaller, deliverable PNG.
const MAX_IMAGE_BYTES: u64 = 10 * 1024 * 1024;
/// Raw bytes that fit the provider adapters' padded-base64 payload ceiling.
const MAX_ATTACHMENT_BYTES: u64 =
    zeroclaw_providers::multimodal::MAX_PROVIDER_IMAGE_RAW_BYTES as u64;

/// Prompt and native-spec description. The English Fluent key `tool-read-image`
/// must stay identical so text-protocol and native-tool prompts agree.
pub const DESCRIPTION: &str = "Load a local image file into visual context so you can see it, the way file_read loads text and a user attachment submits a file. Accepts png, jpeg, webp, and gif directly, and tiff by transcoding it to png (first page only for a multi-page tiff). The name and bytes must agree. The image is declared as an attachment on this result and sent to vision-capable models on the next call of this turn; it is not written into the result text. Use image_info for metadata only, or file_read with encoding=\"base64\" for raw bytes.";

pub struct ReadImageTool {
    // Pre-canonicalization path-allowlist enforcement lives in the
    // PathGuardedTool wrapper. The concrete tool still resolves raw tool
    // paths and applies the read-side post-canonicalization boundary.
    security: Arc<SecurityPolicy>,
}

impl ReadImageTool {
    pub fn new(security: Arc<SecurityPolicy>) -> Self {
        Self { security }
    }

    fn strip_windows_verbatim_prefix(path: &str) -> std::borrow::Cow<'_, str> {
        if let Some(rest) = path.strip_prefix(r"\\?\UNC\") {
            std::borrow::Cow::Owned(format!(r"\\{rest}"))
        } else if let Some(rest) = path.strip_prefix(r"\\?\") {
            std::borrow::Cow::Borrowed(rest)
        } else {
            std::borrow::Cow::Borrowed(path)
        }
    }

    /// How this file enters visual context.
    ///
    /// Provider-loadable formats are attached at their own path. TIFF is not
    /// in that set, so it is transcoded to PNG first; attaching the original
    /// path would be declared and then dropped.
    fn classify(file_name: &str, path: &str, bytes: &[u8]) -> Result<EnteredFormat, String> {
        let declared = provider_loadable_image_mime_for(file_name, bytes);
        let magic = image_mime_from_magic(bytes).filter(|mime| is_provider_image_mime(mime));
        match (declared, magic) {
            (Some(declared), Some(magic)) if declared == magic => {
                return Ok(EnteredFormat::Direct(declared));
            }
            (Some(declared), Some(magic)) => {
                return Err(get_required_tool_string_with_args(
                    "tool-read-image-error-mismatch",
                    &[("path", path), ("declared", declared), ("actual", magic)],
                ));
            }
            (Some(_), None) => {
                return Err(get_required_tool_string_with_args(
                    "tool-read-image-error-contents",
                    &[("path", path)],
                ));
            }
            (None, _) => {}
        }
        match Self::transcode_format(file_name, path, bytes)? {
            Some(source_format) => Ok(EnteredFormat::Transcode(source_format)),
            None => Err(get_required_tool_string_with_args(
                "tool-read-image-error-not-loadable",
                &[("path", path)],
            )),
        }
    }

    /// TIFF when the name and magic agree, or when magic alone identifies TIFF
    /// and the name does not claim a different transcode format.
    fn transcode_format(
        file_name: &str,
        path: &str,
        bytes: &[u8],
    ) -> Result<Option<&'static str>, String> {
        let claimed = transcode_extension(file_name);
        let sniffed = sniff_transcode(bytes);
        match (claimed, sniffed) {
            (Some(claimed), Some(sniffed)) if claimed == sniffed => Ok(Some(claimed)),
            (Some(claimed), Some(sniffed)) => Err(get_required_tool_string_with_args(
                "tool-read-image-error-mismatch",
                &[("path", path), ("declared", claimed), ("actual", sniffed)],
            )),
            (Some(_), None) => Err(get_required_tool_string_with_args(
                "tool-read-image-error-contents",
                &[("path", path)],
            )),
            (None, Some(sniffed)) => Ok(Some(sniffed)),
            (None, None) => Ok(None),
        }
    }
}

enum EnteredFormat {
    Direct(&'static str),
    Transcode(&'static str),
}

fn transcode_extension(file_name: &str) -> Option<&'static str> {
    let ext = std::path::Path::new(file_name)
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or("");
    if ext.eq_ignore_ascii_case("tif") || ext.eq_ignore_ascii_case("tiff") {
        Some("image/tiff")
    } else {
        None
    }
}

fn sniff_transcode(bytes: &[u8]) -> Option<&'static str> {
    if is_tiff(bytes) {
        Some("image/tiff")
    } else {
        None
    }
}

fn is_tiff(bytes: &[u8]) -> bool {
    bytes.starts_with(b"II*\0") || bytes.starts_with(b"MM\0*")
}

/// Decode a directly-attachable image so a corrupt file is rejected before
/// the confirmation claims it entered context. Uses the same limits as the
/// TIFF transcode path.
///
/// The header-only per-image cap gate runs first: `image::Limits` does not
/// bound a WebP's internal buffers, and a small WebP can declare a small canvas
/// with a large `VP8` frame, reserving hundreds of MiB during the decode
/// before anything can reject it.
fn decode_direct_image(source: &str, mime: &str, bytes: &[u8]) -> Result<(), String> {
    zeroclaw_providers::multimodal::ensure_decode_within_per_image_cap(source, mime, bytes)
        .map_err(|error| error.to_string())?;
    let format = match mime {
        "image/png" => image::ImageFormat::Png,
        "image/jpeg" => image::ImageFormat::Jpeg,
        "image/webp" => image::ImageFormat::WebP,
        "image/gif" => image::ImageFormat::Gif,
        other => {
            return Err(format!("unsupported direct format: {other}"));
        }
    };
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(16_384);
    limits.max_image_height = Some(16_384);
    limits.max_alloc = Some(64 * 1024 * 1024);
    let mut reader = image::ImageReader::with_format(std::io::Cursor::new(bytes), format);
    reader.limits(limits);
    reader
        .decode()
        .map(|_| ())
        .map_err(|error| error.to_string())
}

/// Decode a TIFF and return PNG bytes the vision path will accept.
fn transcode_to_png(source_format: &str, bytes: &[u8]) -> Result<Vec<u8>, String> {
    let format = match source_format {
        "image/tiff" => image::ImageFormat::Tiff,
        other => {
            return Err(format!("unsupported transcode format: {other}"));
        }
    };
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(16_384);
    limits.max_image_height = Some(16_384);
    limits.max_alloc = Some(64 * 1024 * 1024);
    let mut reader = image::ImageReader::with_format(std::io::Cursor::new(bytes), format);
    reader.limits(limits);
    let decoded = reader.decode().map_err(|error| error.to_string())?;
    let mut png = std::io::Cursor::new(Vec::new());
    decoded
        .write_to(&mut png, image::ImageFormat::Png)
        .map_err(|error| error.to_string())?;
    Ok(png.into_inner())
}

#[async_trait]
impl Tool for ReadImageTool {
    fn name(&self) -> &str {
        "read_image"
    }

    fn description(&self) -> &str {
        DESCRIPTION
    }

    fn parameters_schema(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "Path to the image file (absolute or relative to workspace). png, jpeg, webp, and gif are attached directly. tiff is transcoded to png."
                }
            },
            "required": ["path"]
        })
    }

    async fn execute(&self, args: serde_json::Value) -> anyhow::Result<ToolResult> {
        let path_str = args.get("path").and_then(|v| v.as_str()).ok_or_else(|| {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({"param": "path"})),
                "read_image: missing path parameter"
            );
            anyhow::Error::msg(get_required_tool_string(
                "tool-read-image-error-missing-path",
            ))
        })?;

        let full_path = self.security.resolve_tool_path(path_str);
        let resolved_path = match tokio::fs::canonicalize(&full_path).await {
            Ok(path) => path,
            Err(e) => {
                let error = if e.kind() == std::io::ErrorKind::NotFound {
                    get_required_tool_string_with_args(
                        "tool-read-image-error-not-found",
                        &[("path", path_str)],
                    )
                } else {
                    get_required_tool_string_with_args(
                        "tool-read-image-error-resolve",
                        &[("error", &e.to_string())],
                    )
                };
                return Ok(ToolResult {
                    success: false,
                    output: ToolOutput::default(),
                    error: Some(error),
                });
            }
        };

        if !self.security.is_resolved_path_readable(&resolved_path) {
            return Ok(ToolResult {
                success: false,
                output: ToolOutput::default(),
                error: Some(get_required_tool_string(
                    "tool-read-image-error-not-readable",
                )),
            });
        }

        let metadata = tokio::fs::metadata(&resolved_path).await.map_err(|e| {
            ::zeroclaw_log::record!(
                ERROR,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({
                        "path": path_str,
                        "error": format!("{}", e),
                    })),
                "read_image: failed to read file metadata"
            );
            anyhow::Error::msg(get_required_tool_string_with_args(
                "tool-read-image-error-metadata",
                &[("error", &e.to_string())],
            ))
        })?;

        if !metadata.is_file() {
            return Ok(ToolResult {
                success: false,
                output: ToolOutput::default(),
                error: Some(get_required_tool_string_with_args(
                    "tool-read-image-error-not-file",
                    &[("path", path_str)],
                )),
            });
        }

        let file_size = metadata.len();
        if file_size > MAX_IMAGE_BYTES {
            return Ok(ToolResult {
                success: false,
                output: ToolOutput::default(),
                error: Some(get_required_tool_string_with_args(
                    "tool-read-image-error-too-large",
                    &[
                        ("size", &file_size.to_string()),
                        ("max", &MAX_IMAGE_BYTES.to_string()),
                    ],
                )),
            });
        }

        use tokio::io::AsyncReadExt;
        let read_result = async {
            let file = tokio::fs::File::open(&resolved_path).await?;
            let mut bytes = Vec::new();
            file.take(MAX_IMAGE_BYTES + 1)
                .read_to_end(&mut bytes)
                .await?;
            Ok::<_, std::io::Error>(bytes)
        }
        .await;
        let bytes = read_result.map_err(|e| {
            ::zeroclaw_log::record!(
                ERROR,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({
                        "path": path_str,
                        "error": format!("{}", e),
                    })),
                "read_image: failed to read image file"
            );
            anyhow::Error::msg(get_required_tool_string_with_args(
                "tool-read-image-error-read",
                &[("error", &e.to_string())],
            ))
        })?;

        // Metadata can become stale between the stat and the read. Never
        // declare an attachment based on an earlier, smaller byte count.
        let file_size = bytes.len() as u64;
        if file_size > MAX_IMAGE_BYTES {
            return Ok(ToolResult {
                success: false,
                output: ToolOutput::default(),
                error: Some(get_required_tool_string_with_args(
                    "tool-read-image-error-too-large",
                    &[
                        ("size", &file_size.to_string()),
                        ("max", &MAX_IMAGE_BYTES.to_string()),
                    ],
                )),
            });
        }

        let file_name = resolved_path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or(path_str);
        let entered = match Self::classify(file_name, path_str, &bytes) {
            Ok(entered) => entered,
            Err(error) => {
                return Ok(ToolResult {
                    success: false,
                    output: ToolOutput::default(),
                    error: Some(error),
                });
            }
        };

        // A direct attachment must decode, or the provider loader would drop
        // it later in the turn while the confirmation still claimed it entered.
        if let EnteredFormat::Direct(mime) = &entered {
            if file_size > MAX_ATTACHMENT_BYTES {
                return Ok(ToolResult {
                    success: false,
                    output: ToolOutput::default(),
                    error: Some(get_required_tool_string_with_args(
                        "tool-read-image-error-too-large",
                        &[
                            ("size", &file_size.to_string()),
                            ("max", &MAX_ATTACHMENT_BYTES.to_string()),
                        ],
                    )),
                });
            }
            let owned = bytes.clone();
            let mime = *mime;
            let source = path_str.to_string();
            let decoded =
                tokio::task::spawn_blocking(move || decode_direct_image(&source, mime, &owned))
                    .await;
            let decode_error = match decoded {
                Ok(Ok(())) => None,
                Ok(Err(error)) => Some(error),
                Err(error) => Some(error.to_string()),
            };
            if let Some(error) = decode_error {
                return Ok(ToolResult {
                    success: false,
                    output: ToolOutput::default(),
                    error: Some(get_required_tool_string_with_args(
                        "tool-read-image-error-unreadable",
                        &[("path", path_str), ("format", mime), ("error", &error)],
                    )),
                });
            }
        }

        let resolved_display = resolved_path.display().to_string();
        let source_path = Self::strip_windows_verbatim_prefix(&resolved_display);
        let (attach_path, format, attached_size, source_format) = match entered {
            EnteredFormat::Direct(mime) => {
                (source_path.clone().into_owned(), mime, file_size, None)
            }
            EnteredFormat::Transcode(source_format) => {
                let owned = bytes.clone();
                let png = match tokio::task::spawn_blocking(move || {
                    transcode_to_png(source_format, &owned)
                })
                .await
                {
                    Ok(Ok(png)) => png,
                    Ok(Err(error)) => {
                        return Ok(ToolResult {
                            success: false,
                            output: ToolOutput::default(),
                            error: Some(get_required_tool_string_with_args(
                                "tool-read-image-error-transcode",
                                &[
                                    ("path", path_str),
                                    ("format", source_format),
                                    ("error", &error),
                                ],
                            )),
                        });
                    }
                    Err(error) => {
                        return Ok(ToolResult {
                            success: false,
                            output: ToolOutput::default(),
                            error: Some(get_required_tool_string_with_args(
                                "tool-read-image-error-transcode",
                                &[
                                    ("path", path_str),
                                    ("format", source_format),
                                    ("error", &error.to_string()),
                                ],
                            )),
                        });
                    }
                };
                if png.len() as u64 > MAX_ATTACHMENT_BYTES {
                    return Ok(ToolResult {
                        success: false,
                        output: ToolOutput::default(),
                        error: Some(get_required_tool_string_with_args(
                            "tool-read-image-error-transcode-too-large",
                            &[
                                ("path", path_str),
                                ("size", &png.len().to_string()),
                                ("max", &MAX_ATTACHMENT_BYTES.to_string()),
                            ],
                        )),
                    });
                }
                let size = png.len() as u64;
                let marker = match zeroclaw_providers::multimodal::register_ephemeral_png(png) {
                    Ok(marker) => marker,
                    Err(error) => {
                        return Ok(ToolResult {
                            success: false,
                            output: ToolOutput::default(),
                            error: Some(get_required_tool_string_with_args(
                                "tool-read-image-error-transcode",
                                &[
                                    ("path", path_str),
                                    ("format", source_format),
                                    ("error", &error.to_string()),
                                ],
                            )),
                        });
                    }
                };
                (marker, "image/png", size, Some(source_format))
            }
        };
        // Declared attachment, never marker syntax in the body. A marker in
        // tool text is prose under the attachment-identity contract and would
        // not be loaded. The path line keeps the source file visible.
        let output = match source_format {
            Some(source_format) => get_required_tool_string_with_args(
                "tool-read-image-entered-transcoded",
                &[
                    ("path", source_path.as_ref()),
                    ("source_format", source_format),
                    ("format", format),
                    ("size", &attached_size.to_string()),
                ],
            ),
            None => get_required_tool_string_with_args(
                "tool-read-image-entered",
                &[
                    ("path", source_path.as_ref()),
                    ("format", format),
                    ("size", &attached_size.to_string()),
                ],
            ),
        };
        Ok(ToolResult {
            success: true,
            output: output.into(),
            error: None,
        }
        .with_attachment(RenderedMarker {
            target: attach_path,
            kind: MarkerKind::Image,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wrappers::{PathAccessMode, PathGuardedTool, RateLimitedTool};
    use std::path::{Component, Path, PathBuf};
    use tempfile::TempDir;
    use zeroclaw_config::autonomy::AutonomyLevel;
    use zeroclaw_config::policy::SecurityPolicy;

    const MINIMAL_PNG: &[u8] = &[
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00, 0x00, 0x90,
        0x77, 0x53, 0xDE, 0x00, 0x00, 0x00, 0x0C, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0xE0,
        0x51, 0xB2, 0x00, 0x00, 0x00, 0xA4, 0x00, 0x67, 0x98, 0xD0, 0xE0, 0x98, 0x00, 0x00, 0x00,
        0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ];

    fn test_security() -> Arc<SecurityPolicy> {
        Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Full,
            workspace_dir: std::env::temp_dir(),
            workspace_only: false,
            forbidden_paths: vec![],
            ..SecurityPolicy::default()
        })
    }

    fn workspace_security(workspace: std::path::PathBuf) -> Arc<SecurityPolicy> {
        Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Full,
            workspace_dir: workspace,
            workspace_only: true,
            ..SecurityPolicy::default()
        })
    }

    fn rootless_path(path: &Path) -> PathBuf {
        let mut relative = PathBuf::new();
        for component in path.components() {
            match component {
                Component::Prefix(_) | Component::RootDir | Component::CurDir => {}
                Component::ParentDir => panic!("test path must not contain parent components"),
                Component::Normal(part) => relative.push(part),
            }
        }
        relative
    }

    async fn expected_marker_path(path: &Path) -> String {
        let canonical = tokio::fs::canonicalize(path).await.unwrap();
        let display = canonical.display().to_string();
        ReadImageTool::strip_windows_verbatim_prefix(&display).into_owned()
    }

    fn wrapped_tool(workspace: std::path::PathBuf) -> Box<dyn Tool> {
        let security = workspace_security(workspace);
        Box::new(RateLimitedTool::new(
            PathGuardedTool::new(
                ReadImageTool::new(security.clone()),
                security.clone(),
                PathAccessMode::Read,
            ),
            security,
        ))
    }

    #[test]
    fn read_image_tool_name() {
        let tool = ReadImageTool::new(test_security());
        assert_eq!(tool.name(), "read_image");
    }

    #[test]
    fn read_image_tool_description_names_the_context_contract() {
        let tool = ReadImageTool::new(test_security());
        assert!(tool.description().contains("visual context"));
        assert!(tool.description().contains("file_read"));
        assert!(tool.description().contains("tiff"));
        assert!(!tool.description().contains("avif"));
        assert!(tool.description().contains("attachment"));
        assert!(!tool.description().contains("[IMAGE:"));
    }

    #[test]
    fn read_image_tool_schema_is_path_only() {
        let tool = ReadImageTool::new(test_security());
        let schema = tool.parameters_schema();
        assert!(schema["properties"]["path"].is_object());
        assert!(schema["properties"]["include_base64"].is_null());
        let required = schema["required"].as_array().unwrap();
        assert!(required.contains(&json!("path")));
    }

    #[test]
    fn strip_verbatim_disk_prefix() {
        assert_eq!(
            ReadImageTool::strip_windows_verbatim_prefix(r"\\?\C:\Users\me\Downloads\a.png"),
            r"C:\Users\me\Downloads\a.png"
        );
    }

    #[test]
    fn strip_verbatim_unc_prefix() {
        assert_eq!(
            ReadImageTool::strip_windows_verbatim_prefix(r"\\?\UNC\server\share\pic.png"),
            r"\\server\share\pic.png"
        );
    }

    #[tokio::test]
    async fn execute_missing_path() {
        let tool = ReadImageTool::new(test_security());
        let result = tool.execute(json!({})).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn execute_nonexistent_file() {
        let tool = ReadImageTool::new(test_security());
        let result = tool
            .execute(json!({"path": "/tmp/nonexistent_read_image_xyz.png"}))
            .await
            .unwrap();
        assert!(!result.success);
        assert!(result.error.as_ref().unwrap().contains("not found"));
    }

    #[tokio::test]
    async fn execute_png_declares_an_image_attachment() {
        let dir = TempDir::new().unwrap();
        let png_path = dir.path().join("test.png");
        tokio::fs::write(&png_path, MINIMAL_PNG).await.unwrap();

        let tool = ReadImageTool::new(test_security());
        let result = tool
            .execute(json!({"path": png_path.to_string_lossy()}))
            .await
            .unwrap();
        assert!(result.success, "{:?}", result.error);
        assert!(result.output.contains("image/png"));
        assert!(!result.output.contains("data:"));
        assert!(!result.output.contains("[IMAGE:"));
        let marker_path = expected_marker_path(&png_path).await;
        assert_eq!(
            result.output.attachments(),
            &[RenderedMarker {
                target: marker_path.clone(),
                kind: MarkerKind::Image,
            }]
        );
        assert!(result.output.contains(&marker_path));
    }

    #[tokio::test]
    async fn direct_png_attachment_byte_limit_is_inclusive() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("padded.png");
        let mut bytes = encode(image::ImageFormat::Png);
        assert!(bytes.len() < MAX_ATTACHMENT_BYTES as usize);
        // Trailing bytes preserve a complete, decodable PNG at both sizes.
        bytes.resize(MAX_ATTACHMENT_BYTES as usize, 0);
        image::load_from_memory_with_format(&bytes, image::ImageFormat::Png).unwrap();
        tokio::fs::write(&path, &bytes).await.unwrap();

        let tool = ReadImageTool::new(test_security());
        let result = tool
            .execute(json!({"path": path.to_string_lossy()}))
            .await
            .unwrap();
        assert!(result.success, "{:?}", result.error);
        assert_eq!(result.error, None);
        let history = vec![
            zeroclaw_providers::ChatMessage::user("inspect this image"),
            zeroclaw_providers::ChatMessage::tool_result(
                zeroclaw_api::model_provider::ToolResultMessage {
                    tool_call_id: "read-image-fixture".into(),
                    tool_name: "read_image".into(),
                    content: result.output.as_str().into(),
                    success: Some(true),
                    attachments: result.output.attachments().iter().map(Into::into).collect(),
                    session_prompt_tool_result: false,
                },
            ),
        ];
        let prepared = zeroclaw_providers::multimodal::prepare_messages_for_provider(
            &history,
            &zeroclaw_config::schema::MultimodalConfig::default(),
        )
        .await
        .unwrap();
        assert!(
            prepared.contains_images,
            "the boundary-sized attachment reaches the provider preparation"
        );
        assert_eq!(
            result.output.attachments(),
            &[RenderedMarker {
                target: expected_marker_path(&path).await,
                kind: MarkerKind::Image,
            }]
        );

        bytes.push(0);
        image::load_from_memory_with_format(&bytes, image::ImageFormat::Png).unwrap();
        tokio::fs::write(&path, &bytes).await.unwrap();
        let result = tool
            .execute(json!({"path": path.to_string_lossy()}))
            .await
            .unwrap();
        assert!(!result.success);
        assert!(result.output.attachments().is_empty());
        assert_eq!(
            result.error.as_deref(),
            Some(
                get_required_tool_string_with_args(
                    "tool-read-image-error-too-large",
                    &[
                        ("size", &(MAX_ATTACHMENT_BYTES + 1).to_string()),
                        ("max", &MAX_ATTACHMENT_BYTES.to_string()),
                    ],
                )
                .as_str()
            )
        );
    }

    #[tokio::test]
    async fn execute_accepts_decodable_jpeg_gif_and_webp() {
        let dir = TempDir::new().unwrap();
        let cases: &[(&str, image::ImageFormat)] = &[
            ("photo.jpg", image::ImageFormat::Jpeg),
            ("anim.gif", image::ImageFormat::Gif),
            ("still.webp", image::ImageFormat::WebP),
        ];
        let tool = ReadImageTool::new(test_security());
        for (name, format) in cases {
            let path = dir.path().join(name);
            tokio::fs::write(&path, encode(*format)).await.unwrap();
            let result = tool
                .execute(json!({"path": path.to_string_lossy()}))
                .await
                .unwrap();
            assert!(result.success, "{name}: {:?}", result.error);
            assert_eq!(result.output.attachments().len(), 1, "{name}");
            assert_eq!(result.output.attachments()[0].kind, MarkerKind::Image);
        }
    }

    #[tokio::test]
    async fn execute_rejects_magic_only_jpeg_gif_and_webp() {
        let dir = TempDir::new().unwrap();
        let cases: &[(&str, &[u8])] = &[
            ("photo.jpg", b"\xFF\xD8\xFF\xE0"),
            ("anim.gif", b"GIF89a"),
            ("still.webp", b"RIFF\x00\x00\x00\x00WEBP"),
        ];
        let tool = ReadImageTool::new(test_security());
        for (name, bytes) in cases {
            let path = dir.path().join(name);
            tokio::fs::write(&path, bytes).await.unwrap();
            let result = tool
                .execute(json!({"path": path.to_string_lossy()}))
                .await
                .unwrap();
            assert!(!result.success, "{name}: {:?}", result.error);
            assert!(result.output.attachments().is_empty(), "{name}");
        }
    }

    /// A small still lossy WebP: a `VP8X` canvas with a `VP8` chunk whose own
    /// header declares a different size. Mirrors the `image-webp` 0.2.4 layout,
    /// where `read_frame_header` sizes `ybuf`/`ubuf`/`vbuf` from the bitstream
    /// header, not from the enclosing canvas.
    fn webp_with_vp8_frame(canvas: (u32, u32), vp8: (u16, u16)) -> Vec<u8> {
        fn chunk(name: &[u8; 4], data: &[u8]) -> Vec<u8> {
            let mut out = Vec::new();
            out.extend_from_slice(name);
            out.extend_from_slice(&(data.len() as u32).to_le_bytes());
            out.extend_from_slice(data);
            if !data.len().is_multiple_of(2) {
                out.push(0);
            }
            out
        }
        let mut vp8x = vec![0x00, 0x00, 0x00, 0x00];
        vp8x.extend_from_slice(&(canvas.0 - 1).to_le_bytes()[..3]);
        vp8x.extend_from_slice(&(canvas.1 - 1).to_le_bytes()[..3]);
        let mut payload = vec![0x10, 0x00, 0x00, 0x9d, 0x01, 0x2a];
        payload.extend_from_slice(&vp8.0.to_le_bytes());
        payload.extend_from_slice(&vp8.1.to_le_bytes());
        let mut body = Vec::new();
        body.extend_from_slice(&chunk(b"VP8X", &vp8x));
        body.extend_from_slice(&chunk(b"VP8 ", &payload));
        let mut bytes = b"RIFF".to_vec();
        bytes.extend_from_slice(&((body.len() + 4) as u32).to_le_bytes());
        bytes.extend_from_slice(b"WEBP");
        bytes.extend_from_slice(&body);
        bytes
    }

    #[tokio::test]
    async fn execute_rejects_webp_with_oversized_vp8_frame_before_allocating() {
        // A tiny 16x16-canvas WebP whose VP8 header declares 16383x16383, the
        // largest size the 14-bit header can express. The decode would reserve
        // roughly 384 MiB of frame planes before anything could reject it.
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("hostile.webp");
        let bytes = webp_with_vp8_frame((16, 16), (16383, 16383));
        tokio::fs::write(&path, &bytes).await.unwrap();
        let tool = ReadImageTool::new(test_security());
        let result = tool
            .execute(json!({"path": path.to_string_lossy()}))
            .await
            .unwrap();
        assert!(!result.success, "{:?}", result.error);
        assert!(result.output.attachments().is_empty());
        let error = result.error.unwrap();
        assert!(error.contains("VP8 bitstream"), "{error}");
    }

    #[tokio::test]
    async fn execute_rejects_bmp_without_attaching() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("pic.bmp");
        tokio::fs::write(&path, b"BM\x00\x00").await.unwrap();
        let tool = ReadImageTool::new(test_security());
        let result = tool
            .execute(json!({"path": path.to_string_lossy()}))
            .await
            .unwrap();
        assert!(!result.success);
        assert!(result.output.attachments().is_empty());
        let error = result.error.unwrap();
        assert!(
            error.contains("vision-loadable") || error.contains("png, jpeg, webp"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn execute_rejects_text_named_as_png() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("notes.png");
        tokio::fs::write(&path, b"not an image").await.unwrap();
        let tool = ReadImageTool::new(test_security());
        let result = tool
            .execute(json!({"path": path.to_string_lossy()}))
            .await
            .unwrap();
        assert!(!result.success);
        assert!(result.output.attachments().is_empty());
    }

    #[tokio::test]
    async fn execute_rejects_extension_that_disagrees_with_magic() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("photo.png");
        tokio::fs::write(&path, b"\xFF\xD8\xFF\xE0").await.unwrap();
        let tool = ReadImageTool::new(test_security());
        let result = tool
            .execute(json!({"path": path.to_string_lossy()}))
            .await
            .unwrap();
        assert!(!result.success);
        assert!(result.output.attachments().is_empty());
        assert!(result.error.unwrap().contains("image/jpeg"));
    }

    #[tokio::test]
    async fn execute_accepts_extensionless_png_by_magic() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("clipboard");
        tokio::fs::write(&path, MINIMAL_PNG).await.unwrap();
        let tool = ReadImageTool::new(test_security());
        let result = tool
            .execute(json!({"path": path.to_string_lossy()}))
            .await
            .unwrap();
        assert!(result.success, "{:?}", result.error);
        assert_eq!(result.output.attachments().len(), 1);
    }

    #[tokio::test]
    async fn execute_rejects_directory() {
        let dir = TempDir::new().unwrap();
        let tool = ReadImageTool::new(test_security());
        let result = tool
            .execute(json!({"path": dir.path().to_string_lossy()}))
            .await
            .unwrap();
        assert!(!result.success);
        assert!(result.error.unwrap().contains("not a file"));
    }

    #[tokio::test]
    async fn execute_rejects_oversized_file_before_reading_bytes() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("huge.png");
        let file = std::fs::File::create(&path).unwrap();
        file.set_len(MAX_IMAGE_BYTES + 1).unwrap();
        let tool = ReadImageTool::new(test_security());
        let result = tool
            .execute(json!({"path": path.to_string_lossy()}))
            .await
            .unwrap();
        assert!(!result.success);
        assert!(result.error.unwrap().contains("too large"));
        assert!(result.output.attachments().is_empty());
    }

    fn encode(format: image::ImageFormat) -> Vec<u8> {
        let image = image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
            1,
            1,
            image::Rgb([12, 34, 56]),
        ));
        let mut bytes = Vec::new();
        image
            .write_to(&mut std::io::Cursor::new(&mut bytes), format)
            .unwrap();
        bytes
    }

    async fn assert_transcoded(name: &str, bytes: &[u8], source_format: &str) {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join(name);
        tokio::fs::write(&path, bytes).await.unwrap();
        let tool = ReadImageTool::new(workspace_security(dir.path().to_path_buf()));
        let result = tool
            .execute(json!({"path": path.to_string_lossy()}))
            .await
            .unwrap();
        assert!(result.success, "{name}: {:?}", result.error);
        assert!(
            result.output.contains(source_format),
            "{name}: {}",
            result.output
        );
        assert!(!result.output.contains("[IMAGE:"));
        let marker_path = expected_marker_path(&path).await;
        assert!(
            result.output.contains(&marker_path),
            "confirmation must name the source file, got {}",
            result.output
        );
        let attached = &result.output.attachments()[0];
        assert_eq!(attached.kind, MarkerKind::Image);
        assert_ne!(attached.target, marker_path);
        assert!(attached.target.starts_with("zeroclaw-ephemeral-png:"));
        assert!(!dir.path().join(".zeroclaw").exists());
    }

    #[tokio::test]
    async fn execute_transcodes_tiff_to_png_attachment() {
        zeroclaw_providers::multimodal::scope_ephemeral_images(async {
            assert_transcoded("scan.tiff", &encode(image::ImageFormat::Tiff), "image/tiff").await;
        })
        .await;
    }

    #[tokio::test]
    async fn tiff_source_above_attachment_limit_transcodes_to_small_png() {
        let mut bytes = encode(image::ImageFormat::Tiff);
        assert!(bytes.len() < MAX_ATTACHMENT_BYTES as usize);
        // Pad a complete TIFF, not just its magic bytes, past the direct cap.
        bytes.resize(MAX_ATTACHMENT_BYTES as usize + 1, 0);
        image::load_from_memory_with_format(&bytes, image::ImageFormat::Tiff).unwrap();
        let png = transcode_to_png("image/tiff", &bytes).unwrap();
        assert!((png.len() as u64) < MAX_ATTACHMENT_BYTES);
        image::load_from_memory_with_format(&png, image::ImageFormat::Png).unwrap();

        zeroclaw_providers::multimodal::scope_ephemeral_images(async {
            assert_transcoded("large-source.tiff", &bytes, "image/tiff").await;
        })
        .await;
    }

    #[tokio::test]
    async fn tiff_without_scope_fails_closed_without_writing() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("scan.tiff");
        tokio::fs::write(&path, encode(image::ImageFormat::Tiff))
            .await
            .unwrap();
        let tool = ReadImageTool::new(workspace_security(dir.path().to_path_buf()));
        let result = tool
            .execute(json!({"path": path.to_string_lossy()}))
            .await
            .unwrap();
        assert!(!result.success);
        assert!(result.output.attachments().is_empty());
        assert!(!dir.path().join(".zeroclaw").exists());
    }

    #[tokio::test]
    async fn tiff_succeeds_in_read_only_mode_without_scratch() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("scan.tiff");
        tokio::fs::write(&path, encode(image::ImageFormat::Tiff))
            .await
            .unwrap();
        let tool = ReadImageTool::new(Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::ReadOnly,
            workspace_dir: dir.path().to_path_buf(),
            workspace_only: true,
            ..SecurityPolicy::default()
        }));
        let result = zeroclaw_providers::multimodal::scope_ephemeral_images(
            tool.execute(json!({"path": path.to_string_lossy()})),
        )
        .await
        .unwrap();
        assert!(result.success, "{:?}", result.error);
        assert!(!dir.path().join(".zeroclaw").exists());
    }

    #[tokio::test]
    async fn execute_rejects_avif_as_not_loadable() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("photo.avif");
        let mut bytes = vec![0, 0, 0, 0x18];
        bytes.extend_from_slice(b"ftypavif");
        tokio::fs::write(&path, &bytes).await.unwrap();
        let tool = ReadImageTool::new(test_security());
        let result = tool
            .execute(json!({"path": path.to_string_lossy()}))
            .await
            .unwrap();
        assert!(!result.success);
        assert!(result.output.attachments().is_empty());
    }

    #[tokio::test]
    async fn execute_rejects_heic_as_not_loadable() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("photo.heic");
        let mut bytes = vec![0, 0, 0, 12];
        bytes.extend_from_slice(b"ftypheic");
        tokio::fs::write(&path, &bytes).await.unwrap();
        let tool = ReadImageTool::new(test_security());
        let result = tool
            .execute(json!({"path": path.to_string_lossy()}))
            .await
            .unwrap();
        assert!(!result.success);
        assert!(result.output.attachments().is_empty());
    }

    #[tokio::test]
    async fn wrapped_blocks_external_absolute_path() {
        let workspace = std::env::temp_dir().join("zeroclaw_read_image_wrap");
        let _ = std::fs::create_dir_all(&workspace);
        let tool = wrapped_tool(workspace);

        #[cfg(unix)]
        let target = "/etc/passwd";
        #[cfg(windows)]
        let target = {
            let sysroot = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".to_string());
            format!(r"{sysroot}\System32\drivers\etc\hosts")
        };

        let result = tool.execute(json!({"path": target})).await.unwrap();
        assert!(!result.success, "external path must be blocked");
        assert!(
            result
                .error
                .as_deref()
                .unwrap_or("")
                .contains("Path blocked"),
            "expected 'Path blocked' error, got: {:?}",
            result.error
        );
    }

    #[tokio::test]
    async fn wrapped_blocks_path_traversal() {
        let workspace = std::env::temp_dir().join("zeroclaw_read_image_trav");
        let _ = std::fs::create_dir_all(&workspace);
        let tool = wrapped_tool(workspace);
        let result = tool
            .execute(json!({"path": "../../../etc/passwd"}))
            .await
            .unwrap();
        assert!(!result.success, "path traversal must be blocked");
        assert!(
            result
                .error
                .as_deref()
                .unwrap_or("")
                .contains("Path blocked"),
            "expected 'Path blocked' error, got: {:?}",
            result.error
        );
    }

    #[tokio::test]
    async fn wrapped_relative_path_attaches_the_canonical_absolute_path() {
        let root = TempDir::new().unwrap();
        let workspace = root.path().join("zeroclaw-data").join("workspace");
        let images_dir = workspace.join("images");
        tokio::fs::create_dir_all(&images_dir).await.unwrap();
        let png_path = images_dir.join("one.png");
        tokio::fs::write(&png_path, MINIMAL_PNG).await.unwrap();

        let workspace_prefixed = rootless_path(&workspace).join("images").join("one.png");
        let tool = wrapped_tool(workspace);
        let result = tool
            .execute(json!({"path": workspace_prefixed.to_string_lossy()}))
            .await
            .unwrap();
        assert!(result.success, "{:?}", result.error);
        let marker_path = expected_marker_path(&png_path).await;
        assert_eq!(result.output.attachments()[0].target, marker_path);
        assert!(marker_path.starts_with('/') || marker_path.contains(":\\"));
    }
}
