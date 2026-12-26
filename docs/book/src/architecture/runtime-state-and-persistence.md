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
│   │   ├── sessions.db         # default chat/session backend
│   │   └── acp-sessions.db     # ACP protocol sessions
│   ├── cron/jobs.db            # scheduled job state
│   ├── sop/runs.db             # optional durable SOP run state
│   ├── control_plane.db        # task supervision records
│   ├── state/
│   │   ├── runtime-trace.jsonl # persisted logs
│   │   └── costs.jsonl         # cost ledger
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
| Config values | `zeroclaw-config::Config` loaded from `config.toml` | `<install>/config.toml` | daemon `LiveConfigAuthority` owns the published config/revision pair; its supervised gateway and RPC context share read-only `LiveConfigHandle` views | `/admin/reload` re-reads config and re-instantiates daemon subsystems. Supervised gateway and RPC config mutations admit through the same authority and process-wide writer mutex, retained across read-mutate-save-publication. Both publish the accepted authorization policy before success, separately from the config pair; see [Config lifecycle](./config-lifecycle.md#published-pair-and-writer-serialization) for publication order. Short config read guards never cross an `.await`. Direct file edits and disk-only CLI writes apply on the next load/reload; with `agent-runtime`, supported agent-alias CLI mutations and CLI authorization edits use the running daemon's RPC (see [When authorization edits take effect](../security/authentication.md#when-authorization-edits-take-effect)), while agent-targeting `config patch` refuses under daemon ownership | Resolve live policy from its canonical authority; other config-derived views must follow their documented rebuild boundary. |
| Config save durability | `save()` / `save_dirty()` atomic-write path in `zeroclaw-config` | `<install>/config.toml` plus retained `config.toml.bak` | same as config values | Writes go through a temp file, pre-replacement directory sync, atomic rename, then a post-replacement directory sync | `Ok(())` means the replacement is **visible**, not that rename durability is proven: a pre-replacement failure aborts with disk and live config unchanged, but a post-rename directory-sync failure still returns `Ok(())` with a warning logged and `config.toml.bak` retained. After a crash immediately following such a save, the directory entry may replay to the prior file; callers must not treat `Ok` as a stronger durability guarantee, and recovery can consult the retained `.bak`. |
| Encrypted secrets | Config secret fields plus `.secret_key` | `<install>/config.toml`, `<install>/.secret_key` | secret-store helpers in `zeroclaw-config` | Reload observes changed config; losing `.secret_key` makes encrypted config secrets unrecoverable | Never copy decrypted values into logs, docs, PR bodies, or runtime metadata. |
| Plugin durable state | Authenticated state envelopes keyed by the host-issued plugin instance identity and portable logical key | `data/plugin-state.db`, encrypted by `<install>/.secret_key` | runtime `PluginStateStore` injected through `PluginHostServices` | SQLite WAL and compare-and-swap revisions serialize writes; tool/channel service frames recheck effective grants | The DB exposes only keyed blind indexes and `enc2:` ciphertext. Back it up with `.secret_key`; a missing or replaced key fails closed. |
| Agent filesystem identity | Per-agent workspace files | `<install>/agents/<alias>/workspace/` | effective `SecurityPolicy` and agent prompt construction | Created lazily when the agent starts; workspace access is evaluated from config | This is the filesystem sandbox, not the config source of truth for providers/channels/tools. |
| Shared skill bundles | Configured skill bundle entries and resolved bundle dirs | `<install>/shared/skills/<bundle>/` by default | skill loading / prompt enrichment | Reload and new agent starts observe config and filesystem changes | Bundle aliases and directory resolution come from config; the files are the bundle content. |
| Conversation memory | `zeroclaw-memory` backend selected per agent | SQLite/Postgres/Qdrant/Markdown backend locations; SQLite shared store lives under `data/memory/` | `Arc<dyn Memory>` wrapped in agent-scoping adapters | Backend choice is locked once an agent has written data; same-backend cross-agent recall is opt-in | Memory rows are agent-scoped. Do not replace memory ownership with copied prompt/session caches. |
| Chat and channel sessions | `[channels].session_backend` plus `SessionBackend` | Default `data/sessions/sessions.db`; legacy/explicit JSONL uses `data/sessions/*.jsonl` | `zeroclaw-infra` backend handles are currently constructed independently by channels, gateway, RPC, and session tools | SQLite backend uses WAL and stores prompt attachments with the owning session; `SessionActorQueue` serializes active turns and fences deleted session incarnations; a gateway WebSocket retains a lifecycle lease and views the active turn. The SSE relay retains its lease while running. The SSE body of a streamed webhook turn that sent `continue_on_disconnect: true` with its `X-Session-Id` views the active turn. A client disconnect detaches and the turn can run to completion. An abort request to `POST /api/sessions/{id}/abort`, a newer turn on the same session, or deletion of the active session generation can cancel it, together with the agentic delegate children it started and the parallel children that run a tool loop (a parallel child making a plain model call ends with that call's own timeout; background delegate tasks outlive the turn and stop only through `cancel_task`); every other streamed webhook body owns its turn and a disconnect cancels, and the webhook keeps no transcript of a detached turn's text. After deletion, a stale socket cannot join a recreated session with the same ID and receives `SESSION_NOT_FOUND`. An idle-queue reaper reclaims unused lifecycle state. JSONL mutations share a process-local sessions-directory lock; persistent RPC Chat and gateway WebSocket admission claim the owning agent alias atomically before transcript restoration or live publication | Chat/Code sessions use the unified backend contract, with prompt attachments requiring SQLite. ACP protocol sessions use a separate store. Process-level backend ownership is not yet single-sourced. On those admission paths, the owning agent alias and any scoped creating principal are durable per-session metadata; an ownerless transcript with history is refused until `migrate session-ownership` runs. |
| Canvas frames | `CanvasStore` in `zeroclaw-tools` | `data/canvas/<sha256 of the canvas id>.json`, one file per canvas holding its current frame | One shared `CanvasStore` handle held by the gateway and the `canvas` tool | After a render or a clear the canvas's saved frame is brought in line with memory, one disk operation at a time and outside the store lock; each write is atomic and saves the frame the canvas displays when it runs, which an `eval` request never changes; a frame already on disk is not written again | The displayed frame survives a restart; the 50-frame history and `eval` requests stay in memory. At startup the most recently written files are restored, up to the canvas limit. Files are named by a digest because canvas ids are supplied by the model and by REST clients, and are owner-readable only. |
| ACP sessions | ACP protocol session store | `data/sessions/acp-sessions.db` | `AcpSessionStore` opened at daemon boot and in RPC context | WAL-backed SQLite store, separate from chat sessions | ACP `session/load` and `session/resume` operate on this protocol store, not the chat session backend. |
| Live RPC/TUI sessions | RPC `SessionStore` | none by itself | `crates/zeroclaw-runtime/src/rpc/session.rs` in-memory map | Process-local; session history persists only through the chat or ACP backend | Live session handles, uploads, cancel tokens, owners, and overrides are runtime state. |
| Cron jobs | Declarative config membership plus cron SQLite store | `data/cron/jobs.db` | `zeroclaw-runtime::cron` scheduler/store | Read paths do not create `jobs.db`; scheduler owns due/lock state | Declarative jobs are reconciled from config, while run metadata and locks live in the cron DB. |
| SOP runs | `SopEngine` plus `SopRunStore` | None by default; `data/sop/runs.db` when durable SQLite initialization succeeds | SOP engine active/finished run caches | The durable store owns admission claims and persisted revisions; the engine restores active and terminal state on startup | Store initialization failure logs a warning and falls back to memory. Memory-backed audit records are not the run-lifecycle source of truth. |
| Background task supervision | Durable task control plane | `data/control_plane.db` | observer/producer handles plus the daemon-only recovery owner and reaper | Owner PID plus process-start identity prevents recovery from reclaiming live work; heartbeat timeout applies only to producers that emit heartbeats | Background delegates require a task row and atomically settle status, output reference, and error there. A process-local supervisor retries failed terminal writes with capped backoff. Their originating agent alias scopes new-row result and cancellation access; terminal pre-route rows retain exact-ID read compatibility only. Subagent registration remains best-effort and leaves route absent. Background delegate rows record the launching tool-loop session key as principal and refresh a heartbeat while running, leaving only the parent field absent; subagent rows leave heartbeat, parent, and principal fields absent. Goal APIs exist, but end-to-end goal execution is not yet wired. |
| Background delegate output | Delegate output artifact | `<workspace>/delegate_results/<task-id>.json` | delegate tool cancellation registry and running future | Output files survive restart; live cancellation handles do not | Current artifacts contain task identity and output but no lifecycle status, error, or timestamps. Reads take lifecycle state from the task row; legacy status-bearing files are fallback-only when no row exists. |
| Runtime logs | `zeroclaw-log` event schema and subscriber layer | `data/state/runtime-trace.jsonl` when persistence is enabled | broadcast hook, JSONL writer, `/api/logs` reader, `Observer` bridge | Rolling/full/none persistence is config-controlled; dashboard SSE receives events even when JSONL is disabled | Logs are evidence and observability, not the source of user config or session state. |
| Cost ledger | `CostTracker` plus rate config | `data/state/costs.jsonl` | process-global `CostTracker` | Reload hot-swaps `CostConfig`; the tracker is constructed on demand if cost tracking becomes enabled | Existing records keep their recorded price; rate edits affect future requests after reload. |
| Gateway pairing tokens | `PairingGuard` from `gateway.paired_tokens` and `gateway.paired_token_users` | token hashes in config; a token bound to a roster user is stored only in `paired_token_users`, with its principal id | pairing guard | Reload reconstructs the guard from both fields; every pairing persist writes both in one save | Valid bearer tokens are config state, not `devices.db` rows. |
| Paired device metadata | Device registry rows keyed by token hash | `data/devices.db` | `DeviceRegistry` cache plus SQLite | Registry reconciles metadata against the canonical paired-token set | This DB makes paired devices visible/manageable; it does not invent valid tokens. |
| Health and component status | running subsystems report component state | none | gateway health/status state | Process-local; reset/rebuilt on daemon restart or reload | `/health`, `/api/health`, and `/api/status` are current observations, not durable configuration. |
| Queues, debouncers, watchdogs | `zeroclaw-infra` process utilities | none unless a caller stores results elsewhere | in-memory queues/debouncers/watchdogs | Process-local; used to serialize, coalesce, or detect stalls | Treat these as coordination state. Persist only the domain data they protect, not the queue itself. |

The supervised gateway's actor queue and cancellation registry are created once
per daemon generation and shared with RPC Chat deletion. Gateway restarts retain
that coordination; daemon reload replaces it. Gateway and RPC turn queues remain
distinct (depth eight and 32 respectively). Cross-surface deletion takes RPC
admission before gateway admission, then invalidates the gateway generation only
after an unambiguous durable Chat deletion commits. Standalone gateways construct
their own coordination and do not acquire a dependency on local RPC.

Each registered gateway cancellation entry retains the exact admitted queue
key and its generation. Deletion matches these bound values, not a normalized
version of the abort lookup key: dotted and underscored WebSocket session IDs
can identify distinct queues. HTTP/SSE registration retains its actual
normalized queue key while preserving the raw ID used by the abort endpoint.
The Rust `AppState::cancel_tokens` field is
`Arc<Mutex<GatewayCancellationRegistry>>`. Its map values are
`GatewayCancellationEntry`, with
`session_key`, `generation`, and `token` fields. Registration and deletion
helpers carry the admitted queue key and generation. This in-memory ownership
binding does not add a wire, configuration or stored-session field.

## Reload and restart

`POST /admin/reload` sends an in-process reload signal to the daemon. The outer
daemon loop re-reads config from disk and re-runs the daemon, creating fresh
gateway, channel, heartbeat, scheduler, MQTT, session, memory, and cost wiring
from the new config. The PID stays the same, but listeners briefly rebind.

A full process restart also rotates process-local state such as live RPC
sessions, health snapshots, actor queues, and any ephemeral tool-receipt key.
Durable stores survive restart according to the table above.

A session's run state (`idle`, `running`, `error`) is one of those durable
values, and a process that is killed mid-turn cannot clear it. The next
process to take ownership of the data directory therefore settles it at
startup, before it admits any turn: every session still marked `running` is
recorded as `error`, with its turn id and its messages kept. The turn is not
restarted. This happens once per process. A reload stays in the same process,
so it leaves the run state of turns still in progress alone, and merely
opening the session store never changes it. If the store cannot be written at
that moment, the attempt is logged and not repeated until the next process
start. Only the SQLite backend tracks run state, and its store is settled
whenever it exists, whichever backend is configured.

## Native event contract and storage foundations

`zeroclaw-api::session_events` defines the additive contract for the replacement
history store. Native storage, catalog, lifecycle, and migration implementations
now use this contract. Existing runtime entry points still use the message
backend described above until the coordinator and host wiring switch them
together. These foundations do not activate full-trace capture on their own.

The proposed canonical record is an immutable `SessionEvent` envelope with an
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
events, not an independently writable session identity. The catalog rebuilds this disposable read model from committed events and synchronizes it to the configured backend. It is not an independently writable session identity and does not replace the legacy entry points until the wiring layer is switched.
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
over the entire installation. The search port remains an explicit caller capability; it builds a temporary index over an authorized window and is not a second history store.

The coordinator below supplies recovery capabilities; live caller wiring and
final legacy-writer removal remain follow-up layers. Native capture and migration must
preserve current session isolation and erasure contracts and remain subject to
the #10526 plaintext-first amendment and Core boundary decisions tracked in
issue #12712. This contract alone does not establish crash recovery or enable replay.

## Session coordinator (entrance wiring pending)

`zeroclaw-kernel::session::SessionCoordinator` owns admission, per-stream
serialization, effect handles, and recovery decisions. It depends on the API
event port; physical SQLite/JSONL implementations remain in infra. Provider,
channel, and tool implementations are supplied through API capabilities rather
than linked into the coordinator. Its additional support dependencies provide
canonical logging, blocking-task scheduling, and tool-call parsing; the consumer
dependency contract continues to reject concrete implementation crates.
Existing runtime entrances are switched by
the dependent host/wiring layer, so these capabilities alone do not enable
native capture in every entrance.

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

## Native application composition (entrance switch pending)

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

This package is not selected by existing runtime entrances yet. Direct host
consumers must stop the installation's legacy writers before native upgrade;
they must not run the old and new writers concurrently against one data root.
The dependent entrance switch establishes that startup ownership boundary and
then removes the old normal-operation writers.

## Structured message contract (consumer transition pending)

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
the new fields or use the message constructors. Existing flat tool-carrier and
media-marker consumers still run in this layer; the dependent integration
replaces those consumers and removes their compatibility paths. These field
declarations alone do not enable full-trace persistence or native attachments.

## Native SQLite and JSONL implementations

`zeroclaw-infra::session_events::SqliteEventStore` implements the event port in
`<data-dir>/sessions/session-events.db`. The installation manifest selects one backend and generation under an installation lock. The existing runtime factory is still switched in a later wiring layer; native handles do not contain protocol-specific adapters or permissions. JSONL, catalog/index projections, installation ownership, and master-to-native migration share the same event contract.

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
The existing `CostTracker` is connected in the later consumer-switch layer.

These APIs must be invoked with exclusive ownership of the installation's
legacy writers. Existing runtime entry points have not yet adopted that
startup boundary in this layer, so selecting the old factory still follows
the legacy migration below. End-to-end recovery and native entrance behavior
are validated after the host/coordinator switch.

## Legacy session backend migration (until entrance switch)

Selecting the SQLite session backend imports legacy `data/sessions/*.jsonl` files when a backend handle is constructed. The importer moves each source to a private `.jsonl.importing` generation while holding the process-local JSONL mutation lock, writes the messages, metadata, and a source-bound import receipt in one SQLite transaction, then retains the source as `.jsonl.migrated` for rollback.

The receipt binds the source filename, session key, SHA-256 digest, and byte length. Before the receipt transaction begins, the importer syncs the staged source file and, on Unix, the live-to-staged directory rename. Migration transactions use full SQLite synchronization for the import commit, then restore the normal runtime setting. Archive handoff likewise syncs directory metadata on Unix before removing the staged source. Backend construction restores the process-local inactive state from durable receipts before scanning source files. As soon as an import receipt is committed, JSONL mutations for that sessions directory remain inactive even if archive handoff or a later file fails. The next construction can verify the staged source against that receipt and finish the handoff without inserting duplicate messages. Empty and whitespace-only JSONL files are retained as zero-message SQLite sessions; a non-empty source with no valid messages still fails closed.

Constructing the SQLite backend without importing a source does not deactivate JSONL mutations. An in-process reload can therefore switch back to JSONL when no durable import receipt exists.

A receipt-less source is not merged over existing SQLite messages or metadata for the same session key. If that pre-commit check fails, the staged source is restored to its live JSONL path. An incompatible receipt, staged source, or archive causes backend construction to return an error. Each process entry point currently decides independently whether that error stops the subsystem or disables persistence; process-level ownership and startup policy are separate from the migration contract.

### Session ownership adoption

For persistent RPC Chat and gateway WebSocket sessions, ownership is claimed atomically by `claim_session_agent_alias`, which reads and conditionally writes the owning agent alias under the backend's own lock before transcript restoration. An empty session with no owner is claimed by the first agent to ask for it; a different agent gets a conflict; and an ownerless session that already carries history is reported as `NeedsMigration` and refused by these admission paths instead of being silently adopted. A backend that cannot enforce the claim is refused for every caller on these paths, empty and non-empty sessions alike, so new sessions cannot proceed there on a backend that would lose the owner across a restart.

`zeroclaw migrate session-ownership` is the only path that adopts those sessions. It lists unowned non-empty sessions, requires `--agent-alias` and the `--claim` opt-in, checks that an explicitly named session exists before claiming it, refuses an alias that is not a configured agent, and refuses ownership-claim/adoption operations on a backend that does not implement the atomic claim instead of falling back to a non-atomic read-then-overwrite. The read-only `--list` mode remains available on such backends. If a session is deleted after that preflight or after bulk collection, a later claim can still create an empty ownership row; it does not restore a transcript. The creating principal is stamped on the persisted row separately from the agent alias, so a session keeps its owner across a daemon restart; a backend that cannot record that stamp fails the creation of a scoped creator rather than publishing a session that would resurface as nobody's.

## Backup and restore

For a normal single-instance install, back up the whole `<install>` directory.
At minimum, include:

- `config.toml`
- `.secret_key` if encrypted secrets are used
- `data/memory/`
- `data/sessions/`
- `data/cron/jobs.db` if cron jobs are configured through runtime surfaces
- `data/sop/runs.db` if durable SOP runs are enabled
- `data/control_plane.db` if supervised task history matters
- `data/state/costs.jsonl` if cost history matters
- `data/state/runtime-trace.jsonl` if logs are needed for incident review
- `data/devices.db` for paired-device metadata
- `data/plugin-state.db` together with `.secret_key` for plugin-owned durable state

Do not run two daemons against the same install root. Several stores use SQLite
with a single-writer model, and the process-local caches assume one daemon owns
the instance.

## Source pointers

- Config, install-root, and data-dir resolution: `crates/zeroclaw-config/src/schema.rs`
- Session backends: `crates/zeroclaw-infra/src/session_sqlite.rs`, `crates/zeroclaw-infra/src/session_store.rs`
- ACP session store: `crates/zeroclaw-infra/src/acp_session_store.rs`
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
