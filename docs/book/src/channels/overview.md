# Channels: Overview

A **channel** is a messaging surface the agent talks through. One ZeroClaw instance can bind multiple channels simultaneously: the same agent can answer in Discord, Telegram, email, and over the REST gateway without you running separate processes.

An agent lists the channels it answers on; see [Agents](../agents/overview.md) for how channels attach to an agent (and how a [peer group](./peer-groups.md) lets agents on a shared channel address each other).

Channels are implementations of the `Channel` trait in `zeroclaw-api`. Each one is feature-gated at compile time, so a minimal build only includes the channels you want.

The default ZeroClaw build includes a lean channel bundle: ACP, webhook, email, Telegram, Discord, and filesystem. These cover local/editor sessions, gateway ingress, and common first-run external messaging without compiling every bundled platform integration. Standard release archives add Git, Lark, and WhatsApp Web; the Android archive omits WhatsApp Web for target compatibility. Only the two ARM32 archives and Android retain [native Matrix](./matrix.md). For source installs that need the historical broad channel set, run `install.sh --source --preset full`, build with `--features channels-full`, or use individual `channel-*` features for selective builds:

<div class="os-tabs-src">

#### sh

```sh
./install.sh --source --preset full
cargo build --features channels-full
cargo build --no-default-features --features "agent-runtime,gateway,channel-slack"
```

</div>

## Categories

### Chat platforms

Real-time messaging where the agent can hold a conversation, get notified of new messages via push or long-poll, and reply as a bot user.

