# Runtime state and persistence

ZeroClaw has one install root, but not one monolithic "workspace database".
Different state surfaces have different owners, reload behavior, and durability.
Use this map when a change adds state, moves state, caches config, touches reload,
or changes session/memory/log/cost behavior.

The single-source-of-truth rule still applies: if a fact already lives in one
surface, do not copy it into another stored field. Store new state only when this
table identifies the owning surface, or resolve it from the canonical owner at
use time.

## Install layout

For a normal install, `<install>` is the resolved config directory
(`~/.zeroclaw/` by default, Homebrew and explicit `--config-dir` installs can
move it). The current layout is:

```text
<install>/
├── config.toml                 # canonical user config
├── .secret_key                 # key for encrypted secrets
├── data/                       # instance-wide runtime data
│   ├── sessions/
│   │   ├── session-events.db  # native SQLite session events
│   │   ├── session-events-jsonl/ # native JSONL segments and manifest
│   │   ├── session-format.json # installation backend, generation and upgrade phase
│   │   └── *.backup           # archived legacy SQLite, JSONL and ACP sources
│   ├── cron/jobs.db            # scheduled job state
│   ├── sop/runs.db             # optional durable SOP run state
│   ├── control_plane.db        # task supervision records
│   ├── state/
│   │   └── runtime-trace.jsonl # persisted logs
│   ├── devices.db              # paired-device metadata
│   ├── plugin-state.db          # encrypted exact-instance plugin state
│   └── memory/                 # shared instance memory stores
├── shared/                     # shared resources, such as skill bundles
└── agents/<alias>/workspace/   # per-agent filesystem sandbox and identity
```

The legacy `<install>/workspace/` name is still accepted during migration, but
new runtime state should be described in terms of `<install>/data/`,
`<install>/shared/`, and per-agent workspaces.

## State map

