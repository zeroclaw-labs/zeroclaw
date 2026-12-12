//! Bounded voice-note audio inspection and native AAC-LC/M4A preparation.
//!
//! SimpleX mobile clients expect a finalized M4A (progressive MP4 with complete
//! duration and sample-index boxes) carrying AAC-LC. This module accepts every
//! container format currently exposed by ZeroClaw's TTS providers, decodes it
//! to interleaved PCM with Symphonia, encodes one continuous AAC-LC stream with
//! `oxideav-aac`, and muxes a fast-start audio-only M4A with Muxide. No external
//! process or native codec library is used.
//!
//! # Dependencies
//!
//! Add these to `crates/zeroclaw-channels/Cargo.toml` when wiring the module:
//!
//! ```toml
//! symphonia = { version = "0.6.1", default-features = false, features = [
//!   "aac",
//!   "flac",
//!   "id3v2",
//!   "isomp4",
//!   "mkv",
//!   "mp3",
//!   "ogg",
//!   "pcm",
//!   "vorbis",
//!   "wav",
//! ] }
//! symphonia-opus = "=0.1.3"
//! oxideav-aac = "=0.1.7"
//! muxide = { version = "=0.5.0", default-features = false }
//! rubato = { version = "=5.1.0", default-features = false, features = ["fft_resampler"], optional = true }
//! ```
//!
//! Add `dep:rubato` to the existing `simplex-native-call` feature. `anyhow` is
//! already a direct dependency of `zeroclaw-channels`.
//!
//! The codec choice was reviewed against the reusable pure-Rust candidates:
//!
//! | Crate | License | Result |
//! |---|---|---|
//! | `oxideav-aac` 0.1.7 | MIT | Selected. Pure Rust, AAC-LC encoder, compatible MSRV, permissive license. |
//! | `muxide` 0.5.0 | MIT OR Apache-2.0 | Selected. Pure Rust, finalized audio-only MP4 output. |
//! | `symphonia` 0.6.1 | MPL-2.0 | Selected decoder/demuxer. MPL is compatible as a dependency; modifications to its files retain MPL terms. |
//! | `symphonia-opus` 0.1.3 | MPL-2.0 | Selected pure-Rust Ogg/WebM Opus decoder. Same file-level MPL obligation. |
//! | `rubato` 5.1.0 | MIT OR Apache-2.0 | Selected pure-Rust FFT resampler for 48 kHz native-call playback. |
//! | `ferrite-aac` 0.4.0 | FDK-AAC | Rejected: no patent grant, custom notice obligations, narrower 44.1/48 kHz scope, and Rust 1.99.1 exceeds this workspace's 1.96.0 MSRV. |
//! | `raash` | LGPL-2.1 | Rejected: stale C-to-Rust port with unsuitable copy-left obligations. |
//!
//! The encoder is currently a young `0.1.x` dependency. Pin the exact version
//! until its public API and SimpleX Android interoperability have been covered
//! by the channel's end-to-end tests. That integration test is a release gate,
//! not an implementation blocker: this module produces the required format.
//!
//! # API
//!
//! [`inspect_audio`] decodes only enough information to count playable frames
//! and stop at the duration bound. [`encode_voice_note`] performs the complete
//! provider-format -> AAC-LC -> finalized M4A pipeline and verifies the result.
//! `decode_playback` (with `simplex-native-call`) decodes and downmixes provider audio to bounded mono
//! 48 kHz PCM for the native call audio graph.
//! These functions are synchronous and CPU-bound, so an async caller should run
//! them in `tokio::task::spawn_blocking`.
//!
//! [`ProviderAudioFormat::from_output_format`] maps the values returned by
//! [`zeroclaw_providers::tts::TtsProvider::output_format`]. Raw `pcm` defaults to the
//! OpenAI-compatible 24 kHz mono signed-16 little-endian layout, while `ulaw`
//! and `audio/basic` default to 8 kHz mono G.711. Callers must use
//! [`ProviderAudioFormat::Pcm16Le`] or [`ProviderAudioFormat::Ulaw`] directly
//! when a provider documents different parameters.

use anyhow::{Context, Result, bail, ensure};
use muxide::api::{AacProfile, AudioCodec, MuxerBuilder};
use oxideav_aac::encoder::{EncoderConfig, StreamEncoder};
#[cfg(feature = "simplex-native-call")]
use rubato::{Fft, FixedSync, Resampler, audioadapter_buffers::owned::InterleavedOwned};
use std::{borrow::Cow, io::Cursor, mem::size_of, time::Duration};
use symphonia::{
    core::{
        audio::GenericAudioBufferRef,
        codecs::{
            audio::{AudioCodecParameters, well_known},
            registry::CodecRegistry,
        },
        common::Tier,
        formats::{
            FormatOptions, TrackType,
            probe::{Hint, Probe},
        },
        io::MediaSourceStream,
        meta::MetadataOptions,
    },
    default as symphonia_default,
};
use symphonia_opus::OpusDecoder;

/// The existing SimpleX voice-note transfer bound.
pub(crate) const MAX_VOICE_NOTE_BYTES: usize = 5 * 1024 * 1024;

