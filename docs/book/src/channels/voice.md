# Voice & Telephony

ClawdTalk supports real-time phone calls, Voice Wake listens for a local wake word, and TTS synthesizes outbound speech. The Gemini Live broker handles real-time speech-to-speech conversations. Voice Call remains a configuration scaffold until production send and listen exist.

## ClawdTalk (real-time SIP)

Full-duplex SIP voice powered by Telnyx. The agent talks over a real phone call (inbound or outbound). Supports barge-in, mid-turn tool use, and regional number provisioning.

{{#config-fields channels.clawdtalk}}

`api_key` (Telnyx) and `webhook_secret` are secrets:

{{#secret-config channels.clawdtalk.<alias>.api_key}}

**Pair with:** a `telnyx` model provider for the brain and ensure your Telnyx account has a SIP connection with the correct webhook URL pointed at the ZeroClaw gateway.

## Voice Call (Twilio / Telnyx / Plivo)

Voice Call is a configuration scaffold, not a supported production channel. The adapter can be compiled with `channel-voice-call`, and `[channels.voice_call.<alias>]` still validates credentials, but production startup does not register a live Voice Call listener. `send()` and `listen()` return an explicit unimplemented error. The production listener does not mount inbound call, status, answer, or hangup routes, and it does not synthesize speech or place a documented agent-driven call.

Use [ClawdTalk](#clawdtalk-real-time-sip) for supported real-time voice. Do not enable Voice Call expecting inbound transcription, TTS replies, or outbound calling.

{{#config-fields channels.voice_call}}

`auth_token` is a secret. A value that begins with `enc2:` or `enc:` is read as
stored ciphertext, so a provider token that happens to begin that way is not used as written and
normally stops the config from loading; store it in 1Password and set `auth_token` to its
`op://vault/item/field` reference instead.

{{#secret-config channels.voice_call.<alias>.auth_token}}

## Voice Wake (local wake-word)

Runs locally, listens on the mic, triggers agent interaction when it hears the wake phrase. Useful for:

- Physical voice assistants on SBCs
- Desktop "hotword → ask" workflows
- Always-listening home-automation agents

The agent doesn't send audio anywhere; wake detection is local. Only post-wake speech is captured and (separately) transcribed before reaching the LLM.

{{#config-fields channels.voice_wake}}

> **Build flag:** Voice Wake is gated by the `voice-wake` cargo feature on `zeroclaw-channels`. Build with `--features voice-wake` to include it.
> On Android, Voice Wake requires Android 8 (API level 26) or newer.

## Speech-to-Speech Broker (Gemini Live)

A realtime bidirectional voice model (Gemini Live) owns the human-facing call
audio and speaks with the caller directly; it reaches the ZeroClaw agent
through exactly one bridge function, `consult_agent`, and relays the agent's
settled reply back in its own words. The voice model never touches tools;
only the agent does, via the normal agent/tool pipeline.

```toml
[channels.speech_to_speech.desk]
enabled = true
model_kind = "native_audio"
model = "gemini-2.5-flash-native-audio-preview-12-2025"
voice = "Autonoe"
activation = "hotkey_toggle"
broker_persona_path = "personas/broker.md"

[agents.primary]
channels = ["speech_to_speech.desk"]
```

`voice` defaults per `model_kind` when omitted (`Autonoe` for `native_audio`,
a Kore-class voice for `half_cascade`), so it's safe to drop from a minimal
config. `broker_persona_path` is resolved relative to, and confined to, the
agent's workspace; it never falls back to or reads `AGENTS.md`.

> **Build flag:** Speech-to-Speech is gated by the `channel-speech-to-speech`
> cargo feature on `zeroclaw-channels` and is **off by default**. Build with
> `--features channel-speech-to-speech` to include it. As of this writing the
> channel ships its broker session engine and config surface; the audio-frame
> transport (mic in / speaker out) lands in a follow-up release, so the
> channel stays inert even when enabled until that lands.

**One call, one conversation.** Each call on an alias gets its own identity,
so two callers in a row do not share a conversation history, and a reply the
agent settles after a call has ended is dropped rather than spoken to whoever
is on the line next.

**When the connection drops.** The provider link reconnects transparently and
anything queued meanwhile can be discarded by the transport. Audio is lossy by
design; the non-audio controls are not left to guesswork. Every reply and every
function acknowledgement carries a receipt, and the broker waits for what the
connection actually did with it: wrote it, dropped it with the dying socket, or
refused it. A reply that was written reaches the model once. A reply that was
lost comes back to the agent as a delivery failure rather than a silent
success, so the next turn can take it into account. A reply the connection
has not taken within its budget is withdrawn and reported undelivered; it is
never spoken later, once the agent has already moved on. A write that is
already under way when the budget runs out is reported as undecided, not as
lost. Nothing is re-sent behind the caller's back, which is what keeps the
same sentence from being spoken twice. A function acknowledgement has no
caller to answer, so its loss is logged with the call id and listed again when
the call ends; one still undecided when the call ends is given the same budget
before it is counted.

**Privacy & cost.** A live session streams caller audio, and the transcripts
and prompts derived from it, to the speech backend provider (Google Gemini
Live). That provider may retain the audio, transcripts, and prompts it
receives, and session resumption can extend retention on the order of ~24h
beyond a single session. Input and output transcription, when enabled, is
billed as text tokens on top of the audio usage. ZeroClaw raises a startup
warning (`speech_to_speech_provider_retention`) for each enabled alias so the
operator sees this next to the alias they turned on.

{{#config-fields channels.speech_to_speech}}

## TTS (outbound speech synthesis)

 TTS is an output service channels call into, not its own inbound channel. Global defaults live under `tts`. TTS provider instances are configured under `providers.tts.<type>.<alias>` (OpenAI, ElevenLabs, Google, Edge, Piper) and selected per agent via the agent's `tts_provider`. See [Model Providers](../providers/overview.md) for the provider entries and per-agent wiring. Provider API keys are secrets; set them through the gateway, zerocode, or `zeroclaw config set`, never in plaintext.

Before a backend synthesizes audio, ZeroClaw prepares a spoken copy of the reply: presentation Markdown is reduced to the words it wraps, and emoji are removed. The chat message itself keeps its original Markdown and emoji. This cleanup is always on; there is no `tts.sanitize_input` toggle.

> **OpenAI-compatible TTS requires `model`.** OpenAI retires its legacy Speech API models (`tts-1`, `tts-1-hd`, `gpt-4o-mini-tts`) on **2027-01-06**, and the provider no longer falls back to `tts-1`. Set `providers.tts.openai.<alias>.model` explicitly for an OpenAI-compatible endpoint (for example a self-hosted Kokoro-FastAPI, openedai-speech, or Groq endpoint); entries without it are skipped and reported by `zeroclaw doctor`.

Piper speaks Piper's own HTTP API (`POST /synthesize` on Piper's server, default `http://127.0.0.1:5000/synthesize`; override with `uri`). Start it with `python3 -m piper_tts.http_server -m <voice>` (install `piper-tts[http]`) and set `voice` to the Piper voice name if needed. An OpenAI-compatible wrapper such as openedai-speech should be configured through the `openai` family with its `uri` and an explicit `model` instead.

---

## Latency budget

Speech feels real-time below ~500 ms end-to-end. Practical budgets:

| Component | Typical latency |
|---|---|
| Wake detection (local) | <100 ms |
| STT (Whisper local) | 300–800 ms per utterance |
| LLM first-token | 100–2000 ms (model dependent) |
| TTS first-audio | 200–700 ms |
| Network (cellular / PSTN) | 100–300 ms RTT |

ClawdTalk shortcuts several of these by keeping the audio stream live. The unimplemented `voice_call` scaffold does not run that STT + LLM + TTS path.

## STT

Speech-to-text is configured separately from the voice channels; see the `[transcription]` config in the [Config reference](../reference/config.md). Voice channels invoke whichever transcription provider is active when they need to turn audio into text.

## Hardware notes

For always-on voice on an SBC:

- USB mic: any UAC-compliant mic works. `arecord -l` to verify the OS sees it.
- Speaker: either USB audio out or the SBC's onboard jack; pick the OS default device for the user the daemon runs as.
- Microphones with built-in AEC (acoustic echo cancellation) dramatically improve wake reliability when the speaker is nearby.

See [Hardware → Android](../hardware/android-setup.md) for Android-specific audio setup.
