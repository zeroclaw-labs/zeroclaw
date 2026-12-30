# Logging architecture

ZeroClaw has exactly one logging surface: the `zeroclaw_log::record!` macro. Every emission in the workspace, agent loop activity, channel I/O, cron runs, tool calls, memory ops, session lifecycle, errors, flows through it. The macro fires a `tracing` event that the installed subscriber feeds to two sibling layers: the stderr fmt layer (terminal output) and the `LogCaptureLayer`. The fmt layer prints colored, alias-prefixed lines on stderr (muted unless `--verbose`). The `LogCaptureLayer` materializes a structured `LogEvent` and fans it out, via `writer::record_event`, to:

1. The optional Observer bridge (`observer_bridge::forward`) for the subset of actions that map to typed Prometheus / OTel events, but only when a caller has installed a binding with `set_observer_bridge`. The current production bootstrap does not install one.
2. The optional native OTLP log exporter (`export_bridge` plus runtime `otel_logs`) when an `observability-otel` build runs with `backend = "otel"`.
3. The process-wide broadcast channel for live subscribers such as the dashboard's SSE stream.
4. The asynchronous JSONL writer for `<workspace>/state/runtime-trace.jsonl` (when `[observability] log_persistence` is `"rolling"`, `"full"`, or `"rotating"`).

Ordinary and metadata-only events are offered to the Observer, OTLP and broadcast before persistence. For shared tool-executor events carrying captured I/O, the writer admits the event and pins its destinations under the reload guard before invoking any sink callbacks. If the writer changed between capture and admission, only metadata is delivered, even for a replacement with the same policy. Verbose terminal formatting never exposes this gated payload. Those four destinations have different completeness and durability guarantees; sharing one `LogEvent` does not make them interchangeable.

## Read this first: attribution is not attrs

Every log event carries two completely separate channels of structured data. Confusing them is the single most common mistake at a call site, so internalize the split before anything else:

| | **Attribution** (`zeroclaw.*`) | **Attrs** (`attributes.*`) |
|---|---|---|
| **Answers** | *Who* did it and *under what context* | *What* specifically happened |
| **Examples** | `channel`, `agent_alias`, `model_provider`, `tool`, `session_key`, `cron_job_id` | `bytes_received`, `tokens_used`, `status_code`, error payloads |
| **Source** | **Spans.** Opened at entry points, walked by the layer. | **The call site.** `Event::with_attrs(json!({...}))`. |
| **Appears at the call site?** | **Never.** Not a `record!` argument. | Yes, that's the only place it can come from. |

The rule that falls out of this: **if a value identifies who or what scope an event belongs to, it comes from a span and must never appear at the call site.** Attribution flows in automatically from `attribution_span!` / `scope!` wrappers opened higher up the stack; the layer walks the span scope leaf→root when an event fires and merges every contribution into the event's `zeroclaw.*` block. The call site that fires `record!` names none of it.

Because attribution is the load-bearing half of this split and the half that trips people up, it comes first.

## Attribution: it all comes from spans

**Attribution is never a call-site argument.** Read that again. Channel composite, agent_alias, model_provider, tool, session_key, cron_job_id: none of these are ever typed into a `record!` call. They flow in through tracing spans opened at entry points and walked by the layer when an event fires. If you find yourself wanting to pass `agent_alias` or `tool` to `record!`, stop: the value is already in scope through a span, or it should be, and the fix is to open or fix the span, not to thread the value into the call site.

The mechanism, end to end:

1. A "thing" (channel, provider, agent, tool, cron job, memory backend, …) implements `Attributable` once, next to its struct.
2. Its entry point wraps work in `attribution_span!(self)`, which opens a tracing span carrying that thing's role and alias.
3. Every `record!` fired anywhere inside that span, directly or nested arbitrarily deep, inherits the attribution automatically.
4. When the event fires, the layer walks the span scope **leaf→root**, merges every `Attributable`'s contribution, and writes the merged `zeroclaw.*` block. The call site named none of it.

This is the whole point of the design: per-thing logging code is zero. You impl the trait once and wrap the entry point once; every emission underneath is attributed for free.

When inheriting attribution, a composite group belongs to the nearest span whose stored attribution contains any of its keys: `<prefix>`, `<prefix>_type`, or `<prefix>_alias`. Missing members of that group do not inherit from an outer span unless the inner group contains only `<prefix>_type` and the outer group has the same type. For example, an inner `scope!(channel: "telegram", ...)` retains an outer `channel = "telegram.outer"` and `channel_alias = "outer"`, while an inner `scope!(channel: "webhook", ...)` stays type-only under that outer Telegram span. An explicit inner composite such as `telegram.inner` keeps its own instance even when the outer type matches. Plain attribution fields and unrelated composite groups still inherit normally. Late field recording within one span continues to fill that span's missing fields.

### The `Attributable` trait

Lives in `crates/zeroclaw-api/src/attribution.rs` so every crate can implement it without depending on `zeroclaw-log`:

```rust
pub trait Attributable {
    fn role(&self) -> Role;
    fn alias(&self) -> &str;
}
```

Each "thing" in the workspace (a `TelegramChannel`, an `AnthropicModelProvider`, an `Agent`, a cron job, a tool, a memory backend, a peer group, a skill bundle, an MCP bundle, a session) impls `Attributable` once next to its struct.

### The `Role` taxonomy

Closed nested enum:

