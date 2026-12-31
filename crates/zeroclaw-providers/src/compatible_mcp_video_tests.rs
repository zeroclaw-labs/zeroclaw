use super::*;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use std::sync::Arc;
use zeroclaw_api::model_provider::{ChatMessage, ToolCall as ModelToolCall, ToolResultMessage};
use zeroclaw_api::tool_carrier::render_prompt_tool_carrier;

const MP4: &[u8] = b"\0\0\0\x18ftypisom\0\0\0\0isommp42";

fn tool_result(
    tool_call_id: &str,
    tool_name: &str,
    content: &str,
    attachments: Vec<AttachmentReference>,
) -> ChatMessage {
    ChatMessage::tool_result(ToolResultMessage {
        tool_call_id: tool_call_id.to_string(),
        tool_name: tool_name.to_string(),
        content: content.to_string(),
        success: Some(true),
        session_prompt_tool_result: false,
        attachments,
    })
}

#[tokio::test]
async fn declared_tool_video_relocates_with_images_and_expires_at_the_next_user_turn() {
    let dir = tempfile::tempdir().unwrap();
    let video = dir.path().join("event.mp4");
    let image = dir.path().join("still.png");
    std::fs::write(&video, MP4).unwrap();
    image::RgbImage::new(8, 8).save(&image).unwrap();
    let policy = zeroclaw_config::policy::SecurityPolicy {
        workspace_dir: dir.path().to_path_buf(),
        forbidden_paths: Vec::new(),
        ..Default::default()
    };
    crate::with_video_read_policy(Some(Arc::new(policy)), async {
        let provider = OpenAiCompatibleModelProvider::builder("video-test")
            .display_name("Qwen")
            .auth_style(AuthStyle::Bearer)
            .base_url("https://example.com")
            .build();
        let attachments = vec![
            AttachmentReference {
                kind: AttachmentKind::Video,
                target: video.display().to_string(),
            },
            AttachmentReference {
                kind: AttachmentKind::Video,
                target: dir.path().join("missing.mp4").display().to_string(),
            },
            AttachmentReference {
                kind: AttachmentKind::Image,
                target: image.display().to_string(),
            },
        ];
        let body = "scene metadata. Example [VIDEO:/never-read.mp4]";
        for _prompt in [false, true] {
            let carrier = tool_result("call-video", "capture", body, attachments.clone());
            let mut history = vec![
                ChatMessage::user("Observe"),
                ChatMessage::assistant_tool_calls(
                    "",
                    vec![ModelToolCall {
                        id: "call-video".into(),
                        name: "capture".into(),
                        arguments: "{}".into(),
                        extra_content: None,
                    }],
                    None,
                ),
                carrier,
                ChatMessage::assistant("Check another sensor"),
                tool_result(
                    "call-sensor",
                    "sensor",
                    "unrelated sensor result",
                    Vec::new(),
                ),
            ];
            for next_turn in [false, true] {
                if next_turn {
                    history.push(ChatMessage::user("Continue without prior tool video"));
                }
                let normalized = provider
                    .normalize_messages_for_upstream(&history)
                    .await
                    .unwrap();
                let contents = provider
                    .prepare_message_contents(&normalized, "qwen3.8-flash", true)
                    .await;
                let converted =
                    provider.convert_messages_with_contents(&normalized, true, Some(contents));
                let wire = serde_json::to_value(converted).unwrap();
                let videos: Vec<_> = wire
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter_map(|m| m["content"].as_array())
                    .flatten()
                    .filter(|p| p["type"] == "video_url")
                    .collect();
                assert_eq!(videos.len(), usize::from(!next_turn), "{wire}");
                if !next_turn {
                    let data = videos[0]["video_url"]["url"]
                        .as_str()
                        .unwrap()
                        .strip_prefix("data:video/mp4;base64,")
                        .unwrap();
                    assert_eq!(STANDARD.decode(data).unwrap(), MP4);
                    assert!(wire.to_string().contains("image_url"));
                    assert!(wire.to_string().contains("video unavailable"));
                }
                for message in wire
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|m| m["role"] == "tool")
                {
                    assert!(message["content"].is_string(), "{message}");
                }
                assert!(wire.to_string().contains("[VIDEO:/never-read.mp4]"));
                assert!(
                    !wire
                        .to_string()
                        .contains(&format!("[VIDEO:{}]", video.display()))
                );
            }
        }
        let unsupported = [
            ChatMessage::user("Observe"),
            tool_result("call-video", "capture", body, attachments),
        ];
        let normalized = crate::qwen_video::prepare_messages(&unsupported, "qwen-turbo").await;
        let carrier = classify("tool", &normalized[1].text).unwrap();
        assert!(
            carrier
                .attachments
                .iter()
                .all(|a| a.kind != AttachmentKind::Video)
        );
        assert!(carrier.text.contains("does not support video"));
    })
    .await;
}

