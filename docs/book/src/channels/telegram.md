# Telegram

Run a ZeroClaw agent as a Telegram bot over long polling. No public URL or
webhook is required. This guide starts with the runtime wiring, then walks from
bot creation through the first authorized conversation.

## How the current implementation is wired

Telegram setup has separate sources of truth. The channel block owns the
Telegram connection, the agent block owns routing, peer groups own sender
authorization, and the optional `trusted_groups` and `trusted_dm_users` lists
add group-, topic-, and direct-message admission:

```mermaid
flowchart LR
    T["channels.telegram.home<br/>token and channel behavior"] --> C["TelegramChannel<br/>alias = home"]
    P["matching peer groups<br/>authorized Telegram identities"] --> C
    TG["channels.telegram.home.trusted_groups<br/>trusted group or topic scopes"] --> C
    TD["channels.telegram.home.trusted_dm_users<br/>trusted DM user IDs"] --> C
    G["Telegram Bot API<br/>getUpdates long poll"] --> C
    C -->|"authorized ChannelMessage"| R["AgentRouter"]
    A["agents.primary<br/>channels includes telegram.home"] --> R
    R --> L["agent turn and Telegram reply"]
```

`collect_configured_channels` constructs one `TelegramChannel` for every
enabled, agent-owned alias. The channel resolves matching peer-group members
from the shared `Config` when each message arrives. It accepts either the
sender's numeric Telegram user ID or username, then hands an authorized
`ChannelMessage` to the shared channel dispatch and agent-turn lifecycle.

There is no `allowed_users` field under `[channels.telegram.<alias>]`.
Sender authorization lives in [Peer Groups](./peer-groups.md); that page is the
canonical reference for peer-group fields, matching, and multi-agent behavior.
Telegram also supports opt-in channel-level grants, `trusted_groups` and
`trusted_dm_users`, described below.

## Streaming voice preparation

When Telegram draft streaming and voice replies are enabled, speech synthesis
can start while the model is still generating text. The opening chunk is a
sentence grown to at least 60 characters when possible, capped at 280; later
chunks follow paragraphs with a 1,200-character ceiling. Smaller configured
TTS limits cap these boundaries as well, including unbroken Unicode text.
Incomplete paragraphs remain buffered until their boundary or finalization.

Each draft owns one synthesis worker. Token updates replace a bounded latest
text snapshot rather than creating an unbounded work queue. Only sanitized,
leak-checked assistant text enters preparation; reasoning and tool-status text
do not. A new assistant phase or rewritten final response discards incompatible
speculative audio. Cancellation drops the draft's worker. Installed outbound
hook handlers make synthesis wait for final approval so a hook can reject or
rewrite the text before it reaches the TTS provider. An enabled hook runner
with no installed handlers does not defer synthesis. Preparation reads the
current per-turn route on every text update; text-only or redirected replies
cancel preparation for the original destination. Segments sent before a route
change cannot be retracted from the configured provider.

Finalization waits for the worker, reuses matching completed clips and encodes
one OGG/Opus file for one Telegram voice upload. There is no quiet-period timer
and no shared audio buffer between replies. Text delivery still follows
the existing peer modality and per-turn voice routing. Non-streaming sends
synthesize after the response is complete. Rejected or empty speech and
synthesis/upload failures retain the existing voice-error logging behavior.
Explicit voice finalization transfers the prepared job before cancelling the
draft placeholder. A failed preview deletion is logged and cannot veto the
final reply; cleanup waits at most two seconds. If pacing drops a final
operation, it also cancels the owned draft and prepared speech. If speculative
synthesis failed, final delivery makes one fresh synthesis attempt using only
the approved final text; it never uploads
partially prepared audio. A failed final attempt is logged without further retries.

This reduces the remaining synthesis work after generation, rather than
removing it: a slower TTS backend can build a backlog, and the final encode and
upload still take time. ffmpeg with libopus remains required. Audio staging uses
private temporary files and, on Unix, a directory created with mode `0700`;
owned temporary paths are removed on success, error or task cancellation.
No separate live-call transport is introduced.

## 1. Create a Telegram bot

