# Gateway HTTP API

The gateway exposes a REST surface alongside the local CLI. Anything that can
be set with `zeroclaw config get/set/list/init/migrate` is also reachable via
HTTP, so the dashboard, third-party tooling, and the CLI all drive the same
underlying `Config` mutation core.

This page is a high-level overview. Field-level definitions, request and response shapes, and "Try it out" forms for the currently documented OpenAPI subset live at `/api/docs` on a running gateway. Those schemas come from runtime types, but the route inventory is assembled separately and does not yet cover every route registered by the gateway. The router in `crates/zeroclaw-gateway/src/lib.rs` remains the authority for the full live surface.

> Tracked under issue #6175.

## Authentication

The configuration value reads and mutations described on this page are gated
by the existing pairing and bearer authentication. Shape discovery through `/api/docs`,
`/api/openapi.json`, and config `OPTIONS` is public. A first-run pairing code is
printed when the daemon starts; subsequent authenticated calls send the derived
bearer token in the `Authorization` header. The Scalar explorer at `/api/docs`
exposes an "Authentication" panel where you paste the token before issuing
authenticated calls.

Local-bound by default. Over-the-network access requires TLS termination at
the gateway or in front of it; the per-property and PATCH endpoints are not
safe to expose unauthenticated regardless of TLS posture.

## Generic webhook request timeout

`POST /webhook` without SSE streaming waits for the agent's final JSON answer.
It uses `gateway.long_running_request_timeout_secs` (default 600 seconds), the
same request budget as manual cron runs and A2A tasks. Ordinary gateway routes
use `gateway.request_timeout_secs` (default 30 seconds).

The longer deadline covers the entire `/webhook` request until response creation,
including body extraction and the SOP-first and SSE branches. It does not set a
total lifetime for the SSE response body or change cancellation on disconnect.
Separate channel, plugin and `/sop/*` webhook admission routes retain their own
timeout behavior. Authentication, rate limits, body limits and idempotency are
unchanged.

Previously, `/webhook` used the ordinary request timeout. Existing deployments
that relied on that deadline must set the long-running timeout accordingly;
that setting also affects manual cron and A2A task routes. Timeout middleware is
configured when the gateway starts, so apply timeout changes through daemon
reload or standalone gateway restart.

Longer deadlines allow connections, including incomplete request bodies, to
remain open longer. Client and reverse-proxy timeouts are independent and may
expire first. A timeout does not prove that external tool effects were rolled
back, and an idempotency reservation does not retrieve a completed answer.

The duplicate-marker lifetime is independently controlled by
`gateway.idempotency_ttl_secs` (default 300 seconds). It is not extended while
an agent turn is active. Consequently, the default 600-second request budget
can outlast its duplicate marker: retrying the same key after expiry can start
another turn while the original is still running. Choose a marker lifetime
covering the expected request and retry window, and avoid automatic retries
of actions with uncertain outcomes. Markers are also bounded and held in
memory, so this configuration does not guarantee exactly-once processing or
survival across restarts. Rate limits do not cap concurrent turns.

## Channel-plugin webhook ingress

Builds with WASM plugin support expose `GET` and `POST /plugin/{path}` when a running,
explicitly configured channel plugin claims that path. This is a raw transport
boundary: the gateway preserves the HTTP method, raw query, body bytes, and
headers, and the core ingress passes them in a typed request to the component's
`parse-webhook` export. Header names are lowercased; a header whose value holds
anything but visible ASCII, space, or tab is dropped. The component verifies
its platform request with its scoped secret and returns either normalized
messages or an explicit challenge reply. The request never runs an agent turn
inline; replies never enter the agent queue.

A claimed path must be 1–64 ASCII letters, digits,
hyphens, or underscores. Duplicate or invalid claimants are rejected before the
daemon atomically publishes its runtime route map.