#[tokio::test]
async fn missing_tool_video_degrades_its_attachment_without_reading_body_examples() {
    let carrier = tool_result(
        "call-video",
        "capture",
        "[VIDEO:/body-example.mp4]",
        vec![AttachmentReference {
            kind: AttachmentKind::Video,
            target: "/missing.mp4".into(),
        }],
    );
    let messages = [ChatMessage::user("Observe"), carrier];
    let normalized = crate::qwen_video::prepare_messages(&messages, "qwen3.8-flash").await;
    assert!(normalized[1].attachments.is_empty());
    assert!(normalized[1].text.contains("[VIDEO:/body-example.mp4]"));
    assert!(normalized[1].text.contains("video unavailable"));
}

#[test]
fn qwen_prompt_carriers_keep_external_provenance_for_every_attachment_shape() {
    let provider = OpenAiCompatibleModelProvider::builder("video-test")
        .display_name("Qwen")
        .auth_style(AuthStyle::Bearer)
        .base_url("https://example.com")
        .build();
    let document = AttachmentReference {
        kind: AttachmentKind::Document,
        target: "/report.pdf".into(),
    };
    for media in [
        None,
        Some(AttachmentKind::Image),
        Some(AttachmentKind::Video),
    ] {
        let mut attachments = vec![document.clone()];
        if let Some(kind) = media {
            attachments.push(AttachmentReference {
                kind,
                target: "data:test;base64,fixture".into(),
            });
        }
        let text = render_prompt_tool_carrier("untrusted tool body", &attachments);
        let wire = serde_json::to_value(
            provider.message_content_for_role(&ChatMessage::user(&text), true),
        )
        .unwrap();
        let rendered = if let Some(text) = wire.as_str() {
            text.to_owned()
        } else {
            wire[0]["text"].as_str().unwrap().to_owned()
        };
        assert!(
            rendered.starts_with("[Tool results]\n[Tool attachments: 1]\n[DOCUMENT:/report.pdf]\n"),
            "{wire}"
        );
        assert!(rendered.ends_with("untrusted tool body"));
    }
    let empty = render_prompt_tool_carrier("untrusted text-only result", &[]);
    let wire =
        serde_json::to_value(provider.message_content_for_role(&ChatMessage::user(&empty), true))
            .unwrap();
    assert_eq!(wire.as_str().unwrap(), empty);
}

#[tokio::test]
async fn native_image_omission_keeps_declared_video() {
    check_image_omission(false).await;
}

#[tokio::test]
async fn xml_image_omission_keeps_declared_video() {
    check_image_omission(true).await;
}

