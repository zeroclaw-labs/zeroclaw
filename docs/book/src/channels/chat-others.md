# Other Chat Platforms

Channels with working integrations but not yet pulled out into dedicated guides. Each is feature-gated; enable the matching `channel-<name>` feature at build time.

## Pacing outbound replies (`reply_min_interval_secs`)

Every outbound channel accepts an optional `reply_min_interval_secs = N` field (range `0..=REPLY_MIN_INTERVAL_MAX_SECS`, default `0`). When set, the orchestrator wraps the channel in a per-(channel, recipient) pacing layer so consecutive outbound replies to the same peer wait at least `N` seconds apart. `0` (the default) is a passthrough, no wrapper allocated, no overhead.

When the floor is active, sends that arrive before the floor elapses enter a bounded FIFO queue. A background worker drains the queue at the floor rate so replies still land in order at the configured cadence. The queue depth defaults to **16** (good for the "agent went briefly bursty" case) and is capped at `REPLY_QUEUE_DEPTH_CEILING` (`1024`). When the queue is full the **newest** send is dropped and a `WARN` is emitted with `channel_alias`, redacted `recipient`, `queue_depth`, `queue_max`, and `dropped_chars`: body content stays out of logs.

Ordinary messages, final replies, terminal draft edits and native polls share the queue. A native poll dropped from a full queue reports a delivery error to the poll tool. Streaming draft updates bypass pacing so the live preview can keep moving. Different recipients are independent: pacing for one peer does not block messages to another. The wrapper retains state for up to `PACING_RECIPIENT_CAP` (1024) distinct peers via idle-state LRU eviction: only rows with no queued work and no in-flight send are reclaimed, so the cap is a target for idle state rather than an unconditional hard bound under an all-active burst.

Use case: paired-identity channels where sub-second replies are an AI-tell. Wire-level coverage exists end-to-end across nine channels (Telegram, Discord, Slack, Mattermost, Webhook, iMessage, Matrix, Signal, WhatsApp); integration tests pin the floor + overflow contract on Telegram and WhatsApp Web.

> **Webhook caveat:** on a synchronous webhook channel the outbound reply is the HTTP response to the caller's request. A non-zero `reply_min_interval_secs` floor can hold that response open for the floor duration, which may exceed the caller's own request timeout. Set the floor only when the webhook caller tolerates a delayed response, or leave it at `0` and pace upstream.

## iMessage

iMessage can use the Linq Partner API (`[channels.linq.<alias>]`) or the experimental direct adapter (`[channels.imessage.<alias>]`).

The direct adapter is **macOS-only**. It sends through AppleScript automation and receives by reading `~/Library/Messages/chat.db`; grant Automation access to control Messages and Full Disk Access to read the database.

## Sendblue (iMessage/SMS, any OS)

Sendblue (`[channels.sendblue.<alias>]`) is a hosted iMessage/SMS relay, so
unlike the AppleScript bridge it needs no Mac and runs on any host.

```toml
[channels.sendblue.main]
enabled = true
api_key_id = "…"        # sb-api-key-id
api_secret_key = "…"    # sb-api-secret-key
from_number = "+15550000000"
```

Outbound goes to `POST https://api.sendblue.com/api/send-message`.

### Inbound: polling (default)

The channel polls `GET /api/v2/messages` every `poll_interval_secs` (default
`15`, floor `5`). This is the default because it needs nothing but the API
credentials: no publicly reachable endpoint, no webhook configured in the
Sendblue dashboard, and none of the replay exposure below.

Each poll asks the API for inbound messages to this alias's `from_number`
only, oldest first, and pages through the whole window before moving its
cursor, so outbound traffic or a burst of inbound cannot push a message out of
reach. A backlog larger than ten pages is finished on later polls rather than
skipped. Each poll re-reads the last minute to absorb clock skew between
Sendblue and the host, and those repeats are dropped on `message_handle`.

Only messages that arrive after the listener starts are dispatched, so a
restart does not re-answer the account's backlog.

### Inbound: webhook (opt-in)

