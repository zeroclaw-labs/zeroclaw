use futures_util::{SinkExt, StreamExt};
use serde_json::json;
use tokio_tungstenite::tungstenite::Message;
use zeroclaw_config::schema::{Config, LocalWhisperTranscriptionProviderConfig};
use zeroclaw_providers::transcription::{build_transcription_manager, live::LiveTranscription};

#[tokio::test]
async fn pcm_stream_authenticates_and_emits_final_without_batch_transcription() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    // The production connection gate permits plaintext only for this exact loopback fixture.
    let uri = format!("ws://{}/stream", listener.local_addr().unwrap()); // nosemgrep: javascript.lang.security.detect-insecure-websocket.detect-insecure-websocket
    let server = zeroclaw_spawn::spawn!(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        use tokio_tungstenite::tungstenite::handshake::server::{
            Callback, ErrorResponse, Request, Response,
        };
        struct Authenticate;
        impl Callback for Authenticate {
            fn on_request(
                self,
                req: &Request,
                response: Response,
            ) -> std::result::Result<Response, ErrorResponse> {
                assert_eq!(req.headers()["Authorization"], "Bearer fixture");
                Ok(response)
            }
        }
        let mut socket = tokio_tungstenite::accept_hdr_async(tcp, Authenticate)
            .await
            .unwrap();
        socket
            .send(Message::Text(
                json!({"type":"ready","sampleRate":16000,"streaming":true})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
        for (id, pcm, transcript) in [
            ("u1", [0, 1, 2, 3], "First utterance"),
            ("u2", [4, 5, 6, 7], "Second utterance"),
        ] {
            loop {
                match socket.next().await.unwrap().unwrap() {
                    Message::Binary(data) => {
                        assert_eq!(data.as_ref(), &pcm);
                        break;
                    }
                    Message::Text(_) => socket
                        .send(Message::Text(json!({"type":"pong"}).to_string().into()))
                        .await
                        .unwrap(),
                    message => panic!("unexpected frame: {message:?}"),
                }
            }
            for event in [
                json!({"type":"speech_start","utteranceId":id}),
                json!({"type":"partial","utteranceId":id,"text":"unfinished"}),
                json!({"type":"final","utteranceId":id,"text":transcript}),
            ] {
                socket
                    .send(Message::Text(event.to_string().into()))
                    .await
                    .unwrap();
            }
        }
        // Dropping the call owner closes its physical connection.
        let _ = socket.next().await;
    });
    let config: Config = toml::from_str(&format!(
        r#"
        schema_version = 5
        [agents.voice]
        transcription_provider = "custom.voice"
        [providers.connections.speech]
        kind = "custom"
        stream_uri = "{uri}"
        auth = {{ mode = "api_key", api_key = "fixture" }}
        [providers.models."custom.voice"]
        capability = "asr"
        provider = "speech"
        model = "asr-1.0"
    "#
    ))
    .unwrap();
    let (stream, mut events) = LiveTranscription::connect_for_agent(&config, "voice")
        .await
        .unwrap()
        .unwrap();
    for (id, pcm, transcript) in [
        ("u1", vec![0, 1, 2, 3], "First utterance"),
        ("u2", vec![4, 5, 6, 7], "Second utterance"),
    ] {
        stream.audio.send(pcm).await.unwrap();
        let start = tokio::time::timeout(std::time::Duration::from_secs(2), events.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(start, json!({"type":"speech_start","utteranceId":id}));
        let final_event = tokio::time::timeout(std::time::Duration::from_secs(2), events.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            final_event,
            json!({"type":"final","utteranceId":id,"text":transcript})
        );
    }
    drop(stream);
    tokio::time::timeout(std::time::Duration::from_secs(2), server)
        .await
        .unwrap()
        .unwrap();
}
#[tokio::test]
async fn rejects_remote_plaintext_and_invalid_endpoints() {
    assert!(zeroclaw_config::schema::live_transcription_url_allowed(
        "wss://example.org/stream"
    ));
    for uri in [
        "ws://example.org/stream", // nosemgrep: javascript.lang.security.detect-insecure-websocket.detect-insecure-websocket
        "ws://user@127.0.0.1/stream", // nosemgrep: javascript.lang.security.detect-insecure-websocket.detect-insecure-websocket
        "ws://0.0.0.0/stream", // nosemgrep: javascript.lang.security.detect-insecure-websocket.detect-insecure-websocket
        "https://127.0.0.1/stream",
    ] {
        let result = LiveTranscription::connect(&LocalWhisperTranscriptionProviderConfig {
            stream_uri: Some(uri.into()),
            ..Default::default()
        })
        .await;
        assert_eq!(
            result.err().expect("endpoint must be rejected").to_string(),
            "live_transcription_requires_wss_or_loopback_ws",
            "{uri}"
        );
    }
}

#[tokio::test]
async fn custom_agent_without_stream_uses_minimax_compatible_batch_request() {
    use wiremock::matchers::{body_string_contains, header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/speech_to_text"))
        .and(header("Authorization", "Bearer fixture"))
        .and(body_string_contains(
            "name=\"file\"; filename=\"voice.wav\"",
        ))
        .and(body_string_contains("name=\"model\""))
        .and(body_string_contains("asr-1.0"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "text": "The batch transcript",
            "duration": 1.0
        })))
        .expect(1)
        .mount(&server)
        .await;

    let config = zeroclaw_config::migration::migrate_to_current(&format!(
        r#"
        schema_version = 4
        [transcription]
        enabled = true

        [agents.voice]
        transcription_provider = "custom.minimax"

        [providers.transcription.custom.minimax]
        uri = "{}/v1/speech_to_text"
        model = "asr-1.0"
        bearer_token = "fixture"
        "#,
        server.uri()
    ))
    .unwrap();
    let registry = config.provider_registry().unwrap();
    let selected = registry
        .resolve_asr(
            &config
                .agents
                .get("voice")
                .unwrap()
                .transcription_provider
                .as_str()
                .into(),
        )
        .unwrap();
    let mut masked = selected.selection.connection.clone();
    assert_eq!(masked.api_key(), Some("fixture"));
    masked.mask_secrets().unwrap();
    assert!(!serde_json::to_string(&masked).unwrap().contains("fixture"));
    assert!(
        LiveTranscription::connect_for_agent(&config, "voice")
            .await
            .unwrap()
            .is_none()
    );
    let manager = build_transcription_manager(
        &config,
        &config.agents.get("voice").unwrap().transcription_provider,
    )
    .unwrap();
    assert_eq!(
        manager
            .transcribe(b"sample audio", "voice.wav")
            .await
            .unwrap(),
        "The batch transcript"
    );
}