const DEFAULT_MAX_DURATION: Duration = Duration::from_secs(10 * 60);
const DEFAULT_MAX_DECODED_BYTES: usize = 128 * 1024 * 1024;
const AAC_FRAME_SAMPLES: u32 = 1024;
const AAC_BITRATE_BPS: u32 = 64_000;
#[cfg(feature = "simplex-native-call")]
const PLAYBACK_SAMPLE_RATE: u32 = 48_000;
#[cfg(feature = "simplex-native-call")]
const PLAYBACK_MAX_SECONDS: u64 = 180;
#[cfg(feature = "simplex-native-call")]
const PLAYBACK_MAX_INPUT_BYTES: usize = 72 * 1024 * 1024;
#[cfg(feature = "simplex-native-call")]
const PLAYBACK_MAX_SAMPLES: usize = 8_640_000;

/// The complete provider formats currently exposed by ZeroClaw's TTS layer.
///
/// `Ogg` also accepts Vorbis. `Opus` and `M4a` are provider output-format
/// names, not necessarily uniquely identifiable file formats, so Symphonia
/// probes the supplied bytes and determines the actual codec.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ProviderAudioFormat {
    Wav,
    Mp3,
    Ogg,
    Opus,
    Flac,
    Aac,
    M4a,
    Webm,
    /// Headerless signed 16-bit little-endian PCM.
    Pcm16Le {
        sample_rate: u32,
        channels: u16,
    },
    /// Headerless 8-bit G.711 mu-law.
    Ulaw {
        sample_rate: u32,
        channels: u16,
    },
}

impl ProviderAudioFormat {
    /// Map a `TtsProvider::output_format()` value to a probeable format.
    ///
    /// Raw provider formats use their documented OpenAI-compatible defaults.
    /// Use the explicit raw enum variants when a provider documents a
    /// different sample rate or channel count.
    pub(crate) fn from_output_format(format: &str) -> Result<Self> {
        let normalized = format.trim().to_ascii_lowercase();
        let parsed = match normalized.as_str() {
            "wav" | "wave" | "audio/wav" => Self::Wav,
            "mp3" | "mpeg" | "audio/mpeg" => Self::Mp3,
            "ogg" | "oga" | "vorbis" | "audio/ogg" => Self::Ogg,
            "opus" | "audio/opus" => Self::Opus,
            "flac" | "audio/flac" => Self::Flac,
            "aac" | "adts" | "audio/aac" => Self::Aac,
            "m4a" | "mp4" | "ipod" | "audio/mp4" => Self::M4a,
            "webm" | "mkv" | "video/webm" | "audio/webm" => Self::Webm,
            "pcm" | "raw" => Self::Pcm16Le {
                sample_rate: 24_000,
                channels: 1,
            },
            "ulaw" | "mu-law" | "audio/basic" => Self::Ulaw {
                sample_rate: 8_000,
                channels: 1,
            },
            _ => bail!("simplex_voice_audio_format_unsupported"),
        };
        Ok(parsed)
    }

    fn hint_extension(self) -> &'static str {
        match self {
            Self::Wav | Self::Pcm16Le { .. } | Self::Ulaw { .. } => "wav",
            Self::Mp3 => "mp3",
            Self::Ogg | Self::Opus => "ogg",
            Self::Flac => "flac",
            Self::Aac => "aac",
            Self::M4a => "m4a",
            Self::Webm => "webm",
        }
    }
}

/// Limits applied before and during decode, plus the final transfer limit.
#[derive(Clone, Copy, Debug)]
pub(crate) struct VoiceNoteLimits {
    /// Maximum total bytes accepted across all provider parts.
    pub max_input_bytes: usize,
    /// Maximum finalized M4A size.
    pub max_output_bytes: usize,
    /// Maximum decoded `i16` storage (two bytes per sample).
    pub max_decoded_bytes: usize,
    /// Maximum playable duration. The bound is inclusive.
    pub max_duration: Duration,
}

impl Default for VoiceNoteLimits {
    fn default() -> Self {
        Self {
            max_input_bytes: MAX_VOICE_NOTE_BYTES,
            max_output_bytes: MAX_VOICE_NOTE_BYTES,
            max_decoded_bytes: DEFAULT_MAX_DECODED_BYTES,
            max_duration: DEFAULT_MAX_DURATION,
        }
    }
}

impl VoiceNoteLimits {
    fn validate(self) -> Result<Self> {
        ensure!(
            self.max_input_bytes > 0
                && self.max_output_bytes > 0
                && self.max_decoded_bytes > 0
                && !self.max_duration.is_zero(),
            "simplex_voice_audio_limit_invalid"
        );
        Ok(self)
    }
}

/// The actual codec identified by Symphonia.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum DetectedAudioCodec {
    AacLc,
    AacOther,
    Opus,
    Vorbis,
    Mp3,
    Flac,
    Pcm,
    Other,
}

/// Metadata established by a bounded decode.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct AudioInfo {
    pub sample_rate: u32,
    pub channels: u16,
    pub frames: u64,
    pub codec: DetectedAudioCodec,
}

impl AudioInfo {
    /// Exact duration rounded down to the nearest nanosecond.
    pub(crate) fn duration(self) -> Duration {
        let nanos = (u128::from(self.frames) * 1_000_000_000) / u128::from(self.sample_rate.max(1));
        Duration::from_nanos(nanos.min(u128::from(u64::MAX)) as u64)
    }