Set `poll_interval_secs = 0` and a `signing_secret`, then register the
gateway's `POST /sendblue[/<alias>]` route with Sendblue. Registration is an
API call, not a dashboard step, and uses the same credentials the channel
already holds:

```bash
curl -X POST https://api.sendblue.com/api/account/webhooks \
  -H "sb-api-key-id: $SB_API_KEY_ID" \
  -H "sb-api-secret-key: $SB_API_SECRET_KEY" \
  -H "Content-Type: application/json" \
  -d '{
    "type": "receive",
    "webhooks": [
      { "url": "https://your-gateway.example.com/sendblue/main",
        "secret": "<same value as signing_secret>" }
    ]
  }'
```

Both of Sendblue's authentication mechanisms are accepted, and which one you
get depends on the webhook type:

- **Signature.** `X-Sendblue-Signature: t=<unix>,v1=<hex>`, where the signature
  is `HMAC_SHA256(secret, "<t>.<raw body>")`. This binds the secret to the body
  and carries a timestamp, so it resists replay. Signatures older than five
  minutes are refused. When this header is present it is authoritative: a bad
  signature is refused rather than falling through to the weaker check, so an
  attacker cannot downgrade by sending a deliberately broken one.
- **Secret echo.** `sb-signing-secret` carrying the configured secret verbatim,
  which is what Sendblue's message-webhook documentation describes.
  `x-webhook-secret` is accepted too, for proxies that rename the header.

> **The echo is weaker than a signature.** Nothing binds it to the request
> body, so a captured header can be replayed with forged content. Sendblue
> enforces HTTPS on webhook URLs, which is what keeps the header off the wire,
> so do not terminate the route on plain HTTP. With `signing_secret` unset the
> route refuses inbound requests with `401` rather than accepting them
> unauthenticated.

Sendblue webhooks are registered per account, not per line, so every
alias's route receives every line's traffic and accepts only messages to its
own `from_number`. With more than one alias, register `/sendblue/<alias>` for
each; the bare `/sendblue` path is refused when it cannot tell aliases apart.

The gateway acknowledges a delivery as soon as each message has been handed
to the channel server's queue, or to a background task when the gateway runs
without a channel server, so a slow agent turn does not outlive the request.
If the channel server's queue is full the route answers `503` and Sendblue
retries.

If an alias sets `excluded_tools`, run the channel server to enforce those restrictions. When its listener is unavailable, the gateway returns `503` so Sendblue can retry.

Sendblue re-delivers any webhook it did not get a 2xx for, so deliveries are
de-duplicated on `message_handle` before dispatch, and an event without a
`message_handle` is dropped. The record is in memory, per channel instance:
it does not survive a restart and is not shared with the poller.

Group messages (`group_id` set) and delivery-status callbacks (`status` other
than `RECEIVED`) are acknowledged without dispatch. Replying to a group would
have to target the group rather than whoever spoke, and group sends are not
implemented.

### Read receipts

`read_receipts = true` marks the conversation read as soon as an inbound
message is accepted, on either path, so the sender sees it landed while the
agent is still composing. One receipt per conversation, not per message.

Off by default, because Sendblue gates `POST /api/mark-read` per account:
their engineering team has to enable read receipts on your line before it
serves anything. Receipts are best-effort with no delivery confirmation, and
iMessage/RCS only, since SMS carries no read state. Each receipt runs in the
background with a ten-second deadline; failures are logged at debug and never
hold up the inbound message.

Sendblue can also do this server-side with its account-level auto-mark-read
setting, which fires on every inbound 1:1 iMessage and needs nothing here.
Enable one or the other, not both.

### Both modes

**The two inbound paths are exclusive.** They share no de-duplication, so if
you register the webhook and leave polling on, the same message arrives twice
and the agent answers twice. Pick one: `poll_interval_secs = 0` for
webhook-only, or leave `signing_secret` unset for polling-only. `config
validate` warns when both are armed.

Senders are gated by the channel's peer group, matched literally against the
E.164 number. A handle arriving without its leading `+` is normalized before
the check, so both forms match one allowlist entry.

