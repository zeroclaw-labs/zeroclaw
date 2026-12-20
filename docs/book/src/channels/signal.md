# Signal

ZeroClaw's Signal channel talks to a running `signal-cli` HTTP daemon. Signal does not provide an official bot API, so ZeroClaw connects to `signal-cli` over local HTTP and lets `signal-cli` own the Signal account, device keys, and message transport.

Use this channel when you already operate a Signal account with `signal-cli`, or when you can run the daemon next to ZeroClaw. If you only have the Signal desktop or mobile app installed, that is not enough by itself; ZeroClaw needs the HTTP daemon endpoint.

## Who can talk to the agent

{{#peer-group signal}}

You can also narrow traffic at the channel level: `dm_only = true` ignores
groups; `group_ids = ["<signal-group-id>"]` accepts only listed groups while
still accepting DMs; `ignore_attachments` and `ignore_stories` drop those
message types before they reach the agent.

Messages you send yourself to your own number ("Note to Self" in the Signal
app) arrive from `signal-cli` as a sync event rather than a normal message,
and ZeroClaw only accepts the ones addressed back to the configured
`account`; sync traffic sent to other contacts, and group sync traffic, is
ignored. Because the sender of a Note-to-Self message is the account
itself, that number must also be listed in the `external_peers` of a
`[peer_groups.<name>]` block with `channel = "signal"` for these messages
to reach the agent. When signal-cli reports a ZeroClaw self-send on the
sync stream, ZeroClaw correlates it with the exact timestamp returned by
the send RPC and does not re-ingest it. An event that arrives before the
RPC response waits for that timestamp; an equal body with a different
timestamp remains a genuine note.

The reply to a Note-to-Self message is always addressed to the configured
`account`, even when the sync envelope names the account by UUID instead of
its number. Sender authorization and reaction bookkeeping still use the
identity carried on the envelope. Replying to the UUID spelling would place
the reply outside echo correlation, so its own sync event would arrive
uncorrelated and start a second turn.

If the daemon accepts a self-send but the HTTP response is lost or cannot
be parsed, ZeroClaw cannot recover the canonical timestamp safely. It then
fails Note-to-Self closed until the ZeroClaw daemon restarts rather than risk
an agent replying to its own output. Restarting only the Signal channel does
not clear this process-wide safety state. Ordinary Signal messages are
unaffected.

Echo correlation is tracked per Signal endpoint and account, so every
outbound surface bound to the same account -- the supervised listener, the
tool-facing channel handle used by the gateway, and the SOP adapter --
shares one record. A self-send performed by any of them is recognized and
suppressed by the listener, instead of returning as a new turn.

Configure at most one enabled Signal alias for a given endpoint and account.
The signal-cli event stream delivers the same account event to every active
listener, so duplicate aliases would duplicate genuine notes and let only one
listener consume a self-echo correlation entry. ZeroClaw parses the endpoint
URL to normalize equivalent scheme and host casing, default ports, and root or
trailing-slash spellings; it also trims surrounding whitespace from the E.164
account. Per-alias proxy routing intentionally does not create a distinct
listener identity because ZeroClaw cannot prove that two proxy routes select
disjoint event sources. Aliases with the same normalized endpoint/account are
therefore all skipped even if their `proxy_url` values differ, rather than
choosing an agent nondeterministically. Give each alias a distinct account or
endpoint, then reload the configuration.

A sent-sync event can arrive before its outbound RPC response supplies the
canonical timestamp. That classification runs in a bounded task while it
waits, so the serial SSE reader continues dispatching later unrelated events;
ordinary envelopes keep their serial dispatch order.

A confirmed self-send is cleared when its own echo arrives on the sync
stream. ZeroClaw tracks at most 128 unresolved self-sends and never evicts
them, because dropping one would let a late echo be replayed as a genuine
note. If 128 self-sends accumulate whose echoes never arrive -- a sustained
sync-stream outage while sending continues -- further Note-to-Self sends are
refused before the RPC with an error naming the 128-message safety limit,
until the ZeroClaw daemon restarts. Restarting only the Signal channel or
reloading its config intentionally keeps the process-wide correlation record,
because a late echo may still arrive on a rebuilt listener. Restart the full
ZeroClaw daemon to clear the record and restore Note-to-Self sending. Inbound
Signal traffic and all other outbound targets keep working throughout; only
self-sends are refused.

Empty correlation guards are retired after their last channel handle is
dropped and another Signal handle is constructed. Guards with pending,
confirmed, indeterminate, or capacity-exhausted state remain process-scoped so
a channel rebuild cannot forget a late echo or weaken the fail-closed recovery
contract.

## Prerequisites

- A Signal account linked or registered in `signal-cli`.
- A running `signal-cli` HTTP daemon, for example `signal-cli daemon --http 127.0.0.1:8686`.
- A ZeroClaw build with the `channel-signal` feature enabled.

Keep the daemon bound to localhost unless you have put it behind your own authenticated network boundary. The daemon can send and receive as the linked Signal account.

## Configure the channel

{{#config-fields channels.signal}}

{{#config-where channels signal}}

Bind the channel to an agent via that agent's `channels` list.

## Media attachments

Inbound attachments are fetched from `signal-cli` and saved under the owning
agent's workspace in `signal_files/`; if no agent owns the channel, they are
saved under the ZeroClaw data directory instead. The agent sees them as
`[IMAGE:...]`, `[AUDIO:...]`, `[VIDEO:...]`, or `[DOCUMENT:...]` markers.

To send a file, the agent writes a marker such as `[IMAGE:report.png]` or
`[DOCUMENT:/path/inside/workspace/notes.pdf]`. Only regular files inside the
workspace are sent; URLs and paths outside the workspace are refused. A file
received over Signal is saved inside the workspace, so the agent can send it
back by reusing the path from its marker.

Each file is limited to Signal's 100 MiB attachment size, which Signal measures
after encryption, so a file just under the limit can still be rejected. All
attachments in one message are also limited to 100 MiB combined: inbound
attachments past that are skipped without downloading, and the message text
still arrives. A marker that cannot be sent, including one past the combined
limit, is removed from the reply, logged, and counted in a short note appended
to the message.

Signal sends a forwarded file and any comment added to it as two separate
messages. To give only the Signal alias named `inbox` time to collect both
parts, set its inbound window in milliseconds. Quote the key so the dot
stays part of the channel name.

```toml
[channels.debounce_ms_by_alias]
"signal.inbox" = 3500
```

Other aliases keep their existing windows. Omit the entry or set it to
zero to use the global `[channels] debounce_ms` on Signal. A batch keeps
all its attachments in arrival order. A file that finishes downloading
after the window expires starts another turn.

## Start and check

Start the daemon first, then start ZeroClaw channels:

<div class="os-tabs-src">

#### sh

```sh
signal-cli daemon --http 127.0.0.1:8686
zeroclaw channel start
```

</div>

Use `zeroclaw channel doctor` to confirm ZeroClaw can load the configured channel. If the channel fails at runtime, check that `http_url` points at the daemon, the account is registered in `signal-cli`, and the build includes `channel-signal`.

## Common confusion

The `signal-cli` project is primarily known as a CLI, but ZeroClaw needs its HTTP daemon mode. If you installed only the command-line binary and never started the daemon, ZeroClaw has nothing to connect to.
