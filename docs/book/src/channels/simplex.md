# SimpleX

The optional `channel-simplex` adapter uses the official SimpleX CLI for
identities, encrypted messaging, and call signaling. ZeroClaw handles direct
text, live replies, and voice notes in Rust. Builds with `simplex-native-call`
(which is also included in `channels-full`) support incoming encrypted audio
calls in Rust.

When upgrading an earlier SimpleX configuration, remove the obsolete
`bridge_command` setting and stop the old helper. Keep the same CLI endpoint
and database so contact IDs and peer grants carry over. For calls, supply the
TURN username and password to the daemon as `SIMPLEX_TURN_USERNAME` and
`SIMPLEX_TURN_PASSWORD`, and restart ZeroClaw. The media path uses
`turn.simplex.im:443` over TLS and offers no direct ICE route. If you use only
messages and voice notes, leave `calls_enabled` off; no TURN credentials are
needed.

The adapter is an opt-in built-in while the registry plugin interface lacks
the process and live speech capabilities it needs. The intended direction is
to move optional channels to registry plugins as those capabilities become
available. Placement of this adapter and its shared channel lifecycle hooks
still requires Core Team agreement under that migration plan (#8850).

## Pair a phone

Use a build with `agent-runtime` and `channel-simplex`. For a new agent,
run `zeroclaw quickstart`, open **Channels**, add a new channel and choose
**SimpleX**. For an existing agent, run this in an interactive terminal.

```sh
zeroclaw channel setup simplex
```

1. Select the agent if prompted. The standalone command uses the alias
   `personal` by default. Pass `--alias phone` to choose another unused alias.
2. On Linux x86-64 with glibc, choose automatic setup to install or reuse
   the [official SimpleX CLI v7.1.6](https://github.com/simplex-chat/simplex-chat/releases/tag/v7.1.6).
   After confirmation, ZeroClaw checks the pinned SHA-256 digest and starts
   a dedicated bot on guest loopback. Alternatively, start a dedicated CLI
   as described below and choose its port. Other platforms use this second path.
3. Scan the private invitation with SimpleX on your phone within three
   minutes. Only confirm the contact if you initiated that connection.
   Approval lets this contact use the selected agent's tools and permissions.
   Calls and file transfers stay off.
4. If your phone uses Flux, approve the optional Flux download prompt.
   This saves the six official Flux file relays in the dedicated SimpleX
   profile. They may see your IP address when you download a file. Declining
   leaves the server list unchanged.
5. Finish quickstart if applicable. Start or restart the daemon, then send
   a new message from the phone.

The wizard binds the numeric ID matching the invitation's connection, even
when other contacts are present. Declining leaves the config unchanged.
The CLI may retain its local identity and contact even after cancellation.
Automatic setup stores the executable and private `simplex/<alias>` databases
under the profile data directory. Back up the databases and configuration
together while the daemon is stopped. Never reuse grants with a replacement
database. The listener starts the verified executable on each managed launch
and refuses to recreate a missing identity. Existing externally managed
channels keep their own service lifecycle.

## Manual installation

Build with `cargo build --release --features channel-simplex` for messages and
voice notes, or build with `--features simplex-native-call` for calls. Add
`embedded-web` if you also want the bundled dashboard. The Rust transport
does not run Node, Chromium, ffmpeg, or ffprobe.

For manual setup, the official SimpleX CLI
remains an external dependency: install and run it for your platform. For
calls, supply TURN credentials through the daemon environment.

Calls run entirely in-process. Encrypted audio, RTP, and the WebRTC peer
connection are handled by the Rust `simplex-native-call` feature, so there is no
browser subprocess and no separate asset directory to install.

Create a private directory for the SimpleX databases and run the CLI with a
loopback WebSocket API (for example, port 5225). Use a service with `UMask=0077`
and do not expose that API: the official CLI API has no authentication.
The official CLI's [local WebSocket server](https://github.com/simplex-chat/simplex-chat/blob/stable/apps/simplex-chat/Server.hs)
uses plaintext WebSockets, not TLS. This is a deliberate local IPC boundary,
not a secure remote transport. ZeroClaw accepts only `ws` URLs whose host is
exactly `127.0.0.1`, `[::1]`, or `localhost`, with no username or password.
Remote hosts, wildcard addresses, and `wss` are rejected because the CLI API itself has no
authentication. Keep this connection on the same machine; do not expose it
through a LAN listener or reverse proxy. Local processes able to access the
socket can control the CLI identity; use it only on a trusted host.

```sh
mkdir -m 700 -p "$HOME/.zeroclaw/data/simplex"
umask 077
"$HOME/.local/share/zeroclaw-simplex/simplex-chat" \
  -d "$HOME/.zeroclaw/data/simplex/agent" -p 5225 \
  --create-bot-display-name Assistant
```

The CLI distributes events across connected WebSocket clients. The running
adapter shares its listener connection with commands, including health checks
and file transfers. Use a dedicated CLI profile and avoid connecting a second
WebSocket client while the adapter is running. A second client can consume
incoming messages, call signaling or file completion events.

Before starting the adapter, create a one-time invitation with the CLI's
`/_connect <userId>` API, connect from Android, and retrieve the numeric contact ID with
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
reload the daemon after changing the CLI endpoint.

To restrict tools for one SimpleX instance, set `excluded_tools = ["shell"]`
in its channel block. The shared channel policy applies the current list to
each new turn, including voice notes and calls. The default list is empty.

## Files and images

Set `attachments_enabled = true` in the SimpleX channel instance to enable
file transfers. Leave it off to keep the default text and voice behavior.
On connection and when this setting changes, ZeroClaw sets the dedicated
SimpleX bot profile's Files preference to match. This affects all contacts
on that profile, including when you run the CLI separately. Contact-specific
preferences can still restrict attachments.

Only admitted direct contacts can transfer files. Each file is limited to
5 MiB. The CLI decrypts incoming files into private staging and the adapter
copies them into a new directory in the owning agent's workspace. Treat
received files as untrusted. The workspace copy persists until you remove it.

For outbound files, also set `attachments_enabled = true` in the recipient's
peer group and include the owning agent in its `agents` list. Immediate
`send_via` attachments and final replies both use this opt-in. Receiving
files does not grant permission to send workspace files.

Final-reply attachments require full autonomy and an available `send_via`
tool. If the channel excludes it or the tool requires approval, inline
markers cannot send files. Use the normal tool flow for approval. The agent can write `<<file:images/example.png>>` on a separate line
outside code or quotes. The path must pass workspace and file-read policy.
URLs and runtime configuration files are refused. The limits in
`[tools.send_via]` apply, with a ceiling of 16 files and 16 MiB per reply.
Images are identified from their bytes. File delivery follows text delivery,
so a failed upload does not cause a second copy of the text.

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
edit. Items outside the bounded history scan can remain unfinished.

## Voice notes

Incoming direct voice notes are downloaded only after checking the live peer
grant and transcription limits. They use the owning agent’s transcription
provider and enter the same conversation as text. `transcription.max_duration_secs`
sets the duration limit; the transport also caps each note at 5 MiB (or the smaller
`transcription.max_audio_bytes`). For ten-minute input, set the duration to 600.
The native decoder checks the actual file duration before transcription.

`peer_groups.<name>.output_modality` controls replies: `voice` sends both text and
a native M4A voice note, `text` sends text, and `mirror` follows the incoming
message type. This does not require `calls_enabled`. Speech is prepared from
approved streaming text and joined with one AAC encode when the final response
is ready. Before upload, the adapter muxes AAC into a finalized M4A
with a populated duration and sample index for Android MediaPlayer; fragmented
pipeline output is never uploaded directly. Final rewrites invalidate speculative
audio. No partial voice notes
are uploaded. Outbound hooks defer preparation until their final decision.

The adapter stages audio in private temporary directories (0700, files 0600).
Incoming files are removed after transcription handoff; outgoing source files
remain until encrypted upload completes. Transfer errors, cancellation, timeout,
and adapter shutdown clean up owned files. The temporary STT copy is plaintext;
the SimpleX transfer remains encrypted. A failed transfer produces a text notice.
On startup, the adapter checks at most 20 recent direct chats and 20 items per
chat, retrying only the newest pending voice invitation created locally within
the last hour. Completed notes and older history are not replayed. Recovery
only emits metadata; native live authorization still precedes every download.
Recovery skips ordinary files and images to avoid importing old downloads.

Completed assistant text alongside tool calls is sent immediately as an
intermediate text message, after the shared outbound hooks and leak checks.
Repeated flushes do not repeat accepted text. Tool status and private reasoning
are excluded. Optional tool-debug notifications use the existing global
`channels.show_tool_calls` setting and are text-only. Set it to `false` to hide
tool notifications while keeping assistant acknowledgments and updates.
The final answer is still delivered with its configured voice
note; intermediate text does not create additional voice notes. During a call,
that same narration already uses the existing live speech stream.

### When a phone voice note fails before transcription

A phone can upload a voice note to Flux even when the bot only knows
SimpleX Chat file servers. The CLI checks every replica in the invitation.
An unknown relay can reset a download to pending and trigger a failure reply
even when outgoing audio works.

For an existing pairing, stop the daemon, keep an externally managed SimpleX
CLI running, and run `zeroclaw channel setup simplex --alias personal` with
your configured alias. Confirm the Flux prompt and restart the daemon.
This preserves the pairing. Avoid simultaneous server edits during setup.
The listener can retry the newest pending voice invitation per direct chat
from the last hour. Send a fresh note if the old invitation has expired.

The CLI recognizes disabled file servers for downloads. Setup adds only
missing [official Flux addresses](https://github.com/simplex-chat/simplex-chat/blob/v7.1.6/src/Simplex/Chat/Operators/Presets.hs#L118-L128)
with uploads disabled. Existing servers and their upload settings stay in
place. The CLI validates the list before saving. The adapter never uses
`approved_relays=on` or learns server addresses from an incoming file.
To undo this choice, remove the added custom Flux entries in the dedicated
CLI profile. Disabling uploads alone leaves them known for downloads.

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

Call playback uses a 48 kHz mono audio graph with native Opus encoding.
This preserves the source model’s bandwidth without first reducing playback to
16 kHz.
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
Speech onset interrupts playback and the preceding turn; transcription of
the next utterance waits for the batch boundary.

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

Group chats and agent-initiated calls are not handled.
The SimpleX client owns phone screen locking, Bluetooth routing, and background
execution. The Rust tests cover encryption, voice-note encoding, and call
interruption and delivery at mocked transport boundaries. A live phone test
is still needed to verify the complete native-only path.

Cancellation stops future synthesis and playback. An already admitted CLI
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

The adapter uses a Rust Markdown parser and never evaluates HTML or fetches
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

The adapter tests run in Rust and need no Node, Chromium, ffmpeg, or ffprobe:

```sh
cargo test -p zeroclaw-channels --no-default-features \
  --features channel-simplex --lib simplex
cargo test -p zeroclaw-channels --no-default-features \
  --features simplex-native-call --lib simplex
cargo test -p zeroclaw-channels --no-default-features \
  --features simplex-native-call --test live_voice_session
cargo test -p zeroclaw-config --lib simplex
cargo test -p zeroclaw-providers --test transcription_stream
```

The default run exercises peer admission, live policy changes, routing,
CLI command acknowledgements, recovery, encryption vectors and speech before
finalization. To verify public TURN allocation and UDP exchange, set
`SIMPLEX_TURN_TEST_HOST`, `SIMPLEX_TURN_TEST_PORT`,
`SIMPLEX_TURN_TEST_USERNAME`, and `SIMPLEX_TURN_TEST_PASSWORD`, then run:

```sh
cargo test -p zeroclaw-channels --no-default-features \
  --features simplex-native-call --lib public_turn_allocates_and_exchanges_udp -- --ignored
```

This relay check is not a complete call to a phone. The official CLI voice-note
round trip and public TURN test are opt-in and are not run in ordinary CI.

For an end-to-end check, send text and a voice note from Android. Confirm
transcription and text-plus-voice delivery with `output_modality = "voice"`.
Then start an audio call from Android. Confirm the encryption indicator, speak,
hear the streamed reply, and interrupt it. Check that playback stops and stale
queued audio does not resume. Confirm that the next reply accounts for the
interruption and the same contact's text chat retains the call's conversation
context. Screen locking and Bluetooth routing remain client-owned behavior;
this adapter does not modify the phone application's lifecycle or audio routes.

Disable `calls_enabled` to stop admitting calls, or disable this channel and
reload the daemon to disconnect the adapter. Stop the CLI service if desired.
Preserve the SimpleX databases and existing ZeroClaw transcripts; removing
the adapter does not require erasing either. `SimpleX event processing failed` and
`Live call speech update failed` identify adapter failures in the daemon log.
