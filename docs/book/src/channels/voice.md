# Voice & Telephony

Real-time voice input and output. ClawdTalk covers supported phone calls. Voice Wake covers local microphone wake, and TTS covers outbound speech synthesis. Voice Call remains a configuration scaffold until production send and listen exist.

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

## TTS (outbound speech synthesis)

 TTS is an output service channels call into, not its own inbound channel. Global defaults live under `tts`. TTS provider instances are configured under `providers.tts.<type>.<alias>` (OpenAI, ElevenLabs, Google, Edge, Piper) and selected per agent via the agent's `tts_provider`. See [Model Providers](../providers/overview.md) for the provider entries and per-agent wiring. Provider API keys are secrets; set them through the gateway, zerocode, or `zeroclaw config set`, never in plaintext.

> **OpenAI-compatible TTS requires `model`.** OpenAI retires its legacy Speech API models (`tts-1`, `tts-1-hd`, `gpt-4o-mini-tts`) on **2027-01-06**, and the provider no longer falls back to `tts-1`. Set `providers.tts.openai.<alias>.model` explicitly for an OpenAI-compatible endpoint (for example a self-hosted Kokoro-FastAPI, openedai-speech, or Groq endpoint); entries without it are skipped and reported by `zeroclaw doctor`.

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