```rust
pub enum Role {
    Swarm,
    Agent,
    Channel(ChannelKind),       // Telegram, Discord, Slack, Matrix, Lark, ...
    Tool(ToolKind),             // Shell, HttpRequest, FetchUrl, ...
    Cron(CronKind),             // Interval, At, Cron, Once
    Provider(ProviderKind),     // Model, Tts, Transcription, Tunnel
    Memory(MemoryKind),         // Sqlite, Json, InMemory, Markdown, Qdrant, ...
    PeerGroup,
    Skill,
    Mcp,
    Sop,
    Session,
    System,
}
```

`ChannelKind`, `ToolKind`, `CronKind`, `MemoryKind`, and the four `ProviderKind` sub-enums (`ModelProviderKind`, `TtsProviderKind`, `TranscriptionProviderKind`, `TunnelProviderKind`) are all closed. The variant's snake_case form via `strum::IntoStaticStr` is the canonical `<type>` portion of the `<type>.<alias>` composite. Adding a new implementation: extend the relevant `Kind` enum, that's it.

### Opening a span, do this at every entry point

Wrap an entry-point's work with `attribution_span!(thing)`. The macro returns a `Span` carrying the thing's role and alias as structured fields. `.instrument(span)` the future (or `let _g = span.entered()` in sync code). **A spawned task that does not re-establish the span loses attribution**: every `tokio::spawn` body that emits must carry the same `attribution_span!` / `scope!` the parent used, or its emissions land un-attributed.

```rust
use zeroclaw_log::Instrument;

let span = zeroclaw_log::attribution_span!(self);  // self impls Attributable
async move {
    // every record! inside automatically carries the alias-bound fields
    record!(INFO, Event::new(module_path!(), Action::Start), "channel online");
    self.poll_loop().await
}.instrument(span).await
```

The layer walks the span scope leaf→root when an event fires, merges every `Attributable`'s contribution into the event's `zeroclaw.*` attribution block, and emits the composite (`channel = "telegram.clamps"`, `channel_type = "telegram"`, `channel_alias = "clamps"`) without the call site naming any of those keys.

### The `scope!` macro, non-role context

`attribution_span!` is for role-bearing `Attributable` things. For per-scope identifiers that aren't tied to one (sender id, message id, turn id, request id), use `scope!`:

```rust
zeroclaw_log::scope!(
    sender: msg.sender.as_str(),
    message_id: msg.id.as_str(),
    => async move { process_message(msg).await }
).await
```

SOP step execution uses the same mechanism with `sop_run_id`. Unlike a turn's
`trace_id`, this attribution is stable across every nested step turn in the run,
so the gateway, CLI, and TUI can all query one durable correlation key.

`scope!` straddles the attribution/attrs line deliberately: field keys that match the alias-bound `ATTRIBUTION_FIELDS` / `COMPOSITE_PREFIXES` (in `crates/zeroclaw-log/src/event.rs`) land in the typed `zeroclaw.*` attribution slot; everything else lands in the event `attributes` map for every descendant emission. Either way the value rides on every nested `record!` without being a call-site argument.

## The `record!` macro and its call-site contract

The `tracing` crate is `zeroclaw-log`'s implementation detail: the `record!` / `scope!` / `attribution_span!` macros expand to `zeroclaw_log::__private::tracing` so a call site never names a tracing type. The log-event macros themselves (`tracing::{trace,debug,info,warn,error}`, `log::*`, `std::dbg`, plus bare `anyhow::anyhow!`) are **hard-banned workspace-wide** as `disallowed-macros` in `clippy.toml`. With `-D warnings` in CI, any direct `tracing::info!` etc. **fails the build**, with a clippy message naming `::zeroclaw_log::record!` as the replacement. This is not a convention; it is enforced.