| Status | Public body | Meaning |
|---|---|---|
| `200` | empty or challenge text | The verified request delivered authorized messages, ignored duplicates/denied senders, or returned a response-only challenge of at most 4096 UTF-8 bytes. |
| `400` | `invalid webhook` | The guest authenticated the request but rejected its payload shape. A request outside the ingress bounds (512 headers, 512 KiB of header names and values, a 64 KiB query) also gets this response before the component is invoked, logged as `plugin_webhook_request_invalid`. The HTTP listener's own header and URI limits are tighter and normally refuse such a request first with `431` or `414`. |
| `401` | `unauthorized webhook` | Guest platform-authenticity verification failed. |
| `404` | `webhook not found` | No live plugin channel owns the path. |
| `405` | empty, `Allow: GET, POST` header | `HEAD` or another unsupported method; the component is not invoked. |
| `429` | rate-limit JSON or `webhook queue full` | The canonical per-client webhook limit or the route's bounded queue rejected admission. |
| `502` | `invalid webhook response` | A component response exceeded the 4096-byte limit. |
| `503` | `webhook unavailable` | The component, host service, or downstream channel receiver is unavailable. |
| `504` | `webhook processing timed out` | The ten-second request lifetime cancelled parsing or delivery. |

The gateway never returns guest, Wasmtime, secret, config, or downstream error
detail on this unauthenticated surface. Those details are bounded and logged
with plugin attribution. The standard 64 KiB gateway body ceiling applies.
After guest authentication, the host applies the live peer group for
`plugin.<alias>` before idempotency reservation and delivery. The core ingress
service, not the gateway, deduplicates stable message IDs. Reservations are
keyed by the owning plugin instance (package and alias), route path, and
message ID, and last for one daemon generation, so a gateway restart keeps them
and a reload clears them. Suppression is best effort: a key is held for
`gateway.idempotency_ttl_secs` or until `gateway.idempotency_max_keys` newer
message IDs across all plugin routes displace it. It collapses platform
retries and is not replay protection, which stays with the plugin's signature
and timestamp checks. An in-flight duplicate waits for commit or rollback
instead of being acknowledged prematurely. The capacity is separate from the
`/webhook` and `/sop/*` replay store.

### Standalone gateway