    /// SimpleX's voice-message duration is an unsigned whole-second field.
    pub(crate) fn duration_ceil_secs(self) -> u64 {
        let rate = u64::from(self.sample_rate.max(1));
        self.frames.saturating_add(rate - 1) / rate
    }
}

/// A finalized, validated AAC-LC M4A ready for the SimpleX CLI upload.
#[derive(Debug)]
pub(crate) struct EncodedVoiceNote {
    pub m4a: Vec<u8>,
    /// Duration reported by the finalized container.
    pub audio: AudioInfo,
}

impl EncodedVoiceNote {
    pub(crate) fn message_duration_secs(&self) -> u64 {
        self.audio.duration_ceil_secs()
    }
}

struct SymphoniaContext {
    codecs: CodecRegistry,
    probe: Probe,
}

impl SymphoniaContext {
    fn new() -> Self {
        let mut codecs = CodecRegistry::new();
        symphonia_default::register_enabled_codecs(&mut codecs);
        // Register below the standard tier so a future first-party Symphonia
        // Opus decoder supersedes this dependency without code changes.
        codecs.register_audio_decoder_at_tier::<OpusDecoder>(Tier::Fallback);

        let mut probe = Probe::new();
        symphonia_default::register_enabled_formats(&mut probe);
        Self { codecs, probe }
    }
}

struct DecodedPart {
    info: AudioInfo,
}

/// Inspect duration and stream properties without materializing decoded PCM.
///
/// Decoding stops as soon as the cumulative playable duration exceeds
/// `limits.max_duration`, so compressed inputs cannot force an unbounded
/// amount of audio work.
pub(crate) fn inspect_audio(
    bytes: &[u8],
    format: ProviderAudioFormat,
    limits: VoiceNoteLimits,
) -> Result<AudioInfo> {
    let limits = limits.validate()?;
    let context = SymphoniaContext::new();
    let mut no_pcm = Vec::new();
    decode_part(bytes, format, &context, limits, 0, &mut no_pcm, false).map(|part| part.info)
}

/// Decode provider audio into mono, 48 kHz signed PCM for native call playback.
///
/// Input is capped at 72 MiB and 180 seconds of playable audio. Mono samples
/// pass through by level; stereo samples are averaged with equal channel
/// weight. A deterministic fixed-ratio FFT resampler converts other rates to
/// 48 kHz and trims its own filter delay, so the returned stream starts and
/// ends at the provider clip boundaries.
#[cfg(feature = "simplex-native-call")]
pub(crate) fn decode_playback(bytes: Vec<u8>, format: ProviderAudioFormat) -> Result<Vec<i16>> {
    let limits = VoiceNoteLimits {
        max_input_bytes: PLAYBACK_MAX_INPUT_BYTES,
        max_output_bytes: PLAYBACK_MAX_INPUT_BYTES,
        max_decoded_bytes: DEFAULT_MAX_DECODED_BYTES,
        max_duration: Duration::from_secs(PLAYBACK_MAX_SECONDS),
    };
    let context = SymphoniaContext::new();
    let mut pcm = Vec::new();
    let info = decode_part(&bytes, format, &context, limits, 0, &mut pcm, true)?.info;
    drop(bytes);

    let mono = downmix_mono(&pcm, info.channels)?;
    drop(pcm);
    ensure!(
        u64::try_from(mono.len()).context("simplex_playback_audio_duration_limit")? == info.frames,
        "simplex_playback_audio_invalid"
    );
    ensure!(
        !duration_exceeds(info.frames, info.sample_rate, limits.max_duration),
        "simplex_playback_audio_duration_limit"
    );

    if info.sample_rate == PLAYBACK_SAMPLE_RATE {
        let mut output: Vec<i16> = mono.into_iter().map(float_to_i16).collect();
        output.truncate(PLAYBACK_MAX_SAMPLES);
        ensure!(!output.is_empty(), "simplex_playback_audio_invalid");
        return Ok(output);
    }

    let input_rate =
        usize::try_from(info.sample_rate).context("simplex_playback_audio_unsupported")?;
    let input_len = mono.len();
    let input = InterleavedOwned::new_from(mono, 1, input_len)
        .context("simplex_playback_audio_resample")?;
    let mut resampler = Fft::<f32>::new(
        input_rate,
        PLAYBACK_SAMPLE_RATE as usize,
        1024,
        1,
        FixedSync::Both,
    )
    .context("simplex_playback_audio_resample")?;
    let output = resampler
        .process_all(&input, input_len, None)
        .context("simplex_playback_audio_resample")?
        .take_data();
    ensure!(
        output.len() <= PLAYBACK_MAX_SAMPLES.saturating_add(64),
        "simplex_playback_audio_duration_limit"
    );
    let mut output: Vec<i16> = output.into_iter().map(float_to_i16).collect();
    output.truncate(PLAYBACK_MAX_SAMPLES);
    ensure!(!output.is_empty(), "simplex_playback_audio_invalid");
    Ok(output)
}

