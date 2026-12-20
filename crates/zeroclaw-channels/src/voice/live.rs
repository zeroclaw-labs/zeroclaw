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
enum LiveVoiceEvent {
    SpeechStarted { utterance_id: String },
    Transcript { utterance_id: String, text: String },
}

/// Operations supplied by an admitted transport. Cancellation targets the
/// existing agent dispatcher; playback stops at the transport that owns it.
#[async_trait::async_trait]
pub trait LiveVoiceCall: Send + Sync {
    /// Check current call admission and speech provider selection.
    fn is_current(&self, endpoint: &str) -> bool;
    /// Stop playback and dispatch the scoped interruption before returning.
    async fn interrupt(&self, utterance_id: &str) -> Result<()>;
    /// Enqueue a finalized utterance without waiting for its agent reply.
    async fn dispatch(&self, utterance_id: &str, text: String) -> Result<()>;
}

/// Owns one recognition connection. Dropping it ends recognition.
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

    pub fn endpoint(&self) -> &str {
        &self.recognition.endpoint
    }

    /// Media ingestion can continue concurrently with playback and dispatch.
    pub fn audio(&self) -> LiveVoiceAudio {
        LiveVoiceAudio(self.recognition.audio.clone())
    }

    /// Handle events in wire order so interruption and its receipt precede
    /// the next finalized utterance. The owner cancels this future on hangup
    /// and ends the call if it returns an error.
    pub async fn run(mut self, call: &impl LiveVoiceCall) -> Result<()> {
        loop {
            let event = self
                .events
                .recv()
                .await
                .context("live_voice_recognition_closed")?;
            ensure!(
                call.is_current(self.endpoint()),
                "live_voice_call_no_longer_current"
            );
            match decode(event)? {
                LiveVoiceEvent::SpeechStarted { utterance_id } => {
                    call.interrupt(&utterance_id).await?
                }
                LiveVoiceEvent::Transcript { utterance_id, text } => {
                    call.dispatch(&utterance_id, text).await?
                }
            }
        }
    }
}

#[derive(Clone)]
pub struct LiveVoiceAudio(mpsc::Sender<Vec<u8>>);

impl LiveVoiceAudio {
    /// Failed enqueue is terminal: end the call rather than discard audio.
    pub async fn send_pcm(&self, pcm: Vec<u8>) -> Result<()> {
        ensure!(
            !pcm.is_empty() && pcm.len() <= 8192 && pcm.len().is_multiple_of(2),
            "live_voice_invalid_pcm"
        );
        tokio::time::timeout(Duration::from_secs(1), self.0.send(pcm))
            .await
            .context("live_voice_audio_backpressure")?
            .context("live_voice_audio_closed")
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

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn full_audio_queue_reports_backpressure_after_one_second() {
        let (tx, mut rx) = mpsc::channel(1);
        let audio = LiveVoiceAudio(tx);
        audio.send_pcm(vec![1, 0]).await.unwrap();

        let start = tokio::time::Instant::now();
        let error = tokio::time::timeout(Duration::from_secs(2), audio.send_pcm(vec![2, 0]))
            .await
            .expect("a stalled receiver must not block the adapter indefinitely")
            .unwrap_err();
        assert_eq!(error.to_string(), "live_voice_audio_backpressure");
        assert_eq!(start.elapsed(), Duration::from_secs(1));
        assert_eq!(rx.try_recv().unwrap(), vec![1, 0]);
        assert!(rx.try_recv().is_err());
    }
}
