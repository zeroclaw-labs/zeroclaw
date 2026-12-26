# Logs & observability

Every event ZeroClaw emits flows through one crate: `zeroclaw-log`. The crate owns the on-disk JSONL schema, the in-process broadcast stream the dashboard reads, the optional typed `Observer` bridge, the native OTLP log-export bridge, and the macros (`record!`, `scope!`, `spawn!`) that subsystems call.

This page covers what an operator needs: configuration, where the log lives,
the shape of the events, and how to query them.

## Desktop daemon capture

The Desktop supervisor captures daemon stdout and stderr into one bounded file: `<config-dir>/logs/zeroclaw-desktop-daemon.log`. `<config-dir>` follows canonical config resolution precedence: `ZEROCLAW_CONFIG_DIR`, then `ZEROCLAW_DATA_DIR`, then deprecated `ZEROCLAW_WORKSPACE`, then Homebrew/default resolution. The file is capped at 8 MiB; when output crosses the cap, the oldest bytes are compacted away and the newest tail is retained.

## Config (`[observability]`)

Defaults: `log_persistence = "rolling"`, `log_persistence_max_entries = 200`,
`log_tool_io = "redacted"`, `log_tool_io_truncate_bytes = 40960`,
`log_llm_request_payload = "off"`. A fresh
install keeps the newest 200 events in a rolling JSONL at
`~/.zeroclaw/data/state/runtime-trace.jsonl`, which holds up to 250 between
trims, and the dashboard's Logs page works without further configuration.

On a running supervised daemon, a published edit to
`observability.log_persistence_max_entries` takes effect when the rolling
writer next appends a row. If an edit is being published at that moment, the
row trims nothing and a later one applies the limit. The same 25% trim margin
applies. Lowering the limit can discard earlier rows, and raising it cannot
restore them. Changing the destination or switching persistence modes still
requires a reload. Until then the open log keeps the last limit read for it.

`log_persistence = "none"` disables persistence entirely but does not gate the broadcast stream used by dashboard SSE or native OTLP export. The optional typed `Observer` bridge is also independent of persistence, but it receives canonical log events only when explicitly bound; the current production bootstrap does not install that binding.