/// Decode ordered provider audio parts, encode one AAC-LC stream, and return a
/// finalized M4A.
///
/// Every part must use the same sample rate and channel count. Mono and stereo
/// provider outputs are supported directly. The module deliberately does not
/// resample or downmix: silently inventing audio policy is worse than returning
/// a stable incompatibility error. Current ZeroClaw bundled TTS providers
/// produce one of the supported rates and one or two channels.
pub(crate) fn encode_voice_note(
    parts: &[Vec<u8>],
    format: ProviderAudioFormat,
    limits: VoiceNoteLimits,
) -> Result<EncodedVoiceNote> {
    let limits = limits.validate()?;
    ensure!(!parts.is_empty(), "simplex_voice_audio_missing");
    let total_input = parts.iter().try_fold(0usize, |total, part| {
        total
            .checked_add(part.len())
            .context("simplex_voice_audio_bytes_limit")
    })?;
    ensure!(
        total_input <= limits.max_input_bytes,
        "simplex_voice_audio_bytes_limit"
    );

    let context = SymphoniaContext::new();
    let mut pcm = Vec::new();
    let mut sample_rate = None;
    let mut channels = None;
    let mut frames = 0u64;

    for part in parts {
        let decoded = decode_part(part, format, &context, limits, frames, &mut pcm, true)?;
        if let Some(expected_rate) = sample_rate {
            ensure!(
                decoded.info.sample_rate == expected_rate
                    && Some(decoded.info.channels) == channels,
                "simplex_voice_audio_format_mismatch"
            );
        } else {
            sample_rate = Some(decoded.info.sample_rate);
            channels = Some(decoded.info.channels);
        }
        frames = frames
            .checked_add(decoded.info.frames)
            .context("simplex_voice_audio_duration_limit")?;
    }

    let sample_rate = sample_rate.context("simplex_voice_audio_invalid")?;
    let channels = channels.context("simplex_voice_audio_invalid")?;
    ensure!(
        matches!(channels, 1 | 2),
        "simplex_voice_audio_channels_unsupported"
    );
    ensure!(!pcm.is_empty(), "simplex_voice_audio_invalid");

    let adts = StreamEncoder::new(EncoderConfig {
        sample_rate,
        channels: channels as u8,
        bitrate: AAC_BITRATE_BPS,
    })
    .map_err(|error| anyhow::Error::msg(format!("simplex_voice_aac_config: {error}")))?
    .encode_all(&pcm)
    .map_err(|error| anyhow::Error::msg(format!("simplex_voice_aac_encode: {error}")))?;

    let (m4a, encoded_frames) = mux_finalized_m4a(&adts, sample_rate, channels)?;
    ensure!(
        m4a.len() <= limits.max_output_bytes,
        "simplex_voice_audio_output_limit"
    );

    let output_limits = VoiceNoteLimits {
        max_input_bytes: limits.max_output_bytes,
        max_output_bytes: limits.max_output_bytes,
        max_decoded_bytes: limits.max_decoded_bytes,
        // AAC priming and the final overlap-flush frame may extend the
        // container by at most a few milliseconds.
        max_duration: limits.max_duration.saturating_add(Duration::from_secs(1)),
    };
    verify_finalized_m4a(&m4a, sample_rate, channels, encoded_frames)?;
    let context = SymphoniaContext::new();
    let mut no_pcm = Vec::new();
    let audio = decode_part(
        &m4a,
        ProviderAudioFormat::M4a,
        &context,
        output_limits,
        0,
        &mut no_pcm,
        false,
    )?
    .info;
    ensure!(
        audio.codec == DetectedAudioCodec::AacLc
            && audio.sample_rate == sample_rate
            && audio.channels == channels
            && audio.frames > 0,
        "simplex_voice_output_profile"
    );

    Ok(EncodedVoiceNote { m4a, audio })
}

