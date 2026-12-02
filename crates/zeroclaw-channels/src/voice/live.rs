//! Live recognition for an admitted call. The transport owns admission and
//! media; the existing dispatcher owns agent turns and cancellation.

use std::time::Duration;

use anyhow::{Context, Result, ensure};
use serde_json::Value;
use tokio::sync::mpsc;
use zeroclaw_config::schema::Config;
use zeroclaw_providers::transcription::live::LiveTranscription;

/// Ordered input to the call adapter. Interrupt playback on speech onset,
/// then dispatch the final transcript through the ordinary agent turn path.
#[derive(Debug, PartialEq, Eq)]
pub enum LiveVoiceEvent {
    SpeechStarted { utterance_id: String },
    Transcript { utterance_id: String, text: String },
}

/// Owns one recognition connection. Dropping this handle ends recognition.
pub struct LiveVoiceSession {
    recognition: LiveTranscription,
    events: mpsc::Receiver<Value>,
}

impl LiveVoiceSession {
    /// Return None when the selected agent has no live recognition endpoint.
    pub async fn connect(config: &Config, agent_alias: &str) -> Result<Option<Self>> {
        Ok(LiveTranscription::connect_for_agent(config, agent_alias)
            .await?
            .map(|(recognition, events)| Self {
                recognition,
                events,
            }))
    }

    /// Borrow independent handles for sending PCM and reading events.
    pub fn split(&mut self) -> (LiveVoiceAudio<'_>, LiveVoiceEvents<'_>) {
        (
            LiveVoiceAudio(&self.recognition),
            LiveVoiceEvents(&mut self.events),
        )
    }
}

pub struct LiveVoiceAudio<'a>(&'a LiveTranscription);

impl LiveVoiceAudio<'_> {
    /// The connection's endpoint, for comparison against current configuration.
    pub fn endpoint(&self) -> &str {
        &self.0.endpoint
    }

    /// Failed enqueue is terminal: end the call rather than discard audio.
    pub async fn send_pcm(&self, pcm: Vec<u8>) -> Result<()> {
        ensure!(
            !pcm.is_empty() && pcm.len() <= 8192 && pcm.len().is_multiple_of(2),
            "live_voice_invalid_pcm"
        );
        tokio::time::timeout(Duration::from_secs(1), self.0.audio.send(pcm))
            .await
            .context("live_voice_audio_backpressure")?
            .context("live_voice_audio_closed")
    }
}

pub struct LiveVoiceEvents<'a>(&'a mut mpsc::Receiver<Value>);

impl LiveVoiceEvents<'_> {
    pub async fn next(&mut self) -> Result<LiveVoiceEvent> {
        let event = self
            .0
            .recv()
            .await
            .context("live_voice_recognition_closed")?;
        decode(event)
    }
}

fn decode(event: Value) -> Result<LiveVoiceEvent> {
    let utterance_id = || {
        event["utteranceId"]
            .as_str()
            .map(str::to_owned)
            .context("live_voice_missing_utterance_id")
    };
    match event["type"].as_str() {
        Some("speech_start") => Ok(LiveVoiceEvent::SpeechStarted {
            utterance_id: utterance_id()?,
        }),
        Some("final") => Ok(LiveVoiceEvent::Transcript {
            utterance_id: utterance_id()?,
            text: event["text"]
                .as_str()
                .context("live_voice_missing_transcript")?
                .to_owned(),
        }),
        _ => anyhow::bail!("live_voice_recognition_failed"),
    }
}
