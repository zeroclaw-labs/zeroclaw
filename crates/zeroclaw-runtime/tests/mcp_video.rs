#![cfg(feature = "test-util")]

#[path = "support/mcp_video.rs"]
mod mcp_video_fixture;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use mcp_video_fixture::{agent, test_policy, video_tool};
use serde_json::{Value, json};
use std::sync::atomic::{AtomicUsize, Ordering};
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{method, path},
};
use zeroclaw_config::schema::ToolResultImagePolicy;

const MP4: &[u8] = b"\0\0\0\x18ftypisom\0\0\0\0isommp42";

#[tokio::test]
async fn mcp_video_reaches_qwen_http_through_native_and_xml_agent_turns() {
    check_image_policies(None).await;
}

#[tokio::test]
async fn mixed_image_and_video_respect_image_policy_in_native_and_xml() {
    // A decodable 1x1 PNG keeps this case on the production image path.
    const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGP4z8AAAAMBAQDJ/pLvAAAAAElFTkSuQmCC";
    check_image_policies(Some(PNG)).await;
}

async fn check_image_policies(png: Option<&str>) {
    for policy in [
        ToolResultImagePolicy::Relocate,
        ToolResultImagePolicy::Omit,
        ToolResultImagePolicy::ImageUrl,
    ] {
        for prompt_mode in [true, false] {
            check_agent_turn(prompt_mode, policy, png).await;
        }
    }
}

async fn check_agent_turn(
    prompt_mode: bool,
    image_policy: ToolResultImagePolicy,
    png: Option<&str>,
) {
    let directory = tempfile::tempdir().unwrap();
    let policy = test_policy(directory.path());
    let (tool, mcp) = video_tool(policy.clone(), MP4, png).await;
    let provider_http = MockServer::start().await;
    let counter = AtomicUsize::new(0);
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(move |_: &wiremock::Request| {
            let message = if counter.fetch_add(1, Ordering::SeqCst) != 0 {
                json!({"role":"assistant","content":"People are moving through the scene."})
            } else if prompt_mode {
                json!({
                    "role":"assistant",
                    "content":r#"<tool_call>{"name":"evidence__clip","arguments":{}}</tool_call>"#
                })
            } else {
                json!({
                    "role":"assistant",
                    "content":null,
                    "tool_calls":[{
                        "id":"call-video", "type":"function",
                        "function":{"name":"evidence__clip","arguments":"{}"}
                    }]
                })
            };
            ResponseTemplate::new(200).set_body_json(json!({"choices":[{"message":message}]}))
        })
        .mount(&provider_http)
        .await;
    let options = zeroclaw_providers::ModelProviderRuntimeOptions {
        provider_api_url: Some(provider_http.uri()),
        native_tools: Some(!prompt_mode),
        tool_result_image_policy: image_policy,
        ..Default::default()
    };
    let provider =
        zeroclaw_providers::create_model_provider_with_options("qwen", Some("test-only"), &options)
            .unwrap();
    let mut agent = agent(provider, tool, policy, prompt_mode);
    let answer = agent
        .turn("Obtain the event clip and describe visible motion")
        .await
        .unwrap();
    assert!(answer.contains("People"), "{answer}");
    agent
        .turn("Continue from the textual conclusion")
        .await
        .unwrap();
    let requests = provider_http.received_requests().await.unwrap();
    assert_eq!(requests.len(), 3, "unexpected model dispatch count");
    for (index, request) in requests.iter().enumerate() {
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        let messages = body["messages"].as_array().unwrap();
        if index == 1 {
            check_tool_result(messages, prompt_mode, image_policy, png);
        } else {
            assert!(
                media_parts(messages, "video_url").is_empty(),
                "dispatch {index}: {body}"
            );
        }
    }
    let calls = mcp
        .received_requests()
        .await
        .unwrap()
        .into_iter()
        .filter(|r| {
            let body: Value = serde_json::from_slice(&r.body).unwrap();
            body["method"] == "tools/call"
        })
        .count();
    assert_eq!(calls, 1);
    let files = std::fs::read_dir(directory.path().join("uploads")).unwrap();
    assert_eq!(files.count(), 1 + usize::from(png.is_some()));
}

fn media_parts<'a>(messages: &'a [Value], kind: &str) -> Vec<(usize, &'a Value)> {
    messages
        .iter()
        .enumerate()
        .flat_map(|(index, message)| {
            message["content"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|part| part["type"] == kind)
                .map(move |part| (index, part))
        })
        .collect()
}

fn check_tool_result(
    messages: &[Value],
    prompt_mode: bool,
    policy: ToolResultImagePolicy,
    png: Option<&str>,
) {
    let videos = media_parts(messages, "video_url");
    assert_eq!(videos.len(), 1, "{policy:?}: {messages:?}");
    let (video_index, video) = videos[0];
    let user = &messages[video_index];
    assert_eq!(user["role"], "user", "{policy:?}: {user}");
    let data = video["video_url"]["url"]
        .as_str()
        .unwrap()
        .strip_prefix("data:video/mp4;base64,")
        .unwrap();
    assert_eq!(STANDARD.decode(data).unwrap(), MP4);

    let inline_image = !prompt_mode && policy == ToolResultImagePolicy::ImageUrl && png.is_some();
    let result = if prompt_mode {
        assert!(
            user["content"][0]["text"]
                .as_str()
                .unwrap()
                .starts_with("[Tool results]")
        );
        assert!(messages.iter().all(|m| m["role"] != "tool"));
        user
    } else {
        let tool = &messages[video_index - 1];
        assert_eq!(tool["role"], "tool");
        assert_eq!(tool["tool_call_id"], "call-video");
        assert_eq!(
            tool["content"].is_string(),
            !inline_image,
            "{policy:?}: {tool}"
        );
        assert!(
            tool["content"]
                .to_string()
                .contains("visual media from tool result 1 relocated")
        );
        assert_eq!(
            user["content"][0]["text"],
            "[external tool output - visual media from tool result 1]"
        );
        tool
    };
    let content = result["content"].to_string();
    assert!(content.contains("[VIDEO:/never-read.mp4]"));
    let omitted = policy == ToolResultImagePolicy::Omit && png.is_some();
    assert_eq!(
        content.matches("tool-result image omitted").count(),
        usize::from(omitted)
    );

    let images = media_parts(messages, "image_url");
    if let Some(data) = png.filter(|_| !omitted) {
        assert_eq!(images.len(), 1, "{policy:?}: {messages:?}");
        let (image_index, image) = images[0];
        assert_eq!(
            image_index,
            if inline_image {
                video_index - 1
            } else {
                video_index
            }
        );
        assert_eq!(
            image["image_url"]["url"],
            format!("data:image/png;base64,{data}")
        );
    } else {
        assert!(images.is_empty(), "{policy:?}: {images:?}");
    }
}
