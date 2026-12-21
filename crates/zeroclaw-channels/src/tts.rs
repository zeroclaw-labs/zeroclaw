//! Telegram draft-owned speech preparation, using the shared provider manager.

pub(crate) use zeroclaw_providers::tts::{FFMPEG_TRANSCODE_TIMEOUT, TtsManager, transcode_to_opus};

pub(crate) mod speech;
pub(crate) use speech::SpeechJob;
