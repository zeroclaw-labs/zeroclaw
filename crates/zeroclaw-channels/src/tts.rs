//! Channel draft-owned speech preparation, using the shared provider manager.

#[cfg(any(feature = "channel-telegram", test))]
pub(crate) use zeroclaw_providers::tts::FFMPEG_TRANSCODE_TIMEOUT;
pub(crate) use zeroclaw_providers::tts::TtsManager;
#[cfg(any(feature = "channel-telegram", test))]
pub(crate) use zeroclaw_providers::tts::transcode_to_opus;

pub(crate) mod speech;
pub(crate) use speech::SpeechJob;