1. Open [@BotFather](https://t.me/BotFather) in Telegram.
2. Send `/newbot` and follow the prompts for a display name and username.
3. Copy the bot token. Telegram's
   [official tutorial](https://core.telegram.org/bots/tutorial#obtain-your-bot-token)
   covers the same flow.

Treat the token like a password. Anyone who has it can control the bot. Do not
paste it into `config.toml`, logs, screenshots, or source control.

## 2. Configure an alias and attach it to an agent

This guide uses `home` as the channel alias and `primary` as the agent alias.
The alias is ZeroClaw's local name for this bot instance; it does not have to
match the Telegram bot username.

Set the token through the masked secret prompt, then enable the channel:

```sh
zeroclaw config set channels.telegram.home.bot_token
zeroclaw config set channels.telegram.home.enabled true
```

List your agent aliases, then add `telegram.home` to the intended agent's
existing channel list. Omitting the value opens the list editor, so you can add
the new entry without discarding other channel bindings:

```sh
zeroclaw agents list
zeroclaw config set agents.primary.channels
```

Afterward, the relevant non-secret structure is equivalent to:

```toml
[channels.telegram.home]
enabled = true
# bot_token is stored encrypted after the masked `config set` prompt

[agents.primary]
channels = ["telegram.home"]
```

Replace `primary` with an existing agent that already has a working model
provider and risk profile. Once any agent in the config declares a `channels`
list, a channel that is enabled but not present in an enabled agent's
`channels` list is not started. If no agent declares any channel bindings,
ZeroClaw falls back to legacy routing instead: every enabled channel is
started and served by the resolved default enabled agent. Declare explicit
bindings as shown above so an unlisted bot is genuinely inactive rather than
silently running under the default agent.

### Command menu

Set `channels.telegram.<alias>.register_commands = false` to skip the startup `setMyCommands` call that publishes the bot command menu; plain text commands such as `/new` still work, and any menu already on the bot is left untouched. Default: `true`.

### Tables and rich messages

Telegram HTML has no table tag. Markdown tables are sent as preformatted text
so a grid stays together instead of being split mid-row or read as inline HTML.
A table longer than one Telegram message continues on the next message with
its header repeated.

Set `rich_messages = true` on the channel alias to send final replies with Bot
API `sendRichMessage`. Headings, lists, quotes, and tables then render
natively. Some clients still show those messages as unsupported, so leave the
flag off unless every client in use can render them.

```toml
[channels.telegram.home]
rich_messages = true
```

Tables wider than 20 columns stay fenced as code, which is the Bot API column
limit. A fenced table longer than one rich message continues as code: each
piece closes the fence, and the next piece opens it again, so the text after
the table stays outside the block. If `sendRichMessage` fails, the reply is
sent as HTML. A retry continues after the HTML pieces Telegram already
accepted. Draft updates while a reply is still being written stay plain text.

Inbound updates that carry only `rich_message` (including a reply to one of
those messages) are projected to GitHub-flavored markdown before the agent
sees them. The same markdown is what the WebUI chat already renders for
assistant messages: headings, lists, quotes, tables, and fenced code. A
Telegram client that does not implement Bot API 10.1 still shows its own
"message is not supported" placeholder for the native rich bubble; that
placeholder is client-side and is not the text ZeroClaw stores.

### Captioned media

When an outbound message contains both text and an `[IMAGE:...]`,
`[VIDEO:...]`, or `[DOCUMENT:...]` marker, the first such marker carries the
text as its caption instead of the text going out as its own message; further
media in the same message is sent without a caption. Captions are rendered
from markdown as Telegram HTML, matching the text-message path. If Telegram
rejects the caption, the attachment is retried without it and the text is sent
as a separate message.

The Bot API also accepts captions on audio and voice messages, but ZeroClaw
keeps the text next to `[AUDIO:...]` and `[VOICE:...]` markers in its own
message so the marker grammar behaves the same on every channel. A message
whose text is longer than the Bot API's 1024-character caption limit also
keeps the text in its own message.

### Voice-note transcripts

When `[transcription]` is enabled, ZeroClaw transcribes eligible Telegram voice notes and audio file messages and passes the text to the agent as `[Voice] ...`. In an active turn, the sender does not see that text by default, so a misheard word only shows up in the agent's answer.

Set `send_transcript = true` on the channel alias to have ZeroClaw send the transcript back to the sender first, as a plain text message in the same chat or topic, for recordings that start an active turn.

```toml
[channels.telegram.home]
send_transcript = true
```

The echo is off by default. It is a direct text message and is not part of the message the agent receives, so it is never read by the model or spoken in a voice reply. If the echo cannot be sent, a warning is logged and the recording is still processed. Each successfully transcribed active recording can produce one extra message, so enable it only where that is acceptable.

### Passive group recordings

`passive_group_context = true` is a separate, default-off group listening setting. In groups with `mention_only = true`, setting it alongside enabled `[transcription]` also admits eligible unaddressed voice notes and ordinary Telegram audio file messages. ZeroClaw checks sender and chat authorization before downloading the recording and sending its audio to the configured transcription service. The normal duration and audio size limits still apply. If that service is remote, the audio leaves the local runtime and can incur additional provider charges. Successful transcripts and any nonempty captions become passive shared group or topic history that can inform later addressed model turns.

There is no separate Telegram passive-audio switch. If both listening and transcription are already enabled in a mention-only group, upgrading begins this audio processing without another configuration change. With `passive_group_context = false`, unaddressed recordings in mention-only groups are skipped. Disable transcription to retain passive text listening without transcribing recordings, which also disables transcription for addressed recordings. Photos, documents, and media groups are still skipped when unaddressed. Passive recordings do not start an agent turn, change voice-reply mode, send a transcript echo even with `send_transcript = true`, or send a failure notice.

## 3. Choose how the first users are authorized

Choose one of the following paths before starting the bot.

### Pair the first user with a one-time code

For a private first run, leave the resolved external-peer set empty. In
particular, no peer group whose `channel` is either `telegram` or
`telegram.home` may contribute any `external_peers` entries. A matching group
that carries only other settings while contributing no external peers does not
affect pairing.

When `TelegramChannel` is constructed with no resolved peers, it creates a
one-time pairing code and writes it to the foreground output and structured
logs. The first approved user redeems it from Telegram with `/bind`.

### Pre-authorize known users

If you already know the numeric Telegram user IDs, authorize them before
startup. A numeric ID is preferable to a username because it remains stable if
the user renames their account. This is the minimal alias-scoped example:

```toml
[peer_groups.telegram_home]
channel = "telegram.home"
external_peers = ["111111111", "222222222"]
```

Use a type-wide `channel = "telegram"` only when the same identities should be
accepted by every configured Telegram alias. For the complete schema and
resolution rules, see [Peer Groups](./peer-groups.md).

Any non-empty resolved external-peer set disables first-user pairing for that
channel instance. This includes a wildcard peer group.

> [!CAUTION]
> `external_peers = ["*"]` accepts every Telegram sender who can reach the bot
> and disables the one-time pairing flow. Those senders can drive the agent and
> any tools its risk profile permits. Use a wildcard only for a deliberately
> public bot with a suitably restricted agent; it is not a shortcut for private
> setup.

### Trust a group or specific topics

`trusted_groups` is a group- or topic-level grant: messages from a listed group
or supergroup are accepted from **any** member, even when that sender has no
peer-group entry. Groups and topics without a matching entry keep using the
normal sender allowlist.

```toml
[channels.telegram.home]
trusted_groups = [
  "-1001234567890",     # whole group: every topic and the general chat
  "-1009876543210:42",  # topic 42 only in another supergroup
]
```

A plain entry is a negative numeric group/supergroup `chat.id` and grants every
message in that group. An entry with one `:` is `<chat_id>:<thread_id>` and
grants only the exact forum topic, where `thread_id` is the positive numeric
`message_thread_id`. Topic entries require `is_topic_message = true`; a general
chat message without a thread, and an ordinary reply-thread that only carries
`message_thread_id`, is not covered by a topic entry. The exact wildcard `"*"`
grants every group and topic the bot can see. User IDs, usernames, positive chat
IDs, partial wildcards, and entries with more than one `:` are rejected by
config validation.

A group with one or more topic entries and no whole-group entry is in
**topic-only mode**. Only the listed topics are active; every other message in
that group, including the general chat and ordinary reply-threads, is ignored
silently for every sender, including peer-authorized members. No agent turn and
no unauthorized notice is sent. Add the plain `chat_id` entry to trust the whole
group and disable topic-only mode; the whole-group or wildcard entry always wins
over topic entries for the same chat.

The grant applies to text, voice, attachments, and media groups; direct messages
are unaffected. A media group must keep one chat, sender, and topic, so an album
cannot mix messages from different topics. `trusted_groups` does not count as a
peer grant for startup pairing, so DM pairing behavior is unchanged.

`trusted_groups` does **not** bypass `mention_only`, and `ignore` deny entries
still win. It also does not grant approval authority: a trusted-group or
trusted-topic member can talk to the agent, but operations that require approval
must still be approved by a sender authorized through peer groups in the same
chat. The non-approval model picker follows the grant, but only in the same
topic.

### Trust direct-message users

`trusted_dm_users` is a private-chat grant: a listed user can message the bot
directly without a peer-group entry. Like `trusted_groups`, it is additive and
does not affect group messages.

```toml
[channels.telegram.home]
trusted_dm_users = ["111111111", "222222222"]
```

Entries must be positive numeric Telegram user IDs, or the exact wildcard `"*"`
to admit any user who starts a private chat. Negative IDs, usernames,
`@username`, and partial wildcards are rejected by config validation. The grant
applies to text, voice, attachments, and media groups in private chats. It does
not bypass `ignore` deny entries and does not grant approval authority. Pairing
is not disabled: if no peer grant resolves at startup, the one-time bind code is
still issued, and `/bind <code>` reaches the pairing handler instead of the
agent.

### Public bot mode

Combine both wildcards to let anyone reach the bot without granting peer or
approval rights:

```toml
[channels.telegram.home]
mention_only = true
trusted_groups = ["*"]
trusted_dm_users = ["*"]
```

Use only one grant to open one side. `trusted_groups = ["*"]` admits every
group the bot is in but leaves direct messages on the peer/pairing path;
`trusted_dm_users = ["*"]` admits every direct sender but leaves groups
unchanged.

> [!CAUTION]
> A public bot can be reached by anyone who knows its username or adds it to a
> group. Every admitted sender can drive the agent and any tools its risk
> profile permits, so expect spam, token spend, and prompt injection. Enable
> wildcards deliberately, set `mention_only = true` for groups, keep `ignore`
> entries for abusive senders, use a restricted agent/tool profile, and apply
> platform-side controls such as BotFather `/setjoingroups`. Approval-gated
> work is still peer-only: a trusted sender can start such a task but cannot
> approve it.
>
> In topic-only mode, a topic is not a separate membership list: anyone who can
> write in that topic gets access. Enable it only for groups and topics whose
> membership you control.

### What an unauthorized sender is told

A sender outside the resolved peer set receives a notice instead of an agent reply. The built-in text follows the authorization path in use. While a one-time pairing code is still outstanding and no effective grant authorizes a peer, it carries the operator `zeroclaw channel bind-telegram` command. Once that code is redeemed or an effective grant authorizes a peer, the notice names the identity to authorize instead. Deny-only lists and grants shadowed by denies keep recovery pairing available.

Set `unauthorized_message` to replace that text, for example when the bot faces end users who need to contact support:

```toml
[channels.telegram.home]
unauthorized_message = """
This assistant only replies to approved contacts.
Ask our support team to release access for {identity}.
"""
```

`{identity}` expands to the sender's Telegram user ID, or the username when no ID is available; `{bind_command}` expands to the bind command for this alias. Unset or blank keeps the built-in notice. The notice is always sent as a text message: a URL, a file path, or an attachment marker in it reaches the sender as written, never as a document or a voice note.

The notice reads the daemon's published configuration when it is sent. Changes published through its shared config authority reach the next notice. Edits made only to disk, including `config.toml` edits and `zeroclaw config set`, need a daemon reload or process restart; see [Restart and persistence behavior](#restart-and-persistence-behavior).

## 4. Start the channel and inspect it

Use the full daemon for normal operation, the channel-only process for a
foreground diagnostic run, or the installed service for long-running use:

```sh
zeroclaw daemon

# Alternative foreground diagnostic: starts all configured channels.
zeroclaw channel start

# If ZeroClaw is installed as a managed service.
zeroclaw service restart
```

Telegram uses `getUpdates` long polling, so it does not need an inbound port or
public callback URL. In another terminal, check connectivity and follow logs:

```sh
zeroclaw channel doctor
zeroclaw service logs --follow
```

With an empty peer set, look for `Telegram pairing required; one-time bind code
issued`. The structured event includes the channel alias and `pairing_code`.
Foreground `zeroclaw daemon` and `zeroclaw channel start` runs also print the
code directly. Treat the code and log output as sensitive until the code is
consumed.

## 5. Pair the first user with `/bind`

Send the printed code to the bot from the Telegram account you want to approve:

```text
/bind 123456
```

The authorization path is:

```mermaid
flowchart TD
    S["Telegram update arrives"] --> I["Read username and numeric user ID"]
    I --> M{"Either identity matches<br/>the resolved peer set?"}
    M -->|"yes"| D["Dispatch ChannelMessage to the owning agent"]
    M -->|"no"| B{"Message is /bind code?"}
    B -->|"no"| H["Reply with the notice for the authorization path in use"]
    B -->|"yes, startup pairing available"| V{"One-time code is valid?"}
    B -->|"yes, but pairing is over"| N["Reply that pairing is not active"]
    V -->|"no"| X["Reject; repeated failures can lock out retries"]
    V -->|"yes"| P["Add numeric user ID to peer_groups.telegram_home"]
    P --> W["Save config.toml and accept subsequent messages"]
```

On success, ZeroClaw prefers the stable numeric sender ID, adds it to
`[peer_groups.telegram_home]` for `telegram.home`, and saves `config.toml`.
The running channel's peer resolver reads that shared config, so the user can
send the next message immediately without a restart.

The code is one-time. On later restarts the saved grant keeps pairing disabled and no replacement code is issued. An effective grant that arrives in the live peer set while the channel runs ends pairing at once: an outstanding code stops being redeemable without waiting for a restart. Binding consumes the code only after the config write succeeds. If persistence fails, nothing is bound and the code remains available; fix the reported config permission or write error and retry.

## 6. Bind another user from the operator CLI

The operator runs `bind-telegram` on the ZeroClaw host with the identity to approve. While startup pairing is available, an unauthorized user who messages the bot receives this command with their numeric ID filled in. Once an effective grant authorizes a peer, the built-in notice names that ID instead, and the operator composes the command. For the `home` alias it has this form:

```sh
zeroclaw channel bind-telegram 111111111 --alias home
```

You can also bind a Telegram username without its leading `@`:

```sh
zeroclaw channel bind-telegram example_user --alias home
```

`--alias` must match the key in `[channels.telegram.<alias>]`. The CLI defaults
to `default`, so only omit the flag when the configured channel really is
`[channels.telegram.default]`:

```sh
zeroclaw channel bind-telegram 111111111
```

The command rejects an unknown alias instead of creating a peer group that no
running channel would read. For a valid alias it creates or updates
`[peer_groups.telegram_<alias>]`, scopes the group to
`telegram.<alias>`, and saves the identity idempotently.

## Restart and persistence behavior

| Change | When the running channel sees it |
|---|---|
| Successful `/bind <code>` in Telegram | Immediately; the channel updates the shared in-process config and saves it. |
| `zeroclaw channel bind-telegram ...` with a detected running systemd, OpenRC, or launchd service | The CLI saves the config and restarts the managed service automatically. |
| `bind-telegram` while `zeroclaw daemon` or `zeroclaw channel start` is running in another terminal | After you stop and restart that foreground process. The CLI process changed the file, not the other process's in-memory config. |
| Direct `config.toml` edit or standalone `zeroclaw config set` change | After a daemon reload or process restart. Saving alone does not rebuild long-running listeners. |
| `trusted_groups` or `trusted_dm_users` changed through the running config authority | On the next message; the channel resolves the grants from live config. |
| Restart with no matching peers | A new one-time pairing code is generated. |
| Restart after a peer was saved | The peer remains authorized and startup pairing is not activated. |

If automatic reload fails, the bind command keeps the saved change and tells
you to restart manually:

```sh
zeroclaw service stop
zeroclaw service start
```

## Switching models from the chat (`/model`)

Authorized senders can switch the active model interactively, without leaving
Telegram.

- `/model` (no argument) opens an inline picker with provider categories and
  model options built from configured `[[model_routes]]`. Pages navigate via
  inline keyboard buttons; ✗ cancels.
- Selecting an option applies it to the **sender's session scope**, the same
  behavior as the text form `/model <hint>` on this sender. The picker never
  creates user- or agent-scoped overrides.
- Route hints that would collide with the command flag syntax (`--user`,
  `--agent`, or any `--flag`) are filtered out of the picker. The text
  command is not a fallback for them: `/model --user <hint>` and
  `/model --agent <hint>` are broader-scope commands, and any other
  leading `--flag` opens the help response. Rename or fix the hint in
  `config.toml` instead, and use `/model <hint>` only for hints that
  round-trip through the parser without being read as scope syntax.
  Unselectable options are also skipped when the provider or target no
  longer resolves, and so is a hint that an earlier route already claims
  (the same hint in a different case, or a hint equal to an earlier route's
  model identifier): `/model <hint>` would resolve to that earlier route
  first. Every route the picker leaves out is reported in the daemon log
  with its reason, so check the log when an expected option is missing.
- The text alternatives remain available: `/model <hint>` for a session-scoped
  route, `/model --user <hint>` / `/model --agent <hint>` for the broader
  scopes (if permitted), and `/models <provider>` to list models of a provider.

## Voice and audio failures

If a recording is permanently rejected, for example because it is too large or uses an unsupported format, ZeroClaw discards the pending update. For active recordings it also attempts to notify the sender. Temporary download or transcription failures are retried up to ten consecutive failed attempts for the same voice or audio update.

After those ten failures, ZeroClaw logs an error and acknowledges and discards the update without delivering it to the agent. This allows later messages to proceed. For active recordings, it also attempts to send a notice asking the sender to resend. The notice is best effort, and passive group recordings never produce a notice. **A voice or audio message can therefore be lost without the sender receiving a notice.**

Service recovery does not automatically replay a discarded update. The sender
must resend the recording after service recovers, or send its contents as
text. Discarding an update does not delete the recording from the Telegram
chat. Operators can look for `Transient failure budget exhausted` in the logs
when investigating a missing voice or audio message.

The ten-attempt limit is not an elapsed-time deadline: a download or
transcription request that remains pending can still delay processing. This
retry limit applies only to voice and audio, not photo, document, or
media-group downloads.

## Streaming and reasoning

Telegram streams replies via the `stream_mode` setting: `off` posts the
whole reply once the agent finishes, `partial` (default) posts a draft and edits it in place,
and `multi_message` posts each paragraph as its own message. `draft_update_interval_ms`
paces the edits; raise it if Telegram rate-limits them. Set `stream_mode = "off"` to
keep a single final message.

`stream_reasoning` controls what that draft shows while the model is generating:

- **`off`** (default): the draft is unchanged.
- **`status`**: the draft shows a liveness-only thinking line, with no reasoning text.
- **`full`**: the draft shows the model's raw reasoning as a collapsed blockquote above
  the in-progress answer.

It is only effective with `stream_mode = "partial"`: the other modes have no editable
draft to carry it, so the setting is inert. Reasoning is draft-only chrome: the
finalized reply is rewritten from the answer alone and never contains it.

## Logs and troubleshooting

For an installed service:

```sh
zeroclaw service logs --lines 200
zeroclaw service logs --follow
```

For a foreground run, read the process output. When persistent structured
logging is enabled, events are also written under the install directory at
`data/state/runtime-trace.jsonl`; see [Observability](../ops/observability.md).

| Symptom | Cause and fix |
|---|---|
| `Telegram channel alias 'default' is not configured` | The channel uses another alias. Re-run the bind with the matching `--alias`, such as `--alias home`. |
| No pairing code appears | A matching peer group already resolves at least one peer, possibly `"*"`. Pairing is intentionally inactive; use the operator bind command or correct the peer group and restart. |
| The bot still asks for operator approval after `bind-telegram` | The running foreground process has not reloaded, or the identity was bound to the wrong alias. Restart it and verify the `--alias` value. |
| The bot is silent | Confirm `enabled = true`, confirm an enabled agent owns `telegram.<alias>`, run `zeroclaw channel doctor`, then inspect logs. |
| `Telegram polling conflict (409)` | More than one process is using the same bot token. Stop the duplicate daemon or channel process. |
| Group messages are ignored | With `mention_only = true`, mention the bot or reply directly to one of its messages. If the sender has no peer-group entry, add the group's negative `chat.id` (or one topic as `<chat_id>:<thread_id>`) to `channels.telegram.<alias>.trusted_groups`, use `"*"`, or authorize the sender. Direct messages are still processed. |
| Direct messages are ignored | Authorize the sender through peer groups, add their positive user ID to `channels.telegram.<alias>.trusted_dm_users` (or use `"*"`), or pair them with `/bind <code>`. A `trusted_groups` entry does not admit direct messages. |
| Draft edits report `Too Many Requests` | Increase `channels.telegram.<alias>.draft_update_interval_ms` or disable streaming. |
| Teammates in one group or forum topic do not see each other's context | Group sessions are keyed per sender by default. Set `channels.telegram.<alias>.per_user_session = false` to share one session per chat (and per forum topic, when present). The shared session shares its controls: any member's `/new` resets the conversation for the whole group/topic, and a session-level `/model` override applies to every member, while `/stop` stays personal to each sender. Direct messages are unaffected. |

The full Telegram field list is generated from the live configuration schema:

{{#config-fields channels.telegram}}

## See also

- [Peer Groups](./peer-groups.md): canonical inbound authorization schema
- [Channel runtime lifecycle](../architecture/channel-runtime-lifecycle.md)
- [Service management](../setup/service.md)
- [Observability](../ops/observability.md)