fn decode_part(
    input: &[u8],
    format: ProviderAudioFormat,
    context: &SymphoniaContext,
    limits: VoiceNoteLimits,
    prior_frames: u64,
    pcm: &mut Vec<i16>,
    collect_pcm: bool,
) -> Result<DecodedPart> {
    ensure!(!input.is_empty(), "simplex_voice_audio_missing");
    ensure!(
        input.len() <= limits.max_input_bytes,
        "simplex_voice_audio_bytes_limit"
    );

    let audio_bytes = match format {
        ProviderAudioFormat::Pcm16Le {
            sample_rate,
            channels,
        } => Cow::Owned(wrap_raw_wave(
            input,
            RawWaveEncoding::Pcm16Le,
            sample_rate,
            channels,
        )?),
        ProviderAudioFormat::Ulaw {
            sample_rate,
            channels,
        } => Cow::Owned(wrap_raw_wave(
            input,
            RawWaveEncoding::Ulaw,
            sample_rate,
            channels,
        )?),
        _ => Cow::Borrowed(input),
    };

    let mut hint = Hint::new();
    hint.with_extension(format.hint_extension());
    let source = MediaSourceStream::new(
        Box::new(Cursor::new(audio_bytes.as_ref())),
        Default::default(),
    );
    let mut reader = context
        .probe
        .probe(
            &hint,
            source,
            FormatOptions::default(),
            MetadataOptions::default(),
        )
        .map_err(|error| anyhow::Error::msg(format!("simplex_voice_audio_unsupported: {error}")))?;

    let track = reader
        .default_track(TrackType::Audio)
        .context("simplex_voice_audio_track_missing")?;
    let track_id = track.id;
    let codec_params = track
        .codec_params
        .as_ref()
        .and_then(|params| params.audio())
        .cloned()
        .context("simplex_voice_audio_track_missing")?;
    let codec = codec_kind(&codec_params);
    let mut decoder = context
        .codecs
        .make_audio_decoder(&codec_params, &Default::default())
        .map_err(|error| anyhow::Error::msg(format!("simplex_voice_audio_unsupported: {error}")))?;

    let mut stream_spec = None;
    let mut frames = 0u64;
    while let Some(packet) = reader
        .next_packet()
        .map_err(|error| anyhow::Error::msg(format!("simplex_voice_audio_demux: {error}")))?
    {
        if packet.track_id != track_id {
            continue;
        }
        let decoded = decoder
            .decode(&packet)
            .map_err(|error| anyhow::Error::msg(format!("simplex_voice_audio_decode: {error}")))?;
        let rate = decoded.spec().rate();
        let channel_count = decoded.spec().channels().count();
        let channel_count =
            u16::try_from(channel_count).context("simplex_voice_audio_channels_unsupported")?;
        ensure!(
            rate > 0 && (1..=2).contains(&channel_count),
            "simplex_voice_audio_channels_unsupported"
        );

        match stream_spec {
            None => stream_spec = Some((rate, channel_count)),
            Some(expected) => ensure!(
                expected == (rate, channel_count),
                "simplex_voice_audio_stream_changed"
            ),
        }

        let buffer_frames =
            u64::try_from(decoded.frames()).context("simplex_voice_audio_duration_limit")?;
        frames = frames
            .checked_add(buffer_frames)
            .context("simplex_voice_audio_duration_limit")?;
        let cumulative_frames = prior_frames
            .checked_add(frames)
            .context("simplex_voice_audio_duration_limit")?;
        ensure!(
            !duration_exceeds(cumulative_frames, rate, limits.max_duration),
            "simplex_voice_audio_duration_limit"
        );

        if collect_pcm {
            append_pcm(&decoded, pcm, limits.max_decoded_bytes)?;
        }
    }

    ensure!(frames > 0, "simplex_voice_audio_invalid");
    let (sample_rate, channels) = stream_spec.context("simplex_voice_audio_invalid")?;
    Ok(DecodedPart {
        info: AudioInfo {
            sample_rate,
            channels,
            frames,
            codec,
        },
    })
}

fn append_pcm(
    decoded: &GenericAudioBufferRef<'_>,
    pcm: &mut Vec<i16>,
    max_decoded_bytes: usize,
) -> Result<()> {
    let samples = decoded.samples_interleaved();
    let next_len = pcm
        .len()
        .checked_add(samples)
        .context("simplex_voice_audio_decoded_limit")?;
    let next_bytes = next_len
        .checked_mul(size_of::<i16>())
        .context("simplex_voice_audio_decoded_limit")?;
    ensure!(
        next_bytes <= max_decoded_bytes,
        "simplex_voice_audio_decoded_limit"
    );

    let start = pcm.len();
    pcm.resize(next_len, 0);
    decoded.copy_to_slice_interleaved(&mut pcm[start..]);
    Ok(())
}

#[cfg(feature = "simplex-native-call")]
fn downmix_mono(interleaved: &[i16], channels: u16) -> Result<Vec<f32>> {
    ensure!(
        matches!(channels, 1 | 2) && interleaved.len().is_multiple_of(usize::from(channels)),
        "simplex_playback_audio_invalid"
    );
    let mut mono = Vec::with_capacity(interleaved.len() / usize::from(channels));
    match channels {
        1 => mono.extend(
            interleaved
                .iter()
                .map(|sample| f32::from(*sample) / 32_768.0),
        ),
        2 => {
            for frame in interleaved.as_chunks::<2>().0 {
                let mixed = (f32::from(frame[0]) + f32::from(frame[1])) / (2.0 * 32_768.0);
                mono.push(mixed);
            }
        }
        _ => bail!("simplex_playback_audio_invalid"),
    }
    Ok(mono)
}

#[cfg(feature = "simplex-native-call")]
fn float_to_i16(sample: f32) -> i16 {
    if sample >= 1.0 {
        i16::MAX
    } else if sample <= -1.0 {
        i16::MIN
    } else {
        (sample * 32_768.0).round() as i16
    }
}

fn codec_kind(params: &AudioCodecParameters) -> DetectedAudioCodec {
    if params.codec == well_known::CODEC_ID_AAC {
        if params.profile == Some(well_known::profiles::CODEC_PROFILE_AAC_LC) {
            DetectedAudioCodec::AacLc
        } else {
            DetectedAudioCodec::AacOther
        }
    } else if params.codec == well_known::CODEC_ID_OPUS {
        DetectedAudioCodec::Opus
    } else if params.codec == well_known::CODEC_ID_VORBIS {
        DetectedAudioCodec::Vorbis
    } else if params.codec == well_known::CODEC_ID_MP3 {
        DetectedAudioCodec::Mp3
    } else if params.codec == well_known::CODEC_ID_FLAC {
        DetectedAudioCodec::Flac
    } else if matches!(
        params.codec,
        well_known::CODEC_ID_PCM_S16LE
            | well_known::CODEC_ID_PCM_MULAW
            | well_known::CODEC_ID_PCM_ALAW
            | well_known::CODEC_ID_PCM_U8
    ) {
        DetectedAudioCodec::Pcm
    } else {
        DetectedAudioCodec::Other
    }
}

