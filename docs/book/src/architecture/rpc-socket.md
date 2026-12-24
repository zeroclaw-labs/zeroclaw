# RPC Socket Transport

The daemon exposes a JSON-RPC 2.0 interface over a local IPC stream, a Unix
domain socket on Unix and a named pipe on Windows. This is the primary
transport for local clients like zerocode. The HTTP/WS gateway remains for
webhooks, the web dashboard, and remote REST consumers.

## Endpoint resolution

Each data directory gets its own endpoint, so multiple daemon instances on the
same machine do not collide. The data dir is derived from the config dir
(`--config-dir` / `ZEROCLAW_CONFIG_DIR`, or `ZEROCLAW_DATA_DIR`).

| OS | Default endpoint |
|---|---|
| Linux | `<data_dir>/daemon.sock` (Unix domain socket) |
| macOS | `<data_dir>/daemon.sock` (Unix domain socket) |
| Windows | `\\.\pipe\zeroclaw-<hash>` where `<hash>` is derived from `data_dir` |

Override with the `ZEROCLAW_SOCKET` environment variable on either platform:

<div class="os-tabs-src">

#### sh

```sh
export ZEROCLAW_SOCKET=/tmp/my-zeroclaw.sock
zeroclaw daemon
```

#### PowerShell

```powershell
$env:ZEROCLAW_SOCKET = '\\.\pipe\my-zeroclaw'
zeroclaw daemon
```

</div>

## Wire protocol

NDJSON (newline-delimited JSON). Each line is a complete JSON-RPC 2.0 message.
No HTTP framing, no length prefix. The framing is identical across platforms;
named pipes carry the same byte stream as Unix sockets.

```
{"jsonrpc":"2.0","method":"initialize","params":{"protocolVersion":1},"id":1}\n
{"jsonrpc":"2.0","result":{"protocolVersion":1,"serverVersion":"0.9.1"},"id":1}\n
```

## Connection limits

The local endpoint bounds what one client can hold:

| Limit | Value | What the client sees |
|---|---|---|
| Frame size | 8 MiB per line | One `-32600` error with `id: null` and `data: {"reason": "frame_too_large", "limit_bytes": 8388608}`, then end of stream. The rest of the oversized line is never read, so the connection cannot continue. |
| Initialize | 30 s from connect | A connection that has not completed `initialize` 30 s after it connected is closed with no reply, so a client that connects and sends nothing cannot hold a connection slot. The deadline covers authentication too: an `initialize` sent in time whose authentication is still running when it passes, such as a slow OIDC check, is closed rather than accepted late. |
| Unfinished frame | 30 s from the frame's first byte | Once a frame starts, the whole line must arrive within 30 s of its first byte, however steadily the rest arrives. Past that the client receives one `-32600` error with `id: null` and `data: {"reason": "frame_timeout", "limit_ms": 30000}`, then end of stream. The wait between frames is not bounded, so an initialized client may stay idle. |
| Write stall | 30 s per frame | A client that stops reading for 30 s while the daemon has output queued for it is disconnected. Other connections are unaffected. Disconnecting ends the turns that connection started, as any other disconnect does. That includes a suspended client: a zerocode stopped with Ctrl-Z, or frozen with Ctrl-S, while a turn streams has that turn cancelled after 30 s, where before it finished once the client resumed. |
| Open connections | `rpc.max_local_connections`, default 512 | A connection past the ceiling receives one `-32004` error with `id: null` and `data: {"reason": "connection_limit", "limit": N}`, then end of stream. The daemon logs one warning when it starts refusing. The value is read when the listener starts. |

