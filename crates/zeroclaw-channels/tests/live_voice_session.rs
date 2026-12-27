#![cfg(feature = "ws-transport")]

use std::{
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use anyhow::Result;
use futures_util::{SinkExt, StreamExt};
use serde_json::json;
use tokio::sync::Notify;
use tokio_tungstenite::tungstenite::Message;
use zeroclaw_channels::voice::live::{LiveVoiceCall, LiveVoiceSession};
use zeroclaw_config::schema::Config;

#[tokio::test]
async fn audio_keeps_flowing_during_barge_in_and_final_waits_for_playback_stop() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("ws://{}/speech", listener.local_addr().unwrap());
        let fed = std::sync::Arc::new(Notify::new());
        let server_fed = fed.clone();
        let server = zeroclaw_spawn::spawn!(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(socket).await.unwrap();
            socket
                .send(Message::Text(
                    json!({"type":"ready","sampleRate":16000,"streaming":true})
                        .to_string()
                        .into(),
                ))
                .await
                .unwrap();
            for (pcm, event) in [
                ([1, 0], json!({"type":"speech_start","utteranceId":"u1"})),
                (
                    [2, 0],
                    json!({"type":"final","utteranceId":"u1","text":"continued speech"}),
                ),
            ] {
                loop {
                    if let Message::Binary(data) = socket.next().await.unwrap().unwrap() {
                        assert_eq!(data.as_ref(), &pcm);
                        break;
                    }
                }
                socket
                    .send(Message::Text(event.to_string().into()))
                    .await
                    .unwrap();
            }
            server_fed.notify_one();
            while matches!(socket.next().await, Some(Ok(message)) if !message.is_close()) {}
        });

        struct Call {
            stopping: Notify,
            received_more_audio: Notify,
            finalized: Notify,
            playing: AtomicBool,
            current: AtomicBool,
        }
        #[async_trait::async_trait]
        impl LiveVoiceCall for Call {
            fn is_current(&self, _: &str) -> bool {
                self.current.load(Ordering::Relaxed)
            }
            async fn interrupt(&self, id: &str) -> Result<()> {
                assert_eq!(id, "u1");
                self.stopping.notify_one();
                self.received_more_audio.notified().await;
                self.playing.store(false, Ordering::Relaxed);
                Ok(())
            }
            async fn dispatch(&self, id: &str, text: String) -> Result<()> {
                assert!(!self.playing.load(Ordering::Relaxed));
                assert_eq!((id, text.as_str()), ("u1", "continued speech"));
                self.finalized.notify_one();
                Ok(())
            }
        }
        let call = std::sync::Arc::new(Call {
            stopping: Notify::new(),
            received_more_audio: Notify::new(),
            finalized: Notify::new(),
            playing: AtomicBool::new(true),
            current: AtomicBool::new(true),
        });
        let config: Config = serde_json::from_value(json!({
            "schema_version": zeroclaw_config::migration::CURRENT_SCHEMA_VERSION,
            "transcription": {"enabled": true},
            "agents": {"voice": {"transcription_provider": "custom.voice"}},
            "providers": {
                "connections": {"speech": {"kind": "custom", "stream_uri": endpoint}},
                "models": {"custom.voice": {
                    "capability": "asr", "provider": "speech", "model": "asr-1.0"
                }}
            }
        }))
        .unwrap();
        let session = LiveVoiceSession::connect(&config, "voice")
            .await
            .unwrap()
            .unwrap();
        let audio = session.audio();
        let runner_call = call.clone();
        let runner = zeroclaw_spawn::spawn!(async move { session.run(runner_call.as_ref()).await });
        audio.send_pcm(vec![1, 0]).await.unwrap();
        call.stopping.notified().await;
        assert!(call.playing.load(Ordering::Relaxed));
        audio.send_pcm(vec![2, 0]).await.unwrap();
        fed.notified().await;
        assert!(call.playing.load(Ordering::Relaxed));
        call.received_more_audio.notify_one();
        call.finalized.notified().await;
        runner.abort();
        assert!(runner.await.unwrap_err().is_cancelled());
        server.await.unwrap();
        assert!(audio.send_pcm(vec![3, 0]).await.is_err());
    })
    .await
    .unwrap();
}
