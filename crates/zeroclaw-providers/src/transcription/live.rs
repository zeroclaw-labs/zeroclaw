//! Client for the optional live PCM transcription protocol. The backend owns
//! recognition and endpoint detection; the caller owns session authorization.
use anyhow::{Context, Result, ensure};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::{
    Message, client::IntoClientRequest, protocol::WebSocketConfig,
};

use zeroclaw_config::provider_registry::{ModelDefinition, ProviderConnection};
use zeroclaw_config::schema::LocalWhisperTranscriptionProviderConfig;

const MAX_EVENT_BYTES: usize = 256 * 1024;

pub struct LiveTranscription {
    pub audio: mpsc::Sender<Vec<u8>>,
    /// Immutable identity of this physical connection, compared with live selection.
    pub endpoint: String,
    worker: tokio::task::JoinHandle<()>,
}
impl Drop for LiveTranscription {
    fn drop(&mut self) {
        self.worker.abort();
    }
}

impl LiveTranscription {
    /// Open the selected agent's stream, or return None when it uses batch transcription.
    pub async fn connect_for_agent(
        config: &zeroclaw_config::schema::Config,
        agent_alias: &str,
    ) -> Result<Option<(Self, mpsc::Receiver<Value>)>> {
        let agent = config
            .agents
            .get(agent_alias)
            .context("live_transcription_agent_missing")?;
        let model_ref = agent.transcription_provider.trim();
        if model_ref.is_empty() {
            return Ok(None);
        }
        let registry = config.provider_registry()?;
        let selection = registry.resolve_asr(&model_ref.into())?.selection;
        if matches!(selection.model, ModelDefinition::Asr(model) if model.enabled == Some(false)) {
            return Ok(None);
        }
        let (provider, service) = match selection.connection {
            ProviderConnection::LocalWhisper(provider) => (provider, "transcription.local_whisper"),
            ProviderConnection::CustomAsr(provider) => (provider, "transcription.custom"),
            _ => return Ok(None),
        };
        let Some(uri) = provider
            .api
            .asr
            .as_ref()
            .and_then(|api| api.stream_uri.as_deref())
        else {
            return Ok(None);
        };
        Self::connect_with_service(uri, selection.connection.api_key(), service)
            .await
            .map(Some)
    }

    pub async fn connect(
        config: &LocalWhisperTranscriptionProviderConfig,
    ) -> Result<(Self, mpsc::Receiver<Value>)> {
        let uri = config
            .stream_uri
            .as_deref()
            .context("live_transcription_not_configured")?;
        Self::connect_with_service(
            uri,
            config.bearer_token.as_deref(),
            "transcription.local_whisper",
        )
        .await
    }

    async fn connect_with_service(
        uri: &str,
        bearer_token: Option<&str>,
        service_key: &str,
    ) -> Result<(Self, mpsc::Receiver<Value>)> {
        ensure!(
            zeroclaw_config::schema::live_transcription_url_allowed(uri),
            "live_transcription_requires_wss_or_loopback_ws"
        );
        ensure!(
            !zeroclaw_config::schema::websocket_requires_proxy(service_key, uri),
            "live_transcription_proxy_unsupported"
        );
        let mut request = uri
            .into_client_request()
            .map_err(|_| anyhow::Error::msg("live_transcription_invalid_url"))?;
        if let Some(token) = bearer_token.filter(|s| !s.trim().is_empty()) {
            request
                .headers_mut()
                .insert("Authorization", format!("Bearer {}", token.trim()).parse()?);
        }
        let (mut socket, _) = tokio::time::timeout(
            std::time::Duration::from_secs(15),
            tokio_tungstenite::connect_async_with_config(
                request,
                Some(
                    WebSocketConfig::default()
                        .max_message_size(Some(MAX_EVENT_BYTES))
                        .max_frame_size(Some(MAX_EVENT_BYTES)),
                ),
                false,
            ),
        )
        .await
        .context("live_transcription_connect_timeout")?
        .map_err(|_| anyhow::Error::msg("live_transcription_connect_failed"))?;
        let ready = tokio::time::timeout(std::time::Duration::from_secs(15), socket.next())
            .await
            .context("live_transcription_ready_timeout")?
            .context("live_transcription_closed")??;
        let ready: Value = serde_json::from_str(ready.to_text()?)?;
        ensure!(
            ready["type"] == "ready" && ready["sampleRate"] == 16000 && ready["streaming"] == true,
            "live_transcription_protocol_mismatch"
        );
        let (audio, mut incoming) = mpsc::channel::<Vec<u8>>(32);
        let (events, rx) = mpsc::channel(16);
        let worker = zeroclaw_spawn::spawn!(async move {
            let result = async {
                let mut heartbeat = tokio::time::interval(std::time::Duration::from_secs(20));
                loop {
                    tokio::select! {
                        audio = incoming.recv() => {
                            let Some(audio) = audio else { break; };
                            ensure!(!audio.is_empty() && audio.len() <= 8192 && audio.len() % 2 == 0,
                                "live_transcription_invalid_pcm");
                            socket.send(Message::Binary(audio.into())).await?;
                        }
                        event = socket.next() => {
                            let event = event.context("live_transcription_closed")??;
                            match event {
                                Message::Text(text) => {
                                    let value: Value = serde_json::from_str(text.as_str())?;
                                    match value["type"].as_str() {
                                        Some(kind @ ("speech_start" | "final")) => {
                                            ensure!(value["utteranceId"].as_str().is_some_and(|id| !id.is_empty() && id.len() <= 128
                                                && id.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')),
                                                "live_transcription_invalid_utterance");
                                            ensure!(kind != "final" || value["text"].is_string(), "live_transcription_missing_text");
                                            events.send(value).await.context("live_transcription_consumer_closed")?;
                                        }
                                        Some("partial" | "pong" | "interrupted") => {},
                                        Some("error") => anyhow::bail!("live_transcription_backend_failed"),
                                        _ => anyhow::bail!("live_transcription_invalid_event"),
                                    }
                                }
                                Message::Ping(_) => socket.flush().await?,
                                Message::Pong(_) => {},
                                Message::Close(_) => anyhow::bail!("live_transcription_closed"),
                                _ => anyhow::bail!("live_transcription_invalid_frame"),
                            }
                        }
                        _ = heartbeat.tick() => socket.send(Message::Text(json!({"type":"ping"}).to_string().into())).await?,
                    }
                }
                Ok::<(), anyhow::Error>(())
            }.await;
            if result.is_err() {
                let _ = events.send(json!({"type":"error"})).await;
            }
        });
        Ok((
            Self {
                audio,
                worker,
                endpoint: uri.to_string(),
            },
            rx,
        ))
    }
}