Payloads larger than a frame travel as a chunked upload rather than in one
line. See [Chunked uploads](#chunked-uploads).

## Live sessions

The daemon keeps at most 64 sessions live at once, across all clients. Past
that, `session/new` is refused with `-32001` ("Session limit reached").

A session stays live when its client disconnects, so the client can reconnect
with its identity and carry on. A remote client (WSS) that stays away
releases its sessions. Once the client has had no live connection for
`wss.orphaned_session_timeout_secs` (default 1800), the daemon closes each of
its sessions that:

- has also been idle that long (a turn counts as activity when it finishes);
- has no turn running;
- has no approval pending.

Closing one works as `session/close` does: the session leaves the live map,
and its transcript is kept. Retirement never writes a transcript: a chat
session is closed only when its store already holds all of its history. A
session whose store lacks part of it (a failed save, say), differs from it, or
can't be read stays live. The daemon logs each one it closes.

After that, the transcript is in the store but out of a remote client's reach.
Over WSS a client reaches only live sessions its own identity owns, so it
can't list, read or resume a closed one. A local client can resume it.

Sessions of local clients are not closed this way. Setting
`wss.orphaned_session_timeout_secs` to `0` keeps every orphaned session live
until the daemon restarts. A change takes effect within a minute, without a
restart.

## Handshake

The first RPC call on the local socket must be `initialize`. The daemon rejects
other methods until `initialize` succeeds, except `cert/renew`, `auth/refresh`,
and `auth/sign_out`. Those three are admitted only on the mutually authenticated
WSS plane, by the presenting device certificate, and are denied on the local
socket. `auth/refresh` takes `auth_provider` (for example `oidc.corp`) and
returns only a verified `access_token` plus an optional `expires_in` that does
not exceed the verified credential's remaining lifetime. It does not bind a
principal; `initialize` remains that step. `auth/sign_out` deletes the
presenting device's local refresh grant before attempting issuer revocation,
and still succeeds when the grant was already absent or the issuer cannot be
reached. A notification does not redeem or delete a grant. Production
enrollment does not retain refresh grants until a later per-provider opt-in.
Protocol version mismatch produces a structured error with code `-32011`.

```json
{
  "jsonrpc": "2.0",
  "method": "initialize",
  "params": {
    "protocolVersion": 1
  },
  "id": 1
}
```

The endpoint does not require a pairing token. Access control is handled by
the operating system:

- Unix: socket is `0o600`, parent directory is `0o700`.
- Windows: named pipe ACL defaults to the creating user and `SYSTEM`.

## Methods

| Method | Direction | Description |
|---|---|---|
| `initialize` | client -> daemon | Authenticate and negotiate protocol version |
| `auth/refresh` | client -> daemon | WSS device certificate only. Returns a verified access token; does not bind a principal |
| `auth/sign_out` | client -> daemon | WSS device certificate only. Deletes that device's refresh grant, then attempts issuer revocation |
| `session/new` | client -> daemon | Create an agent session (requires `agentAlias`, optional `cwd`, `sessionId`; an ID that is already live rebinds the caller to that canonical in-memory session instead of replacing its agent history, and is refused with `FORBIDDEN` when the forwarded environment the caller may use under its current grants differs from the one that session was created with; optional `keep_siblings` suppresses the idle same-mode sibling eviction for multi-session clients that manage sibling lifecycle themselves) |
| `session/close` | client -> daemon | Remove the live session owner; ACP durable history remains resumable |
| `session/kill` | client -> daemon | Remove the live session and tombstone its ACP durable history |
| `session/delete` | client -> daemon | Remove the live session and its selected durable history |
| `session/prompt` | client -> daemon | Run a turn (streamed via `session/update` notifications) |
| `session/cancel` | client -> daemon | Cancel an in-flight turn |
| `session/state` | client -> daemon | Read live session lifecycle state, active turn identity, and the optional current plan; active or queued work is represented by `state: "running"` so recovery clients can confirm terminal status before releasing retained work |
| `status` | client -> daemon | Server version, protocol version, active session list |
| `file/upload/begin`, `file/upload/chunk`, `file/upload/commit` | client -> daemon | Upload one file in ordered chunks; see [Chunked uploads](#chunked-uploads) |
| `plugin-webhook/dispatch` | client -> daemon | Deliver one plugin webhook request to the channel plugin that owns its path (local IPC only; see [Plugin webhook dispatch](#plugin-webhook-dispatch)) |
| `plugin-webhook/cancel` | client -> daemon | Cancel an in-flight plugin webhook dispatch on the same connection (local IPC only) |
| `plugin-webhook/routes` | client -> daemon | List the published plugin webhook routes and their owners (local IPC only) |
| `session/update` | daemon -> client | Streaming notification during a turn (text chunks, tool calls, approvals) |
| `elicitation/create` | daemon -> client | Request interactive input for ask-user and poll flows |

### Atomic configuration writes

`config/set-many` accepts an ordered `sets` array containing 1–256 objects,
each with `prop` and `value`. It uses the same property syntax and value rules
as `config/set`. For example, after creating a permission profile named
`operator`, an administrator can create a complete user in one request:

```json
{"jsonrpc":"2.0","method":"config/set-many","params":{"sets":[{"prop":"users.example.uid","value":1001},{"prop":"users.example.permission_profiles","value":["operator"]}]},"id":2}
```

Success returns `{"props":["users.example.uid","users.example.permission_profiles"],"set":true}`.
All fields are staged on one candidate and validated before one persistent
commit. Later entries for the same property win. A staging or commit failure
leaves the persisted and live config unchanged; an invalid entry error names
its zero-based index.

The caller needs `Config:Update` and authorization for every requested path.
The daemon resolves current authority while holding the config write lock,
before staging any entry. If one path is forbidden, the entire batch is
refused with `FORBIDDEN`, including the entry index, even if earlier paths
were allowed. Revocation while waiting for that lock also refuses the batch.
Provider/model views are prepared from the complete candidate and installed
after the successful commit. Deletes and map-key operations are not part of
this method.

### Bidirectional requests

Either side may send a request on the established socket. The receiver must
answer with the same `id` and exactly one of `result` or `error`. Each peer uses
its own `zc-out-<number>` sequence for outbound requests; the prefix is not a
globally unique namespace. Correlation remains directional: each peer matches
responses only against its own pending-request map, so the same textual ID can
be in flight independently in opposite directions.

```json
{"jsonrpc":"2.0","method":"elicitation/create","params":{"message":"Continue?"},"id":"zc-out-0"}
{"jsonrpc":"2.0","result":{"action":"accept","content":{"answer":"yes"}},"id":"zc-out-0"}
```

An explicit `"result": null` is a successful response and still resolves the
pending caller. An `error` object resolves it as a failure. If the peer does not
answer, the initiating ask-user or poll operation retains its existing timeout
behavior.

Every frame must be a JSON object with `"jsonrpc": "2.0"`. Requests require a
string `method`; when present, `params` must be an object or array. Responses
require a string, numeric, or null `id` and exactly one response member. Invalid
JSON produces `-32700` (parse error). A malformed request-shaped envelope
produces `-32600` (invalid request), using its valid request ID when one can be
recovered. A malformed response-shaped envelope is logged without frame
contents and dropped without a reply, because echoing its ID could complete an
unrelated request in the opposite direction. Direction-ambiguous envelopes use
`id: null`. Unknown valid response IDs are likewise logged and ignored rather
than answered, preventing response loops.

### Turn streaming

The request form of `session/prompt` answers an empty object
(`SessionPromptAck`) once the turn has ended; the turn's text and outcome
arrive on the `turn_complete` `session/update` notification. During
execution, the daemon sends `session/update` notifications with incremental
events:

```json
{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"...","type":"agent_message_chunk","text":"Hello"}}
{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"...","type":"tool_call","toolCallId":"tc_1","name":"bash","rawInput":{...}}}
{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"...","type":"tool_result","toolCallId":"tc_1","name":"bash","rawOutput":"..."}}
```

Event types: `agent_message_chunk`, `agent_thought_chunk`, `tool_call`,
`tool_result`, `approval_request`.

While a foreground agentic delegate runs, each of its tool calls also arrives
as a `delegate_activity` event against the parent's `delegate` call:

```json
{"jsonrpc":"2.0","method":"session/update","params":{"session_id":"...","type":"delegate_activity","parent_tool_call_id":"tc_2","agent":"researcher","depth":0,"tool_call_id":"call_1","tool_name":"web_fetch","phase":"started","arguments_summary":"url: https://example.com"}}
```

`phase` is `started` (with `arguments_summary`, secret-redacted) or `finished`
(with `success` and `output_preview`). `output_preview` carries child tool
output, scrubbed for credentials and truncated at 400 characters with an
ellipsis when longer. RPC clients receive it even though ZeroCode does not
render it. `depth` counts nested delegates below the parent's call. These
events are live only: session history and turn checkpoints do not record them,
and background delegates do not send them.

For `session/approve`, `acknowledged` indicates whether the response was
consumed. A refused persistent action on a still-pending strict request may
also return `retryable: true`, allowing the owner to answer once instead.
The field is omitted when retryability is unknown, including for expired or
unmatched requests and older servers. It describes the request at response
time; it can still expire before a subsequent answer.

### ACP durable lifecycle

Native RPC keeps the original visible transcript separate from the retained provider context. Automatic trimming does not delete or renumber original transcript rows. A trim notification is sent only after its retained-context snapshot and covered checkpoint boundary have committed together; a failed write suppresses that notification. The snapshot excludes runtime system prompts, recalled-memory injection, and hidden reasoning. On interruption, recovery appends visible checkpoint progress once while restoring the model from the latest retained snapshot plus later checkpoint events. An explicitly empty retained snapshot remains authoritative. Sessions without a snapshot keep the legacy provider-safe replay path.

ACP sessions can retain durable history before reaching a terminal state. When the in-memory owner is reaped, RPC prompt recovery considers only durable rows whose persisted `interaction_surface` is supported; an unsupported surface is left untouched so a later direct recovery can inspect the original checkpoint.

Recovery adds a client-visible interruption marker for an unfinished turn. Provider replay excludes that synthetic marker, and persisted tool output remains subject to the existing transcript bounds.

The lifecycle operations have distinct durable meanings:

- `session/close` may retain durable resumable history.
- `session/kill` retains the history but marks the row as tombstoned, so it is not eligible for runtime rehydration.
- `session/delete` removes the ACP row and its recoverable checkpoint before unregistering and removing the live session when the target is a live ACP session, or when no live mode exists and an ACP durable row is selected. A live same-ID Chat session remains isolated from ACP storage.

Kill and delete signal cancellation before attempting their fallible SQLite operation. If that operation fails for an idle target, the RPC reports an internal error and preserves the live owner and channel registration. If hard cancellation has already removed an active owner, the RPC cannot restore that live generation; the durable row and recoverable checkpoint remain available once storage is working again.

### Chat deletion across RPC and the gateway

In a supervised daemon, RPC `session/delete` shares the gateway's existing
cancellation registry and actor queue. When the admitted durable target is a
gateway session, Chat deletion captures that gateway generation, signals its
authorized predecessor, and waits for its gateway permit after acquiring the
RPC permit. It revalidates ownership
and generation before deleting an unambiguous raw, `rpc_` or `gw_` Chat row.
Multiple distinct candidates are refused because they may be different
sessions even when their owner is the same; SQLite checks this in the deletion
transaction. The guarded preflight checks all observed owners before reporting
ambiguity. Storage repeats that check at each signal and commit; a newly arrived
foreign or legacy-unowned row receives the same scoped ownership denial.
Deletion retains the selected row's incarnation across queue waits and refuses
if it was reset or replaced. For an accepted full stored-key spelling, the
original wire ID remains in the response while cancellation and fencing use
the identified owning RPC or gateway queue; unprovable identities are refused.
An unqualified reaped deletion checks both configured durable domains, including
normalized gateway keys. At commit it rejects an arrival in the other domain,
preserving both transcripts. If a configured store is unavailable, specify
`chat_mode` to select an available domain. Raw keys that could name a channel-owned
transcript require a lifecycle binding before RPC can delete them.

Dashboard notifications, RPC append, and `sessions_send` select an existing
transcript and retain its identity until the write. A pending append cannot
create a missing transcript or modify a same-key successor. The Dashboard
notification queue serializes a successful append and its publication with
RPC deletion, including for RPC or raw stored keys. JSONL append coordination
is limited to handles in the same process.

Custom `SessionBackend` implementations must implement
`admit_existing_append` to support these three writers. A forwarding backend
must forward the admission and preserve its conditional append behavior.
The default returns an unsupported-operation error.

Only a successful durable deletion invalidates the captured gateway generation.
Old WebSockets cannot recreate metadata or write into a same-ID successor;
a newly connected successor remains usable. Failed storage deletion preserves
the rows, attachments and generations, although already-observed cancellation
cannot be reversed. ACP deletion remains isolated from the Chat gateway.

The shared gateway coordination lasts for one daemon generation, including
supervised gateway restarts. A daemon reload creates fresh coordination.
Standalone gateway construction retains its own coordination. Gateway depth
remains eight; the separate RPC queue remains depth 32.

### Chunked uploads

`file/attach` carries a whole file in one frame, which caps it well below the
per-file limit once base64 is counted. `file/upload/begin`, `file/upload/chunk`,
and `file/upload/commit` carry the same upload in pieces and land it exactly as
`file/attach` does: in the session agent's workspace, under its content hash,
deduplicated per session, with the same marker in the result.

1. `file/upload/begin` with `session_id`, `size_bytes`, and optionally
   `filename` and `sha256` (hex). The result gives an `upload_id`,
   `chunk_bytes` (1 MiB), and `max_bytes` (the 10 MB per-file limit).
2. `file/upload/chunk` with `upload_id`, `offset`, and `data_b64`, in order.
   `offset` must equal the bytes received so far; the result reports
   `received_bytes`. Resending an accepted chunk with the same bytes is
   acknowledged unchanged, so a client can retry after a lost response.
3. `file/upload/commit` with `upload_id` once every declared byte has arrived.
   A declared `sha256` must match. The result is a `file/attach` file entry.

An upload belongs to the connection that began it: no other connection can
name it, and it is discarded when that connection closes. The limits:

- A connection may stage four uploads at a time.
- The daemon stages at most 256 MiB across all connections. The charge covers
  each upload's payload and the metadata it keeps (session id, owner, agent,
  filename, declared hash), so an empty payload cannot hold memory for free. A
  `filename` longer than 255 bytes is refused.
- An upload idle for five minutes is discarded. When a new upload does not
  fit in the budget, the daemon first reclaims every upload idle past that
  deadline, even one whose connection is still open, so a silent client
  cannot hold the budget.

The three methods are served on local connections only; a WSS peer gets
`-32012`. They need the `files:create` grant, and `begin` checks that the
principal owns the session (for a principal without `admin`) and may use the
session's agent.

An upload is bound to the exact session it was begun for: the live session
with that id, its owner, and its agent. `commit` stores it in one step under
the session lock. It first confirms that session is still the same one, then
checks the caller's credential, `files:create`, session ownership, and agent
entitlement against the policy in force at that moment, and only then writes
and indexes the file. A grant withdrawn while the upload was in progress, or
a session closed or recreated under the same id, fails the commit before
anything is written. The check and the write hold the accepted
authorization policy and the set of paired tokens still, so a policy change or
an unpairing that arrives after the check completes only once the file is
stored: the upload is ordered before it, never between the check and the
write. `file/attach` stores through the same step and carries
the same ownership requirement.

A repeat of an upload the session already indexed is checked against the file
on disk. If the file was edited, deleted, or replaced by a link, the uploaded
bytes are written back at the indexed path before it is returned.

### Plugin webhook dispatch

Each daemon generation runs one plugin webhook ingress. It owns route lookup,
per-route queue admission, the request deadline, and message dedup for
channel plugins. The gateway's `/plugin/{path}` route is one caller of it; the
`plugin-webhook/*` methods let a local process deliver the same requests over
this socket. In builds with plugin support, on Unix, the standalone
`zeroclaw gateway` calls these methods over the local socket; the supervised gateway inside the daemon calls the same
ingress in process.

| Method | Grant | Purpose |
|---|---|---|
| `plugin-webhook/dispatch` | `channels:execute` | Deliver one webhook request to the channel plugin that owns its path and answer with the outcome |
| `plugin-webhook/cancel` | `channels:execute` | Cancel one of this connection's in-flight dispatches |
| `plugin-webhook/routes` | `channels:read` | List the published routes and their owners |

All three are served only on the local IPC endpoint. A WSS connection,
including one that arrives through the relay, and an in-process connection
get `FORBIDDEN` whatever their grants: the supervised gateway reaches the
ingress directly, never through the in-process seam. Grants are checked when
a request is admitted. A dispatch ends within
the ingress deadline, so it is not rechecked while it runs.

Each grant reaches only the channel instances the caller's permission profile
names in `allowed_channels`, written `<type>.<alias>` (for example
`plugin.support`), or every instance with the explicit `"*"` entry; `admin`
reaches all of them. Config can also close the path for a channel or an agent
whatever grants exist. A dispatch that meets any of these refusals is answered
`FORBIDDEN` with an audit record, and nothing is queued or reserved. The check
runs at dispatch, on the route owner the request would be queued to, so a
route that changes owner meanwhile cannot redirect it.

| Refusal | Config |
|---|---|
| The caller's profile does not name the route's channel instance | `[permission_profiles.<name>] allowed_channels` |
| The live config no longer binds the route's channel instance | `[channels.plugin.<alias>]` removed |
| The channel instance refuses injected webhooks | `[channels.plugin.<alias>] accept_injected_webhooks = false` |
| An agent that handles the channel refuses them | `[agents.<alias>] accept_injected_webhooks = false` |

The refusal for an ungranted channel does not say which channel owns the
path; the audit record names it. A route outlives a config write that removes
its channel instance until the next reload, and takes no dispatch meanwhile.

Both `accept_injected_webhooks` fields default to `true`. They govern only
webhooks delivered through `plugin-webhook/dispatch`, which a standalone
gateway also uses; webhooks through the daemon's own gateway are not affected.

```json
{"jsonrpc":"2.0","method":"plugin-webhook/dispatch","params":{"request_id":"gw-1","path":"ops","method":"POST","query":"","headers":[{"name":"content-type","value":"application/json"}],"body_b64":"e30="},"id":3}
{"jsonrpc":"2.0","result":{"outcome":"ack"},"id":3}
```

Every dispatch param is required. The request bounds are the
`MAX_PLUGIN_WEBHOOK_*` constants in `zeroclaw_api::webhook`, which the gateway
enforces too. The `request_id` format also applies to `plugin-webhook/cancel`;
its uniqueness applies to dispatch alone:

| Param | Rule |
|---|---|
| `request_id` | 1 to 128 bytes of printable ASCII without spaces, unique among the connection's in-flight dispatches |
| `path` | The `{path}` of `/plugin/{path}`. An unknown path, or one that is not 1 to 64 ASCII letters, digits, `-` or `_`, is the `not_found` outcome |
| `method` | `GET` or `POST` |
| `query` | Raw query string without the leading `?`, at most 65,536 bytes |
| `headers` | At most 512 `{name, value}` entries holding at most 524,288 bytes of names and values together. The core lowercases each name, which must then be 1 to 65,535 bytes, each an RFC 9110 token character or `"`: the lowercase names the `http` crate's `HeaderName` accepts. Values may hold only visible ASCII, space, and tab. Order and repeated names are kept |
| `body_b64` | The exact body bytes in standard base64 with padding, at most 65,536 bytes once decoded |

A dispatch that breaks any of these rules except the `path` rule, or reuses a
`request_id` that is still in flight on the connection, is refused with
`INVALID_PARAMS` and never reaches a plugin. The result's `outcome` reports
everything else; JSON-RPC errors are kept for the caller's own faults.

| Outcome | Meaning |
|---|---|
| `ack` | The plugin accepted the request |
| `reply` | The plugin answered with `result.body`, at most 4096 UTF-8 bytes |
| `not_found` | No live route owns the path |
| `queue_full` | The route's queue (64 requests) or the connection's in-flight limit is full |
| `unavailable` | The route or plugin could not take the request, or the daemon runs no plugin webhook ingress |
| `unauthorized` | The plugin rejected the request's credentials |
| `bad_request` | The plugin rejected the payload as malformed |
| `invalid_response` | The plugin's response broke the host response rules |
| `timeout` | No outcome within 10 seconds of the request entering the route's queue |
| `cancelled` | A `plugin-webhook/cancel` for this `request_id` ended the dispatch |

Outcomes carry no plugin diagnostic detail, and neither do the daemon's
records. A rejection is logged with the plugin name, the channel alias and
an `error_key` (`plugin_webhook_unauthorized`, `plugin_webhook_invalid` or
`plugin_webhook_unavailable`; `plugin_webhook_route_closed` and
`plugin_webhook_reply_dropped` when the route stopped serving), under a fixed
message. The route's path stays out of the record, because some vendors use
it as the shared secret, and so does the plugin's own rejection text.

Each dispatch runs in its own task, so the connection keeps answering other
requests, including `plugin-webhook/cancel`, while the plugin works. A
connection holds at most 1024 dispatches, each counted until its response is
queued on the connection's bounded writer. Past that, a dispatch answers
`queue_full` without reaching the ingress, so a caller that stops reading
responses runs out of room instead of piling up work in the daemon.

Cancellation:

- `plugin-webhook/cancel` answers `{"cancelled":true}` when a dispatch with
  that `request_id` is in flight on the same connection, and `false`
  otherwise. The dispatch's own response stays authoritative: it reports
  `cancelled`, or its real outcome if it finished first. A `request_id` that
  breaks the rule above is refused with `INVALID_PARAMS`.
- Closing the connection, or a daemon reload, cancels every dispatch in flight
  on it. The plugin's copy of the request is cancelled and no response is
  sent.
- A `request_id` is released when its dispatch finishes. Reuse one only after
  reading its response.
- `plugin-webhook/cancel` sent as a notification cancels and sends nothing.

A `plugin-webhook/dispatch` sent as a notification, with no `id`, is dropped
and logged with `error_key` `plugin_webhook_dispatch_notification`, because
its outcome would have nowhere to go.

`plugin-webhook/routes` returns the routes of the channel instances the
caller is granted, sorted by `path`, each with its `plugin` package and
`channel_alias`, and a `generation` that counts the
channel supervisor's route generations. `generation` starts over after a
reload, so compare it only within one connection. The list is for
diagnostics: a dispatch resolves its path when it arrives. When the daemon
wires no ingress, dispatch answers `unavailable` and routes lists nothing.

## Ephemeral mode

`zeroclaw daemon --ephemeral` tracks connected clients and self-terminates
when the last one disconnects (after a 1-second grace period). A reconnect
during the grace period cancels the shutdown. The daemon will not exit until
at least one client has connected.

Daemons started without `--ephemeral` ignore client count and run until
explicitly stopped.

In builds with plugin support, a standalone `zeroclaw gateway` on Unix holds a
connection for as long as it runs, so it counts as a client and keeps an ephemeral daemon up.

## Security

- Unix socket directory: `0o700` (owner only)
- Unix socket file: `0o600` (owner only)
- Windows named pipe: default ACL grants the creating user and `SYSTEM`
- A `zeroclaw config` authorization edit is written over a pipe only after
  the CLI has checked, with the kernel, that the server process is the one
  the daemon heartbeat names and runs as this account or `SYSTEM`
- `SO_PEERCRED` on Linux provides the connecting process PID and UID for
  audit logging; Windows logs `pipe:local` as the peer label
- The `plugin-webhook/*` methods are refused with `FORBIDDEN` on WSS,
  including relayed connections, and on in-process connections, whatever
  the caller's grants
- A local caller holding `channels:execute` can dispatch to the routes of
  the channel instances its profile names in `allowed_channels`, unless the
  instance or an agent handling it refuses injected webhooks. The gateway's
  per-client webhook rate limit does not apply. Plugins still verify each
  request's platform signature, and the core enforces the request bounds
- `channels:read` lists the paths of those routes. Some vendors treat an
  unguessable webhook path as the shared secret, so grant it only to callers
  that may know those paths
- In builds with plugin support, the standalone `zeroclaw gateway` on Unix
  forwards `/plugin/{path}` only to a
  socket whose kernel-reported peer uid equals its own effective uid, checked
  before it sends anything, so a socket another user serves never sees
  webhook traffic. Under the default `security.trust_daemon_uid = true` it
  then connects as the shared operator, which holds every grant (see
  [Authentication](../security/authentication.md#local-connections)); only
  its `/plugin/{path}` route uses that connection. A channel instance or
  agent with `accept_injected_webhooks = false` still refuses what it
  forwards. On Windows it does not forward at all, because nothing verifies
  which process serves the daemon's named pipe yet

## Quick test

Start the daemon in one terminal:

<div class="os-tabs-src">

#### sh

```sh
zeroclaw daemon
```

</div>

In a second terminal on Unix, connect with `socat`:

<div class="os-tabs-src">

#### sh

```sh
socat READLINE UNIX-CONNECT:~/.zeroclaw/data/daemon.sock
```

</div>

Paste lines one at a time:

```
{"jsonrpc":"2.0","method":"initialize","params":{"protocolVersion":1},"id":1}
{"jsonrpc":"2.0","method":"status","params":{},"id":2}
```

On Windows, use any named-pipe client (PowerShell `[System.IO.Pipes.NamedPipeClientStream]`,
`nc` via WSL, or just run `zerocode`).

## Contract document

The method table, every wire type's JSON Schema, the notification names and
the error codes are rendered into
[`zeroclaw-rpc.openrpc.json`](zeroclaw-rpc.openrpc.json) by
`cargo generate openrpc`. CI fails when that file drifts from
`zeroclaw-rpc-proto`. OpenRPC describes what travels inside the JSON-RPC
envelope; the NDJSON framing, handshake and transport rules on this page are
the prose half of the contract.

## Internals

The wire contract lives in `crates/zeroclaw-rpc-proto/` and the dispatch
layer in `crates/zeroclaw-runtime/src/rpc/`:

| File | Role |
|---|---|
| `zeroclaw-rpc-proto/src/method.rs` | `Method` enum, the single wire-name table, per-method params/result contract |
| `zeroclaw-rpc-proto/src/types.rs` | wire-stable request, response and notification payload types |
| `zeroclaw-rpc-proto/src/notification.rs` | server-to-client notification names |
| `zeroclaw-rpc-client/src/client.rs` | `RpcClient`: dial, handshake, request/notification mux, reconnect backoff |
| `transport.rs` | `RpcTransport` trait |
| `turn.rs` | `execute_turn()` shared turn executor |
| `session.rs` | `RpcSession`, `SessionStore` |
| `dispatch.rs` | `RpcDispatcher` method routing and `Method::authz` classification |
| `local.rs` | `LocalTransport` + listener (Unix socket / Windows named pipe) |
| `inproc.rs` | `InprocTransport` + `InprocConnector`: in-memory duplex connections for the supervised gateway; their own transport class, no peer credential, and no anonymous compatibility path, so every in-process `initialize` needs an explicit credential |
| `wss.rs` | WSS (WebSocket Secure) transport + TLS acceptor |
| `attachments.rs` | File upload processing, dedup, marker generation |
| `upload.rs` | Chunked-upload staging: ordering, per-connection and process-wide bounds |

The `RpcTransport` trait is designed so that additional transports (vsock,
custom IPC) slot in without touching the dispatch or session logic. The
`local.rs` module wraps the Unix and Windows primitives behind a single
`LocalTransport` struct using `tokio::io::split`, so the read/write loop is
shared across both platforms.