fn duration_exceeds(frames: u64, sample_rate: u32, max_duration: Duration) -> bool {
    u128::from(frames) * 1_000_000_000
        > max_duration
            .as_nanos()
            .saturating_mul(u128::from(sample_rate))
}

#[derive(Clone, Copy)]
enum RawWaveEncoding {
    Pcm16Le,
    Ulaw,
}

fn wrap_raw_wave(
    bytes: &[u8],
    encoding: RawWaveEncoding,
    sample_rate: u32,
    channels: u16,
) -> Result<Vec<u8>> {
    ensure!(
        !bytes.is_empty() && sample_rate > 0 && (1..=8).contains(&channels),
        "simplex_voice_audio_invalid"
    );
    let bytes_per_sample = match encoding {
        RawWaveEncoding::Pcm16Le => 2usize,
        RawWaveEncoding::Ulaw => 1usize,
    };
    let block_align = usize::from(channels)
        .checked_mul(bytes_per_sample)
        .context("simplex_voice_audio_bytes_limit")?;
    ensure!(
        bytes.len().is_multiple_of(block_align),
        "simplex_voice_audio_invalid"
    );
    let byte_rate = sample_rate
        .checked_mul(block_align as u32)
        .context("simplex_voice_audio_bytes_limit")?;
    let riff_len = bytes
        .len()
        .checked_add(36)
        .and_then(|len| u32::try_from(len).ok())
        .context("simplex_voice_audio_bytes_limit")?;
    let data_len = u32::try_from(bytes.len()).context("simplex_voice_audio_bytes_limit")?;
    let format_tag = match encoding {
        RawWaveEncoding::Pcm16Le => 1u16,
        RawWaveEncoding::Ulaw => 7u16,
    };
    let bits_per_sample = (bytes_per_sample * 8) as u16;

    let mut wave = Vec::with_capacity(bytes.len() + 44);
    wave.extend_from_slice(b"RIFF");
    wave.extend_from_slice(&riff_len.to_le_bytes());
    wave.extend_from_slice(b"WAVEfmt ");
    wave.extend_from_slice(&16u32.to_le_bytes());
    wave.extend_from_slice(&format_tag.to_le_bytes());
    wave.extend_from_slice(&channels.to_le_bytes());
    wave.extend_from_slice(&sample_rate.to_le_bytes());
    wave.extend_from_slice(&byte_rate.to_le_bytes());
    wave.extend_from_slice(&(block_align as u16).to_le_bytes());
    wave.extend_from_slice(&bits_per_sample.to_le_bytes());
    wave.extend_from_slice(b"data");
    wave.extend_from_slice(&data_len.to_le_bytes());
    wave.extend_from_slice(bytes);
    Ok(wave)
}

fn mux_finalized_m4a(adts: &[u8], sample_rate: u32, channels: u16) -> Result<(Vec<u8>, u64)> {
    let mut muxer = MuxerBuilder::new(Vec::<u8>::new())
        .audio(AudioCodec::Aac(AacProfile::Lc), sample_rate, channels)
        .with_fast_start(true)
        .build()
        .map_err(|error| anyhow::Error::msg(format!("simplex_voice_m4a_open: {error}")))?;

    let mut offset = 0usize;
    let mut frame_index = 0u64;
    while offset < adts.len() {
        let frame_len = validate_generated_adts_frame(
            adts.get(offset..).context("simplex_voice_aac_frame")?,
            sample_rate,
            channels,
        )?;
        let end = offset
            .checked_add(frame_len)
            .context("simplex_voice_aac_frame")?;
        let frame = adts.get(offset..end).context("simplex_voice_aac_frame")?;
        let pts_seconds =
            (frame_index * u64::from(AAC_FRAME_SAMPLES)) as f64 / f64::from(sample_rate);
        muxer
            .write_audio(pts_seconds, frame)
            .map_err(|error| anyhow::Error::msg(format!("simplex_voice_m4a_write: {error}")))?;
        frame_index += 1;
        offset = end;
    }
    ensure!(
        offset == adts.len() && frame_index > 0,
        "simplex_voice_aac_frame"
    );

    let stats = muxer
        .finish_in_place_with_stats()
        .map_err(|error| anyhow::Error::msg(format!("simplex_voice_m4a_finalize: {error}")))?;
    ensure!(
        stats.audio_frames == frame_index,
        "simplex_voice_m4a_finalize"
    );
    Ok((muxer.into_writer(), frame_index))
}