| Channel | Feature flag | Dedicated guide |
|---|---|---|
| Matrix | `channel-matrix` | [Matrix](./matrix.md) |
| XMPP / Prosody | `channel-xmpp` | [XMPP](./xmpp.md) |
| Telegram | `channel-telegram` | [Telegram](./telegram.md) |
| Discord | `channel-discord` | [Discord](./discord.md) |
| Slack | `channel-slack` | [Slack](./slack.md) |
| Mattermost | `channel-mattermost` | [Mattermost](./mattermost.md) |
| Microsoft Teams | `channel-msteams` | [Microsoft Teams](./msteams.md) |
| Zulip | `channel-zulip` | [Zulip](./zulip.md) |
| LINE | `channel-line` | [LINE](./line.md) |
| Nextcloud Talk | `channel-nextcloud` | [Nextcloud Talk](./nextcloud-talk.md) |
| Signal | `channel-signal` | [Signal](./signal.md) |
| WhatsApp Cloud API | `channel-whatsapp-cloud` | [WhatsApp](./whatsapp.md) |
| WhatsApp Web | `whatsapp-web` | [WhatsApp](./whatsapp.md) |
| WeCom (Bot Webhook / AI Bot WS) | `channel-wecom`, `channel-wecom-ws` | [Other chat platforms](./chat-others.md) |
| Sendblue (iMessage/SMS) | `channel-sendblue` | [Other chat platforms](./chat-others.md#sendblue-imessagesms-any-os) |
| iMessage, WeChat personal iLink Bot, DingTalk, Lark, QQ, Mochat, Notion | per channel | [Other chat platforms](./chat-others.md) |

### Social & broadcast

One-to-many or public-feed integrations.

| Channel | Feature flag | Protocol / service |
|---|---|---|
| Bluesky | `channel-bluesky` | AT Protocol |
| Nostr | `channel-nostr` | NIP-01 relays |
| Twitter / X | `channel-twitter` | API v2 |
| Reddit | `channel-reddit` | JSON API |

See [Social channels](./social.md).

### Developer platforms

| Channel | Feature flag | Protocol / service |
|---|---|---|
| Git | `channel-git` | Git forge behind a provider seam (GitHub, Gitea, Forgejo); REST polling of issues, PRs, CI runs & releases with per-event routing |

See [Git](./git.md).

### Email

| Channel | Feature flag | Notes |
|---|---|---|
| IMAP / SMTP | `channel-email` | Classic poll-based inbox |
| Gmail Push | `channel-email` | Google Pub/Sub push notifications: real-time, no polling |

See [Email](./email.md).

### Voice & telephony

| Channel | Feature flag | Service |
|---|---|---|
| ClawdTalk | `channel-clawdtalk` | Telnyx SIP real-time voice |
| Voice Call | `channel-voice-call` | Twilio / Telnyx / Plivo |
| Voice Wake | `voice-wake` | Local wake-word detection |
| TTS | always compiled with channel support | Outbound speech synthesis (OpenAI, ElevenLabs, Google Cloud, Edge, Piper) |

See [Voice & telephony](./voice.md).

### Webhooks & programmatic

| Channel | Feature flag | Shape |
|---|---|---|
| Webhook | `channel-webhook` | Inbound HTTP → agent |
| CLI | always on | Local stdin/stdout |
| Gateway REST/WS | `gateway` (enabled by default) | HTTP + WebSocket |
| ACP (Agent Client Protocol) | `channel-acp-server` | JSON-RPC 2.0 over stdio: editor/IDE sessions |

See [Webhooks](./webhook.md) and [ACP](./acp.md).

### Event sources

Input-only transports that feed events into the agent loop or the SOP engine. They have no outbound reply; each one is also a [SOP fan-in](../sop/fan-in/overview.md).

| Channel | Feature flag | Shape |
|---|---|---|
| MQTT | `channel-mqtt` | Broker messages → agent or SOP |
| AMQP | `channel-amqp` | Broker deliveries → agent or SOP |
| Filesystem | `channel-filesystem` | Path changes → agent or SOP |

See [MQTT](./mqtt.md), [AMQP](./amqp.md), and [Filesystem](./filesystem.md).

### Plugin channels

Some channels ship as WASM plugins in the plugin registry rather than as
compiled-in features. Installing one needs no rebuild of ZeroClaw:

| Channel | Plugin | Guide |
|---|---|---|
| IRC | `irc` | [`irc` plugin](https://github.com/zeroclaw-labs/zeroclaw-plugins/tree/main/plugins/irc) |
| Twitch | `twitch` | [`twitch` plugin](https://github.com/zeroclaw-labs/zeroclaw-plugins/tree/main/plugins/twitch) |

Install a plugin channel, bind it to an alias, and route `plugin.<alias>` to
an agent like any other channel:

```sh
zeroclaw plugin install twitch
zeroclaw plugin bind twitch --channel-alias stream --egress declared
```

See [Activating a channel plugin](../plugins/writing-a-channel-plugin.md#activating-a-channel-plugin)
for the config the binding writes, and
[Declaring and granting egress](../plugins/index.md#declaring-and-granting-egress)
for granting a server the package does not declare, as an IRC server.

#### Moving from the built-in IRC or Twitch channel

Earlier builds compiled IRC and Twitch in. Their `[channels.irc.<alias>]`
and `[channels.twitch.<alias>]` sections are now retired keys. Each load
drops them and prints a notice naming the plugin to install. The next save
removes them from `config.toml`, credentials included, and
`zeroclaw config migrate` removes them immediately.

That is not the only copy on disk. `zeroclaw config migrate` first copies the
whole original file to `config.toml.backup`, which keeps the old IRC SASL or
NickServ password and Twitch OAuth token until a later migration replaces it.
Any `config.toml.v<version>.backup` an earlier upgrade kept, and any copy you
made yourself, holds them too (see
[Config lifecycle](../architecture/config-lifecycle.md)). Treat those files as
secret material. Delete them once the plugin binding is delivering messages
and you no longer need to roll back to a build with the built-in channel.
Rotate the credential if a copy may have been exposed.

## Configuration

Modern channel instances are configured under `[channels.<type>.<alias>]`, with `default` as the common first alias. Set them through any config surface:

{{#config-where channels}}

Secrets (bot tokens, API keys, passwords) are stored encrypted; set them through the gateway, zerocode, or `zeroclaw config set` (masked), never in plaintext. A secret field reserves the prefixes `enc2:` and `enc:` for stored ciphertext: a value that begins with either is decrypted at load, so a literal credential that happens to begin that way is not used as written and normally stops the config from loading, with or without encryption at rest. Store such a credential in 1Password and set the field to its `op://vault/item/field` reference instead; the reference resolves to the exact literal. The `channels` entry on an agent binds a channel alias to that agent. Field names differ per channel; `zeroclaw config schema` is the authoritative list. Fields that recur across many channels:

| Key | What it does |
|---|---|
| `enabled` | On/off without removing the section |
| `mention_only` | Ignore messages that don't @-mention the bot (chat platforms) |
| `proxy_url` | Per-channel proxy (http/https/socks5/socks5h); overrides global `[proxy]` |
| `excluded_tools` | Tools withheld from the model when answering on this channel |
| `draft_update_interval_ms` | Streaming edit cadence (default 500 ms) |
| `approval_timeout_secs` | Seconds to wait for operator approval on `always_ask` tools before auto-denying |

Inbound senders are gated through [peer groups](./peer-groups.md). Some channels also expose explicit channel-level grants, such as Telegram's `trusted_groups` and `trusted_dm_users`, which admit members of listed groups or topics, or listed direct-message senders, without replacing the sender allowlist or granting approval authority. When a group has only topic entries, those topics become the group's complete allowlist and all other messages in that group are ignored; the exact `"*"` group wildcard admits every group and topic.

### Tool-round progress status

`channels.tool_status_mode` controls the draft progress status emitted after the model requests tool calls. It applies globally to the shared channel orchestrator and CLI streaming status output, and is read from the live config at turn start. Gateway web chat, ZeroCode, RPC, and ACP agent turns do not emit this channel draft status and are unchanged.

| Mode | Draft status |
|---|---|
| `thinking` (default) | Liveness-only `🤔 Thinking...` / `🤔 Thinking (round N)...` line |
| `detailed` | Legacy tool-call summary with the tool-call count and elapsed seconds |
| `off` | No tool-round status line or per-tool start/completion progress lines |

`off` suppresses the tool-round status line and the per-tool `⏳ <tool>` / `✅ <tool> (Xs)` draft progress lines; other draft updates and the final reply are unchanged. Channel draft policies still apply: Telegram drops raw progress status text and renders typed lifecycle/reasoning progress according to its own settings, so `detailed` does not expose the tool-call count there; Slack normalizes legacy status lines to its lifecycle labels, so `detailed` appears as its standard planning status rather than the tool-call count; Lark, Matrix, and ordinary draft surfaces render the emitted status text subject to their own scrubbing and limits. `channels.show_tool_calls` still controls separate observer tool-notification messages, not this draft status. Set the mode with `zeroclaw config set channels.tool_status_mode thinking`.

### Model fallback notices

`channels.model_fallback_notice` controls notices for ordinary fallback to a different model within the same provider family. The default is `off`. Cross-family fallback notices and safeguard notices keep their existing behavior in every mode.

| Mode | Delivered notice |
|---|---|
| `off` | No ordinary same-family model fallback notice |
| `redacted` | A generic notice that a fallback model served the reply, without provider or model identifiers |
| `detailed` | The requested and served provider/model identifiers |

The setting applies globally to all channels that use the shared channel orchestrator. Choose the mode for every audience that can receive a reply, including shared rooms and public channels. `detailed` exposes routing identifiers to those audiences; `redacted` reports recovery without those identifiers. There are no per-channel overrides.

This setting does not control fallback notices in gateway web chat, ZeroCode, or RPC sessions; those use the agent turn path and retain their existing detailed notices with provider and model identifiers.

Set the mode through ZeroCode Config or another supported config editor, or use:

```bash
zeroclaw config set channels.model_fallback_notice redacted
```

The orchestrator reads the current live config when it delivers the reply, so a published mode change can affect a turn already in progress. Saving a file alone does not update a running daemon's live config. Use the existing config publication and reload paths described in [Config lifecycle](../architecture/config-lifecycle.md#saved-vs-applied); standalone CLI writes take effect on the next load or reload.

These notices are added only to outbound delivery. Stored assistant history keeps the model's response without the notice, so later turns do not receive this delivery metadata as conversation content. Attribution must identify a successful fallback to a different model before a notice is added; same-family, same-model profile changes remain indistinguishable in the current attribution record.

### Acknowledgement reactions

`channels.ack_reactions` (default `true`) controls whether the shared channel orchestrator reacts to an inbound message while the agent works. The emoji themselves are configurable under `[channels]`:

| Key | Default | What it does |
|---|---|---|
| `ack_reaction_in_progress` | 👀 | Added to the inbound message while the agent works. An empty string disables the in-progress acknowledgement. |
| `ack_reaction_done` | ✅ | Replaces the in-progress acknowledgement once the turn completes. An empty string withdraws the acknowledgement and adds nothing. |
| `ack_reaction_error` | ⚠️ | Replaces the in-progress acknowledgement when the turn fails. An empty string withdraws the acknowledgement and adds nothing. |

Slack, Matrix, and Lark instances override each value per alias; an override that is left out keeps the global value.

```toml
[channels]
ack_reaction_in_progress = "👀"

[channels.slack.work]
ack_reaction_in_progress = "⏳"
ack_reaction_done = ""
```

With that config the Slack `work` instance shows ⏳ while the turn runs and leaves no reaction behind when it finishes.

On Slack the value is either a Unicode emoji (`⏳`) or a Slack short name (`:hourglass_flowing_sand:`). Names outside the built-in Unicode-to-name map are passed to the Slack reactions API with their colons trimmed, so workspace emoji work too. Channels that translate acknowledgement emoji into their own vocabulary, such as the Git forge channels, skip a configured emoji they cannot express.

Telegram is not covered by these emoji settings. It posts its own acknowledgement from the fixed set Telegram accepts (⚡️, 👌, 👀, 🔥, 👍) and honours `ack_reactions` only as an on/off switch, because a Telegram bot has one reaction slot per message and a narrower allowed emoji set than Slack or Matrix. Because that reaction is posted by the channel rather than the orchestrator, cleanup still clears it when `ack_reaction_in_progress` is empty: an empty value means the orchestrator adds nothing, not that Telegram has nothing to withdraw. `ack_reactions = false` is the only way to leave a Telegram message reaction-free.

Lark's inbound fast-ack uses the same resolved in-progress emoji, so the reaction the channel adds is the one the orchestrator later withdraws.

### Provider fallback footer

When a reply is served by a different provider than the one requested, channel delivery tells the audience, naming both providers and the served model. `channels.provider_fallback_footer` decides where that notice goes:

| Value | What the audience gets |
|---|---|
| `inline` (default) | The notice appended to the reply, after a `---` line. |
| `separate` | The reply on its own, then the notice as a second message right behind it, in the same thread. The reply can be forwarded or copied without the notice. |

```bash
zeroclaw config set channels.provider_fallback_footer separate
```

With `separate`, the notice is sent only after the reply was delivered, is never voiced, and is not stored in the conversation history. If sending it fails, the failure is logged and the turn is unaffected. The model-naming line the channel footer adds beside a server-side safeguard notice follows the same setting.

This setting affects channel delivery only: agent turns (gateway web chat, ZeroCode, RPC sessions, scheduled jobs) are unchanged, as are `channels.model_fallback_notice` (same-family fallback, above) and the safeguard notices. Like `model_fallback_notice`, it is global, has no per-channel override, and is read from the live config when the reply is delivered.

## Recovery when session persistence fails

The shared orchestrator checkpoints completed tool exchanges before publishing
a final answer. If that write fails, it sends the incomplete-operation notice
instead of the model's final answer and suppresses the terminal recovery marker.
The in-memory history is reconciled with the accepted persisted rows, so a
restart does not imply that an unrecorded tool result was saved.

A superseded or cancelled turn also sends this notice if its checkpoint fails.
A timed-out turn whose checkpoint fails sends the incomplete-operation notice
instead of the timeout message. Ordinary cancellation without a checkpoint
failure keeps its existing behavior.
Operators should verify completed external effects before retrying an incomplete
operation. The notice does not mean those effects were rolled back.

## Streaming capability

Channels declare what kind of streaming they support: see [Providers → Streaming](../providers/streaming.md) for the capability matrix and what `supports_draft_updates` / `supports_multi_message_streaming` mean.

## Adding a channel

Implementing a new channel means adding a file to `crates/zeroclaw-channels/src/` that implements the `Channel` trait. The canonical reference is any existing channel of similar shape: `discord.rs` for push-based, `email_channel.rs` for polling, `webhook.rs` for HTTP-driven.