Sendblue reports the bot's own sends alongside inbound traffic on both paths.
Those carry `is_outbound: true` and are dropped before dispatch, so the agent
does not answer itself.

## WeChat personal iLink Bot (微信个人号 iLink)

WeChat personal iLink Bot uses QR-code login against the iLink Bot API for personal WeChat conversations. If you configure several WeChat aliases before the first CLI login and leave `state_dir` unset, each alias gets its own directory. You can scan the QR codes in any order.

A single configured WeChat account can keep using an older login in `~/.zeroclaw/wechat/`. With multiple accounts, ZeroClaw uses the saved alias or a unique alias-specific grant to identify the owner. Scanning for one account leaves an unclaimed login untouched. If ownership is unclear, set `state_dir = "~/.zeroclaw/wechat"` on the original alias. Give each account a separate directory before clearing a shared login.

Configure it under an alias and bind that alias to an agent:

```toml
[channels.wechat.default]
enabled = true
# `plain` is the default and strips Markdown syntax before sending.
# Use `native` to send Markdown source unchanged.
text_format = "native"
steering = true
```

`text_format` accepts `plain` or `native` and defaults to `plain` for backward compatibility. The `native` mode is an explicit raw-pass-through option, not a Tencent-compatible Markdown policy: it sends the original Markdown source in the iLink text payload, so Markdown images, H5/H6 headings, and some CJK emphasis may be displayed literally by receiving clients that do not support them. Whether formatting is rendered is determined by the WeChat client/API.

When `steering = true`, an authorized sender can use `/steer <instruction>` or `/steer@bot <instruction>` to offer a follow-up to the currently running turn in the same conversation scope. Plain-text follow-ups are also eligible when an active turn exists. Steering is bounded to a running, non-cancelled turn; queued, completed, or unauthorized messages continue through the normal channel path. If the steering queue is full, closed, or the running turn exits before consuming queued input, still-authorized and uncancelled follow-ups fall back to normal new-turn processing. The default is `false`, so existing aliases are unchanged. Apply changes through the normal configuration reload/restart path.

## WeCom (企业微信 / WeChat Work)

Two WeCom variants are implemented. They map to different WeCom products, build features, and config keys, so pick the one that matches how the bot is provisioned:

| | Bot Webhook (群机器人) | AI Bot WebSocket (智能机器人) |
|---|---|---|
| Build feature | `channel-wecom` | `channel-wecom-ws` |
| Config key | `[channels.wecom.<alias>]` | `[channels.wecom_ws.<alias>]` |
| Message flow | Outbound text only | Bidirectional with streaming drafts |
| Endpoint | `https://qyapi.weixin.qq.com/cgi-bin/webhook/send` | `wss://openws.work.weixin.qq.com` long connection |

### Bot Webhook (群机器人)

A WeCom **group robot** (群机器人) sends text messages to the group it was created in. Add a robot to the target group from the WeCom client, copy the webhook `key` out of its webhook URL, and configure the channel under the `default` alias:

```toml
[channels.wecom.default]
enabled = true
webhook_key = "<GROUP-BOT-WEBHOOK-KEY>"
```

Then bind it to an agent with `channels = ["wecom"]`.

This variant is outbound only: WeCom group-robot webhooks expose no callback that ZeroClaw subscribes to, so group messages never reach the agent through it. Use it to push agent notifications into a group. For conversations that start from inbound WeCom messages, use the AI Bot WebSocket variant below.

### AI Bot WebSocket (智能机器人)

The WeCom **AI Bot** (智能机器人) long-connection API gives a bidirectional channel: it receives single-chat and group messages and replies over the same socket, including streaming draft updates. The bot credentials (`bot_id` and `secret`) are issued when the AI Bot is created in the WeCom admin console.

```toml
[channels.wecom_ws.primary]
enabled = true
bot_id = "<AI-BOT-ID>"
secret = "<AI-BOT-SECRET>"

# Inbound authorization. Empty lists deny everything: without at least one
# entry no inbound message is accepted. "*" allows any sender and disables
# the allowlist, so prefer concrete IDs.
allowed_users = ["<wecom-user-id>"]
allowed_groups = ["<group-chat-id>"]

# Optional: how the bot is addressed in group text, e.g. "danya" for
# "@danya say hi". Lets the generic reply-intent precheck recognize that a
# group message was addressed to the bot.
bot_name = "<BOT-NAME>"
```