fn validate_generated_adts_frame(data: &[u8], sample_rate: u32, channels: u16) -> Result<usize> {
    ensure!(data.len() >= 7, "simplex_voice_aac_frame");
    ensure!(
        data[0] == 0xff && data[1] & 0xf0 == 0xf0,
        "simplex_voice_aac_frame"
    );
    let profile = (data[2] >> 6) & 0x03;
    let sample_rate_index = (data[2] >> 2) & 0x0f;
    let channel_configuration = ((data[2] & 0x01) << 2) | (data[3] >> 6);
    let frame_len = (usize::from(data[3] & 0x03) << 11)
        | (usize::from(data[4]) << 3)
        | (usize::from(data[5]) >> 5);
    ensure!(
        profile == 1
            && sample_rate_index
                == aac_sample_rate_index(sample_rate).context("simplex_voice_aac_config")?
            && usize::from(channel_configuration) == usize::from(channels)
            && frame_len >= 7
            && frame_len <= data.len()
            && data[6] & 0x03 == 0,
        "simplex_voice_aac_frame"
    );
    Ok(frame_len)
}

fn aac_sample_rate_index(sample_rate: u32) -> Option<u8> {
    const RATES: [u32; 12] = [
        96_000, 88_200, 64_000, 48_000, 44_100, 32_000, 24_000, 22_050, 16_000, 12_000, 11_025,
        8_000,
    ];
    RATES
        .iter()
        .position(|rate| *rate == sample_rate)
        .and_then(|index| u8::try_from(index).ok())
}

fn verify_finalized_m4a(
    m4a: &[u8],
    expected_rate: u32,
    expected_channels: u16,
    expected_frames: u64,
) -> Result<()> {
    let top = parse_iso_boxes(m4a).context("simplex_voice_m4a_layout")?;
    ensure!(
        top.first().is_some_and(|item| item.kind == *b"ftyp"),
        "simplex_voice_m4a_layout"
    );
    ensure!(
        !top.iter().any(|item| item.kind == *b"moof"),
        "simplex_voice_m4a_fragmented"
    );

    let moov_index = top
        .iter()
        .position(|item| item.kind == *b"moov")
        .context("simplex_voice_m4a_layout")?;
    let mdat_index = top
        .iter()
        .position(|item| item.kind == *b"mdat")
        .context("simplex_voice_m4a_layout")?;
    ensure!(
        moov_index < mdat_index && !top[mdat_index].body.is_empty(),
        "simplex_voice_m4a_layout"
    );

    let moov = top[moov_index];
    let mvhd = find_box(moov.body, b"mvhd").context("simplex_voice_m4a_duration")?;
    let (timescale, duration) =
        parse_mvhd_duration(mvhd.body).context("simplex_voice_m4a_duration")?;
    ensure!(timescale > 0 && duration > 0, "simplex_voice_m4a_duration");

    let trak = find_box(moov.body, b"trak").context("simplex_voice_m4a_sample_index")?;
    let mdia = find_box(trak.body, b"mdia").context("simplex_voice_m4a_sample_index")?;
    let minf = find_box(mdia.body, b"minf").context("simplex_voice_m4a_sample_index")?;
    let stbl = find_box(minf.body, b"stbl").context("simplex_voice_m4a_sample_index")?;
    let stsz = find_box(stbl.body, b"stsz").context("simplex_voice_m4a_sample_index")?;
    ensure!(stsz.body.len() >= 12, "simplex_voice_m4a_sample_index");
    let sample_count = u32::from_be_bytes(
        stsz.body[8..12]
            .try_into()
            .context("simplex_voice_m4a_sample_index")?,
    );
    ensure!(
        u64::from(sample_count) == expected_frames,
        "simplex_voice_m4a_sample_index"
    );

    let stsd = find_box(stbl.body, b"stsd").context("simplex_voice_output_profile")?;
    ensure!(
        stsd.body.windows(4).any(|kind| kind == b"mp4a"),
        "simplex_voice_output_profile"
    );
    ensure!(
        aac_sample_rate_index(expected_rate).is_some() && matches!(expected_channels, 1 | 2),
        "simplex_voice_output_profile"
    );
    Ok(())
}

fn parse_mvhd_duration(body: &[u8]) -> Result<(u32, u64)> {
    ensure!(!body.is_empty(), "simplex_voice_m4a_duration");
    match body[0] {
        0 => {
            ensure!(body.len() >= 20, "simplex_voice_m4a_duration");
            let timescale = u32::from_be_bytes(
                body[12..16]
                    .try_into()
                    .context("simplex_voice_m4a_duration")?,
            );
            let duration = u32::from_be_bytes(
                body[16..20]
                    .try_into()
                    .context("simplex_voice_m4a_duration")?,
            );
            Ok((timescale, u64::from(duration)))
        }
        1 => {
            ensure!(body.len() >= 32, "simplex_voice_m4a_duration");
            let timescale = u32::from_be_bytes(
                body[20..24]
                    .try_into()
                    .context("simplex_voice_m4a_duration")?,
            );
            let duration = u64::from_be_bytes(
                body[24..32]
                    .try_into()
                    .context("simplex_voice_m4a_duration")?,
            );
            Ok((timescale, duration))
        }
        _ => bail!("simplex_voice_m4a_duration"),
    }
}

#[derive(Clone, Copy)]
struct IsoBox<'a> {
    kind: [u8; 4],
    body: &'a [u8],
}