| Surface | Canonical source | Durable path | In-memory owner | Reload / concurrency boundary | Notes |
| --- | --- | --- | --- | --- | --- |
| Config values | `zeroclaw-config::Config` loaded from `config.toml` | `<install>/config.toml` | daemon `LiveConfigAuthority` owns the published config/revision pair; its supervised gateway and RPC context share read-only `LiveConfigHandle` views | `/admin/reload` re-reads config and re-instantiates daemon subsystems. Supervised gateway and RPC config mutations admit through the same authority and process-wide writer mutex, retained across read-mutate-save-publication. Both publish the accepted authorization policy before success, separately from the config pair; see [Config lifecycle](./config-lifecycle.md#published-pair-and-writer-serialization) for publication order. Short config read guards never cross an `.await`. Direct file edits and disk-only CLI writes, including authorization sections, apply on the next load/reload; supported agent-alias CLI mutations use the daemon RPC with `agent-runtime`, while agent-targeting `config patch` refuses under daemon ownership | Resolve live policy from its canonical authority; other config-derived views must follow their documented rebuild boundary. |
| Config save durability | `save()` / `save_dirty()` atomic-write path in `zeroclaw-config` | `<install>/config.toml` plus retained `config.toml.bak` | same as config values | Writes go through a temp file, pre-replacement directory sync, atomic rename, then a post-replacement directory sync | `Ok(())` means the replacement is **visible**, not that rename durability is proven: a pre-replacement failure aborts with disk and live config unchanged, but a post-rename directory-sync failure still returns `Ok(())` with a warning logged and `config.toml.bak` retained. After a crash immediately following such a save, the directory entry may replay to the prior file; callers must not treat `Ok` as a stronger durability guarantee, and recovery can consult the retained `.bak`. |
| Encrypted secrets | Config secret fields plus `.secret_key` | `<install>/config.toml`, `<install>/.secret_key` | secret-store helpers in `zeroclaw-config` | Reload observes changed config; losing `.secret_key` makes encrypted config secrets unrecoverable | Never copy decrypted values into logs, docs, PR bodies, or runtime metadata. |
| Plugin durable state | Authenticated state envelopes keyed by the host-issued plugin instance identity and portable logical key | `data/plugin-state.db`, encrypted by `<install>/.secret_key` | runtime `PluginStateStore` injected through `PluginHostServices` | SQLite WAL and compare-and-swap revisions serialize writes; tool/channel service frames recheck effective grants | The DB exposes only keyed blind indexes and `enc2:` ciphertext. Back it up with `.secret_key`; a missing or replaced key fails closed. |
| Agent filesystem identity | Per-agent workspace files | `<install>/agents/<alias>/workspace/` | effective `SecurityPolicy` and agent prompt construction | Created lazily when the agent starts; workspace access is evaluated from config | This is the filesystem sandbox, not the config source of truth for providers/channels/tools. |
| Shared skill bundles | Configured skill bundle entries and resolved bundle dirs | `<install>/shared/skills/<bundle>/` by default | skill loading / prompt enrichment | Reload and new agent starts observe config and filesystem changes | Bundle aliases and directory resolution come from config; the files are the bundle content. |
| Conversation memory | `zeroclaw-memory` backend selected per agent | SQLite/Postgres/Lucid/Qdrant/Markdown backend locations; SQLite shared store lives under `data/memory/` | `Arc<dyn Memory>` wrapped in agent-scoping adapters | Backend choice is locked once an agent has written data; same-backend cross-agent recall is opt-in | Memory rows are agent-scoped. Do not replace memory ownership with copied prompt/session caches. |
| Native session history | Committed session events; installation manifest selects the backend | `data/sessions/session-events.db` or `data/sessions/session-events-jsonl/`; `session-format.json` fences upgrades and backend changes | kernel `SessionCoordinator`, injected through `NativeSessionHub` | Foreground execution lane, short stream commit gate, atomic backend append; current authority is resolved again at effect and read boundaries | Message/context/model-selection/search views derive from events. A disconnected viewer does not own or terminate execution. See [Append-only session events](./session-events.md). |
| Legacy transcripts | Upgrade sources, retained as backups after verification | Old SQLite, JSONL and ACP files are renamed with `.backup` | installation importer | The installation fence rejects old writers throughout upgrade and after Ready | No per-session locator or dual writing remains after migration. |
| ACP sessions | Standard session events and the same `Session` projection as RPC and CLI | Configured native session store; opaque session ID with `source` recording the creation protocol | `SessionRepository` and the shared native execution source | Execution metadata uses the coordinator commit lock; queries resolve the fixed event prefix | Ownership, workspace, plans, usage, lifecycle and context have no separate ACP database or metadata table. |
| Live RPC/TUI sessions | Runtime execution handles; durable model selection derives from native events | none for handles | `crates/zeroclaw-runtime/src/rpc/session.rs` in-memory map | Session incarnation guards stale work; uploads, cancel tokens and connected-client state are ephemeral | The live agent/provider box implements the committed selection; its map is not a second durable history owner. |
| Cron jobs | Declarative config membership plus cron SQLite store | `data/cron/jobs.db` | `zeroclaw-runtime::cron` scheduler/store | Read paths do not create `jobs.db`; scheduler owns due/lock state | Declarative jobs are reconciled from config, while run metadata and locks live in the cron DB. |
| SOP runs | `SopEngine` plus `SopRunStore` | None by default; `data/sop/runs.db` when durable SQLite initialization succeeds | SOP engine active/finished run caches | The durable store owns admission claims and persisted revisions; the engine restores active and terminal state on startup | Store initialization failure logs a warning and falls back to memory. Memory-backed audit records are not the run-lifecycle source of truth. |
| Background task supervision | Durable task control plane | `data/control_plane.db` | observer/producer handles plus the daemon-only recovery owner and reaper | Owner PID plus process-start identity prevents recovery from reclaiming live work; heartbeat timeout applies only to producers that emit heartbeats | Background delegates require a task row and atomically settle status, output reference, and error there. A process-local supervisor retries failed terminal writes with capped backoff. Their originating agent alias scopes new-row result and cancellation access; terminal pre-route rows retain exact-ID read compatibility only. Subagent registration remains best-effort and leaves route absent. Background delegate rows record the launching tool-loop session key as principal and refresh a heartbeat while running, leaving only the parent field absent; subagent rows leave heartbeat, parent, and principal fields absent. Goal APIs exist, but end-to-end goal execution is not yet wired. |
| Background delegate output | Delegate output artifact | `<workspace>/delegate_results/<task-id>.json` | delegate tool cancellation registry and running future | Output files survive restart; live cancellation handles do not | Current artifacts contain task identity and output but no lifecycle status, error, or timestamps. Reads take lifecycle state from the task row; legacy status-bearing files are fallback-only when no row exists. |
| Runtime logs | `zeroclaw-log` event schema and subscriber layer | `data/state/runtime-trace.jsonl` when persistence is enabled | broadcast hook, JSONL writer, `/api/logs` reader, `Observer` bridge | Rolling/full/none persistence is config-controlled; dashboard SSE receives events even when JSONL is disabled | Logs are evidence and observability, not the source of user config or session state. |
| Cost ledger | `CostTracker` plus rate config | selected session backend (`session-events.db` table or `session-events-jsonl/costs.jsonl`) | process-global `CostTracker` | Reload hot-swaps `CostConfig`; the tracker is constructed on demand if cost tracking becomes enabled | Existing records keep their recorded price; rate edits affect future requests after reload. |
| Gateway pairing tokens | `PairingGuard` from `gateway.paired_tokens` | token hashes in config | pairing guard | Reload reconstructs the guard from config | Valid bearer tokens are config state, not `devices.db` rows. |
| Cost ledger | `CostTracker` plus rate config | `data/state/costs.jsonl` | process-global `CostTracker` | Reload hot-swaps `CostConfig`; the tracker is constructed on demand if cost tracking becomes enabled | Existing records keep their recorded price; rate edits affect future requests after reload. |
| Gateway pairing tokens | `PairingGuard` from `gateway.paired_tokens` and `gateway.paired_token_users` | token hashes in config; a token bound to a roster user is stored only in `paired_token_users`, with its principal id | pairing guard | Reload reconstructs the guard from both fields; every pairing persist writes both in one save | Valid bearer tokens are config state, not `devices.db` rows. |
| Paired device metadata | Device registry rows keyed by token hash | `data/devices.db` | `DeviceRegistry` cache plus SQLite | Registry reconciles metadata against the canonical paired-token set | This DB makes paired devices visible/manageable; it does not invent valid tokens. |
| Health and component status | running subsystems report component state | none | gateway health/status state | Process-local; reset/rebuilt on daemon restart or reload | `/health`, `/api/health`, and `/api/status` are current observations, not durable configuration. |
| Queues, debouncers, watchdogs | `zeroclaw-infra` process utilities | none unless a caller stores results elsewhere | in-memory queues/debouncers/watchdogs | Process-local; used to serialize, coalesce, or detect stalls | Treat these as coordination state. Persist only the domain data they protect, not the queue itself. |

## Reload and restart

A gateway WebSocket is a viewer, not the owner of its active turn. Disconnecting
detaches the viewer; explicit session abort cancels the turn and its agentic
delegate children and parallel children running tool loops. A parallel child
making a plain model call ends with that call's own timeout. Background delegate
tasks outlive the turn and stop through `cancel_task`.

`POST /admin/reload` sends an in-process reload signal to the daemon. The outer
daemon loop re-reads config from disk and re-runs the daemon, creating fresh
gateway, channel, heartbeat, scheduler, MQTT, session, memory, and cost wiring
from the new config. The PID stays the same, but listeners briefly rebind.

A full process restart also rotates process-local state such as live RPC
sessions, health snapshots, actor queues, and any ephemeral tool-receipt key.
Durable stores survive restart according to the table above.

With session persistence enabled, committed events preserve turn state across
process loss in either backend. Before discovery or continuation, the native
host acquires exclusive execution ownership and the kernel settles abandoned
executions, including children. Live execution leases prevent another reader
from settling work that is still running. Recovery preserves interrupted or
unknown tool outcomes and never retries an uncertain effect. Accepted input
that is verified to have no effects can resume only after current routing and
authorization are resolved again. Recovery and storage failures propagate;
opening a repository handle alone does not settle executions. A gateway TTL
expiry releases the idle execution window; the next request for the same session
restores its persisted context. Disabling persistence retains the existing
in-memory behavior and cannot provide durable restart recovery.

## Native event contract and storage foundations

`zeroclaw-api::session_events` defines the contract used by native storage,
catalog, lifecycle, migration, and application execution. CLI, RPC/ACP, gateway,
and channel entry points use the shared native host and coordinator; legacy
storage readers are limited to installation migration.

The canonical record is an immutable `SessionEvent` envelope with an
event ID, stream-scoped sequence, branch/turn/invocation references, observed and
committed timestamps, actor attribution, and an outer `kind` tag. Typed bodies
cover content, provider attempts and reasoning, context transforms, tools,
approvals, model selection, child execution, interruption, and payload erasure.
Message and payload IDs reference their original records; neither content
hashes nor a hash chain define their identity. Batch commitments distinguish
idempotent retries and are not a tamper-detection policy.

Unknown event tags and future body codecs remain readable with their original
type and raw JSON fields. New writers accept only the body version they can
validate. Payload availability distinguishes present, erasure pending, and
redacted content without deleting event identity. Authentication observations
record attribution only: current principal authorization remains authoritative,
and persisted audit fields never grant access or retain tokens or claims.

The published UUID `SessionStreamId` and `EventCursor` wire shape remains
unchanged: zero is the empty prefix, one is the first event, and a cursor rejects
gaps, repeats, wraparound, or a different stream. A logical session can contain
separate root and child ordering domains; source protocols do not form IDs.

Shared historical validation lives beside the contract: `HistoryIndex` checks
lifecycle and reference coordinates, `PayloadIndex` checks codec reachability
and erasure, and frozen lineage selects an ancestor prefix for a branch. These
are disposable projections of committed facts, with transaction-local deltas
that publish only after a backend commit. They do not own live authorization,
scheduling, or another durable copy of session state. Both backend implementations
must use these same rules. Unknown codecs stay readable but cannot authorize
reference mutation or erasure. A previously observed tool start makes a turn
ineligible for automatic requeue, even if its final outcome is unavailable.

The shared read model is `catalog::Session`; `SessionDetail` adds a context
reference without another metadata owner. `SessionReducer` resolves the latest
metadata observations and derives running/message state. `HistoryProjection`
tracks turns, invocations, content supersession, and unknown-event coverage
over a contiguous prefix. A rejected page does not publish its partial state.
Neither projection executes tools or grants access from historical attribution.

`SessionIndexRecord` defines the disposable discovery row: session and stream
IDs, owner, creation source, title, timestamps, first-user message ID/preview,
cwd/Git information, provider/model, category/project, parent stream/agent,
owning agent, lifecycle state, head sequence, message count, and extension
metadata. Protocol source is metadata only. The record is a read model of
events, not an independently writable session identity. The catalog rebuilds
this read model from committed events and synchronizes it to the configured
backend. Ordinary discovery uses the index rather than replaying every history.
Backend-independent lifecycle and authorized-window search ports let callers
use this model without choosing concrete files or databases.

`zeroclaw-infra::session_events::search::FullTextSearch` implements the search
port over a caller-supplied message window. The caller must authorize and
resolve erased content before supplying that window. Each query builds a
temporary in-memory SQLite FTS5 index and returns matching positions in input
order. Queries use case-insensitive literal substring semantics, including a
scan for terms shorter than three characters. This adds no retained search
database or independent history writer. Building the index costs time and
memory proportional to the supplied window; it is not an incremental index
over the entire installation.

Native capture and migration preserve current session isolation and erasure
contracts, subject to the #10526 plaintext-first amendment and Core boundary
decisions tracked in issue #12712. The coordinator and host below supply
execution ownership and recovery; the storage contract alone does not enable
effect replay.

## Session coordinator

`zeroclaw-kernel::session::SessionCoordinator` owns admission, per-stream
serialization, effect handles, and recovery decisions. It depends on the API
event port; physical SQLite/JSONL implementations remain in infra. Provider,
channel, and tool implementations are supplied through API capabilities rather
than linked into the coordinator. Its additional support dependencies provide
canonical logging, blocking-task scheduling, and tool-call parsing; the consumer
dependency contract continues to reject concrete implementation crates.
Application entrances reach the coordinator through the shared native host and
API execution ports.

Current authorization is resolved at admission and dispatch. Long-lived handles
carry identity and resolver capabilities, not copied live configuration or
historical permission grants. Config revisions can be serialized as evidence,
but cannot be deserialized into a new live authority. Approval responses may
carry the exact captured reply event ID; it correlates the response and cannot
authorize an effect by itself. The kernel approval gate accepts terminal input
through a callback; terminal I/O and Fluent rendering remain in runtime.
The API owns the cooperative turn-cancellation marker, with its original runtime
path re-exported. It proves local cooperation, not remote effect cancellation.

The coordinator captures provider attempts and cancellations, tool preparation
and outcomes, approval decisions, delivery, child executions, model selection,
context transforms, erasure, and interruption through the shared event contract.
Committed history drives queries and recovery. A previously started tool or an
unknown effect outcome prevents automatic requeue; reading or reconstructing
history does not execute effects. Context maintenance freezes its source
projection before requesting a summary and commits the resulting projection
before it becomes the continuation context. The caller supplies model-request
execution through an API callback; retention and context policy stay in the
coordinator.

## Native application composition

`zeroclaw-session-host::NativeSessionHub` combines the API execution source,
kernel coordinator, and infra installation/catalog/store implementations.
Application entrances supply live authority; the host neither imports a concrete
protocol/provider implementation nor caches a permission decision. Its shared
owner slots and store pool retain execution resources, not another transcript
or writable session list. Backend selection resolves from the current config
and canonical installation manifest.

The host prepares the configured native installation before discovery or
execution, binds scoped ownership leases, and settles only executions whose
physical owner has disappeared. A live or escaped writer keeps its lease and
is not recovered by another reader. Backend changes require drained owners.
Common discovery and history use the catalog; creation source remains metadata,
independent of the logical session ID and stream-scoped cursor.

Application startup establishes installation ownership before migration and
execution. The host selects the configured backend and completes any legacy
import before serving discovery or history. Old transcript writers are removed
from normal operation; migration readers must not run concurrently with an old
binary writing the same data root.

## Structured message contract

`ChatMessage` keeps its literal text in `content`. Explicit fields hold the
observed `timestamp`, attachment references, assistant tool calls, tool-result
identity and outcome, and opaque `reasoning_content`. A tool result owns its text
and attachments once; its metadata refers to the call rather than duplicating
the body. `ConversationMessage::chat_messages()` and
`ChatMessage::into_conversation()` project those typed fields without parsing
JSON or media markers out of text. The message timestamp remains a number; a
provider adapter can render it at the request boundary.

Missing optional fields default to empty values, and serializing a plain message
still emits only `role` and `content`. Rust struct-literal callers must initialize
the new fields or use the message constructors. Internal consumers pass typed
tool, reasoning, and attachment fields. Provider and channel adapters perform
the final wire conversion; marker-looking text does not create media or tool
identity. Only legacy migration interprets the old media markers. Persisting
original attachment bytes for every ingress remains the separate #9488 scope.

## Native SQLite and JSONL implementations

`zeroclaw-infra::session_events::SqliteEventStore` implements the event port in
`<data-dir>/sessions/session-events.db`. The installation manifest selects one
backend and generation under an installation lock. Native handles do not contain
protocol-specific adapters or permissions. JSONL, catalog/index projections,
installation ownership, and master-to-native migration share the same event
contract.

The native database has three canonical tables: `session_events` stores ordered
envelopes, `event_payloads` stores codec-tagged bytes and erasure state, and
`session_append_receipts` stores idempotent commit ranges. Expression indexes
on outer event kind, branch, and turn support latest-event lookup. SQLite assigns
sequence/commit time and commits events, payload updates, and receipts in one
transaction under WAL with full synchronization. Shared historical validators
stage deltas before commit. Physical erasure clears payload bytes and checkpoints
the WAL; a pinned reader can make acknowledgement uncertain, so the caller must
retry the same receipt. Reopening resumes checkpoint cleanup from canonical state.

Readers use contiguous, stream-scoped pages with a bounded event count per page;
payload reads have no total byte limit. There is no content hash or hash chain.
Unknown event types retain raw envelope bytes. Opaque IDs use the same validation
when encoded and decoded, including IDs nested inside semantic bodies.

Fresh empty databases initialize schema version one. Nonempty unversioned native
databases and future versions are rejected without attempting an intermediate
format migration. Legacy master databases have separate paths and are not read
or modified by this implementation. Process-exit tests cover the boundaries
immediately before and after transaction commit; they do not simulate machine
power loss.

## Native installation, catalog, and migration

`SessionCatalog` resolves metadata and lifecycle from committed events. The
SQLite `session_index` table and JSONL index file are disposable discovery
projections; metadata changes append events before updating the projection.
Session IDs are independent of the creation protocol. Shared query and command
surfaces support renaming, ownership observations, and lifecycle changes.
`SessionRepository` exposes the same catalog to protocol consumers without
creating a second protocol database. Callers still authorize operations against
current policy; stored owner observations are not access grants.

`session-format.json` records the selected backend, installation generation, and
upgrade/switch/ready phase. An installation lock fences native mutations and
cutover. Scoped handles resolve the active format on use and reject obsolete
generations rather than recreate an archived store. Execution and temporary
session leases are local resources, not another persisted session identity.
Copies retain a frozen ancestor coordinate; temporary sessions remain hidden
and are removed after their owner exits. Session history stays canonical.

The native upgrade API imports master SQLite, JSONL, and ACP history into the
configured backend. It preserves available message times, metadata, tool
exchanges, retained context, and cost rows. Legacy media markers are interpreted
only in migration. It does not infer or strip timestamp-like text from legacy
bodies. Completed imports retain the old files as renamed backups; an
interrupted import resumes from committed receipts. There is no per-session
locator and no upgrade path between unpublished intermediate PR schemas.
Backend transfer preserves committed events, payload availability, receipts,
and lineage before publishing the new generation.

The raw cost ledger uses a table in native SQLite or a JSONL file in the native
backend directory. Installation migration owns transfer and backup ordering.
`CostTracker` writes through the native ledger port rather than owning a separate
history backend. Session usage events and the discovery index expose their
respective event and summary views; the raw ledger supports cost queries.

## Legacy session backend migration

Session startup upgrades the whole installation into the configured SQLite or
JSONL event format before opening execution. The installation manifest records
the backend, generation and upgrade phase; session identity comes from events.
All legacy SQLite, JSONL and ACP sessions are imported with resumable receipts,
then their source files are renamed with `.backup` before Ready is published.
Conflicting or unreadable sources fail closed. Opening a repository handle does
not independently create an ACP database or trigger an implicit migration.

Backend changes drain executors, transfer the verified event image, payloads,
receipts and erasure relationships, and reject stale writer generations.
Restoring an old transcript writer is not a rollback. See
[Append-only session events](./session-events.md) for recovery and cutover details.

## Backup and restore

For a normal single-instance install, back up the whole `<install>` directory.
At minimum, include:

- `config.toml`
- `.secret_key` if encrypted secrets are used
- `data/memory/`
- `data/sessions/` for session and cost history, manifest, and migration backups
- `data/cron/jobs.db` if cron jobs are configured through runtime surfaces
- `data/sop/runs.db` if durable SOP runs are enabled
- `data/control_plane.db` if supervised task history matters
- `data/state/runtime-trace.jsonl` if logs are needed for incident review
- `data/devices.db` for paired-device metadata
- `data/plugin-state.db` together with `.secret_key` for plugin-owned durable state

Do not run two daemons against the same install root. Several stores use SQLite
with a single-writer model, and the process-local caches assume one daemon owns
the instance.

## Source pointers

- Config, install-root, and data-dir resolution: `crates/zeroclaw-config/src/schema.rs`
- Native session stores: `crates/zeroclaw-infra/src/session_events.rs`, `crates/zeroclaw-infra/src/session_events/jsonl.rs`
- Read-only legacy SQLite/JSONL migration inputs: `crates/zeroclaw-infra/src/session_events/upgrade/readers.rs`
- Old-schema test fixtures (test builds only): `crates/zeroclaw-infra/src/session_events/upgrade/fixtures/`
- Standard session repository: `crates/zeroclaw-infra/src/session_repository.rs`
- Installation upgrades: `crates/zeroclaw-infra/src/session_events/upgrade.rs`
- RPC live sessions: `crates/zeroclaw-runtime/src/rpc/session.rs`
- Cron persistence: `crates/zeroclaw-runtime/src/cron/store.rs`
- SOP persistence: `crates/zeroclaw-runtime/src/sop/store/`
- Background task and goal supervision: `crates/zeroclaw-runtime/src/control_plane/`
- Background delegation results: `crates/zeroclaw-runtime/src/tools/delegate.rs`
- Logs: `crates/zeroclaw-log/`
- Cost ledger: `crates/zeroclaw-config/src/cost/tracker.rs`
- Pairing guard: `crates/zeroclaw-config/src/pairing.rs`
- Device registry: `crates/zeroclaw-gateway/src/api_pairing.rs`
- Plugin durable state: `crates/zeroclaw-runtime/src/plugin_state.rs`
- Reload endpoint: `crates/zeroclaw-gateway/src/lib.rs`