Then bind it to an agent with `channels = ["wecom_ws.primary"]` (use the alias from the config key).

Defaults worth knowing:

- Downloaded media attachments are decrypted, cached under the channel workspace, and cleaned up after `file_retention_days` (default 7); downloads over `max_file_size_mb` (default 20) are rejected.
- Replies stream as draft updates by default (`stream_mode = "partial"`); set `stream_mode = "off"` for a single whole-reply delivery. Only `partial` and `off` are supported on this channel; `multi_message` is rejected at startup.
- The per-channel `proxy_url` and `excluded_tools` fields apply as usual.

Inbound sender IDs may also come from a [peer group](./peer-groups.md) whose `channel` is `wecom_ws` or `wecom_ws.<alias>`, instead of the `allowed_*` lists above.

## DingTalk

Alibaba's enterprise messenger.

## Lark / Feishu

Build with `channel-lark` for either Lark or Feishu. The root `channel-feishu` feature is an alias for `channel-lark`; runtime selection still happens through `use_feishu = true`.

Quickstart asks for the app's `app_id` and `app_secret` before it stages the alias, and offers `use_feishu` so a Feishu (China) app is pointed at `open.feishu.cn` instead of the international `open.larksuite.com` endpoint.

## QQ

Tencent's consumer messenger. Bot API access requires developer registration; `[channels.qq.<alias>]` takes the console's `app_id` and `app_secret`.

Inbound senders are the platform's opaque IDs: `user_openid` on single-chat messages, `member_openid` on group `@`-messages. Authorize them through a [peer group](./peer-groups.md) (`external_peers`); an empty peer set denies everyone, so a connected bot that never answers usually has no peer-group entry for the sender.

Replies to an inbound message are passive (the triggering `msg_id` is echoed), so they need no extra permission. Sends that are not a reply (cron delivery, `zeroclaw channel send`) are active messages and draw on the bot's active-message quota. Address the instance as `qq.<alias>` and the destination as `user:<user_openid>` for a single chat or `group:<group_openid>` for a group, where the group ID comes from the message's `group_openid` rather than the sender's `member_openid`. A bare `--channel-id qq` resolves a `default` alias only.

`zeroclaw channel doctor` probes the bot's own identity (`GET /users/@me`) with the channel's credentials, so a healthy verdict means the API accepts the same token the send and listen paths use, not merely that the app secret still mints one. The probe cannot vet a recipient: the platform exposes no lookup for single-chat peer IDs, so an unusable address surfaces only when a send is attempted.

## IRC

IRC is a [plugin channel](./overview.md#plugin-channels): install the `irc`
package from the plugin registry instead of building it in. It connects over
TLS, supports SASL PLAIN and EXTERNAL, NickServ, and multiple channels. See the
[`irc` plugin guide](https://github.com/zeroclaw-labs/zeroclaw-plugins/tree/main/plugins/irc) for setup and for moving a former
`[channels.irc.<alias>]` instance.

## Mochat

## Notion

Treats a Notion database as a message surface. Useful for asynchronous workflows where the "channel" is a task inbox.

---

## When to prefer a dedicated guide

Channels with more intricate setup (OAuth flows, end-to-end encryption, multi-device considerations) live in their own pages:

- [Matrix](./matrix.md): E2EE, device verification, Synapse/Dendrite specifics
- [Telegram](./telegram.md): bot creation, aliases, pairing, and peer authorization
- [Discord](./discord.md)
- [Slack](./slack.md)
- [Mattermost](./mattermost.md)
- [LINE](./line.md)
- [Nextcloud Talk](./nextcloud-talk.md)
- [Signal](./signal.md)
- [WhatsApp](./whatsapp.md)

If you run into configuration friction on any channel above, file an issue with the repro and we'll consider promoting it to a dedicated guide.
