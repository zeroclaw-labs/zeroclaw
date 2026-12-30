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
| Write stall | 30 s per frame | A client that stops reading for 30 s while the daemon has output queued for it is disconnected. Other connections are unaffected. Disconnecting ends the ordinary turns that connection started, as any other disconnect does. That includes a suspended client: a zerocode stopped with Ctrl-Z, or frozen with Ctrl-S, while an ordinary turn streams has that turn cancelled after 30 s, where before it finished once the client resumed. Durable Goal execution follows the separate lifecycle described below. |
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
| `session/goal` | client -> daemon | Submit a typed Goal Mode control command for an existing session |
| `session/cancel` | client -> daemon | Cancel an in-flight turn |
| `session/abort` | client -> daemon | Interrupt an in-flight turn with operator authority |
| `session/state` | client -> daemon | Read live session lifecycle state, active turn identity, and the optional current plan; active or queued work is represented by `state: "running"` so recovery clients can confirm terminal status before releasing retained work |
| `status` | client -> daemon | Server version, protocol version, active session list |
| `file/upload/begin`, `file/upload/chunk`, `file/upload/commit` | client -> daemon | Upload one file in ordered chunks; see [Chunked uploads](#chunked-uploads) |
| `session/update` | daemon -> client | Streaming notification during a turn (text chunks, tool calls, approvals) |
| `elicitation/create` | daemon -> client | Request interactive input for ask-user and poll flows |

### Goal controls and parent output

`session/goal` uses the existing authenticated session and the same Goal control
plane as Matrix. It is available through local IPC and WSS, not through Web
chat or the in-process dashboard transport. The latter does not advertise the
method or command. Native clients opt in during each `initialize` with
`"clientCapabilities": {"goalStreamOwnership": {}}`, declaring they handle
Goal output without settling a separately submitted ordinary prompt. Without
this capability the daemon does not advertise Goal Mode, refuses explicit
`session/goal` requests, and does not attach the connection to Goal output,
including after a successful resume and history read. Ordinary chat and
authorized transcript reads remain available. A TUI identity provides
continuity; neither the identity nor the capability is an authorization grant.
`session/goal` requires `sessions:execute`.
Session ownership and current permissions are rechecked after admission waits,
before preparing a parent operation.

For interactive Goal choices, add `"goalInputSelection": {}` to
`clientCapabilities` alongside `goalStreamOwnership`. Wait for the matching
top-level acknowledgement in the initialize result on each connection.
After a pause or reattachment, authorized `/goal status` can include
`pending_input` with `request_id`, `question` and ordered `choices`.
This is independent of ordinary `elicitation/create`. Selecting an option
submits `/goal resume <exact choice>` with `expected_request_id` in
`session/goal`. The daemon checks the current request and choice at commit,
even after a wait. Never retry a stale selection as an unguarded resume.
Without negotiation, use the ordinary text command.

Ordinary start, resume, pause and budget mutations acknowledge queued work
promptly and apply at the current turn boundary. Cancel and `pause now`
interrupt immediately while already admitted usage and cleanup settle. The
channel-only `/stop` shortcut uses the same immediate-pause semantics.
A foreground delegate can finish its current step. Its answer or incomplete
progress is a parent tool result; live child activity stays out of history.
`resume [RESPONSE]` preserves multiline text in the same durable session when
execution is acquired, before the next parent prepares its history. Plain
resume inserts no user response.
An idle session resumes directly. When Resume must wait, the command result
includes an optional `resume_wait` reason: `previous_goal_turn` for a
predecessor still finishing or settling, or `busy_session` when the session
boundary is occupied. Clients that don't recognize this field still receive
the existing queued response. Neither reason grants execution admission.

Parent thinking, drafts, text, tool calls, results and errors retain the normal
`session/update` path. Goal lifecycle notices use the typed
`session/goal_update` payload in the OpenRPC contract. A
`session_unavailable` reply does not disclose a session's owner or Goal state;
it is distinct from `no_current_goal`.
Started/resumed notices precede execution; an agent's question precedes a
verifier-blocked pause. A concise blocker detail, when safe to display, arrives
as a separate `pause_blocker_detail` update after the ordinary
`paused_for_blocker` update. Clients that do not recognize the detail still
receive the pause. The legacy `verified_candidate` update is a successful
parent's presentation fallback after its ordinary event stream drains. It is
not a verifier verdict or a persistence acknowledgement. A client that resumed
while the parent was already running may use it to show the full response in
place of the partial text it received. The daemon sets `presentation_only: true`
on native `agent_message_chunk` events for a Goal parent's trailing tool
receipts, model fallback notice, or safeguard notice. Clients display these
chunks in arrival order after the answer; restoring the complete answer must
not discard them. Ordinary text omits the field (equivalent to `false`).
These notices are not part of the saved answer or the verifier input.

If the pane has already displayed part of the answer before a tool call, it
keeps that text and the tool in order instead of inserting the whole answer
again. A client that joined midway through that text can therefore miss the
beginning in the live view. The saved transcript contains the full candidate
after the separate, once-only append succeeds. If the append fails, the client
receives the original error and the typed `candidate_persistence_failed` reason.
Native Goal core errors retain the ordinary `turn_complete` event with
`goal_owned: true`. That provenance marks presentation only; it cannot
finish a separately submitted `session/prompt`.

An admitted Start/Resume can encounter a forward configuration revision conflict
before worker registration. Only a conflict within the same canonical storage,
configuration epoch and process generation, with fresh authorization, enabled
scope and valid configuration, can settle as `Paused/ExternalDependency`.
After successful settlement, the initial Started/Resumed acknowledgement is
followed by a late lifecycle response on `session/goal_update`, reflecting the
actual canonical winner. No worker executes the refused request. A fresh
authorized Resume can continue the same durable Goal and session under current
settings; the daemon does not retry automatically. A refused Resume's response
text is not appended or automatically replayed: include it again in the explicit
retry if still intended. Disabled scope, malformed configuration, authority
failures and genuine operation or persistence failures retain their existing
policies; this is not general failure resumability.

After the worker is registered, a same-epoch forward publication while it waits
for the session lane does not by itself interrupt the Goal. The worker checks
fresh configuration and scope eligibility, and the existing session authority
checks still apply. If they pass, it appends an optional Resume response once
to the canonical session before the first parent turn. Disabled scope, invalid
configuration, different or older epochs and authority failures keep their
existing failure policies. Revocation cancels before publication; an answer
from an acquisition that is refused, fenced or fails before append is not
automatically replayed.

The native parent has no additional overall Goal timeout. Existing finite
tool, child, summary and Matrix turn bounds remain enforced. A daemon restart
requires explicit authorized resume; an ordinary client disconnect does not
cancel a durable Goal. With a control plane installed, orphan retirement
keeps live sessions with active, resumable, or unsettled Goals. Opening
another same-mode session also keeps siblings with any bound Goal, including
terminal ones. If a Goal lookup fails, the sweep retains the live session.

Matrix and ZeroCode support the same objective controls. `/goal objective`
shows only the current objective, also shown by `/goal status`.
`/goal objective <text>` replaces it on the existing running or paused Goal,
without resetting its budget, usage, history, or execution epoch. An edit
during a running step applies at its boundary. The next parent turn uses the
new objective; a valid verifier verdict for the old objective cannot decide
the revised Goal. Editing a paused Goal leaves it paused. Terminal Goals'
objectives can be read but not edited.

`/goal start --paused` takes the normal objective and budget options but creates
the Goal paused; no model call starts until an authorized `/goal resume`.
If an ordinary turn is active, creation waits for its boundary. Older
ZeroCode clients need an update to use the new objective commands. Existing
clients can ignore the optional objective field on status; lifecycle events
do not gain the field.

The control-plane database upgrade adds an internal objective revision and
retains previous Goal and audit rows. Preserve a pre-upgrade database snapshot
if you may need to roll back to a binary that predates this schema.
A binary predating a local-stop pause reason cannot read Goals paused with
that reason, including Matrix's `turn_timeout`. Resolve such pauses before a
downgrade, or restore a compatible database snapshot.

Goal output follows the client that currently holds the session once it has
read the complete session history (a `session/messages` request without
`limit`, `before_index` or `cursor`) and that history reads back without errors.
After a client reattaches, the rest of a parent turn already under way is
delivered live from that point; earlier events of that
turn are not replayed. Each frame is sent only while that client may still read
the session. Output produced before the attach is not replayed; the saved
transcript and `/goal status` remain available. Over WSS, the client that already
owns the session can resume it while its Goal runs; the resume is checked
against the same current credentials, policy, ownership, environment and
channel rules, and approvals move to it between turns.
This approval route is independent of Goal stream ownership: an authorized
older client that resumes the same session can receive approval requests even
though it cannot receive the Goal stream; the stream owner no longer receives
those requests. If the resumer lacks form capability, form prompts are not
sent to either client.

During initialization a native client can send
`"clientCapabilities": {"replyOccurrence": {}}`. This opts in only that
connection to reply identifiers, independently of `goalStreamOwnership`.
Without the reply-identifier capability, the daemon omits `reply_occurrence`
from notifications and history. An older daemon can ignore the capability;
no echo or protocol-version change is required.

The optional `reply_occurrence` identifies one ordinary or Goal assistant
reply, not its text. Two identical answers can have different IDs. When
ZeroCode reloads history after missing updates, it keeps events received
during the reload in order. It skips replaying reply text only when that ID
is already on an assistant row it actually displayed for the same session.
Live text can carry an ID before the reply is saved. A discarded attempt
or narration before a tool call does not share the saved answer's ID.
Thoughts, tools, display-only notices and terminal bookkeeping still run.
When replaying held events, ZeroCode shows text without a matching ID
even if it could be a duplicate. An ID is not a grant, a verifier verdict,
or proof of persistence. This does not replay events the client never received.

An older client must be updated to receive live Goal output from a daemon
that requires `goalStreamOwnership`. An older daemon may ignore that
capability; its existing delivery behavior remains unchanged.

If the daemon starts without control-plane supervision, ordinary live-session
eviction can still run. Neither automatic sweep fences, settles, or deletes a
durable Goal or deletes the durable transcript. Explicit session disposal and
daemon-generation shutdown have their own fence-and-drain boundaries.

For an executing Goal, an accepted `session/cancel` or `session/abort` fences
continuation and requests an immediate pause without removing its session.
Cancel uses `Sessions:Update` and Abort uses `Sessions:Delete`. Over WSS both
keep the existing owning-client restriction; a trusted local connection may
stop any live session it can access, including another client's turn.
Neither operation requires the `session/goal` grant. Both recheck current
authority and the captured live session after admission waits; a reused session
ID does not authorize stopping its replacement.

The stop fences Goal continuation before waiting for admitted work to settle.
It releases Goal command serialization before that wait and signals ordinary
turn cancellation only after Goal operation settlement is established. The
request response precedes any separately owed Goal failure notice, so a notice
waiting for the foreground does not hold up the acknowledgement. Notifications
still perform an accepted stop without a response. Losing the connection
withdraws undeliverable output, not already accepted settlement duties. Genuine
terminal outcomes still win: a failure committed before the stop stays terminal,
and pending, unknown or incomplete accounting still ends the Goal Failed. A fully
accounted operation error that settles after the committed stop leaves the Goal
paused. The ordinary cancellation response is not a promise that the Goal ended
paused.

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

Goal policy revocation has a separate durable effect: affected Goals are
cancelled before the configuration is saved. A later save or publication
failure does not revive them; the error reports the committed cancellation
alongside the configuration failure. Expanding Goal eligibility requires
runtime replacement before a new Goal may execute. See [Config lifecycle](config-lifecycle.md)
for the distinction between saved, published and applied configuration.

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

Kill and delete can signal cancellation before attempting the SQLite operation.
A definite rejection before that operation commits leaves the ACP row and its
recoverable checkpoint in place. It also preserves an idle live owner and its
channel registration. An active owner already evicted for hard-cancel recovery
cannot be restored in place.

### Goal-bound session disposition

A rejected replacement, close, kill, or delete does not dispose of the bound
Goal. Disposal is bound to the authorized change to the exact session, not the
request or an early cancellation signal. For live-only changes, exact Goal
disposal commits before the live session changes. A storage failure rejects
the change and preserves the Goal. A previously running Goal may remain paused
if its turn was interrupted. After storage recovers, an authorized retry of the
same live removal can clear an abandoned preparation without replaying it.

If an independent session store commits the change but the previous Goal's
cleanup fails, the RPC reports an error. Pending cleanup can block same-ID
admission; it cannot attach the old Goal to a new session or remove a
successor's Goal. Recovery does not replay the command. See
[Goal-mode target contract](./background-work-lifecycle.md#goal-mode-target-contract).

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

## Ephemeral mode

`zeroclaw daemon --ephemeral` tracks connected clients and self-terminates
when the last one disconnects (after a 1-second grace period). A reconnect
during the grace period cancels the shutdown. The daemon will not exit until
at least one client has connected.

Daemons started without `--ephemeral` ignore client count and run until
explicitly stopped.

## Security

- Unix socket directory: `0o700` (owner only)
- Unix socket file: `0o600` (owner only)
- Windows named pipe: default ACL grants the creating user and `SYSTEM`
- A `zeroclaw config` authorization edit is written over a pipe only after
  the CLI has checked, with the kernel, that the server process is the one
  the daemon heartbeat names and runs as this account or `SYSTEM`
- `SO_PEERCRED` on Linux provides the connecting process PID and UID for
  audit logging; Windows logs `pipe:local` as the peer label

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

Long-running `session/prompt`, `session/goal`, `session/cancel` and
`session/abort` work belongs to the accepted connection generation. The
dispatcher retains their task handles through
connection teardown, and a ZeroCode Goal worker retains the generation's
liveness token for its full lifetime. This prevents a replacement daemon
generation from admitting work for the same durable session while old Goal
work is still unwinding. An ordinary client disconnect still retains the
session and its Goal; explicit session lifecycle operations remain responsible
for Goal disposal.

Goal start and resume use the same post-admission session authority checks as
ordinary prompts. Remote WSS execution refuses sessions with local channel or
other non-RPC capabilities. If those capabilities appear before a later Goal
parent turn, execution fails before that turn begins. Status, budget, pause,
cancel, and stop controls remain available subject to ordinary authorization;
they do not grant permission to execute the session.

The `RpcTransport` trait is designed so that additional transports (vsock,
custom IPC) slot in without touching the dispatch or session logic. The
`local.rs` module wraps the Unix and Windows primitives behind a single
`LocalTransport` struct using `tokio::io::split`, so the read/write loop is
shared across both platforms.