`zeroclaw gateway start` (and `zeroclaw gateway`, `zeroclaw gateway restart`) runs the gateway
without a daemon generation. On Unix it holds no plugin routes of its own: each `/plugin/{path}`
request is forwarded to the running daemon over the daemon's local RPC socket, using the
`plugin-webhook/*` methods described in
[RPC socket](../architecture/rpc-socket.md#plugin-webhook-dispatch). The daemon resolves the route,
applies the queue bound, the ten-second deadline and message dedup, and returns the outcome, so
statuses and bodies are the ones in the table above, and dedup holds across restarts of the
standalone gateway. The rate limit, the method check, the request bounds and the 64 KiB body
ceiling still apply in the gateway before anything is forwarded.

A running daemon owns its config state exclusively, so a standalone gateway cannot start on the
daemon's config directory: it exits with `config lifecycle is already owned`. Give the gateway a
config directory of its own, whose `[gateway]` section sets a port the daemon's supervised gateway
does not use, and point `ZEROCLAW_SOCKET` at the daemon's socket, `daemon.sock` in the daemon's
data directory:

```bash
ZEROCLAW_SOCKET="$HOME/.zeroclaw/data/daemon.sock" \
  zeroclaw --config-dir "$HOME/.zeroclaw-gateway" gateway start
```

Without `ZEROCLAW_SOCKET` the gateway dials `daemon.sock` in its own data directory, where no
daemon listens, and every `/plugin/{path}` answers `503`. The gateway's config needs no plugin or
channel settings: the daemon's config declares the routes.

The gateway connects as the operating-system user it runs as, and only to a daemon running as
that user. Before it sends anything on the socket, it compares the kernel-reported uid of the
process serving it with its own effective uid. A socket served by any other user (root included)
is closed unused, logged once with `error_key` `core_rpc_untrusted_peer`, and dialed again on the
same slow backoff as a refused connection; webhooks answer `503` meanwhile. This keeps a socket
another user binds, for example through a `ZEROCLAW_SOCKET` in a shared directory, from receiving
webhook traffic and the platform credentials it carries.

The daemon admits its own uid while `security.trust_daemon_uid` is on (the default). Under that
default policy the standalone gateway connects as the shared operator, which holds every grant
(see [Authentication](../security/authentication.md#local-connections)). Only the
`/plugin/{path}` route uses this connection. With `security.trust_daemon_uid = false`, that uid
needs a `[users.<name>].uid` entry whose profile grants `channels:execute`. The connection is listed among the daemon's clients (for example in
`/api/tuis`), and a daemon started with `--ephemeral` stays up while a standalone gateway is
connected.

When the daemon cannot answer, the standalone gateway fails fast instead of queueing:

| Condition | Status | Body |
|---|---|---|
| The daemon is not running, or the connection dropped | `503` | `webhook unavailable` |
| The daemon's socket is served by another user | `503` | `webhook unavailable` |
| The daemon refused the gateway's connection or call | `503` | `webhook unavailable` |
| The path's channel instance, or an agent that handles it, refuses injected webhooks (`accept_injected_webhooks = false`) | `503` | `webhook unavailable` |
| The daemon does not support plugin webhook dispatch | `503` | `webhook unavailable` |
| The daemon returned a result the gateway cannot use | `503` | `webhook unavailable` |
| The daemon did not answer within eleven seconds | `504` | `webhook processing timed out` |

Every forwarded request shares the gateway's one RPC connection, and the daemon admits at most
1024 dispatches in flight on a connection. Past that, the gateway answers `429`
`webhook queue full` for every path: a gateway-wide limit on top of each route's own queue.

Route ownership is resolved by the daemon, so while it is unreachable every path answers `503`,
including paths no plugin owns. The gateway reconnects on its own after the daemon restarts or
reloads; a refused connection is retried every 30 seconds at first, backing off to every five
minutes while the refusal lasts. A connection the daemon stops recognising while it is open,
because a policy change removed or revoked the gateway's identity, is closed by the gateway at
the first dispatch refused for that reason and dialed again the same way, so access the operator
restores is picked up at the next handshake. A standalone gateway bound to a public address
serves the daemon's plugin routes on that listener.

`zeroclaw gateway restart` first POSTs `/admin/shutdown` to the gateway address in the config it
runs with, so run it with the standalone gateway's `--config-dir` and `ZEROCLAW_SOCKET`. With the
daemon's config it would stop the daemon's own supervised gateway, which listens at that address.

On Windows the standalone gateway does not forward yet. Named pipes share one global namespace and
the gateway cannot yet verify which process serves the daemon's pipe, so it fails closed: every
`/plugin/{path}` answers `404` `webhook not found`, as it did before forwarding existed, and the
gateway logs once at startup (INFO, `error_key` `plugin_webhook_forwarding_disabled`) that
forwarding is disabled. The daemon's own supervised gateway serves plugin webhooks on Windows.

## Discovering the surface

Two endpoints answer the question "what can I do here?":

- `OPTIONS /api/config` returns the JSON Schema for the whole-config type.
  Static per build; clients should cache against the `ETag` header. Its current
  `Allow` header still lists legacy `PUT`, which the router does not register.
- `OPTIONS /api/config/prop?path=<dotted>` returns the schema fragment for a
  specific path with `Allow: GET, PUT, DELETE, OPTIONS`. Returns 404 if the
  path doesn't exist in the schema.

`OPTIONS` returns capabilities. `GET /api/config/prop` and `GET /api/config/list` return the user's current values. Forms in the dashboard issue `OPTIONS` once at load time to learn types and constraints, then `GET` to populate fields, then `PUT`/`PATCH` to write. A compatibility `GET /api/config` also returns a whole-config snapshot with secrets masked so older bundled dashboard pages do not fail against newer gateways. New clients should prefer the per-property surface because it carries field metadata and explicit secret handling.

CORS preflight requests (those carrying `Access-Control-Request-Method`) get
the standard preflight response and short-circuit before the schema body is
returned.

`GET /api/plugins` returns the authenticated, read-only package catalog used by
the dashboard. It materializes one row per package name from host-admitted
installed manifests and the already-cached registry, using the same unpinned
registry selection rule as `plugin install`. Installed and registry records
remain separate so clients can show both versions without guessing that an
upgrade exists. The endpoint performs no registry fetch and no mutation.

The route exists in every gateway build. When WASM plugin support is absent it
returns `wasm_plugins_available: false` and an empty package source rather than
a 404. `[plugins].enabled` is reported as configuration intent, not runtime
health. Stable `issues` codes distinguish source failures from a valid empty
catalog while detailed diagnostics remain in gateway logs. Registry download
URLs and the cached registry URL are never returned; an available record only
exposes inert `name@version` install identity.

Catalog discovery runs on a blocking worker because host admission reads and
verifies installed WASM payloads. Only one scan runs at a time; a concurrent
request receives `503 Service Unavailable` and may retry. The endpoint does not
cache admitted package state between requests.

## Runtime activity

`GET /api/config/activity` returns only `{"busy": boolean}` from the live
admission coordinator, including admission in progress. It is registered on
the configuration route group, so a scoped OIDC principal needs only the
`Config:Read` grant to use it. Configuration helpers can therefore probe idle
without presenting the shared pairing token.

`GET /api/sessions/running?activity_only=true` exposes the same typing with the
normal sessions endpoint's pairing authentication. Both projections skip
transcript reads and history reduction. The result is a point-in-time
observation, not an admission lock.

Omitting `activity_only`, or setting it to `false`, preserves the running-session
list response with its additional `busy` field.

## Per-property CRUD

| Method | Path | Purpose |
|---|---|---|
| `GET` | `/api/config` | Compatibility whole-config snapshot with secrets masked; new clients should prefer the per-property surface. |
| `PATCH` | `/api/config` | Apply a JSON Patch (RFC 6902) document atomically. |
| `OPTIONS` | `/api/config` | Whole-config JSON Schema (capabilities, not values). |
| `GET` | `/api/config/prop?path=...` | Read one field. Secrets return `{path, populated}` only. |
| `PUT` | `/api/config/prop` | Write one field. Body: `{path, value, comment?}`. Secrets respond with `{path, populated: true}` only. |
| `DELETE` | `/api/config/prop?path=...` | Reset one field to its default. Secrets respond with `{path, populated: false}`. |
| `OPTIONS` | `/api/config/prop?path=...` | Per-field schema fragment. |
| `GET` | `/api/config/list?prefix=...` | Enumerate every reachable path with type and category. Secret entries carry `{path, populated, is_secret: true}` and no value. |
| `GET` | `/api/config/drift` | Report reload differences. Use `?for_write=true` to inspect a PATCH conflict before startup fills in built-in approvals. |
| `POST` | `/api/config/init?section=...` | Instantiate `None` nested sections with defaults. Dynamic-map aliases are not created here; use `POST /api/config/map-key`. |
| `POST` | `/api/config/migrate` | Apply on-disk schema migration in place. Mirrors `zeroclaw config migrate`. |

A missing built-in approval on an existing default risk profile does not need a
reload if startup would recreate exactly the running list. The write guard still
compares the stored list. If that comparison fails (for example, the loader
cannot recover a malformed file), both `GET /api/config/drift?for_write=true`
and a PATCH without an explicit drift override return HTTP 409
`config_changed_externally`. The PATCH stops before applying any operations.
The normal reload view still returns an empty list on comparison failure.
Use `true` or `false` for `for_write`; an invalid boolean returns HTTP 400.

## Atomic batch writes: JSON Patch

`PATCH /api/config` accepts a JSON Patch document (RFC 6902). The supported
config operations are `add`, `replace`, `remove`, and `test`. ZeroClaw also
accepts a `comment` extension for config annotations. Config operations run
against an in-memory copy; once every operation has applied,
`Config::validate()` runs once on the result. If validation passes, the new
state is persisted and swapped in. If any operation or final validation fails,
on-disk and in-memory state are unchanged. Comment annotations are applied
after the save on a non-fatal, best-effort basis.

`move` and `copy` return `400 op_not_supported` because safe reference-graph
rewriting is not part of this surface. `test` against a `#[secret]` path is
rejected with `secret_test_forbidden`: a differential outcome would be the
only signal a client could read, and that would leak the value.

Path syntax: JSON Pointer (`/agents/researcher/model_provider`) or the
dotted form (`agents.researcher.model_provider`). Both are accepted; the
server normalises.

The CLI counterpart is `zeroclaw config patch <file-or-stdin>`, which applies
the same op set and returns the same structured response shape (`--json` for
scripts). The op set goes through the running daemon when the patch touches
the authorization sections (`[users]`, `[permission_profiles]`, `[oidc]`,
`security.trust_daemon_uid`) and the daemon can take every write in it, and
against the local Config otherwise. A patch bound for the daemon fails and
saves nothing if it has any `test` op, because the CLI would check the
`test` against the file, not the daemon's live configuration that the patch
writes. Its `--json` envelope may also carry a `daemon` member
saying whether the daemon applied the batch;
[Authentication & principals](../security/authentication.md#when-authorization-edits-take-effect)
lists the reason codes for a batch left pending reload.

## Secrets: write-only over HTTP

Per-property reads never expose secret fields (those marked `#[secret]` or
`#[derived_from_secret]` in the schema). Their responses carry
`{populated: bool}` only, with no value, length, masked stand-in, or hash. The
compatibility `GET /api/config` instead serializes the whole config after
applying `MaskSecrets`, so secret fields can appear there only as masked
placeholders. Neither config read surface returns the underlying secret value.

`PUT` and `PATCH` write the new secret value and respond with
`{populated: true}`; `DELETE` clears it and responds with
`{populated: false}`. There is no HTTP path to retrieve a secret by any means.

## Stable error codes

Errors return JSON with a stable `code` field plus a human-readable `message`.
Frontends and scripts match against the code; UI matches against the path.

| Code | Status | Meaning |
|---|---|---|
| `path_not_found` | 404 | The requested property does not exist in the schema. |
| `validation_failed` | 400 | The whole-config validator rejected the proposed state. |
| `dangling_reference` | 400 | A configured alias reference (e.g. `agents.<x>.model_provider`) names a missing target (e.g. `providers.models.<type>.<alias>`). |
| `value_type_mismatch` | 400 | The submitted JSON value cannot coerce into the target type. |
| `op_not_supported` | 400 | JSON Patch op is `move` / `copy` / unknown. |
| `secret_test_forbidden` | 400 | JSON Patch `test` op targeted a secret path. |
| `config_changed_externally` | 409 | The on-disk config differs from the running copy or could not be compared. |
| `reload_failed` | 500 | The save succeeded but daemon reload could not pick up the new state; on-disk reverted. |
| `internal_error` | 500 | Unclassified server-side failure. |

## Live exploration

Once a gateway is running, browse to `http://<gateway-host>:<port>/api/docs` for the Scalar API explorer. The raw specification is available at `/api/openapi.json` for other compatible viewers.

The explorer's authentication panel binds to the `bearerAuth` scheme declared
in the spec, paste your pairing-derived bearer token there before issuing
live calls. The CLI shortcut for the URL is `zeroclaw config docs`.

If the Scalar bundle can't load from the CDN (offline / air-gapped install),
the page degrades gracefully and points you at the raw spec at
`/api/openapi.json` so you can use any compatible viewer
(Insomnia, Postman, Swagger UI, etc.).

## Chat WebSocket: questions and messages

A client of `/ws/chat` can let the agent ask it questions and send it messages.
It opts in with the `ask_user` capability in the `connect` frame, which must be
the first frame on the socket:

```json
{ "type": "connect", "capabilities": ["ask_user"] }
```

With the capability, `ask_user` (with choices or free-form) and
`escalate_to_human` (with or without `wait_for_response`) work on the
conversation. Without it, the socket behaves as if these frames did not exist:
the tools fail there, and an `ask_response` frame is answered with
`UNKNOWN_MESSAGE_TYPE`. The `poll` tool is not supported on this socket either
way.

The gateway sends a question as `ask_request`. An empty `choices` list means a
free-form question. `timeout_secs` is how long the tool waits.

```json
{ "type": "ask_request", "request_id": "<uuid>", "question": "Deploy now?", "choices": ["Yes", "No"], "timeout_secs": 300 }
```

The client replies with either an answer or a dismissal:

```json
{ "type": "ask_response", "request_id": "<uuid>", "answer": "Yes" }
{ "type": "ask_response", "request_id": "<uuid>", "dismissed": true }
```

A response carries exactly one of `answer` or `dismissed: true`. An `answer`
must be a non-empty string, and for a question with choices it must equal one of
them. An invalid response gets an `error` frame with the code
`INVALID_ASK_RESPONSE` and the question stays pending. A response for an unknown
or expired `request_id` is ignored.

A message that needs no reply, such as an escalation sent without waiting,
arrives as `channel_message`:

```json
{ "type": "channel_message", "content": "..." }
```

`ask_request` and `channel_message` can arrive before the `tool_call` or `chunk`
frames that precede them in the turn. A question does not survive a reconnect:
closing the socket, or aborting the turn, fails the waiting tool at once.

A dashboard sign-in session that is not an administrator session chats through
the daemon core instead. The capability has no effect on that path.

## Chat WebSocket memory consolidation

For `/ws/chat` connections handled locally by the gateway, `memory.auto_save` controls automatic memory consolidation. When enabled, the gateway skips user messages shorter than 20 characters. For messages of 20 characters or more, it can summarise the completed turn in a daily note and record durable facts.

A test harness or measurement job can opt out of consolidation for one connection by setting `consolidate_memory=false`.

```text
/ws/chat?agent=<alias>&session_id=<id>&consolidate_memory=false
```

Omitting the parameter or setting it to `true` leaves `memory.auto_save` in control. The parameter does not affect explicit memory tool calls or scoped dashboard sessions that chat through the daemon core.

For a successful turn handled locally, the gateway includes `turn_id` in the `done` frame. If consolidation runs, match this value to the INFO event’s `trace_id`. The event and the frame can arrive in either order. Scoped dashboard sessions that chat through the daemon core receive neither this `turn_id` nor this consolidation record.

The `WS memory consolidation stored` and `WS memory consolidation failed` events include the session key and a report of completed writes. The report lists the daily note key (`daily_key`), new core keys (`core_keys`), keys of existing rows updated by a merge (`merged_keys`) and a count of skipped duplicates (`duplicates_skipped`). These fields omit memory contents. Failure events also include diagnostic error text.

## Event stream contract

`GET /api/events` is a raw Server-Sent Events stream of observable runtime
events. It is not a deduplicated one-row-per-turn lifecycle timeline.

Gateway handlers, webhook handling, cron/heartbeat work, and agent-loop
observers can all publish lifecycle-shaped events into the same broadcast path.
Clients should treat the stream as an append-only observation log. If a
dashboard wants a compact turn timeline, it should group or deduplicate by the
identifiers present on the event payload rather than assuming each
`agent_start`, `llm_request`, or `agent_end` frame appears only once.

`GET /api/events/history` replays the retained recent events from the same
buffer, oldest first. It is a reconnect window for subscribers, not a separate
canonical lifecycle store.