Persistence is not a transactional audit guarantee. Ordinary and metadata-only events go to the Observer bridge, native OTLP queue and live stream before the persistence queue. For captured tool I/O the writer first offers persistence and pins the destinations under the reload guard, then invokes the other sinks. A full queue makes the caller wait for the writer rather than lose the event. An event can still miss JSONL when the writer is stalled for 10 seconds or more, when its write fails, or when the process dies with events queued; the first two are counted and [recorded in the log](#events-that-were-not-written). Periodic sync covers the current active file; daily rotation before a new UTC day's first append and size rotation after a threshold-crossing append can rename the active file without first syncing it, so the cadence does not bound durability for a just-rotated archive. See [Logging architecture](../architecture/logging.md#delivery-surfaces-have-different-guarantees) for the separate delivery contracts.

### Tool executor events

For every tool, `log_tool_io = "off"` or a match in `log_tool_io_denylist` omits `input`, `output` and `error` from the shared executor's structured events. The tool name and call ID remain. In the default `redacted` mode, each credential-scrubbed field over `log_tool_io_truncate_bytes` (40,960 bytes by default) becomes a string excerpt with `<field>_truncated` and `<field>_original_bytes` attributes. Smaller fields keep their JSON types. `full` still scrubs credentials but does not truncate. A writer replacement between capture and admission, including while waiting for queue space, drops the prepared fields, even if the new policy is identical. This setting does not filter messages independently emitted by tool implementations or configure the separate `otel_tool_io` span attributes.

The optional Observer bridge projects these log records **after** the capture policy is applied. The executor also calls `Observer::record_event` directly: its `ToolCallStart` and `ToolCall` callbacks can still carry arguments even with `log_tool_io = "off"`. Do not rely on the log setting to suppress arguments at a direct Observer.

### Archive rotation (`log_persistence = "rotating"`)

`rotating` retains every event by rotating the active file rather than trimming it. The active file is renamed to a timestamped archive on a size, daily-boundary, or entry-count trigger. Old archives are pruned by count and age after each rotation.

| Key | Default | Effect |
| --- | --- | --- |
| `log_persistence_max_bytes` | `0` | Rotate once an append leaves the active file at or above this many bytes. `0` disables size rotation. |
| `log_persistence_rotate_daily` | `true` | Before the first event of a new UTC day, archive a file whose last write fell on an earlier day. |
| `log_persistence_max_entries_per_segment` | `0` | Rotate once the segment's non-empty line count reaches this cap. In steady state each archive holds exactly this many entries. When first enabled on an existing log, the file is archived whole (one over-cap transition); steady state resumes on the next rotation. `0` disables entry-count rotation. |
| `log_persistence_retention_max_files` | `7` | Keep at most this many archives; after a rotation the oldest beyond the cap are deleted. `0` keeps all. |
| `log_persistence_retention_max_age_days` | `0` | Delete archives older than this many days after a rotation. `0` disables age-based cleanup. |

Archives sit next to the active file and keep its extension, with a sortable
UTC stamp inserted before that extension. For example, `runtime-trace.jsonl`
rotates to `runtime-trace.0000000001-20260624-031500.jsonl`. The sequence
prefix (`0000000001`) is written at rotation time and determines reader-side
ordering. A best-effort sidecar preserves the high-water mark across restarts.
If that sidecar cannot be written, retention removes every numbered archive,
and the daemon then restarts, a sequence can be reused; an outstanding cursor
can consequently bind to newer history. Archives written before sequence
numbering existed keep their old shape (`runtime-trace.20260624-031500.jsonl`)
and sort before every numbered archive.

The dashboard and `GET /api/logs` now read the active file **and** all retained
archives as one logical event stream, merging them oldest-archive-first and
returning events newest-first. The API exposes a segment-aware cursor
(`next_segment_cursor`) alongside the existing byte-offset cursor
(`next_cursor_line_offset`); pass `?until_segment_cursor=` on subsequent
requests to paginate across segment boundaries. Old byte-offset cursors remain
valid and are interpreted as an offset into the active file.

Daily rotation keys off the UTC calendar, so its boundary may not line up with
local midnight in other time zones. These keys are ignored unless
`log_persistence = "rotating"`, and the `none`, `rolling`, and `full` modes are
unchanged.

### Native OTLP logs (`observability-otel`)

The opt-in `observability-otel` feature exports traces, metrics, and logs through
the official OpenTelemetry SDK. Logs use OTLP/HTTP with protobuf encoding and
are batch-posted to `<otel_endpoint>/v1/logs`; traces and metrics keep their
standard `/v1/traces` and `/v1/metrics` endpoints. The feature remains outside
default builds because of its larger SDK and HTTP-client footprint.

```toml
[observability]
backend = "otel"
otel_endpoint = "http://localhost:4318"
otel_service_name = "zeroclaw"

# Local/offline inspection remains available at the same time.
log_persistence = "rolling"

# Optional vendor or collector headers.
[observability.otel_headers]
Authorization = "Bearer <collector-token>"
```

Build with `--features observability-otel`. The endpoint can be an OpenTelemetry
Collector, Grafana Alloy, or any vendor endpoint that accepts OTLP logs over
HTTP/protobuf. Header values are secret config fields and never appear in the
exported records.

Each canonical `LogEvent` maps into the stable OpenTelemetry Logs Data Model:

| ZeroClaw field | OpenTelemetry destination |
| --- | --- |
| `@timestamp` | LogRecord `Timestamp`; export time becomes `ObservedTimestamp` |
| `severity_number`, `severity_text` | LogRecord normalized severity fields |
| `message` | LogRecord `Body` |
| configured service name + crate version | Resource `service.name`, `service.version` |
| valid 16-byte trace + 8-byte span identifiers | LogRecord `TraceId`, `SpanId` |
| `event.*` | ECS-compatible LogRecord attributes |
| `_file`, `_line` | `code.file.path`, `code.line.number` |
| model/provider/token fields | `gen_ai.*` semantic attributes |
| tool identity | `tool.name` |
| `zeroclaw.*` attribution | namespaced LogRecord attributes, including `zeroclaw.sop_run_id` |

Application correlation strings that are not valid OTel trace/span identifiers
remain searchable as `zeroclaw.trace_id` / `zeroclaw.span_id` attributes rather
than being coerced into invented trace context. Nested JSON values map to OTel
`AnyValue` maps and lists. Broadcast-only ephemeral attributes, including pairing
codes, are never presented to the exporter.

The exporter is additive. JSONL, dashboard SSE, `/api/logs`, CLI, and ZeroCode
keep their existing schema and continue working if the collector is unavailable.
Exporter replacement or shutdown force-flushes the SDK batch queue; runtime
emission itself only queues and does not perform network I/O on the caller.

### GenAI span attributes (`observability-otel`)

`llm.response` spans carry the OTel GenAI message-content attributes
`gen_ai.input.messages`, `gen_ai.output.messages`, and `gen_ai.system_instructions`
(JSON-string encoded), which populate the Input/Output/System panes in Langfuse/Tempo.

> **Privacy & cost.** Captured content is sanitized best-effort: inline image data is
> elided and known credential shapes (key=value, bearer, and `sk-`/`ghp_`/`xoxb-`-style
> prefixes) are redacted. This does NOT guarantee removal of all secrets or PII. Prefer
> an access-controlled trace backend if conversations may be sensitive. Capture cost is
> O(prompt size) **per agent-loop iteration** (the growing history is re-scanned each
> round), and full text grows per-span payload proportionally. On per-byte backends,
> apply exporter-side truncation rather than dropping the attributes.

### OTel Content Capture

OTel content capture is independent of log-based capture (`log_tool_io`, `log_llm_request_payload`). It controls what content is emitted as OpenTelemetry span attributes.

#### GenAI Content

Controls `gen_ai.system_instructions`, `gen_ai.input.messages`, and `gen_ai.output.messages` on OTel spans.

```toml
[observability]
otel_genai_content = "off"            # off | redacted | full
otel_genai_content_max_chars = 1000  # per-field truncation limit
```

- `off` (default): No content attributes, only metadata.
- `redacted`: Content is leak-scanned and truncated at `max_chars` per field.
- `full`: Content is leak-scanned but not truncated.

#### Tool I/O

Controls `gen_ai.tool.arguments`, `input.value`, `gen_ai.tool.result`, and `output.value` on OTel spans.

```toml
[observability]
otel_tool_io = "off"                  # off | redacted | full
otel_tool_io_max_chars = 1000        # per-field truncation limit
```

- `off` (default): No content attributes, only tool name + outcome.
- `redacted`: Content is leak-scanned and truncated at `max_chars` per field.
- `full`: Content is leak-scanned but not truncated.

#### Behavior Notes

- Setting `*_max_chars = 0` is equivalent to `off` for that policy.
- Content is always scrubbed (credential patterns + secret patterns) before truncation.
- Truncation preserves JSON structure for tool arguments (leaf strings truncated).
- Truncated fields get a `…[truncated {n} of {total} chars]` marker. The marker is metadata and does not count against `max_chars`: the kept content is exactly `max_chars` characters, with the marker appended on top.
- Default `off` is a privacy-first change from previous behavior (feature-gated but always-on when enabled).
- The content policy is bound to the observer/config instance, not to the process. There is no process-global OTel content policy: each `OtelObserver` derives an immutable content config from `ObservabilityConfig` at construction and consults it at the OTel export boundary. Multiple observers in the same process keep independent policies: a later observer cannot override or silence an earlier one's privacy setting (no last-writer-wins, no cross-observer drift).

### Turn-nested memory and RAG spans (`observability-otel`)

`memory.recall`, `memory.store`, and `rag.retrieve` spans nest under the
`gen_ai.agent.invoke` turn span whenever the operation runs inside an
attributed agent turn, so a full turn (memory recall, autosave store,
LLM calls, tool calls) renders as one trace in Langfuse/Tempo. The three
events carry the same `channel` / `agent_alias` / `turn_id` triple as LLM
and tool events, exposed as `zeroclaw.channel`, `gen_ai.agent.name`, and
`zeroclaw.turn_id` span attributes.

Memory operations outside a correlated turn keep producing root spans: the
gateway REST memory store, and the `process_message` hardware-RAG
retrieval, which runs before the turn bracket opens and therefore stays a
root span carrying the matching `zeroclaw.turn_id` attribute (full nesting
of that span is tracked in #8844). A `turn_id` that no longer matches a
live turn also degrades to a root span rather than guessing a parent.

### LLM request payload capture (`log_llm_request_payload`)

`log_llm_request_payload` controls whether the `llm_request` event records the
outbound prompt and conversation in addition to its `messages_count`. It is
**off by default** and is a privacy-sensitive surface: when enabled, ZeroClaw
persists the full system prompt plus the entire conversation history on every
turn.

| Value | What is captured |
| --- | --- |
| `off` (default) | No message content is recorded. The event still carries `messages_count` plus the always-on prefix fingerprints described below (`system_chars`, `tools_count`, and when present `system_sha256`, `tools_sha256`); they are digests, not content, but a trace reader can still test them for equality. |
| `redacted` | Full message history (role + content), credential-scanned with the same `scrub_credentials` pass used for `raw_response` and tool I/O, then truncated at `log_tool_io_truncate_bytes`. Truncation is flagged with `request_messages_truncated` and `request_messages_original_bytes`. |
| `full` | Same credential scrubbing as `redacted`, but untruncated (replay fidelity, mirroring `raw_response`). |

Every `llm_request` event also carries prefix fingerprints of the runtime's
request inputs, whatever the payload policy: `system_chars` and `tools_count`
are always present; `system_sha256` (the first 16 hex chars of a SHA-256 over
the contiguous leading `system` messages, serialized as a JSON array of their
contents, present only when the first message has the `system` role) and
`tools_sha256` (the same over the native tool specs serialized as a JSON
array, present only when tool specs are attached, so a reordered tool set
fingerprints differently). They describe what the runtime
handed the provider adapter, one row per logical request; provider-side
transforms (schema cleaning, cache-control placement, an OAuth system prefix,
system-message merging on compatible wires, a second leading system message
that the Anthropic adapter drops, retries inside the adapter) are outside the
hashed bytes. Read a change as a diagnostic hint, not a cache
verdict: a changed `system_sha256` means one of the leading system messages
changed, or one was inserted or removed, for example after an included
workspace file changed, a before-call hook edited or added one, or the tool
framing switched between native and text protocol;
a changed `tools_sha256` means the runtime tool-spec serialization changed,
which includes metadata fields the wire does not carry. In text-protocol mode
the tool instructions live inside the system text, so `tools_count` is 0 and
`tools_sha256` is absent while a tool-set change shows up under
`system_sha256`. Confirm an actual cache hit or miss from the provider's
reported cache usage. The fingerprints are counts and unsalted truncated
hashes, not content: they reveal whether an input changed and let a known
candidate text be tested for equality, but persist no message text. Anyone
who can read the trace can test a known candidate prompt or tool set for
equality, so treat trace files with the same access controls as the opt-in
payload capture that sits beside them.

Both `redacted` and `full` always run credential scrubbing; the only difference
between them is truncation. The capture reuses the existing
`log_tool_io_truncate_bytes` cap rather than introducing a second one. Set or
leave `log_llm_request_payload = "off"` to disable capture instantly, with no
redeploy.

## On-disk format

JSONL: one event per line, UTF-8, `0o600` permissions on Unix. The
hot path does no file I/O: `record_event` hands the serialized event
to a dedicated background thread (`zeroclaw-log-writer`) via a bounded
channel and returns, unless the channel is full (see
[Events that were not written](#events-that-were-not-written)). The worker calls `sync_all` on a
periodic cadence: every 100 writes or every 1 second of wall-clock
time, whichever fires first, plus a final `sync_all` when the channel
closes on normal shutdown. This trades per-event durability (the prior
synchronous behaviour) for bounded write latency: a process crash may
lose up to one sync interval of pending writes. If the worker falls
behind and the channel fills, `record_event` waits for room instead of
dropping the event. Workers are per-process singletons;
disabling and re-enabling persistence via `init_from_config` drops the
old worker (channel close triggers its final sync and thread exit) and
spawns a fresh one.

The worker is a detached thread, so events still in its queue when the
process ends would never be written. A process that exits normally
therefore first gives the worker up to 5 seconds to write what is
queued. If that time runs out, or a write has failed, it prints a
warning on stderr with the cause and exits anyway. The wait covers the
events that had reached the queue before it began. A command that
reports its errors as JSON on stderr leaves the warning out, to keep
that output one JSON document. A process that is killed loses what was
queued.

A daemon's exit also syncs the active file, within the same 5 seconds,
so that its last events survive the machine going down. Other commands
do not sync: what they wrote outlives the process, and a sync on every
exit would cost each command a disk flush. A segment that rotation
moved aside since its last sync is not covered by that sync. A daemon
or standalone gateway that restarts itself after an upgrade first
writes its backlog, as far as 5 more seconds allow, and then starts its
successor.

The 5 seconds come out of the time a supervisor allows a stopping
daemon: 10 seconds under the launchd service wrapper, 600 under the
generated systemd and OpenRC units, 15 under the Nix module. A daemon
whose own teardown uses up that time is killed before the wait ends.

Line shape mirrors `zeroclaw_log::event::LogEvent`. Top-level keys:

| Key | Type | Notes |
| --- | --- | --- |
| `id` | UUID v4 string | Persistent event id. |
| `@timestamp` | RFC 3339 + ms, UTC | Lexicographic-sortable; the reader sorts on this. |
| `severity_number` | u8 | OTel: 1 TRACE, 5 DEBUG, 9 INFO, 13 WARN, 17 ERROR. |
| `severity_text` | string | Bucket label for `severity_number`. |
| `event.category` | string | `agent`, `channel`, `cron`, `memory`, `tool`, `provider`, `session`, `system`, or `internal`. |
| `event.action` | string | Stable identifier (`llm_request`, `channel_message_inbound`, …). |
| `event.outcome` | string \| omitted | `success`, `failure`, `unknown` (omitted when `unknown`). |
| `service.name` | string | Constant `"zeroclaw"`. |
| `service.version` | string | Crate version of the running daemon. |
| `trace_id` | hex string \| omitted | Per-turn correlation. One agent turn = one trace_id. |
| `span_id` | hex string \| omitted | Sub-span within a turn. |
| `zeroclaw.*` | flat string map | Alias-bound attribution (see below). |
| `message` | string \| omitted | Human-readable line body. |
| `attributes` | object \| omitted | Free-form per-action payload. |
| `schema_version` | u8 | Currently `2`. v1 rows migrate in-place on startup. |

### Events that were not written

The writer queue holds 1,024 events. A caller that finds it full waits,
so a burst slows the callers down instead of thinning the log out. The
wait follows the writer's progress, not a clock: it lasts as long as
the writer keeps moving, with no upper limit. A writer on a slow disk
therefore slows everything that logs. Waiting callers are not served in
order of arrival.

If the writer takes nothing for 10 seconds, the disk is treated as
stalled. Callers stop waiting, so the daemon keeps running, and each
event that cannot be queued is counted. Waiting resumes as soon as the
writer takes an event again. The same rule covers a config reload that
does not finish while its 1,024-event buffer is full.

An event that does not reach the file for one of the reasons in the
table below is counted, and the writer adds a row for the count once it
can write again. On its own it adds at
most one per second; a flush and the writer's exit add one whenever a
count is pending:

```json
{
  "severity_text": "WARN",
  "event": { "category": "system", "action": "note", "outcome": "failure" },
  "message": "12 log event(s) were not written to the trace log",
  "attributes": {
    "events_lost": 12,
    "writer_stalled": 10,
    "write_failed": 2,
    "first_lost_at": "2026-12-10T16:20:11.412Z"
  }
}
```

| Attribute | Counts events that |
| --- | --- |
| `events_lost` | were not written, in total |
| `writer_stalled` | met a full queue while the writer was stalled |
| `reload_stalled` | met a full reload buffer while the reload was stalled |
| `write_failed` | the writer took but could not write to the file |
| `writer_stopped` | were offered after the writer thread had exited |
| `writer_diagnostics` | the writer thread recorded about its own work and could not hold until they were written |

A reason with a count of zero is left out. A count that cannot be
written stays pending and is reported later, by the next writer if a
reload replaces this one.

The absence of such a row does not prove the log is complete. A count
is only in memory until it is written: a writer thread that has stopped,
or a log file that stays unwritable, never reports it, and neither does
a process that is killed. Events the writer had accepted when its
thread died are not counted at all, nor is an event that could not be
serialized. Under `rolling`, the row ages out of the
window like any other. A row that was written but whose trim or
rotation failed is not counted as lost, and neither is one that reached
the file without the newline that ends it. The writer starts its next
row in that file on a new line. A second process that appends to the
same file first does not, and the two rows then share one line that
cannot be parsed.

### `zeroclaw.*` attribution

The Rust source of truth is `ATTRIBUTION_FIELDS` + `COMPOSITE_PREFIXES`
in `crates/zeroclaw-log/src/event.rs`. The `/api/logs` response carries
the canonical list as `attribution_keys`; fetch it instead of
hard-coding.

Plain fields (`ATTRIBUTION_FIELDS`) carry a single string each.
Composite prefixes get three keys: `<prefix>`, `<prefix>_type`,
`<prefix>_alias` (e.g. `channel = "discord.glados"`,
`channel_type = "discord"`, `channel_alias = "glados"`). Filters can
match either coarse or precise.

When a tracing call sets a composite-prefix field to a bare type (no
`.`), only the `_type` slot is populated, that way a
`tracing::*!(model_provider = name, …)` call inside a span that
already carries the full `<type>.<alias>` composite doesn't clobber it
on the leaf→root merge.

## Querying

The dashboard's Logs page is the primary surface. Underneath:

```
GET /api/logs
```

Top-level filters (query params): `since_ts`, `until_ts`, `until_line_offset`, `until_segment_cursor`, `action`, `category`, `outcome`, `severity_min`, `trace_id`, `q` (substring across `message` + `attributes`), `hide_internal` (drops `event.category = "internal"`), `limit`. The legacy `until_id` field remains available for timestamp/ID cursor compatibility.

Every other `?<key>=<value>` is treated as a per-attribution equality
filter, the gateway validates the key against `is_attribution_field`
and rejects unknowns with `400`. The response includes
`attribution_keys: string[]`, so callers don't have to guess.

Examples:

<div class="os-tabs-src">

#### sh

```sh
# All WARN+ events since the daemon started.
curl "$ZEROCLAW_GATEWAY/api/logs?severity_min=13"

# A specific agent's events:
curl "$ZEROCLAW_GATEWAY/api/logs?agent_alias=glados"

# Discord traffic for one bot:
curl "$ZEROCLAW_GATEWAY/api/logs?channel=discord.glados"

# A single agent turn:
curl "$ZEROCLAW_GATEWAY/api/logs?trace_id=<value-from-a-prior-event>"

# Every retained event attributed to one SOP run (across its step turns):
curl "$ZEROCLAW_GATEWAY/api/logs?sop_run_id=<run-id>"
```

</div>

Log pagination walks backward with a segment-aware cursor. While `at_end` is false:
1. Prefer `next_segment_cursor`, passed back unchanged as `until_segment_cursor`. Treat it as an **opaque token**: its internal shape depends on which segment the page ended in and may change between releases. Clients must round-trip the returned string verbatim rather than constructing or parsing one. This is the only cursor that can advance once the oldest event in a page is in a rotated archive.
2. Fall back to `next_cursor_line_offset` passed back as `until_line_offset` when the segment cursor is absent. This is a plain byte offset into the active file and resolves to `null` when the oldest event is in an archive.
3. The legacy `next_cursor: [timestamp, id] | null` response remains for compatibility; passing it back as `until_ts` + `until_id` is deprecated because the lexicographic ID tie-break can silently skip events with the same timestamp.

Restart from the newest page after changing filters. Treat `at_end: true` as the signal to stop requesting older pages for that walk.

`at_end` is scoped to the segments the daemon could actually read. When a retained segment cannot be opened, or stops decoding mid-file (for example invalid UTF-8), it is logged, the unread part is left out of the merged view, and the response sets `incomplete: true`. The page is still returned, but `at_end` then means "no older events among the segments that could be read" rather than "no older events exist". Present such a walk as partial rather than complete. The same applies to a single-event lookup: rather than reporting a miss as `not found`, the daemon says the event was not found *and* that part of the retained history was unreadable, so it may still exist. An unresolvable segment cursor follows the same rule: when the anchor it addresses could not be validated because its segment would not open or decode, the end-of-history page carries `incomplete: true` too. Older daemons omit the field; treat its absence as `false`.

`until_line_offset` is a position in the current active file. Archive rotation, startup migration, and a configured path change replace the bytes or active file it refers to; restart from the newest page after those boundaries.

`until_segment_cursor` is resilient across those boundaries, by different means depending on where the page ended:

- **A page ending in an archive** is addressed by the archive's own identity, which is fixed when the archive is written and never reassigned to different content. Subsequent rotations therefore cannot invalidate it. If retention has since deleted that archive, the reader reports the history as finished rather than silently resuming at an unrelated position.
- **A page ending in the active file** carries an anchor event id alongside the offset, because the active file's path is stable while its content is replaced on each rotation. On resume the reader checks that the event at the cursor boundary still matches the anchor; on a mismatch it searches the retained segments for that event and resumes from wherever it now lives, so pagination crosses a rotation without duplicating or skipping events. If the anchored event is gone entirely, the reader reports the history as finished.

A cursor issued by an older daemon, which named a segment by filename without an anchor, is still accepted. That form cannot say whether it means a rotated archive or the active file, so the reader tries the archives first, where a name is never reassigned, and falls back to the active file.

The log response includes `persistence_enabled: boolean`, which distinguishes
"no matching events" from a daemon where runtime-trace persistence is disabled.
The `/api/status` response includes `daemon_started_at: string` (RFC
3339), so a dashboard can default to "since daemon start" without an
extra round-trip.

## External log viewers

The JSONL schema is an OTel-logs + ECS hybrid: `@timestamp`,
`severity_number` + `severity_text`, `event.{category,action,outcome}`,
`service.{name,version}`, `attributes`, plus the `zeroclaw.*` vendor
namespace. Most log viewers ingest it with little or no transform.
Replace `<install>` with the absolute path to your install dir in the
examples below (typically `~/.zeroclaw` expanded).

### Grafana Loki

Promtail labels lift `agent_alias`, `channel`, and `severity_text` so
they're filterable in Grafana:

```yaml
scrape_configs:
  - job_name: zeroclaw
    static_configs:
      - targets: [localhost]
        labels:
          job: zeroclaw
          __path__: <install>/data/state/runtime-trace.jsonl
    pipeline_stages:
      - json:
          expressions:
            agent: zeroclaw.agent_alias
            channel: zeroclaw.channel
            level: severity_text
      - labels:
          agent:
          channel:
          level:
      - timestamp:
          source: '@timestamp'
          format: RFC3339
```

### OpenTelemetry Collector

With an `observability-otel` build, prefer the native OTLP receiver; no parsing
or field transform is needed:

```yaml
receivers:
  otlp:
    protocols:
      http:
        endpoint: 127.0.0.1:4318
```

Point `observability.otel_endpoint` at that listener. The existing `filelog`
receiver remains a useful fallback for default builds, backfilling retained
JSONL, or running a separate file shipper:

```yaml
receivers:
  filelog/zeroclaw:
    include: [<install>/data/state/runtime-trace.jsonl]
    operators:
      - type: json_parser
        timestamp:
          parse_from: attributes["@timestamp"]
          layout: '%Y-%m-%dT%H:%M:%S.%LZ'
        severity:
          parse_from: attributes.severity_number
```

### Kibana / Elastic

Ingest works as-is. Strict ECS pipelines expect `log.level` in place
of `severity_text`. A Filebeat ingest pipeline that renames
`severity_text` to `log.level` (and `severity_number` to
`log.syslog.severity.code`) covers the gap. `@timestamp` and
`event.{category,action,outcome}` are already in canonical positions.

### Vector / Fluent Bit

Both tail JSONL with a JSON parser stage; no schema transforms needed
before shipping to any backend.

## Terminal format

The daemon's stderr formatter prefixes every line with the closest
enclosing alias-bound identity:

- agent context → `[<agent_alias>]`
- channel-only context (channel listener, no agent yet) → `[<channel_composite>]` (e.g. `[discord.glados]`)
- otherwise → `[system]`

The span chain follows: `channel_listener{channel=discord.glados}: …`.
Span fields are visible inline.

## Schema migration

On startup, if `log_persistence` is enabled and the active file exists,
the writer scans the file for schema-1 rows, including rows after v2 or
malformed entries. If it finds legacy rows, it streams the file one line
at a time, converts those rows to schema-2, and atomically replaces the
active file. Malformed rows remain in the file and trigger a warning
during the rewrite. With no legacy rows, the file stays untouched.
See [Logging architecture](../architecture/logging.md#schema-migration-is-an-active-file-rewrite) for the detection and rewrite details.

A migration (or a `rolling` trim) cut short by a kill can leave its temp file
in the `.zeroclaw-log-staging` directory inside the log directory; a start (or
a config reload) removes it once it is at least 30 minutes old and no live
process holds it, as described in
[Logging architecture](../architecture/logging.md#orphaned-temp-files-are-swept-when-the-writer-starts).
Temp files that earlier versions left next to the log are not removed
automatically; the same page says how to remove them by hand.

If migration fails, the daemon logs a `warn` and continues writing v2
appends; the old v1 rows remain readable by tools that still
understand v1 but won't pass the v2 reader's deserializer.

## What is `internal`?

`event.category = "internal"` is the bucket for ops noise an operator
doesn't need on the dashboard by default: heartbeat ticks, idle
broadcasts, lossy sync retries, and the like. The dashboard's "Hide
internal" toggle (on by default) filters these.

Use it when you have a high-frequency event whose presence matters for
forensics but whose absence is the normal state. Don't use it as a
volume governor for genuine errors.

## Files of interest

- `crates/zeroclaw-log/src/event.rs`: the canonical `LogEvent` shape.
- `crates/zeroclaw-log/src/layer.rs`: the `tracing-subscriber` Layer
  that captures every `tracing::*` call and feeds the pipeline.
- `crates/zeroclaw-log/src/macro.rs`: `record!`, `scope!`, `spawn!`.
- `crates/zeroclaw-log/src/writer.rs`: append, rolling trim, and archive
  rotation.
- `crates/zeroclaw-log/src/reader.rs`: `/api/logs` reader.
- `crates/zeroclaw-log/src/config.rs`: `StoragePolicy`, `ToolIoPolicy`,
  `ResolvedPolicy`.
- `crates/zeroclaw-log/src/migrate.rs`: schema-1 → schema-2 streaming
  migration.
- `crates/zeroclaw-log/src/observer_bridge.rs`: typed `Observer`
  projection for Prometheus / OTel consumers.
- `crates/zeroclaw-log/src/export_bridge.rs`: nonblocking canonical-event
  bridge used by the native OTLP log exporter.
- `crates/zeroclaw-observability/src/observability/otel_logs.rs`: OTel Logs Data
  Model mapping and OTLP/HTTP protobuf exporter.
- `crates/zeroclaw-gateway/src/api_logs.rs`: the HTTP adapter.

Touch the source before you trust the prose on this page.