The only exemptions are the few files inside `crates/zeroclaw-log/` that bootstrap the pipeline and carry a local `#![allow(clippy::disallowed_macros)]`. A handful of crates (`zeroclaw-api`, `zeroclaw-spawn`, `zeroclaw-providers`, `zeroclaw-hardware`, `zeroclaw-log`) still list `tracing` / `tracing-subscriber` in `Cargo.toml`, but only for span and subscriber plumbing, not for emitting log macros. The dependency being present does not license calling the banned macros. (`tokio::spawn` is banned the same way via `disallowed-methods`; use `::zeroclaw_spawn::spawn!` so spawned tasks inherit the caller's attribution span.)

The macro is locked-shape: it takes a level, a single `Event` expression, and a message literal.

```rust
use zeroclaw_log::{record, Event, Action, EventCategory, EventOutcome};

record!(INFO, Event::new(module_path!(), Action::Start), "starting step");
record!(WARN, Event::new(module_path!(), Action::Fail).with_outcome(EventOutcome::Failure).with_attrs(serde_json::json!({"exit_code": 137})), "tool failed");
```

`module_path!()` is the canonical source of the event name: it's the Rust module path of the call site (e.g. `zeroclaw_channels::telegram`), so events are searchable, jump-to-source-able, and impossible to typo. The same convention is used at every `record!` site in the workspace.

The macro injects `file!()` and `line!()` automatically. The `LogCaptureLayer` attaches them to the event's `attributes` map as `_file` and `_line` so operators jump to source from a log viewer.

### Call-site contract

Every `record!` call is a single line of code that says **what happened**, not **who did it or under what context**.

- The single positional argument after the level is an `Event` expression.
- The next argument is a string literal for the human-readable message.
- That is everything. Channel, agent_alias, provider, tool, session_key, cron_job_id, model: none of those are call-site arguments. They flow in from spans (see [Attribution: it all comes from spans](#attribution-it-all-comes-from-spans)).

The shape is enforced by the `Event` struct: unknown fields are a compile error.

### When attrs are warranted

`Event::with_attrs(serde_json::json!({...}))` is for per-event measurements and ad-hoc data that exist nowhere in the surrounding scope. Concretely:

- Per-event measurements: `bytes_received`, `tokens_used`, `retry_count`, `status_code`, `queue_depth`.
- Error payloads when the error is the event itself: anyhow chain text, HTTP error body, parse-error details.
- External-system identifiers: a remote API's `request_id`, an upstream trace header.
- Derived state captured at this instant: in-flight count, retry-after seconds.

**Attrs are NOT for** anything that comes from the surrounding scope: channel composite, agent_alias, model_provider, tool, session_key, cron_job_id, sender, message_id, etc. Those belong in a wrapping `attribution_span!` or `scope!`.

The serde rule: pass the **raw value**, never `format!("{}", v)` or `format!("{:?}", v)`. `serde_json::json!` serializes strings as strings, numbers as numbers, `Vec<T>` as arrays, `Option<T>` as null-or-value. Wrap with `.to_string()` only when the type doesn't `impl Serialize` (e.g. `anyhow::Error`, `reqwest::Error`, `std::io::Error`, `Path::Display`, `StatusCode`).

### Placeholder rule

Rust string-literal placeholders like `"raw error body: {body}"` are forbidden inside `record!` messages. Rust 2021's implicit format-string capture does not flow through `record!`: every `{var}` becomes a literal substring with no substitution. The conversion rule:

```rust
// BAD — {body} is a literal, never interpolated
record!(WARN, Event::new(module_path!(), Action::Fail), "raw error body: {body}");

// GOOD — body in attrs, message is plain prose
record!(WARN, Event::new(module_path!(), Action::Fail).with_attrs(serde_json::json!({"body": body})), "raw error body");
```

## `Event`, `Action`, `EventOutcome`, `EventCategory`

All four are closed enums defined in `crates/zeroclaw-log/src/event.rs`. Adding a value is the only point of change: call sites do not invent strings.

- `Action`: closed verb set, snake-cased on disk via `strum::IntoStaticStr`: `Start`, `Complete`, `Fail`, `Cancel`, `Skip`, `Timeout`, `Retry`, `Inbound`, `Outbound`, `Send`, `Receive`, `Connect`, `Disconnect`, `Reconnect`, `Spawn`, `Kill`, `Tick`, `Trigger`, `Schedule`, `Approve`, `Reject`, `Defer`, `Read`, `Write`, `Delete`, `List`, `Query`, `Invoke`, `Dispatch`, `Resolve`, `Register`, `Unregister`, `Load`, `Save`, `Migrate`, `Validate`, `Note`.
- `EventOutcome`: `Success`, `Failure`, `Unknown`. `Unknown` is the default and is skipped on serialization (omitted from the on-disk `event.outcome`), so a row with no `outcome` key is implicitly `Unknown`.
- `EventCategory`: `Agent`, `Channel`, `Cron`, `Memory`, `Tool`, `Provider`, `Session`, `System`, `Internal`. Derived from the innermost role span unless overridden via `Event::with_category(...)`.

## Tool input/output propagation

The central tool executor (`crates/zeroclaw-kernel/src/agent/tool_execution.rs::execute_one_tool`) wraps ordinary `Tool::execute(args)` calls with invoke/complete/fail events. Each event's name is `module_path!()` (the executor's own module), not a hardcoded string; the `Action` and severity distinguish them:

1. Before running: `record!(DEBUG, Event::new(module_path!(), Action::Invoke).with_category(EventCategory::Tool).with_attrs(...))` with `tool`, `tool_call_id`, and policy-gated `input`.
2. Runs `execute(args).await`.
3. On success (`r.success`): `record!(DEBUG, ... Action::Complete)` with `Outcome::Success`, the duration, and `tool` / `tool_call_id` / `input` / `output` in attrs.
4. On tool-reported failure (`!r.success`): `record!(WARN, ... Action::Fail)` with `Outcome::Failure`, the duration, and `tool` / `tool_call_id` / `input` / `error` / `output` in attrs.
5. On `Err` from `execute`: `record!(ERROR, ... Action::Fail)` with `Outcome::Failure`, the duration, and the debug-formatted error in attrs.

In all four event shapes, `input`, `output` and `error` are optional payload fields governed by [the tool I/O capture policy](../ops/observability.md#tool-executor-events); the identifiers are metadata.

These events are emitted inside a `scope!`-style span (`target = "zeroclaw_log_internal_scope"`, field `tool = <name>`) opened around the call, so the `tool` field rides on every descendant emission too. Per-tool `Tool::execute` impls add zero logging code.

Session-prompt tools are a sensitive-I/O exception: their executor events retain
tool identity, call ID, outcome and duration, but omit arguments, output and
error text. The post-execution `tool_call_result` event, payload-bearing stream
cards and receipts are suppressed. This keeps attachment content out of
ordinary logs and captures; see
[Tool execution lifecycle](./tool-execution-lifecycle.md) for the provider,
explicit list-result and exact ephemeral approval-preview boundaries.

## `LogCaptureLayer` and the on-disk schema

The layer in `crates/zeroclaw-log/src/layer.rs` is a `tracing-subscriber` Layer that:

1. On span creation/record with target `"zeroclaw_log_internal_attribution"` (the target the `attribution_span!` macro opens with): parses the role + alias fields into a `ZeroclawAttribution` snapshot stored on the span's extensions.
2. On span creation/record with target `"zeroclaw_log_internal_scope"` (`scope!`-opened): parses ad-hoc kvps and stashes them similarly.
3. On event emission with target `"zeroclaw_log_event"` (the target the `record!` macro fires through): builds a `LogEvent` from the `zc_*` field set, walks the span scope leaf→root merging every attribution snapshot it finds, parses the `zc_attrs` JSON blob into the event `attributes`, attaches `_file`/`_line` from auto-captured source location, and hands the event to the writer. Ordinary events use `writer::record_event` and fan out in this order:
   - Observer bridge (`observer_bridge.rs`) for mapped Prometheus / OTel typed events when an Observer is bound.
   - Native structured-log bridge (`export_bridge.rs`) for every canonical event when an exporter is installed; the `observability-otel` runtime maps it to an SDK LogRecord and queues OTLP/HTTP protobuf export.
   - Broadcast hook (`broadcast.rs`) for current SSE/dashboard subscribers when a sender is installed.
   - JSONL persistence (`writer.rs`), offered last to the asynchronous writer queue only when `log_persistence` is enabled.

The on-disk JSON shape (`LogEvent` in `event.rs`):

```json
{
  "id": "<uuid>",
  "@timestamp": "2026-05-16T10:08:59.002Z",
  "severity_number": 9,
  "severity_text": "INFO",
  "event": { "category": "channel", "action": "inbound", "outcome": "success" },
  "service": { "name": "zeroclaw", "version": "0.9.1" },
  "trace_id": "<turn id>",
  "span_id": "<sub-span id>",
  "zeroclaw": {
    "channel": "telegram.clamps",
    "channel_type": "telegram",
    "channel_alias": "clamps",
    "agent_alias": "clamps",
    "model_provider": "anthropic.clamps",
    "model_provider_type": "anthropic",
    "model_provider_alias": "clamps",
    "model": "claude-sonnet-4-6"
  },
  "message": "inbound message",
  "attributes": { "sender": "...", "_file": "...", "_line": 42 },
  "schema_version": 2
}
```

`@timestamp` is `chrono::DateTime<Utc>` serialized as RFC 3339 with `Z`. The schema version is `2`; older `version: 1` rows are migrated in place at daemon startup by `migrate::migrate_legacy_jsonl_in_place`.

## Delivery surfaces have different guarantees

The writer delivers the same selected event to the configured sinks. For captured tool I/O, `writer::record_tool_event` rechecks the writer on each queue retry, offers persistence and pins the destinations before invoking callbacks outside the handoff lock. A reload while waiting discards the captured fields for every sink. Each destination has a separate contract:

| Destination | Owner | Contract and loss boundary |
|---|---|---|
| Optional typed Observer bridge | `observer_bridge.rs` | `forward` is a no-op until an Observer is explicitly bound, and the current production bootstrap does not bind one. When bound, it forwards synchronously but projects only actions recognized by `project`; the current mapping may omit actions or default fields. Treat it as a selective metrics/tracing projection, not a complete event ledger, and inspect `project` for the current field mapping. |
| Native OTLP logs | `export_bridge.rs` + `observability/otel_logs.rs` | Present only in an `observability-otel` build with `backend = "otel"`. Every canonical event is synchronously handed to the OpenTelemetry SDK's nonblocking batch queue, then exported as OTLP/HTTP protobuf. Queue/export failures do not block or disable JSONL/broadcast. Reconfiguration and Observer flush request a batch flush, but an abrupt process death can still lose queued records. Ephemeral broadcast attributes never reach this bridge. |
| Live broadcast | `broadcast.rs` and its consumer | Sends the structured event to current in-process subscribers. A subscriber only sees events emitted after it subscribes, bounded receivers can lag, and the gateway SSE adapter skips lagged frames. Broadcast-only ephemeral attributes may appear in an authenticated live frame but are excluded from persisted JSONL. This is a live notification path, not replayable evidence. |
| Persisted JSONL | `writer.rs` | Enqueues the serialized event without file I/O on the calling thread. When the bounded queue is full the caller waits for the writer to make room instead of dropping the event, for as long as the writer keeps moving, with no upper limit. If the writer does not move for 10 seconds, callers stop waiting until it does. An event that does not reach the file (a stalled writer, a stalled reload, a failed write, a writer thread that is gone) is counted, and the writer records the count in the log as a `system` warning row with `attributes.events_lost` once it can write again. The count is held in memory until then, so a process that ends first, or a file that stays unwritable, leaves no such row (see [Events that were not written](../ops/observability.md#events-that-were-not-written)). Periodic `sync_all` covers only the current active file. Daily rotation before a new UTC day's first append and size rotation after a threshold-crossing append can rename the active file without first syncing it, so the cadence does not bound durability for a just-rotated archive. Persistence mode then decides whether the active file is trimmed, retained indefinitely, or rotated. Load alone does not lose a row, but this is still operational history, not a transactional audit log: a process that dies can lose what was queued or not yet synced. |

Do not use Observer, OTLP, or SSE delivery to prove that every canonical event was retained. Conversely, do not assume a row absent from JSONL was never emitted: it may have reached OTLP or live broadcast, and the Observer bridge when bound, before persistence failed it. Such a row is counted in the next `events_lost` row when its loss is one the writer counts and the writer gets to write that row.

## Observer events share the same bus

Typed observer events (`agent_start`, `agent_end`, `llm_request`, `tool_call`, `tool_call_start`, `history_trimmed`, `error`) reach the same broadcast channel through a separate path: `zeroclaw_runtime::observability::broadcast`. Every observer built by `create_observer` tees into one process-wide broadcast hook, and an `EventBus` (the live sender plus a 500-frame history buffer) supplies that hook.

- **Under the daemon**, `daemon::run` creates the bus and installs its hook once, whether or not the gateway runs. RPC `logs/subscribe` therefore carries these frames with the gateway off. A supervised gateway reuses the daemon's bus and installs nothing, so each frame is delivered once and buffered once.
- **A standalone gateway** (`zeroclaw gateway start`) builds and installs its own bus.
- **History:** `GET /api/events/history` and RPC `events/history` (grant `Logs:Read`) replay the buffered observer frames, oldest first. Like live delivery, they never carry pairing credentials: frames with the ephemeral marker are withheld from history, and `logs/subscribe` withholds them from live delivery.

Log-layer frames sent directly on the channel are live-only; the history buffer holds observer frames only.

## RPC subscriptions are replayable and never end silently

RPC streams do not read the broadcast channel directly. A `SubscriptionHub` (`zeroclaw_runtime::rpc::subscription`) copies the bus into bounded rings, one per source, and every subscriber is just a cursor into a ring. Two sources exist today:

| Method | Ring | Notification |
|---|---|---|
| `logs/subscribe` | every bus frame | `logs/event` |
| `events/subscribe` | observer frames only | `events/event` |

- **Bounds:** each ring is capped at 2,048 frames and 4 MiB, and all rings share a 16 MiB process-wide budget. Over budget, the oldest frame across all rings is evicted.
- **Producers never wait for a subscriber;** a slow subscriber only falls behind.
- **Sequence numbers:** start at 1 per source. Every notification carries `subscription_id` and its `seq`. The subscribe result returns the newest `seq` and the hub's `epoch`.
- **Epochs:** every hub (every daemon start or reload) gets a new random `epoch`, and numbering restarts at 1, so a sequence number means nothing outside its epoch.
- **Resume:** `X/subscribe{since_seq, epoch}` replays the frames after `since_seq` that are still buffered, then continues live, but only when `epoch` matches.
  - With a different epoch, or none, the client gets `subscription/lagged` with `epoch_changed: true`, then every frame the new hub still buffers.
  - A `since_seq` ahead of the newest frame in the same epoch is refused with `INVALID_PARAMS`.
- **Gaps:** a gap is reported, never skipped. A cursor that points at frames that are gone (evicted by the caps or the budget, or overrun on the bus) receives `subscription/lagged{subscription_id, from_seq, resume_seq}` and continues at `resume_seq`. `from_seq` is never greater than `resume_seq`. A replay batch stops at a gap, so the cursor never jumps over a recorded loss.
- **Cancel:** `subscription/cancel{subscription_id}` (grant `Logs:Read`, the same as subscribing) ends one subscription on the calling connection. Closing the connection ends them all.
- **Authority:** these streams, `events/history`, and the persisted log read through `logs/query` and `logs/get` are unscoped-only. Their frames and records come from every principal's work (session messages, cron results, log lines, other principals' authorization denials), and many name no owner, so they cannot be filtered per principal. The caller needs `Logs:Read`, and it must be an administrator or the unauthenticated shared operator, the same principals that bypass session ownership. An authenticated non-admin principal is refused, even with the `*` agent selector: addressing every agent is not owning every user's sessions.
- **Recheck:** every delivery, whether a frame or a `lagged` notice, is rechecked against the caller's live credential. When the policy changes, the principal is resolved again, and demoting it or removing `Logs:Read` ends the stream.
- **Replay reach:** an administrator or the shared operator can replay frames from before it connected, up to the ring caps.
- **Pairing credentials** are dropped before they reach a ring, so neither stream can deliver or replay them.

## Reader cursors span the active file and retained archives

`GET /api/logs` and `logs/query` call `reader::query_log_page`, which owns segment
enumeration. What it merges depends on the installed storage policy: only
`rotating` owns archives, so only under `rotating` does the reader merge the
active file with retained archives into one logical event stream. Under
`rolling`, `full`, and `none` it reads the active file alone, even when
timestamped files from an earlier `rotating` configuration are still present
beside it; those are unmanaged and not part of the policy's logical stream.
Segments are scanned oldest-archive-first and the merged result is returned
newest-first, identical to the prior single-file semantics. The merge is
sequential and in-process; no event is re-serialized.

Segment order comes from a sequence number written into each archive name at
rotation time, not from file mtimes. Ordering by mtime would be an observation
made at enumeration time, and several rotations landing during one read can
leave it describing an order that no longer holds. Archives written before
sequence numbering existed carry no number; they are ordered by mtime and sort
before every numbered archive.

The primary pagination cursor is `next_segment_cursor`, an opaque string. Pass
it back verbatim as `until_segment_cursor` to resume; do not construct or parse
it. Its internal shape depends on which segment the page ended in, because the
three segment kinds have different stability properties:

- A **numbered archive** is addressed by the sequence number written into its
  name at rotation. A best-effort sidecar keeps numbers monotonic across normal
  restarts. If its write fails, retention removes all numbered archives, and
  the daemon restarts, a number can be reused and an outstanding cursor can
  bind to newer history.
- A **legacy archive**, written before sequence numbering existed, is addressed
  by filename. An archive name is never reassigned to different content, so this
  is stable in the same way.
- The **active file** is addressed by offset plus an anchor event id. Its path
  is stable but its content is replaced on each rotation, so the anchor is what
  lets the reader detect that a rotation happened and resume from the archive
  the anchored event now lives in.

The legacy byte-offset cursor `next_cursor_line_offset` / `until_line_offset`
remains valid and resolves against the active file only. It is `None` when the
oldest event on the current page is in an archive file. For multi-segment
deployments, use `next_segment_cursor` instead.

The offset is not a durable event identity or cross-file checkpoint. A segment
cursor becomes unresolvable when the segment it names has been pruned by
retention; the reader then reports the history as finished rather than resuming
at an unrelated position, so a paging client stops where it was instead of
silently jumping back to the newest events. A byte-offset cursor becomes stale
whenever the active file's bytes are replaced or its path changes:

- `rotating` renames the active file to an archive; the next append creates a new active file.
- schema migration rewrites the active file through a temporary file and atomic rename.
- a daemon config reload can install a new persistence path.

After one of those boundaries, restart pagination from the newest page. The legacy timestamp/ID cursor remains for compatibility but is deprecated under [#8012](https://github.com/zeroclaw-labs/zeroclaw/issues/8012) because lexicographic ID ordering can skip tied events.

Enumeration and reading are not atomic, so a rotation can land between them: the listing names the pre-rotation active file, the rename turns that file into an archive, and the scan reads the fresh replacement instead. The rotated-away events would then sit unlisted between two segments the page did read, unreachable forever because pagination only walks toward older history. The reader re-checks the archive set after the read and redoes the page when it moved. Checking afterwards rather than before is what closes the window, because a check before opening leaves room for a rotation between the check and the open. The same race exists inside enumeration itself: the archives are listed first and the active path is stat'd second, and a rotation landing between those steps hides the data from both halves, because the vacuum between the rename and the next append leaves the active path absent. So the re-check is skipped only for a page that stops short of a *listed* active file; archives are immutable, so such a scan cannot have raced anything, but a listing with no active file at all is verified like any other.

A segment that cannot be read is logged, left out of the merged view, and marked in the response with `incomplete: true` rather than failing the whole query, since one bad file should not cost the caller every other segment. `at_end` is then scoped to what could be read, and the flag is what tells the caller so; the daemon's own log reaches the operator, not the client that has to decide whether to keep paging. Single-event lookup carries the same distinction: a hit is authoritative however many segments were skipped, but a miss over a skipped segment is reported as unreadable-history rather than `not found`.

Archive discovery rejects symlinks. Matching the writer's filename shape is not path confinement, and following a link would let anyone who can write into the log directory point an archive-shaped name at any file the daemon can read. Validation and open are separate operations, so an actor who can replace entries in the log directory can still race a validated archive into a symlink before it is opened; deployments must keep the log directory trusted until the reader uses no-follow or descriptor-stable opens.

## Persistence policy owns rewrites and retention

`StoragePolicy` in `config.rs` controls only the JSONL destination. Observer, OTLP, and broadcast delivery remain independent of it.

| Policy | Active-file behavior | Retention owner |
|---|---|---|
| `none` | No new JSONL writes. | None. |
| `rolling` | After an append takes the file more than a quarter past `max_entries`, rewrite the newest `max_entries` entries to a temporary file and rename it over the active file. A trim that fails before the rename removes its temporary file and leaves the active file unchanged. | The writer keeps the newest `max_entries` entries, plus up to a quarter as many older ones between trims. It creates no archives and leaves archives from an earlier `rotating` configuration unmanaged. |
| `full` | Append without writer-managed trim or rotation. | The operator owns file growth and any external rotation. |
| `rotating` | Before a new UTC day's first append, or after an append reaches the byte or entry-count threshold, rename the active file to a timestamped archive. | After each successful rotation, the writer prunes matching archives by age and then count. Removal is best-effort and never fails the enclosing append. |

Age and count retention run only after rotation. They do not sweep continuously, do not apply to `full` or `rolling`, and do not delete arbitrary neighboring files: archive discovery accepts only names generated from the active path's archive shape. The only other deletions are inside the staging directory `.zeroclaw-log-staging` of the log directory: a failed trim or migration removing its own temp file, and the sweep of orphaned temp files that runs when the writer starts, described [below](#orphaned-temp-files-are-swept-when-the-writer-starts). Under `rotating`, the live `/api/logs` reader merges the active file with all retained archives; under the other policies it reads the active file alone. See [Reader cursors](#reader-cursors-span-the-active-file-and-retained-archives).

Only `rotating` lists the log directory to seed the archive sequence when the writer starts: it needs the highest archive number already on disk to keep that sequence increasing. The other policies create no archives, so the writer skips that listing for them. The writer's background sweep of orphaned temp files, described next, does not list the log directory: it opens only the staging directory, and it runs under every policy except `none`.

Both entry caps count undecodable rows as nonblank. Rolling trim copies the raw bytes of retained rows, so an undecodable row ages out with its neighbors while the configured window is enforced.

A rolling trim rewrites the whole retained window, so the writer does not run one per append. It lets the active file grow to `max_entries` plus a quarter, then cuts it back to exactly `max_entries`. A cap of 200 holds between 200 and 250 entries once it has filled; a cap under four has no slack and trims on every append past it. While one process writes the log, the newest `max_entries` entries are always on disk.

The active file is the source of truth for the entry count. The worker reads it on its first append, on the first append after each trim, and after a failed write, and counts its own appends in between. An entry that another process appends in that stretch is not in the worker's count, so the file can pass the threshold by that many entries until a worker next reads it. A writer with no trim of its own, such as a second process using `full` on the same path, can grow the file until this worker's own appends pass the threshold.

## Orphaned temp files are swept when the writer starts

The rolling trim and the schema migration each copy the log into a temp file and rename it over the active file. The temp file lives in a staging directory of its own, `.zeroclaw-log-staging`, inside the directory of the active log, and is named `<file name>.tmp.<pid>.<nanos>` (trim) or `<file name>.migrate.<pid>.<nanos>` (migration), where `<file name>` is the whole name of the active file, extension included. For long names, the writer instead uses `<sha256>.tmp-sha256.<pid>.<nanos>` or `<sha256>.migrate-sha256.<pid>.<nanos>`, where `<sha256>` is the hexadecimal SHA-256 digest of the whole basename. This bounds the filename and keeps it distinct from ordinary names. The directory is created the first time a trim or migration needs it and created with mode `0o700` on Unix; the writer never removes it.

A failure before the rename removes the temp file, but nothing runs when the process is killed, loses power, or panics in a build that aborts on panic, so the file stays on disk.

Each temp file is owned by lock, not by its name. The trim or migration takes an exclusive advisory lock on the file (`File::try_lock`) when it creates it and keeps it until the rename or the removal. The lock is mandatory on Windows, where it is released just before the rename so that the renamed log can be read by other handles; for that instant only the age of the file protects it.

Each time the writer starts under any policy except `none`, which includes a config reload that restarts it, a background thread named `zeroclaw-log-sweep` opens the staging directory, without following a link, and removes the leftovers. It never lists the log directory. It removes an entry only when all of these hold:

- The name exactly matches one of the trim or migration shapes above for the active file, including its digest form for long names. `<pid>` is ASCII digits that fit in a `u32` and `<nanos>` is ASCII digits that fit in an `i64`.
- It is a regular file. A symlink or a directory with such a name is left alone.
- The creation time in `<nanos>` is at least 30 minutes old, which spares a trim or migration that started more recently. A name stamped in the future, or with a time of `0`, is kept, because its age cannot be trusted.
- The file was last modified at least 30 minutes ago. This is read only for entries whose name already looks old. A file whose modification time was set back by hand, for instance with `touch -d` or `cp -p`, is judged by that time. A modification time in the future, or one that cannot be read, keeps the file.
- The sweep can take the same lock itself. A lock that is held means a live owner, however old the file looks: a trim that stays in its copy for hours, or a process stopped by a suspended machine, keeps its file. An error other than "held" while locking keeps the file and is counted as an error.
- The file it locked is still the one the name points at (same device and inode on Unix; same length and creation time on Windows, a weaker check) when it removes it, and the removal goes through the staging directory handle.

The ages are compared with the sweeping process's clock, so with the lock they only cover the instant between a producer creating its file and locking it, and on Windows the instant between releasing the lock and the rename. A sweep whose clock is 30 minutes or more ahead of the clock that stamped the file can, in those instants, remove a live temp file. That trim or migration then fails and the active log stays as it was.

The thread does not delay startup, pauses between batches of removals, and at most one sweep runs at a time, so a config reload during a sweep does not start another. A reload that points the log at a different directory while a sweep is running does not sweep the new directory until the next start. The sweep is one pass: a leftover that is still younger than 30 minutes when the sweep reaches it stays until a later start or reload, and nothing revisits it when it ages. Switching to `none` stops new sweeps from starting; it does not stop one that is already running. A log directory or staging directory that does not exist yet has nothing to sweep and is not an error. When the sweep finds anything it logs one `info` summary with the counts and the ages, taken from the names, of the oldest and newest leftover whose name stamp is usable; a very recent one means a trim or migration was cut short recently. Entries it could not process are counted and logged once as a `warn`. A directory that exists but cannot be opened or listed, or a staging path that is a link or a file, is logged as a `warn` too, and the sweep stops there.

If a temp file cannot be locked when it is created (a file system without lock support), the trim or migration goes on and the process logs one `warn` for the whole process, not one per trim: the file then has no owner the sweep can see, and only its age protects it.

### What the sweep does not cover

- **Leftovers of earlier versions.** Before the staging directory, the temp files sat next to the log as `<stem>.tmp.<pid>.<nanos>` and `<stem>.migrate.<pid>.<nanos>` (`<stem>` is the active file name without its last extension, so `runtime-trace.tmp.<pid>.<nanos>` for `runtime-trace.jsonl`). The sweep never lists the log directory, so it does not remove them. To clean them up, stop the zeroclaw process that writes that log first (a process of an older version may still own one), then delete the files of exactly that shape by hand.
- **Other names and other directories.** Temp files of other writers, names that differ in any way, and files outside the staging directory are not touched.
- **Anyone who can write in the log directory.** Such a process can already replace the log itself. The sweep does not defend against one that, between the sweep looking at an entry and opening it, puts a FIFO in its place (the open would then wait for a writer, which stalls that sweep and, since one runs at a time, every later one in this process; not reproduced, read from the code), or against a staging directory that already exists with another mode or owner (it is accepted if it is a real directory, not a link). Both are declared limits.
- **File systems whose locks differ.** Network file systems (NFS, SMB) have not been tested. The sweep opens the file read-only to lock it; the standard library documents the result of that as unspecified for some systems. Whether a lock there can look free to a sweep of the same process is not verified.
- **Windows.** The directory handle of the sweep is opened without delete access, which is what the sweep relies on to keep the staging directory from being renamed or replaced while it holds it, but the removal itself is by path rebuilt from that handle, not relative to it. The check that the file is still the same is weaker than on Unix.

The sweep does not run under `none`.

## Schema migration is an active-file rewrite

When persistence is enabled and the active path exists, `writer::init_from_config` runs `migrate::migrate_legacy_jsonl_in_place` before starting the disk worker. The migrator scans until it finds a row with string `timestamp` and `event_type` fields and no `@timestamp` field. A legacy row can appear after current, blank, or malformed rows. If the scan finds no legacy row, the file stays untouched.

The scan runs each time the writer is initialized, at process start and on a config reload, and reads to the end of a file that holds no legacy row, so it parses as few rows as it can. A row is parsed only if it contains the bytes `event_type` or `\u`: the legacy shape needs a top-level `event_type` key, and JSON can spell that key only with those literal bytes or with `\u` escapes. Every other row is skipped unparsed.

When it finds a legacy row, the migrator streams the active file through a temporary file and converts every recognized legacy row. It copies blank, current, and malformed rows as written and warns about malformed JSON during the rewrite. It adds a newline at the end if needed for the next append, syncs the temporary file, and atomically renames it over the active path.

Migration is best-effort. If it returns an error, initialization warns and continues, so later v2 appends can coexist with old rows that the v2 reader cannot deserialize. Migration applies only to the active file.

`LogEvent` is the schema source of truth. For each schema change, assess migration compatibility, active-file deserialization, HTTP and RPC serialization/consumers, and the architecture and operator documentation; update only the boundaries whose behavior or compatibility changes. The RPC log surfaces live in `crates/zeroclaw-runtime/src/rpc/types.rs` and `dispatch.rs`. A migration that replaces the active file invalidates byte-offset cursors, while an additive compatible change that does not rewrite existing bytes does not.

## `LogConfig` vs `ObservabilityConfig`

`zeroclaw-log` defines its own minimal `LogConfig` (in `crates/zeroclaw-log/src/config.rs`): `log_persistence`, `log_persistence_path`, `log_persistence_max_entries`, `log_persistence_max_bytes`, `log_persistence_rotate_daily`, `log_persistence_retention_max_files`, `log_persistence_retention_max_age_days`, `log_persistence_max_entries_per_segment`, `log_tool_io`, `log_tool_io_truncate_bytes`, `log_tool_io_denylist`. This breaks what would otherwise be a dep cycle: `zeroclaw-config::ObservabilityConfig` carries the full schema (with TOML deserialization and validation), and the runtime converts to `LogConfig` at startup and after daemon config reload via `crates/zeroclaw-observability/src/observability/runtime_trace.rs::to_log_config`. The supervised daemon also binds a read-only lookup to the installed rolling writer. After each complete append, the worker looks up the current `log_persistence_max_entries` once, for both the trim decision and the rewrite. It does not wait for a config publication: a row written while one is in progress trims nothing, and the next row that can read the config applies the limit. While the published storage mode, configured path or data directory differs from the installed writer's, that writer keeps the last limit it read for its own file. A writer without a lookup keeps its installed limit. Rotation, export and capture policies keep their existing reload behavior.

## Subscriber installation

The daemon installs the global subscriber via:

```rust
zeroclaw_log::install_global_subscriber(
    recording_filter.as_deref(),   // Option<&str> — the --log-level flag, if set
    &default_filter,               // &str — fallback filter when no flag and no RUST_LOG
    cli.verbose,                   // bool — gates the stderr fmt (terminal) layer
);
```

Two independent axes: the **recording floor** (what reaches `LogCaptureLayer`, resolved as flag → `RUST_LOG` → default) and **terminal display** (the stderr fmt layer, muted entirely unless `verbose` is true). That single call sets up the agent-alias-prefixed terminal formatter + the `LogCaptureLayer` over a `tracing-subscriber::Registry`. `src/main.rs` is the only place that calls it. Tests use `zeroclaw_log::try_install_capture_subscriber()` + `zeroclaw_log::subscribe_or_install()` to drain emitted events through the broadcast hook without any tracing types named in the test crate.

## When to extend the closed enums

- **New channel impl**: add a variant to `ChannelKind`. The snake_case form is the on-disk `channel_type` string. Add `#[strum(serialize = "...")]` only when the variant name doesn't snake-case to the desired value (e.g. `OpenAi` → `"openai"`).
- **New tool impl** (workspace built-in): add to `ToolKind`.
- **New cron schedule shape**: add to `CronKind`.
- **New model / TTS / transcription / tunnel provider**: add to the relevant `*ProviderKind` sub-enum under `ProviderKind`.
- **New memory backend**: add to `MemoryKind`.
- **New `Role` family altogether** (PeerGroup / Skill / Mcp gain sub-types): nest with its own `Kind` on the fly: the pattern is uniform.

Then add `impl Attributable for X` next to the new struct (`fn role() -> Role::Family(Kind::Variant)`, `fn alias() -> &str { &self.alias }`) and wrap its entry point with `attribution_span!(self)`. The layer picks up everything else automatically.

## Operator concerns

For configuration knobs (`log_persistence`, `log_tool_io`, OTel export) and query syntax, see [Logs & observability](../ops/observability.md).
