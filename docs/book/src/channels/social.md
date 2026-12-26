# Social Channels

Broadcast / social-feed integrations. These differ from chat channels in two ways: messages are typically public, and the agent often acts as a poster rather than a bidirectional responder.

> **Build note:** Social channels are **not included** in the lean default build. To use them, build with `--features channels-full` (all channels) or the specific feature flag (e.g. `--features channel-twitter`). Prebuilt binaries do not include these channels by default. See [Channels → Overview](./overview.md) for the full build-options table.

## Twitch

Twitch chat is a [plugin channel](./overview.md#plugin-channels): install the
`twitch` package from the plugin registry instead of building it in. See the
[`twitch` plugin guide](https://github.com/zeroclaw-labs/zeroclaw-plugins/tree/main/plugins/twitch) for the token, configuration, rate
limits, and moving a former `[channels.twitch.<alias>]` instance.

## Bluesky (AT Protocol)

{{#peer-group bluesky}}

- **Auth:** Bluesky app-password (not your real password). Create one in settings.
- **Inbound:** `mention` and `reply` notifications, from peers only.
- **Outbound:** 300-character posts; longer responses auto-thread.
- **Protocol:** AT Protocol via the `atrium-api` crate.

A peer entry may be either the handle or the DID. Prefer the DID if you want the
entry to survive the account renaming itself.

Each poll walks the unread notifications to the end before delivering any of
them, so a failure part-way through the walk delivers nothing and retries the
whole range on the next poll. That trades a short delay for not re-delivering
the pages that did arrive: a notification the agent has already answered is
worse than one it answers five seconds late.

## Nostr

{{#peer-group nostr}}

- **Auth:** raw private key (`nsec` bech32 or hex).
- **Inbound:** kind-1 (text), kind-4 (DM, NIP-04), and kind-1059 (gift-wrap, NIP-17). A gift-wrapped NIP-25 reaction (kind-7 rumor), e.g. a user reacting to one of the agent's replies, is ignored rather than treated as a message.
- **Outbound:** same kinds. Zap handling is experimental.
- **Relays:** the agent connects to all listed relays; use 3–5 for reliability. If `relays` is omitted, ZeroClaw connects to a built-in set of popular public relays.
- **Acknowledgement reactions:** opt-in via `channels.nostr.<alias>.ack_reactions = true` (default off; unlike other channels it does not inherit `[channels].ack_reactions`). When on, each accepted NIP-17 DM gets one NIP-25 reaction on receipt, picked at random from the same set Telegram uses (⚡️ 👌 👀 🔥 👍). The reaction is gift-wrapped to the sender (`e` = inner rumor id, `p` = sender, `k` = rumor kind), so nothing public is published. As on Telegram, there is no completion reaction. Legacy NIP-04 DMs are not reacted to. Amethyst and Nostur show these reactions; clients that only keep kind-14 rumors (e.g. YakiHonne) ignore them.
- **Restarts:** DMs sent while the channel was stopped are answered when it starts again. The channel keeps its inbox position in `<data_dir>/state/nostr/<alias>.json`; the first start without that file skips older history.
- **DM inbox list and auth:** opt-in via `channels.nostr.<alias>.inbox_relays = ["wss://relay.example"]` (default empty: nothing is published). NIP-17 clients send DMs only to the relays a recipient advertises, so without this list they cannot reach the bot. When set, each start publishes a kind 10050 DM relay list, signed by the bot key and naming only the `inbox_relays` entries, to every relay in `relays`. The list is public: leave private relay addresses out of it. The bot reads DMs only from `relays`, so each advertised relay must also be reachable through that list. A relay that refuses the list is retried every 30 seconds, up to 10 times, while the channel runs. Emptying `inbox_relays` stops publishing but does not withdraw a list relays already hold. The channel answers NIP-42 auth challenges, so relays that serve DMs only to an authenticated recipient deliver them.
- **Long replies:** a reply too large for one encrypted DM is sent as up to 60 DMs, each dated one second after the one before so clients show them in order; a longer reply is refused before any part is sent.
- **Tool approvals:** the agent DMs the requester a numbered prompt; reply `approve 12`, `deny 12` or `always 12` (`#12` and `12 approve` also work), or reply to the prompt itself with the bare word. Send nothing else in that message: a reply with more words goes to the agent as an ordinary message and approves nothing. A bare word sent as a new message approves nothing: the channel asks for the number, and names it when one prompt is waiting for you. Numbers come from a counter saved in the channel's state file before each prompt is sent, so they never repeat across restarts. In the tool arguments, `http://` and `https://` are shown as `hxxp://` and `hxxps://`, so clients do not turn those URLs into links or previews. A prompt too long for one DM is not sent: it approves nothing, and a short DM says so. If long argument values are the cause, lower `approval_preview_chars` on the risk profile; the prompt then shows less of each value, with `…` where it is cut. Unanswered prompts are denied after `approval_timeout_secs` (default 300). A numbered reply to a prompt that expired or died with a restart is answered as expired; neither it nor a bare word is passed to the agent.

## Twitter / X

{{#peer-group twitter}}

- **Auth:** Twitter API v2 OAuth 2.0 Bearer Token only.
- **Inbound:** mentions via the Filtered Stream endpoint.
- **Outbound:** posts, replies, threads.
- **Caveat:** the free tier is rate-limited to the point of near-uselessness. Budget accordingly.

## Reddit

{{#peer-group reddit}}

- **Auth:** OAuth 2.0 with a refresh token. Generate one with a script-type Reddit app and the `password` or `code` flow.
- **Inbound:** the unread inbox, which is mentions, comment replies and DMs. Every item must come from a peer.
- **Outbound:** posts, comments, private messages.

`subreddits` narrows *where* an item may come from; the peer set decides *who*
may send one. Both apply, and neither substitutes for the other. A DM carries no
subreddit, so `subreddits` cannot filter it and the peer set is the only gate.

---

## Operating social channels safely

Bots on public social networks attract adversarial input. Two precautions:

1. **Restrict who the agent will respond to.** Gate inbound senders with a peer group (per channel, above): an empty peer set denies everyone, `["*"]` accepts anyone. This applies to every social channel, so an enabled channel with no peer group configured answers no one until you populate it.
2. **Keep autonomy level at `Supervised` or lower.** A public-facing agent in `Full` autonomy is effectively a public shell. For public-facing channels, restrict the tool surface in the global tool-policy config rather than expecting per-channel `tools_allow` (no such per-channel field exists).

## Rate limits

Rate-limit handling differs by channel. If you hit persistent rate-limiting, throttle the agent's posting cadence at the source rather than relying on per-channel streaming knobs (none of these channels expose draft-update intervals; their schema is intentionally minimal).
