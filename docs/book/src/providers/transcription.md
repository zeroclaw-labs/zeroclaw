# Speech-to-text providers

Enable speech-to-text with `[transcription]` and select a provider with
`transcription_provider` on the agent that owns the channel. ZeroClaw supports
Groq, OpenAI, Deepgram, AssemblyAI, Google, and local Whisper-compatible
endpoints for recorded audio.

## Custom HTTP endpoints

Use `providers.transcription.custom` for a local or cloud service that accepts a
multipart POST with a `file` part and returns JSON with a top-level `text` string.
Set `uri` to the full request URL. ZeroClaw sends an optional `model` form field
and uses `bearer_token`, if set, as an Authorization header. Use HTTPS for cloud
services. Existing `local_whisper` configurations work as before.

For example, [MiniMax Speech to Text](https://platform.minimax.io/docs/api-reference/speech-to-text)
accepts this request format:

```toml
[transcription]
enabled = true

[agents.voice]
transcription_provider = "custom.minimax"

[providers.transcription.custom.minimax]
uri = "https://api.minimax.io/v1/speech_to_text"
model = "asr-1.0"
```

Set `providers.transcription.custom.minimax.bearer_token` through your normal
secret configuration. MiniMax's streaming option streams results from a file
upload. It does not stream live microphone input.

## Normalize quiet audio (`normalize_audio`)

Quiet recordings (for example low-gain phone voice memos) can be dropped by
server-side voice activity detection before transcription. Set
`normalize_audio = true` on a `local_whisper` or `custom` provider to transcode
inbound audio with `ffmpeg` before upload:

```toml
[providers.transcription.local_whisper.default]
uri = "http://speaches:8000/v1/audio/transcriptions"
model = "deepdml/faster-whisper-large-v3-turbo-ct2"
normalize_audio = true
```

ZeroClaw writes the input into a private temporary directory and runs
`ffmpeg` with `loudnorm=I=-16:TP=-1.5:LRA=11`, resampling to 16 kHz mono PCM
WAV, then uploads that WAV. `ffmpeg` must be on `PATH`. If `ffmpeg` is missing,
fails, or times out after 120 seconds, ZeroClaw logs a warning and uploads the
original bytes unchanged.

The normalized WAV is uncompressed 16 kHz mono 16-bit PCM (about 32 KB/s, or
about 77 MB for 40 minutes), so it must still fit the provider's
`max_audio_bytes`; raise that limit when normalizing long recordings. Default:
`false`.

## Live WebSocket transcription

Channels that use the live transcription client can open a persistent
connection for a live audio session. Configure `stream_uri` on the agent's
chosen `custom` or typed `local_whisper` provider. For example:

```toml
[providers.transcription.custom.speech]
uri = "https://speech.example.com/v1/audio/transcriptions"
stream_uri = "wss://speech.example.com/v1/audio/stream"
```

Select `custom.speech` as the agent's transcription provider. ZeroClaw sends
microphone audio to that endpoint. It acts as the client and does not host a
speech recognition server. Remote endpoints require WSS. Plain WS is allowed
on loopback only. Keep credentials in `bearer_token`; this token is used for
both URLs. When an applicable network proxy is configured, the live client
fails before connecting directly.

Keep `uri` for voice notes and other audio files. If `stream_uri` is absent,
callers can use batch transcription. A configured live stream that fails
returns an error; it does not silently replay audio through HTTP.

The backend must implement this protocol:

- After optional bearer authentication on upgrade, send a JSON text message
  with `type: "ready"`, `sampleRate: 16000`, and `streaming: true`.
- Receive binary mono PCM frames at 16 kHz, with signed 16-bit little-endian
  samples and up to 8,192 bytes per frame.
- Send `speech_start` and `final` JSON events. Both use an `utteranceId`
  containing 1 to 128 ASCII letters, digits, or hyphens. A `final` also
  contains a `text` string. Keep the connection open across utterances.
- Optional `partial`, `interrupted`, and `pong` events are ignored by the
  caller. The client sends a periodic `{"type":"ping"}`. Report backend
  failures with `{"type":"error"}`. Server messages are capped at 256 KiB.

[Soniox](https://soniox.com/docs/stt/api-reference/websocket-api) uses a
different protocol: a session configuration message followed by token results
and endpoint markers. Its WebSocket URL requires a Soniox adapter.

## Live call integration

A call adapter can use `zeroclaw_channels::voice::live::LiveVoiceSession` after
admitting a caller and resolving the agent that owns the call. The session
provides an audio sender and runs ordered interruption and transcript callbacks.
Keep audio ingestion running while processing those events so that a pause
followed by more speech does not lose audio. Treat a send timeout or stream
failure as a call error. Dropping the session closes recognition.

This interface is the recognition portion of a live call. Media transport,
authorization, playback, and agent turn dispatch still belong to the adapter
and existing runtime paths. It does not open a microphone listener.