fn parse_iso_boxes(data: &[u8]) -> Result<Vec<IsoBox<'_>>> {
    let mut boxes = Vec::new();
    let mut offset = 0usize;
    while offset < data.len() {
        let fixed = data
            .get(offset..offset + 8)
            .context("simplex_voice_m4a_layout")?;
        let size32 = u32::from_be_bytes(fixed[..4].try_into().context("simplex_voice_m4a_layout")?);
        let kind = [fixed[4], fixed[5], fixed[6], fixed[7]];
        let (size, header_len) = match size32 {
            0 => (
                data.len()
                    .checked_sub(offset)
                    .context("simplex_voice_m4a_layout")?,
                8usize,
            ),
            1 => {
                let header = data
                    .get(offset..offset + 16)
                    .context("simplex_voice_m4a_layout")?;
                let size = u64::from_be_bytes(
                    header[8..16]
                        .try_into()
                        .context("simplex_voice_m4a_layout")?,
                );
                (
                    usize::try_from(size).context("simplex_voice_m4a_layout")?,
                    16usize,
                )
            }
            size => (
                usize::try_from(size).context("simplex_voice_m4a_layout")?,
                8usize,
            ),
        };
        ensure!(size >= header_len, "simplex_voice_m4a_layout");
        let end = offset
            .checked_add(size)
            .context("simplex_voice_m4a_layout")?;
        ensure!(end <= data.len(), "simplex_voice_m4a_layout");
        boxes.push(IsoBox {
            kind,
            body: &data[offset + header_len..end],
        });
        offset = end;
    }
    ensure!(!boxes.is_empty(), "simplex_voice_m4a_layout");
    Ok(boxes)
}

fn find_box<'a>(data: &'a [u8], kind: &[u8; 4]) -> Result<IsoBox<'a>> {
    parse_iso_boxes(data)?
        .into_iter()
        .find(|item| item.kind == *kind)
        .context("simplex_voice_m4a_layout")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wave_fixture(frames: usize, sample_rate: u32, channels: u16) -> Vec<u8> {
        let mut pcm = Vec::with_capacity(frames * usize::from(channels) * 2);
        for frame in 0..frames {
            let sample = if frame & 1 == 0 { 4096i16 } else { -4096i16 };
            for channel in 0..channels {
                let sample = sample.saturating_add(channel as i16);
                pcm.extend_from_slice(&sample.to_le_bytes());
            }
        }
        wrap_raw_wave(&pcm, RawWaveEncoding::Pcm16Le, sample_rate, channels).expect("valid fixture")
    }

    #[test]
    fn inspection_reports_playable_duration_without_external_tools() {
        let wave = wave_fixture(4_800, 24_000, 1);
        let info = inspect_audio(&wave, ProviderAudioFormat::Wav, VoiceNoteLimits::default())
            .expect("inspect WAV");
        assert_eq!(info.sample_rate, 24_000);
        assert_eq!(info.channels, 1);
        assert_eq!(info.frames, 4_800);
        assert_eq!(info.codec, DetectedAudioCodec::Pcm);
        assert_eq!(info.duration(), Duration::from_millis(200));
        assert_eq!(info.duration_ceil_secs(), 1);
    }

    #[test]
    #[cfg(feature = "simplex-native-call")]
    fn playback_decode_downmixes_and_resamples_to_mono_48khz() {
        let wave = wave_fixture(24_000, 24_000, 2);
        let pcm = decode_playback(wave, ProviderAudioFormat::Wav).expect("decode playback");
        assert!((47_900..=48_100).contains(&pcm.len()));
        assert!(pcm.iter().any(|sample| *sample != 0));
    }

    #[test]
    fn inspection_stops_when_duration_bound_is_exceeded() {
        let wave = wave_fixture(4_800, 24_000, 1);
        let error = inspect_audio(
            &wave,
            ProviderAudioFormat::Wav,
            VoiceNoteLimits {
                max_duration: Duration::from_millis(100),
                ..VoiceNoteLimits::default()
            },
        )
        .expect_err("duration must be bounded");
        assert!(
            error
                .to_string()
                .contains("simplex_voice_audio_duration_limit")
        );
    }

    #[test]
    fn encoding_returns_a_finalized_aac_lc_m4a() {
        let wave = wave_fixture(9_600, 24_000, 1);
        let output = encode_voice_note(
            &[wave],
            ProviderAudioFormat::Wav,
            VoiceNoteLimits::default(),
        )
        .expect("encode voice note");

        assert_eq!(output.audio.codec, DetectedAudioCodec::AacLc);
        assert_eq!(output.audio.sample_rate, 24_000);
        assert_eq!(output.audio.channels, 1);
        assert!(output.audio.frames > 0);
        assert!(output.m4a.windows(4).any(|kind| kind == b"ftyp"));
        assert!(output.m4a.windows(4).any(|kind| kind == b"moov"));
        assert!(output.m4a.windows(4).any(|kind| kind == b"mdat"));
        assert!(!output.m4a.windows(4).any(|kind| kind == b"moof"));
    }

    #[test]
    fn output_size_is_bounded_before_upload() {
        let wave = wave_fixture(4_800, 24_000, 1);
        let error = encode_voice_note(
            &[wave],
            ProviderAudioFormat::Wav,
            VoiceNoteLimits {
                max_output_bytes: 64,
                ..VoiceNoteLimits::default()
            },
        )
        .expect_err("output must be bounded");
        assert!(
            error
                .to_string()
                .contains("simplex_voice_audio_output_limit")
        );
    }
}