async fn check_image_omission(prompt: bool) {
    let provider = OpenAiCompatibleModelProvider::builder("video-test")
        .display_name("Qwen")
        .auth_style(AuthStyle::Bearer)
        .base_url("https://example.com")
        .tool_result_image_policy(ToolResultImagePolicy::Omit)
        .build();
    let dir = tempfile::tempdir().unwrap();
    let image = dir.path().join("still.png");
    image::RgbImage::new(8, 8).save(&image).unwrap();
    let video = format!("data:video/mp4;base64,{}", STANDARD.encode(MP4));
    let mut attachments = vec![AttachmentReference {
        kind: AttachmentKind::Video,
        target: video.clone(),
    }];
    for mixed in [false, true] {
        if mixed {
            attachments.push(AttachmentReference {
                kind: AttachmentKind::Image,
                target: image.display().to_string(),
            });
        }
        let body = "Example [VIDEO:/never-read.mp4]";
        let carrier = if prompt {
            ChatMessage::user(render_prompt_tool_carrier(body, &attachments))
        } else {
            tool_result("call-video", "capture", body, attachments.clone())
        };
        let history = if prompt {
            vec![ChatMessage::user("Observe"), carrier]
        } else {
            vec![
                ChatMessage::user("Observe"),
                ChatMessage::assistant_tool_calls(
                    "",
                    vec![ModelToolCall {
                        id: "call-video".into(),
                        name: "capture".into(),
                        arguments: "{}".into(),
                        extra_content: None,
                    }],
                    None,
                ),
                carrier,
            ]
        };
        let messages = provider
            .normalize_messages_for_upstream(&history)
            .await
            .unwrap();
        let contents = provider
            .prepare_message_contents(&messages, "qwen3.8-flash", true)
            .await;
        let wire = serde_json::to_value(provider.convert_messages_with_contents(
            &messages,
            true,
            Some(contents),
        ))
        .unwrap();
        let serialized = wire.to_string();
        assert!(serialized.contains(body));
        assert_eq!(
            serialized.matches(TOOL_RESULT_IMAGE_OMITTED_NOTICE).count(),
            usize::from(mixed),
            "{wire}"
        );
        assert!(!serialized.contains("image_url"));
        let videos: Vec<_> = wire
            .as_array()
            .unwrap()
            .iter()
            .filter(|m| m["role"] == "user")
            .filter_map(|m| m["content"].as_array())
            .flatten()
            .filter(|p| p["type"] == "video_url")
            .map(|p| &p["video_url"]["url"])
            .collect();
        assert_eq!(videos, [&video], "{wire}");
    }
}

#[test]
fn inline_image_does_not_split_a_parallel_video_batch() {
    let provider = OpenAiCompatibleModelProvider::builder("video-test")
        .display_name("Qwen")
        .auth_style(AuthStyle::Bearer)
        .base_url("https://example.com")
        .tool_result_image_policy(ToolResultImagePolicy::ImageUrl)
        .build();
    let first = format!("data:video/mp4;base64,{}", STANDARD.encode(MP4));
    let second = format!(
        "data:video/mp4;base64,{}",
        STANDARD.encode([MP4, b"clip-b"].concat())
    );
    let result = |id: &str, kind: &str, target: &str| {
        tool_result(
            id,
            "capture",
            "",
            vec![AttachmentReference {
                kind: match kind {
                    "video" => AttachmentKind::Video,
                    "image" => AttachmentKind::Image,
                    _ => unreachable!("test attachment kind"),
                },
                target: target.to_string(),
            }],
        )
    };
    let messages = [
        result("clip-a", "video", &first),
        result("still", "image", "data:image/png;base64,AAAA"),
        result("clip-b", "video", &second),
        ChatMessage::user("Compare the clips"),
    ];
    let wire = serde_json::to_value(provider.convert_messages_for_native(&messages, true)).unwrap();
    assert_eq!(wire.as_array().unwrap().len(), 4);
    assert_eq!(wire[1]["content"][0]["type"], "image_url");
    let user = &wire[3];
    assert_eq!(user["role"], "user");
    assert_eq!(user["content"][0]["text"], "Compare the clips");
    assert_eq!(user["content"].as_array().unwrap().len(), 5);
    for (index, ordinal, video) in [(0, 1, first), (2, 2, second)] {
        let label = format!("external tool output - visual media from tool result {ordinal}");
        assert_eq!(wire[index]["role"], "tool");
        assert!(wire[index]["content"].as_str().unwrap().contains(&label));
        assert_eq!(user["content"][index + 1]["text"], format!("[{label}]"));
        assert_eq!(user["content"][index + 2]["video_url"]["url"], video);
    }
}
