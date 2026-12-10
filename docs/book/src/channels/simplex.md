# SimpleX

The optional `channel-simplex` adapter uses the official SimpleX CLI for
identities, encrypted messaging, and call signaling. ZeroClaw handles direct
text, live replies, and voice notes in Rust. Builds with `simplex-native-call`
(which is also included in `channels-full`) support incoming encrypted audio
calls in Rust.

To switch an existing configuration to Rust, supply the TURN username and
password to the daemon as `SIMPLEX_TURN_USERNAME` and
`SIMPLEX_TURN_PASSWORD`, remove `bridge_command`, and restart ZeroClaw.
Keep the same CLI endpoint and database so contact IDs and peer grants carry
over. The media path uses `turn.simplex.im:443` over TLS and offers no direct
ICE route. If you use only messages and voice notes, leave `calls_enabled`
off; no TURN credentials are needed.

The adapter is an opt-in built-in while the registry plugin interface lacks
the process and live speech capabilities it needs. The intended direction is
to move optional channels to registry plugins as those capabilities become
available. Placement of this adapter and its shared channel lifecycle hooks
still requires Core Team agreement under that migration plan (#8850).

## Install

Build with `cargo build --release --features channel-simplex` for messages and
voice notes, or build with `--features simplex-native-call` for calls. Add
`embedded-web` if you also want the bundled dashboard. The Rust transport
does not run Node, Chromium, ffmpeg, or ffprobe.

The existing bridge remains available as a rollback option. Restore your
previous `bridge_command` and restart ZeroClaw to switch back. To run it, install Node.js 20 or newer and ffmpeg
and ffprobe with AAC support, then run:

```sh
cd contrib/simplex
npm ci --ignore-scripts
node setup.mjs
npx playwright-core install chromium
```

The setup command verifies pinned upstream artifact digests and preserves the
SimpleX license. It downloads a Linux x86-64 CLI binary on that platform; other
platforms need their own compatible official CLI. SimpleX and its WebRTC assets
remain separately installed external software, with their upstream licenses.

Set `CHROMIUM_PATH` in the daemon's environment to the installed Chromium
executable. `SIMPLEX_CALL_ASSETS` can select the directory containing `call.js`
and `lz-string.min.js`; it defaults to `~/.local/share/zeroclaw-simplex`.

The helper starts Chromium headlessly with `chromiumSandbox: true` and a fixed
launch argument list. It never adds `--no-sandbox`, falls back to an unsandboxed
browser, or reads an environment switch for either behavior. If Chromium cannot
start with its sandbox, the call fails with `simplex_rtc_start_failed` instead
of running upstream WebRTC code without that boundary. Configure the host to
provide Chromium's sandbox before enabling calls.

ZeroClaw starts the Node helper with a short bridge allowlist: `PATH`, `HOME`,
temporary-directory and locale variables, plus the explicit `CHROMIUM_PATH` and
`SIMPLEX_CALL_ASSETS` settings described above. The RTC module then gives the
Chromium child its own, smaller runtime allowlist for `PATH`, `HOME`, temporary
directories, locale, and the platform paths needed to start the executable.
Provider keys, `ZEROCLAW_*` overrides, `CHROMIUM_FLAGS`, and loader variables
are not inherited. The asset path and Chromium executable path are consumed by
the Node helper and are not passed to the browser environment.

Create a private directory for the SimpleX databases and run the CLI with a
loopback WebSocket API (for example, port 5225). Use a service with `UMask=0077`
and do not expose that API: the official CLI API has no authentication.
ZeroClaw accepts only `ws` URLs whose host is exactly `127.0.0.1`, `[::1]`, or
`localhost`, with no username or password. Remote hosts, alternate wildcard
addresses, and `wss` are rejected because the CLI API itself has no
authentication. Keep this connection on the same machine; do not expose it
through a LAN listener or reverse proxy.

```sh
mkdir -m 700 -p "$HOME/.zeroclaw/data/simplex"
umask 077
"$HOME/.local/share/zeroclaw-simplex/simplex-chat" \
  -d "$HOME/.zeroclaw/data/simplex/agent" -p 5225 \
  --create-bot-display-name Assistant
```

Create a one-time invitation with the CLI's `/_connect <userId>` API, connect
from Android, and retrieve the resulting numeric contact ID with
`/_contacts <userId>`. Keep the invitation private. Use the actual local contact
ID in the configuration below; display names never authorize access.

## Chat controls and quoted replies

Use `/new` or bare `/clear` to reset the conversation context, and `/stop`
to interrupt the current reply. `/model` shows the current selection; type
`/model <hint>` to switch routes. `/models` lists providers, `/config` shows
runtime settings, and `/thinking` controls reasoning effort. These are text
commands; model selection uses the same scope and permission checks as other
channels. Commands can also be typed if the bot menu has not refreshed.

When you reply to a text message, the agent receives an excerpt of the quoted
message with its direction, so it can tell what “this one” refers to. Quoted
commands are context only; to run a command, send it as your own message.

## Configuration

```toml
[channels.simplex.personal]
enabled = true
websocket_url = "ws://127.0.0.1:5225"
calls_enabled = true # Requires the simplex-native-call build feature and TURN credentials.
interrupt_on_new_message = false

[peer_groups.simplex_owner]
channel = "simplex.personal"
external_peers = ["17"] # example contact ID, replace after pairing
output_modality = "voice" # text plus a voice note for every reply

# Add "simplex.personal" to the owning agent's channels list.
```

Contacts use the existing per-channel, per-contact session handling. Calls and
text from the same contact share that contact's conversation. Back up the
SimpleX database with its configuration: numeric contact IDs belong to that
local database and must be rebound after replacing it.

Channels and calls default disabled. Only explicit numeric peer grants are
accepted; wildcard grants do not authorize this adapter. Existing `ignore`
rules still override grants. Authorization, agent ownership, speech activation,
and speech-provider selection resolve from live config at use time. Restart or
reload the daemon after changing the bridge executable or CLI endpoint.

## Live text replies

Live messages are the default for SimpleX. An admitted turn starts with
`Processing…` and keeps it while awaiting provider output, including prompt
prefill. It shows `Thinking…` only after the provider emits reasoning progress.
Providers that do not expose reasoning stay at `Processing…` until response
text arrives. Safe response text replaces the label in the same message as it streams. Updates are
coalesced to at most two per second, and the message leaves live mode when the
response completes. Completed narration before tools becomes a finished message;
the next response phase starts another live message. `channels.show_tool_calls`
continues to control tool details independently of these status labels.

These labels are transport status only: they never enter the conversation or
speech synthesis. Provider reasoning is not exposed. If outbound hooks must
approve content, or the reply is explicitly routed elsewhere, speculative text
is withheld until the shared delivery path approves it. Text finalizes before
waiting for a voice note, so text and speech do not delay one another.

Cancellation deletes an unused placeholder or finalizes visible partial text
with `[Interrupted]`. On reconnect, ZeroClaw checks bounded recent direct-chat
history for unfinished live replies and rechecks authorization before cleanup. Items older than an hour remain eligible, so a long turn can be
finalized after a restart. It does not replay an answer after an uncertain final
edit. Items outside the bounded history scan can remain unfinished. Update the
helper and the native binary together when upgrading this adapter.

## Voice notes

Incoming direct voice notes are downloaded only after checking the live peer
grant and transcription limits. They use the owning agent’s transcription
provider and enter the same conversation as text. `transcription.max_duration_secs`
sets the duration limit; the transport also caps each note at 5 MiB (or the smaller
`transcription.max_audio_bytes`). For ten-minute input, set the duration to 600.
The helper checks the actual file duration before transcription.

`peer_groups.<name>.output_modality` controls replies: `voice` sends both text and
a native M4A voice note, `text` sends text, and `mirror` follows the incoming
message type. This does not require `calls_enabled`. Speech is prepared from
approved streaming text and joined with one AAC encode when the final response
is ready. Before upload, the helper losslessly remuxes AAC into a finalized M4A
with a populated duration and sample index for Android MediaPlayer; fragmented
pipeline output is never uploaded directly. Final rewrites invalidate speculative
audio. No partial voice notes
are uploaded. Outbound hooks defer preparation until their final decision.

The helper stages audio in private temporary directories (0700, files 0600).
Incoming files are removed after transcription handoff; outgoing source files
remain until encrypted upload completes. Transfer errors, cancellation, timeout,
and helper shutdown clean up owned files. The temporary STT copy is plaintext;
the SimpleX transfer remains encrypted. A failed transfer produces a text notice.
On startup, the helper checks at most 20 recent direct chats and 20 items per
chat, retrying only the newest pending voice invitation created locally within
the last hour. Completed notes and older history are not replayed. Recovery
only emits metadata; native live authorization still precedes every download.
Generic attachments are ignored.

Completed assistant text alongside tool calls is sent immediately as an
intermediate text message, after the shared outbound hooks and leak checks.
Repeated flushes do not repeat accepted text. Tool status and private reasoning
are excluded. Optional tool-debug notifications use the existing global
`channels.show_tool_calls` setting and are text-only. Set it to `false` to hide
tool notifications while keeping assistant acknowledgments and updates.
The final answer is still delivered with its configured voice
note; intermediate text does not create additional voice notes. During a call,
that same narration already uses the existing live speech stream.

The CLI’s configured server list owns relay approval. Configure the official
file-relay presets used by your phone (including Flux when enabled there).
A note can reference several relay replicas; all must satisfy the CLI’s policy.
The adapter does not bypass this with `approved_relays=on`. A policy rejection
after a multipart file description arrives produces an immediate text notice.

Ordinary text follow-ups use the existing queue behavior unless `interrupt_on_new_message` is enabled. Speech onset cancels the current call scope immediately; a passive playback observation then records what audio was heard without starting another model turn.

## Calls and speech

Configure the owning agent's existing `transcription_provider` and `tts_provider`.
The adapter uses those providers; it does not create a separate model loop or
conversation store. Both global speech subsystems must also be enabled.

Only encrypted audio invitations are accepted. Video invitations and invitations
without a shared encryption key are rejected. The phone's call screen should
show encryption. Public SimpleX messaging and TURN relays are used by default;
neither needs access to message or encrypted call content. A configured external
model provider still receives agent prompts after decryption on your server.

Call playback uses a 48 kHz mono audio graph and a 64 kbps Opus sender ceiling.
A fidelity-oriented content hint is applied to the synthesized track. This
preserves the source model’s bandwidth without first reducing playback to
16 kHz. Opus can still adapt to network conditions and receiver limits.
Recognition uses a separate 16 kHz audio graph, keeping the existing PCM and
voice-detection timing contract. Voice-note encoding is independent of this path.

For Parakeet Unified live recognition, configure the owning agent's selected
`local_whisper` provider with an explicit loopback WebSocket endpoint:

```toml
[providers.transcription.local_whisper.local]
uri = "http://127.0.0.1:18162/v1/audio/transcriptions" # files and voice notes
stream_uri = "ws://127.0.0.1:18161/v1/audio/stream" # live PCM
# bearer_token uses the provider's existing secret configuration
```

`stream_uri` defaults absent. When set, it must use `ws` or `wss` with a host
that is exactly `127.0.0.1`, `[::1]`, or `localhost`, no username/password, and
no URL fragment. Remote endpoints and wildcard bind addresses are rejected
before a connection is opened, so PCM and the optional bearer token cannot be
sent to a non-loopback plaintext transport. The companion must implement the
Parakeet protocol: authenticated WebSocket, `ready` with `sampleRate` 16000 and
`streaming` true, binary mono PCM16 input, and `speech_start`, `partial`, and
`final` JSON events carrying `utteranceId`. The companion owns streaming ASR,
voice activity detection, noise reduction, and endpoint timing. Configure its
buffered attention profile there. Parakeet Unified's balanced 560 ms chunk plus
560 ms right context provides 1.12 s of algorithmic lookahead; that is separate
from end-of-speech silence and processing/network latency.

With this endpoint selected, microphone frames stream continuously in bounded,
memory-only queues. Partials stay ephemeral; only the finalized utterance enters
the existing conversation and model loop. Speech-start stops queued playback,
pending decoding, and synthesis, and cancels the preceding call's model turn
immediately without waiting for final transcription. This explicit call control
does not depend on the ordinary-message `interrupt_on_new_message` setting. A
stream failure ends the call rather than silently dropping PCM or switching to
batch recognition. Only one companion connection is owned by an admitted call;
ending it releases recognition resources. Peer grants, speech activation, and
endpoint selection are checked against live configuration during the call.

Without `stream_uri`, the adapter retains its bounded batch fallback: an energy
detector ends utterances after approximately 700 ms of silence, transcribes
continuous speech in 30-second chunks, and combines them into one user turn.
Model cancellation in that fallback still waits for a recognized utterance.

Playback receipts outlive model generation. Interrupting a clip records completed
segments, the partly played segment's text and elapsed/duration milliseconds, and
discarded queued audio. A passive delivery observation precedes the next spoken
user turn in the contact's conversation, including when generation had already
finished. The observation does not rewrite the stored assistant reply or change
the existing session backend's retention policy. Synthetic output is not
transcribed again.
The elapsed time is measured at the sender, so network and phone buffering make
it an estimate of playout, not an exact word boundary or proof of what was heard.
The agent is explicitly told that only part of the current segment was played.
Cancellation does not undo completed tool effects. The streaming detector does
not provide semantic turn-taking or guarantee that noise will never interrupt.

Outbound speech uses the existing sentence/paragraph segmenter and the agent's
TTS provider. Sanitized, leak-checked assistant text may become audible while the
model is streaming. Reasoning, tool protocol, and progress are excluded. When
outbound hooks are active, speech waits for their final decision. Already spoken
audio cannot be withdrawn; a rewrite of spoken content stops that speech worker
instead of replaying it. Text replies are also delivered to the SimpleX chat.

Group chats, generic file attachments, and agent-initiated calls are not handled.
The SimpleX client owns phone screen locking, Bluetooth routing, and background
execution. Adapter verification covers encrypted transport, playable voice-note
encoding, streamed call audio, interruption, and reply delivery through the
agent's SimpleX profile.

Cancellation stops future synthesis and playback. An already admitted bridge
request settles its acknowledgement before its owner exits. Lost final-delivery
acknowledgements are reported as uncertain and never authorize resending the
whole answer. This transport uses the existing session backend and introduces
no transcript migration or permanent-history store.

## Text formatting

Approved outbound text is converted from standard Markdown to SimpleX's inline
formatting before sending through the CLI. This covers ordinary messages,
intermediate narration and the text delivered alongside voice notes. Conversation
history and speech synthesis retain their original text.

Bold (`**text**` or `__text__`) becomes `*text*`; italics become `_text_` and
strikethrough becomes `~text~`. Headings become bold lines; lists and tables use
readable text layouts. Links retain a visible destination. SimpleX cannot nest
styles, so nested emphasis is flattened. Intraword emphasis becomes plain text
to preserve identifiers and words. Inline and fenced code, escaped source and
raw HTML are passed through verbatim outside headings; inline code in headings
keeps its content within one bold heading instead of nesting incompatible styles.
Horizontal rules become a Unicode text separator. Simple delimited TeX arrow
expressions (for example, `$\rightarrow$`, `$\to$`, or `\(\Rightarrow\)`)
become Unicode arrows. Unknown commands and structured math stay as source text;
code contents and link destinations are not converted. This does not add a full
code-block, HTML, or math renderer to SimpleX.

The helper uses a pinned Markdown lexer and never evaluates HTML or fetches
linked resources. Text is split at the existing 12,000-character limit without
splitting Unicode characters; JSON-encoded chunks also respect a byte budget; each converted emphasis span closes inside its
message. There is no formatting setting to synchronize with the model.

## Verification and rollback

To verify the Rust voice-note transfer against two temporary official CLI
profiles, set `SIMPLEX_CLI_PATH` to the official CLI binary and run:

```sh
cargo test -p zeroclaw-channels --features channel-simplex --lib \
  simplex::notes::tests::official_cli_round_trips_native_voice_note -- --ignored
```

This requires access to the public SimpleX relays.

The opt-in native call fixture runs the real daemon against the pinned SimpleX
browser client over public TURN/TLS. It uses simulated CLI signaling and local
test providers. It checks batch and streaming transcription, audible responses,
interruption receipts, hangup, and redial. With the test dependencies installed
in `contrib/simplex`, supply the TURN environment above and run:

```sh
SIMPLEX_NATIVE_DAEMON_TEST=1 ZEROCLAW_TEST_BINARY=/path/to/zeroclaw \
  node --test native-daemon.test.mjs
```

Chromium runs only as the caller in this fixture.

Run the Node tests from `contrib/simplex`. `ffmpeg` and `ffprobe` are required
for the voice-note tests:

```sh
npm ci --ignore-scripts
npm test
```

The default run includes checks that the Chromium launch always enables its
sandbox, gives the browser only the environment allowlist, closes a browser
after setup failure, and returns the stable startup error without retrying the
launch. The encrypted-call integration tests are opt-in because they use public
TURN relays:

```sh
export CHROMIUM_PATH=/usr/bin/chromium
export SIMPLEX_CALL_ASSETS="$HOME/.local/share/zeroclaw-simplex"
SIMPLEX_RTC_TEST=1 node --test rtc.test.mjs
```

That run checks encrypted audio in both directions and rejects mismatched
encryption keys. `SIMPLEX_CLI_TEST=1 npm test` additionally creates two
temporary CLI profiles and verifies live message creation, edits, finalization,
parsed formatting, and encrypted voice-note transfers in both directions
through public relays; `SIMPLEX_CLI_PATH` selects the CLI binary.
`SIMPLEX_DAEMON_TEST=1 node --test live-daemon.test.mjs` drives an isolated real
daemon and helper with mock model and SimpleX WebSocket endpoints. Build the
native binary first; `ZEROCLAW_TEST_BINARY` can select its path. This checks
status, streaming edits, tool narration, finalization, and conversation
continuity without contacting existing users or model services. Rust adapter
tests exercise peer denial, live policy changes, routing, and speech before
finalization. `SIMPLEX_RELAY_TEST=1 npm test` additionally exercises the real
helper through public TURN relays with simulated CLI signaling, including
speech detection and interruption. It does not contact phone users or invoke
model providers.

For an end-to-end check, send text and a voice note from Android. Confirm
transcription and text-plus-voice delivery with `output_modality = "voice"`.
Then start an audio call from Android. Confirm the encryption indicator, speak,
hear the streamed reply, and interrupt it. Check that playback stops and stale
queued audio does not resume. Confirm that the next reply accounts for the
interruption and the same contact's text chat retains the call's conversation
context. Screen locking and Bluetooth routing remain client-owned behavior;
this adapter does not modify the phone application's lifecycle or audio routes.

Disable `calls_enabled` to stop admitting calls, or disable this channel and
reload the daemon to disconnect the helper. Stop the CLI service if desired.
Preserve the SimpleX databases and existing ZeroClaw transcripts; removing
the adapter does not require erasing either. `SimpleX event processing failed` and
`Live call speech update failed` identify adapter failures in the daemon log.
