//! Regression tests for Telegram attachment fallback behavior.

use std::sync::Arc;
use wiremock::matchers::{method, path_regex};
use wiremock::{Mock, MockServer, ResponseTemplate};
use zeroclaw::channels::telegram::TelegramChannel;
use zeroclaw::channels::{Channel, SendMessage};

fn test_channel(mock_url: &str) -> TelegramChannel {
    let peer_resolver: Arc<dyn Fn() -> Vec<String> + Send + Sync> = Arc::new(|| vec!["*".into()]);
    let mention_only = false;
    TelegramChannel::new(
        "TEST_TOKEN".into(),
        "telegram_test_alias",
        peer_resolver,
        mention_only,
    )
    .with_api_base(mock_url.to_string())
}

/// Helper: mount a mock that accepts sendMessage requests (the fallback path).
async fn mock_send_message_ok(server: &MockServer) {
    Mock::given(method("POST"))
        .and(path_regex(r"/botTEST_TOKEN/sendMessage$"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "result": {
                "message_id": 1,
                "chat": {"id": 123},
                "text": "ok"
            }
        })))
        .expect(1..)
        .mount(server)
        .await;
}

#[tokio::test]
async fn document_url_failure_falls_back_to_text_link() {
    let server = MockServer::start().await;

    // sendDocument returns 400 (simulates Telegram rejecting the URL)
    Mock::given(method("POST"))
        .and(path_regex(r"/botTEST_TOKEN/sendDocument$"))
        .respond_with(ResponseTemplate::new(400).set_body_json(serde_json::json!({
            "ok": false,
            "error_code": 400,
            "description": "Bad Request: wrong type of the web page content"
        })))
        .expect(1)
        .mount(&server)
        .await;

    // sendMessage should succeed (this is the fallback)
    mock_send_message_ok(&server).await;

    let channel = test_channel(&server.uri());
    let msg = SendMessage::new("Here is the report", "123").with_attachments(vec![
        zeroclaw_api::media::MediaAttachment {
            reference: Some(zeroclaw_api::media::AttachmentReference {
                kind: zeroclaw_api::media::AttachmentKind::Document,
                target: "https://example.com/page.html".into(),
            }),
            ..Default::default()
        },
    ]);

    // This should NOT error — it should fall back to text
    let result = channel.send(&msg).await;
    assert!(
        result.is_ok(),
        "send should succeed via text fallback, got: {result:?}"
    );
}

#[tokio::test]
async fn photo_url_failure_falls_back_to_text_link() {
    let server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path_regex(r"/botTEST_TOKEN/sendPhoto$"))
        .respond_with(ResponseTemplate::new(400).set_body_json(serde_json::json!({
            "ok": false,
            "error_code": 400,
            "description": "Bad Request: failed to get HTTP URL content"
        })))
        .expect(1)
        .mount(&server)
        .await;

    mock_send_message_ok(&server).await;

    let channel = test_channel(&server.uri());
    let msg = SendMessage::new("Check this", "456").with_attachments(vec![
        zeroclaw_api::media::MediaAttachment {
            reference: Some(zeroclaw_api::media::AttachmentReference {
                kind: zeroclaw_api::media::AttachmentKind::Image,
                target: "https://internal-server.local/screenshot.png".into(),
            }),
            ..Default::default()
        },
    ]);

    let result = channel.send(&msg).await;
    assert!(
        result.is_ok(),
        "send should succeed via text fallback, got: {result:?}"
    );
}

#[tokio::test]
async fn caption_survives_a_failed_attachment_as_text() {
    let server = MockServer::start().await;

    // sendDocument fails
    Mock::given(method("POST"))
        .and(path_regex(r"/botTEST_TOKEN/sendDocument$"))
        .respond_with(ResponseTemplate::new(400).set_body_json(serde_json::json!({
            "ok": false,
            "error_code": 400,
            "description": "Bad Request: wrong type of the web page content"
        })))
        .expect(1)
        .mount(&server)
        .await;

    // The reply text is the document's caption now, so the failed send
    // produces exactly one fallback message carrying both the link and text.
    Mock::given(method("POST"))
        .and(path_regex(r"/botTEST_TOKEN/sendMessage$"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "result": {
                "message_id": 1,
                "chat": {"id": 789},
                "text": "ok"
            }
        })))
        .expect(1)
        .mount(&server)
        .await;

    let channel = test_channel(&server.uri());
    let msg = SendMessage::new("Here is the file", "789").with_attachments(vec![
        zeroclaw_api::media::MediaAttachment {
            reference: Some(zeroclaw_api::media::AttachmentReference {
                kind: zeroclaw_api::media::AttachmentKind::Document,
                target: "https://example.com/report.html".into(),
            }),
            ..Default::default()
        },
    ]);

    let result = channel.send(&msg).await;
    assert!(result.is_ok(), "send should succeed, got: {result:?}");

    let requests = server.received_requests().await.unwrap();
    let fallback = requests
        .iter()
        .find(|request| request.url.path().ends_with("/sendMessage"))
        .map(|request| String::from_utf8_lossy(&request.body).into_owned())
        .expect("fallback message");
    assert!(
        fallback.contains("Here is the file"),
        "the caption text must survive the failed attachment; body: {fallback}"
    );
}

