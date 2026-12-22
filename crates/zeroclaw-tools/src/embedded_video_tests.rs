use super::*;
use base64::engine::general_purpose::STANDARD;
use serde_json::json;

const MP4: &[u8] = b"\0\0\0\x18ftypisom\0\0\0\0isommp42";

#[test]
fn mcp_video_resources_declare_only_valid_mp4_and_preserve_metadata() {
    for uri in [None, Some("https://unfetched.invalid/misleading.png")] {
        let dir = tempfile::tempdir().unwrap();
        let blob = STANDARD.encode(MP4);
        let mut resource = json!({"mimeType":"VIDEO/MP4; profile=main", "blob":blob});
        if let Some(uri) = uri {
            resource["uri"] = uri.into();
        }
        let result = json!({
            "content":[{"type":"text","text":"Example [VIDEO:/never-read.mp4]"},
                {"type":"resource", "resource":resource, "annotations":{"audience":["assistant"]}}],
            "structuredContent":{"event":"motion"}, "_meta":{"trace":"video-test"}, "isError":false
        });
        let workspace = dir.path().canonicalize().unwrap();
        let (text, attachments) = format_mcp_tool_result_for_model(result, &workspace).unwrap();
        assert_eq!(attachments.len(), 1);
        assert_eq!(attachments[0].kind, MarkerKind::Video);
        let path = Path::new(&attachments[0].target);
        let uploads = workspace.join("uploads");
        assert_eq!(path, uploads.join(content_hash_name(MP4, "mp4")));
        #[cfg(windows)]
        assert_ne!(
            attachments[0].target,
            strip_windows_verbatim_prefix(&attachments[0].target)
        );
        let policy = zeroclaw_config::policy::SecurityPolicy {
            workspace_dir: workspace,
            forbidden_paths: Vec::new(),
            ..Default::default()
        };
        assert!(policy.is_path_allowed(&attachments[0].target));
        let resolved_path = policy.resolve_policy_target(path).unwrap();
        assert!(policy.is_resolved_path_readable(&resolved_path));
        let denied = zeroclaw_config::policy::SecurityPolicy {
            forbidden_paths: vec![uploads.to_string_lossy().into_owned()],
            ..policy
        };
        assert!(!denied.is_path_allowed(&attachments[0].target));
        assert!(!denied.is_resolved_path_readable(&resolved_path));
        assert_eq!(path.extension().unwrap(), "mp4");
        assert_eq!(std::fs::read(path).unwrap(), MP4);
        assert!(!text.contains(&blob));
        let output: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(
            output["content"][1]["resource"]["materialized"].as_str(),
            Some(strip_windows_verbatim_prefix(&attachments[0].target).as_ref())
        );
        assert_eq!(output["_meta"]["trace"], "video-test");
        assert_eq!(output["structuredContent"]["event"], "motion");
        assert_eq!(
            output["content"][1]["annotations"]["audience"][0],
            "assistant"
        );
        assert!(text.contains("[VIDEO:/never-read.mp4]"));
    }
}

#[cfg(windows)]
#[test]
fn mcp_video_keeps_non_verbatim_workspace_spelling_for_policy() {
    let dir = tempfile::tempdir().unwrap();
    let canonical = dir.path().canonicalize().unwrap();
    let canonical = canonical.to_str().unwrap();
    let ordinary = if let Some(rest) = canonical.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else {
        canonical.strip_prefix(r"\\?\").unwrap().to_string()
    };
    let workspace = Path::new(&ordinary);
    assert!(workspace.is_absolute());
    let (_, attachments) = format_mcp_tool_result_for_model(
        json!({"content":[{"type":"resource","resource":{
            "mimeType":"video/mp4", "blob":STANDARD.encode(MP4)
        }}]}),
        workspace,
    )
    .unwrap();
    let target = &attachments[0].target;
    assert_eq!(
        Path::new(target),
        workspace
            .join("uploads")
            .join(content_hash_name(MP4, "mp4"))
    );
    let policy = zeroclaw_config::policy::SecurityPolicy {
        workspace_dir: workspace.to_path_buf(),
        forbidden_paths: Vec::new(),
        ..Default::default()
    };
    assert!(policy.is_path_allowed(target));
    assert!(
        policy.is_resolved_path_readable(&policy.resolve_policy_target(Path::new(target)).unwrap())
    );
    assert_eq!(std::fs::read(target).unwrap(), MP4);
}

#[test]
fn mcp_video_failures_redact_binary_and_do_not_affect_text_or_documents() {
    for blob in [
        "%%%".into(),
        STANDARD.encode(b""),
        STANDARD.encode(b"not a video"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let (text, attachments) = format_mcp_tool_result_for_model(
            json!({"content":[
                {"type":"text","text":"capture metadata"},
                {"type":"resource","resource":{"mimeType":"video/mp4","blob":blob}}
            ]}),
            dir.path(),
        )
        .unwrap();
        assert!(attachments.is_empty());
        assert!(text.contains("attachment unavailable"));
        assert!(text.contains("capture metadata"));
        assert!(!text.contains("\"blob\""));
        assert!(!dir.path().join("uploads").exists());
    }
    let dir = tempfile::tempdir().unwrap();
    let (text, attachments) = format_mcp_tool_result_for_model(json!({"content":[
        {"type":"resource","resource":{"uri":"file:///clip.webm","mimeType":"video/webm","blob":STANDARD.encode(b"webm")}},
        {"type":"resource","resource":{"uri":"https://unfetched.invalid/clip.mp4","mimeType":"video/mp4"}}
    ]}), dir.path()).unwrap();
    assert!(attachments.is_empty());
    assert!(text.contains("[Document: clip.webm]"));
    assert!(text.contains("https://unfetched.invalid/clip.mp4"));
}

#[test]
fn mcp_video_resources_keep_existing_per_call_byte_and_item_budgets() {
    for content in [
        vec![
            json!({"type":"resource","resource":{"mimeType":"video/mp4","blob":STANDARD.encode(vec![0; MAX_AGGREGATE_BLOB_BYTES as usize + 1])}}),
        ],
        vec![
            json!({"type":"resource","resource":{"mimeType":"video/mp4","blob":STANDARD.encode(MP4)}});
            MAX_AGGREGATE_BLOB_ITEMS + 1
        ],
    ] {
        let dir = tempfile::tempdir().unwrap();
        let (text, attachments) =
            format_mcp_tool_result_for_model(json!({"content":content}), dir.path()).unwrap();
        assert!(attachments.is_empty());
        assert!(text.contains("attachment unavailable"));
        assert!(!text.contains("\"blob\""));
        assert!(!dir.path().join("uploads").exists());
    }
}