#[tokio::test]
async fn multiple_attachments_independent_fallback() {
    let server = MockServer::start().await;

    // sendDocument fails (for the .html attachment)
    Mock::given(method("POST"))
        .and(path_regex(r"/botTEST_TOKEN/sendDocument$"))
        .respond_with(ResponseTemplate::new(400).set_body_json(serde_json::json!({
            "ok": false,
            "error_code": 400,
            "description": "Bad Request: wrong type of the web page content"
        })))
        .expect(1)
        .mount(&server)
        .await;

    // sendPhoto also fails
    Mock::given(method("POST"))
        .and(path_regex(r"/botTEST_TOKEN/sendPhoto$"))
        .respond_with(ResponseTemplate::new(400).set_body_json(serde_json::json!({
            "ok": false,
            "error_code": 400,
            "description": "Bad Request: failed to get HTTP URL content"
        })))
        .expect(1)
        .mount(&server)
        .await;

    // The first failure falls back with the reply text, the second with its
    // bare link: two messages, and no separate text message before them.
    Mock::given(method("POST"))
        .and(path_regex(r"/botTEST_TOKEN/sendMessage$"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "result": {
                "message_id": 1,
                "chat": {"id": 100},
                "text": "ok"
            }
        })))
        .expect(2)
        .mount(&server)
        .await;

    let channel = test_channel(&server.uri());
    let msg = SendMessage::new("Files:  and", "100").with_attachments(vec![
        zeroclaw_api::media::MediaAttachment {
            reference: Some(zeroclaw_api::media::AttachmentReference {
                kind: zeroclaw_api::media::AttachmentKind::Document,
                target: "https://example.com/page.html".into(),
            }),
            ..Default::default()
        },
        zeroclaw_api::media::MediaAttachment {
            reference: Some(zeroclaw_api::media::AttachmentReference {
                kind: zeroclaw_api::media::AttachmentKind::Image,
                target: "https://internal.local/pic.png".into(),
            }),
            ..Default::default()
        },
    ]);

    let result = channel.send(&msg).await;
    assert!(
        result.is_ok(),
        "send should succeed with fallbacks for all attachments, got: {result:?}"
    );
}

#[tokio::test]
async fn successful_attachment_no_fallback() {
    let server = MockServer::start().await;

    // sendDocument succeeds
    Mock::given(method("POST"))
        .and(path_regex(r"/botTEST_TOKEN/sendDocument$"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "result": {
                "message_id": 2,
                "chat": {"id": 200},
                "document": {"file_id": "abc"}
            }
        })))
        .expect(1)
        .mount(&server)
        .await;

    // The reply text rides as the document's caption, so no sendMessage is
    // sent and no fallback is needed.
    Mock::given(method("POST"))
        .and(path_regex(r"/botTEST_TOKEN/sendMessage$"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "result": {
                "message_id": 1,
                "chat": {"id": 200},
                "text": "ok"
            }
        })))
        .expect(0)
        .mount(&server)
        .await;

    let channel = test_channel(&server.uri());
    let msg = SendMessage::new("Report attached", "200").with_attachments(vec![
        zeroclaw_api::media::MediaAttachment {
            reference: Some(zeroclaw_api::media::AttachmentReference {
                kind: zeroclaw_api::media::AttachmentKind::Document,
                target: "https://example.com/report.pdf".into(),
            }),
            ..Default::default()
        },
    ]);

    let result = channel.send(&msg).await;
    assert!(
        result.is_ok(),
        "send should succeed normally, got: {result:?}"
    );

    let requests = server.received_requests().await.unwrap();
    let document = requests
        .iter()
        .find(|request| request.url.path().ends_with("/sendDocument"))
        .map(|request| String::from_utf8_lossy(&request.body).into_owned())
        .expect("document request");
    assert!(
        document.contains("Report attached"),
        "the reply text must ride as the document caption; body: {document}"
    );
}

#[tokio::test]
async fn document_only_message_falls_back_to_text() {
    let server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path_regex(r"/botTEST_TOKEN/sendDocument$"))
        .respond_with(ResponseTemplate::new(400).set_body_json(serde_json::json!({
            "ok": false,
            "error_code": 400,
            "description": "Bad Request: failed to get HTTP URL content"
        })))
        .expect(1)
        .mount(&server)
        .await;

    // Fallback text link
    Mock::given(method("POST"))
        .and(path_regex(r"/botTEST_TOKEN/sendMessage$"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "result": {
                "message_id": 1,
                "chat": {"id": 300},
                "text": "ok"
            }
        })))
        .expect(1)
        .mount(&server)
        .await;

    let channel = test_channel(&server.uri());
    // Message is ONLY the attachment marker — no surrounding text
    let msg =
        SendMessage::new("", "300").with_attachments(vec![zeroclaw_api::media::MediaAttachment {
            reference: Some(zeroclaw_api::media::AttachmentReference {
                kind: zeroclaw_api::media::AttachmentKind::Document,
                target: "https://example.com/file.html".into(),
            }),
            ..Default::default()
        }]);

    let result = channel.send(&msg).await;
    assert!(
        result.is_ok(),
        "document-only message should fall back to text, got: {result:?}"
    );
}
