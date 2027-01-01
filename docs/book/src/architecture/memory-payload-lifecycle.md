# Memory and payload lifecycle

ZeroClaw carries several kinds of "remembered" information during a turn. They
do not all have the same owner, durability, privacy boundary, or review risk.

Use this page when a change touches memory, history, session persistence, tool
results, files, media attachments, summaries, context trimming, or prompt
assembly. The most important question is not "does the agent remember this?"
but "which surface owns this data, and how long does it live?"

## What owns what

| Surface | Owner | Durability | What reviewers should check |
| --- | --- | --- | --- |
| Long-term memory | `zeroclaw-memory` behind `Arc<dyn Memory>` | Backend-specific: SQLite/Postgres/Qdrant/shared stores, or per-agent Markdown files | Stores and recalls must stay agent-scoped. A tool result, log line, or session row is not long-term memory unless a memory write happened. |
| Relationship memory | `knowledge` tool and knowledge graph | Graph backend, when enabled | Capture is explicit. Enabling the graph does not automatically ingest conversations, files, or channel data. |
| Session history | `zeroclaw-infra` session backends, ACP store, and live RPC/session maps | Chat/ACP history can persist; live RPC handles are process-local | History preserves conversation continuity. It is not the canonical store for user preferences, config, or files. |
| Current prompt context | Agent loop prompt assembly | Ephemeral provider request | Recalled memory, hardware RAG, current input, system prompt, skills, and tool results may be sent to the provider. This does not make them durable. |
| History trimming | `agent::history` and `agent::history_trim` | Lossy change to the request/session history shape | Trimming must be visible, preserve tool-call/tool-result pairing, and avoid pretending old context is still available. |
| Tool result payloads | `ToolResult`, `ToolResultMessage`, and the tool dispatcher | Current turn and any persisted session history that records the turn | Bound size and provenance. Large outputs should be capped or summarized intentionally; nothing in a tool's output text is promoted to an attachment unless the tool declared it. Promotion is explicit: a producing tool declares a `RenderedMarker` attachment, which rides the tool-result carrier at a fixed position (`attachments` array native, `[Tool attachments: N]` count line plus marker lines in prompt mode) and is never recovered by scanning the result text. The runtime infers no attachments from tool text, so a bare image path in any tool's output stays text. |
| Files and workspaces | Per-agent workspace security policy | Files persist according to the filesystem, not memory | File contents are not memory just because a tool read them. Writes belong in the agent workspace unless policy explicitly allows more. |
| Media attachments | Channel/gateway media pipeline and `MediaAttachment` | Inbound payload by default; persistence depends on the receiving path | Raw bytes should stay bounded and path-validated. Store summaries or references deliberately rather than silently copying media into memory. |
| Logs and observer events | `zeroclaw-log`, `ObserverEvent`, runtime trace | Optional runtime trace and live observers | Logs are evidence and diagnostics, not source-of-truth memory. Scrub or bound user/tool payloads before logging. |
| Cost and usage records | Cost tracker and provider usage events | Cost ledger when enabled | Usage records describe model calls. They should not carry prompt bodies, tool outputs, or memory contents. |

This table complements [Runtime state and persistence](./runtime-state-and-persistence.md).
That page says where state lives; this page says how user-facing payloads move
through memory, history, tools, files, media, and provider requests.

## Long-term memory

An agent receives its memory handle from the memory factory. Shared backends and
Markdown storage have different concrete layouts, but the review rule is the
same: memory access must stay bound to the agent identity and configured peer
allowlist described in [Runtime internals](../agents/internals.md).

There are two normal ways information becomes durable memory:

- the agent calls a memory tool such as `memory_store`;
- runtime code explicitly stores a memory entry, such as the configured
  conversation autosave path.

Do not treat prompt context, tool output, files, or logs as durable memory by
default. A PR that makes one of those surfaces persistent must name the memory
category, session scope, agent scope, retention behavior, and operator-visible
control.

## Consolidation extraction

Memory consolidation validates a complete extraction before decoding or storing
its fields. The canonical contract is
`crates/zeroclaw-memory/src/consolidation.schema.json`, using JSON Schema Draft
2020-12. It also supplies the internal extraction tool's schema.

The result requires a nonblank `history_entry` and a nullable `memory_update`.
Optional `facts`, `trend`, and `kind` keep their existing defaults. Facts contain
at most five nonblank strings. Kind is `preference`, `fact`, `decision`,
`entity`, or null, and must be absent or null when the update is null. Unknown
fields, invalid types, blank required values, excess facts, and strings over
these limits reject the complete extraction:

| String field | Maximum Unicode characters |
| --- | ---: |
| `history_entry` | 2,000 |
| `memory_update` | 4,000 |
| Each `facts` item | 1,000 |
| `trend` | 2,000 |
| `kind` | 10 |

Consolidation selects one [provider extraction mode](../providers/configuration.md#consolidation-tool-forcing)
and shares one allowance of two client generation submissions across initial
extraction, one schema repair, adapter recovery, transport retries, and failover.
Retries retain their configured order within that allowance. If recovery uses
both submissions, invalid output falls back to history without another repair.
The allowance caps client submissions, not work performed internally by a remote
provider or gateway.
Repair feedback contains at most eight schema keyword/path pairs within 256
bytes. It includes neither candidate values nor unknown field names, and the
failed response is not copied into the repair conversation.

Native output must contain exactly one extraction call. Prompt output may
contain one named tool envelope or one plain, fenced, or prefixed JSON object.
Duplicate keys in raw JSON strings, multiple candidates, and partial JSON fail
extraction. Native adapters may normalize object-valued tool arguments before
consolidation receives them, so raw native duplicate keys cannot be detected
here. Candidate
JSON is capped at 256 KiB, including room for escaped Unicode at every field
limit. The
internal tool is never executed. Provider failure, missing output, or failed
repair uses the existing UTF-8-safe, history-only raw-turn fallback. No partial
memory update, fact, or trend is stored. After saving fallback history, provider
failures return to the caller with a fixed error summary and the original cause
retained. Channel and gateway callers handle these failures in background tasks
outside response delivery. Missing or invalid output still returns success
after fallback. Existing storage, policy, retention,
deduplication, conflict resolution, and typed-memory controls still apply.

Providers that cannot enforce the allowance decline extraction before submitting
generation requests. CLI adapters and the directly constructed native Ollama
adapter use the history-only fallback and return a fixed-context error.
Configured Ollama and GLM routes use Compatible and support bounded extraction.

There is no persisted migration. Reverting the extraction change restores the
previous prompt-and-parse behavior without rewriting stored memories.

## Prompt context and recall

At turn start, the runtime can recall relevant memories and inject a bounded
`[Memory context]` block into the user-visible prompt context. Related entry
points do not all apply identical filters. The channel/interactive loop filters
generated autosave noise, stale `<tool_result>` blocks, and Conversation entries
when the turn has no safe session scope or is not user-initiated. Generic memory
loading filters autosave noise and relevance, but does not by itself enforce
that channel-loop Conversation exclusion.

Maximal marginal relevance (MMR) reranking breaks ties in favor of the
earlier candidate in relevance order. With `mmr_lambda = 1.0`, a scoreless
recall keeps the backend's order, so a newest-first list stays newest first
when the result is limited.

With `rerank_enabled = true` and `rerank_strategy = "external"`, one more
party sees memory: the endpoint in `[memory.external_rerank]` receives the
recall query and the text of the candidate memories, after the scope,
eligibility, content-scan and relevance-floor checks and before the final
selection. It returns only scores. Without `min_score`, if it times out,
errors or answers in an unexpected shape, the block is the one the `none`
strategy renders. With `min_score` set, only candidates it scored at or above
the floor are injected, so a failed call injects no memories. Either way, a
warning records the reason and the candidate count without any memory text.
Point it at a service you would also trust with the memories themselves, such
as a local llama.cpp server started with `--reranking`.

The endpoint goes through the shared network guard. A cloud metadata or
link-local address is refused when the config is loaded and again on every
call. A private, loopback or local host (`127.0.0.1`, `192.168.x.x`,
`localhost`, a `.local` name) needs `allow_private_endpoint = true`. Each call
resolves the host once, checks every address it returns, and sends only to
those addresses, without a proxy and without following redirects. An address
under one of the deployment's `security.nat64_prefixes` is also judged by the
IPv4 destination it translates to, so a translated metadata or private address
is refused like a direct one; if that list does not parse, every call is
refused.

For a hosted service that needs a key, set `api_key`; it is stored as a secret
and sent as `Authorization: Bearer <key>`. The key is sent over `https`, or over
plain `http` only when every address of the endpoint is loopback, so a reranker
elsewhere on your network needs `https` once it has a key.

An `https` endpoint is trusted if its certificate chains to a public root or to
a certificate in the operating system's trust store. For a private authority
that is not in that store, set `tls_ca_cert_path` to the absolute path of a PEM
file. Those certificates are trusted as well; the setting does not narrow what
else is trusted. The file is read on each call, and a file that cannot be read
or used fails the call. So does a relative path, or a CA path on an `http`
endpoint, even if ZeroClaw started with that config and only warned about it.
The server certificate must be a leaf certificate: issue it from your own CA
rather than using one self-signed certificate for both.

```bash
zeroclaw config set memory.external_rerank.api_key
zeroclaw config set memory.external_rerank.tls_ca_cert_path /etc/zeroclaw/rerank-ca.pem
```

The provider request can therefore contain recalled memory without making the
current turn a new memory. Review prompt-assembly changes by asking:

- which memory backend and agent scope were queried;
- whether the query is session-scoped when conversation entries are allowed;
- whether autosave noise, stale tool-result blocks, and low-relevance entries
  remain filtered;
- whether anything new receives memory text before the final selection;
- whether the user or operator can see when older context was removed.

The interactive CLI keeps the injected block for the current request and
its retries. It removes that block before retaining the turn for the next
request or saving the session file. User-authored text and the assistant's
reply remain part of the transcript.

## Session history and trimming

Session history is the continuity record for a conversation. It can include
chat messages, assistant tool calls, and tool results. It is not the same thing
as long-term memory.

[History management](../agents/history-management.md) owns the trimming
mechanics. This page only names the lifecycle boundary: trimming is a lossy
change to provider-visible/session-visible context, not a memory delete, and it
must be visible rather than silently pretending old context remains available.

Tool-call pairing matters more than byte savings. A history change must not
leave a provider request with a dangling `tool_use` without the matching
`tool_result`, or the reverse.

## Tool results

Tools return a small structured result: `success`, `output`, and `error`. The
dispatcher converts those results into provider messages for the next model
call, while streaming clients can receive correlated `ToolCall` and
`ToolResult` events during the turn.

Tool result payloads require explicit privacy provenance as well as size limits.

The typed `ToolResultMessage.session_prompt_tool_result` flag carries the host's
executed-result privacy provenance through Agent history and request replay.
It is independent of the original provider-selected tool name, which a hook may
have changed before execution. Native reconstruction restores the host result
key; text reconstruction restores the private-result carrier marker. Provider
content remains intact while non-provider exports mask the result. Ordinary
Rust struct literals set the flag to `false`; absent serialized fields default
to `false` and ordinary serialized results omit it. Chat replay conversions
preserve the flag. This adds no ACP prompt-tool capability.

Reviewers should check:

- maximum result size, including `max_tool_result_chars`;
- whether truncation preserves structured envelopes and image markers;
- whether search/listing tools avoid turning incidental image paths into media
  payloads;
- whether receipts, logs, and observer events carry bounded, scrubbed evidence
  rather than raw sensitive output;
- whether the result is only in the current turn/session history or is also
  intentionally written to memory.

When `max_tool_result_chars` truncates a result, the runtime emits a
`tool_result_truncated` log event with the original, retained, elided, and limit
byte counts. The event carries no tool-result content; it makes the lossy prompt
boundary visible through the normal live and persisted log surfaces.

If a PR says a tool result is "remembered", require it to say whether that means
provider-visible history, persisted session history, a memory backend row, a
file artifact, a receipt, or a log event.

## Files and media

Successful `file_write` results preserve the target's existence and byte size observed before the write, together with the byte count written. Previous contents are omitted from ordinary results, model messages, observers, receipts, checkpoints and restored history. The observation is bound to the authorized parent directory but is not an atomic snapshot of the inode replaced by a concurrent external writer.

[Workspace identity history](../agents/multi-agent-setup.md#recover-workspace-instructions) is a separate opt-in operator facility. Before replacement, the authorized tools seal the previous bytes to the workspace recipient with HPKE. Only the CLI accepts the offline recovery key. No historical payload is added to the local diff collector, tool result, model context, session transcript, observer or log. The private journal records the file name, version, timestamp, public key and ciphertext. Its 30-day and 1 MiB limits apply across both files. An atomic update can temporarily require another journal-sized staging file. A subsequent open removes abandoned encrypted staging files. The existing local diff rules below remain independent.

Trusted local native ZeroCode connections can receive temporary execution-time diffs through a separate connection-only notification. Capture requires an effective native `file_read` tool with no exclusion or outstanding read approval, workspace containment and readable-path authorization. It uses a no-follow read through the bound parent directory and skips unreadable files, binary or control-containing text, listed credential filenames and key extensions, Unix files with multiple hard links, and either text over 16 KiB or 1,024 lines. This capture is a read that does not count toward the `file_read` rate limit and emits no observer or audit read event. Failed capture does not fail an authorized write. The per-invocation collector publishes only after a successful replacement and never enters ordinary tool output or event-bus persistence. Before sending `TurnEvent::LocalFileDiff`, the runtime drops the entire pair if `scrub_credentials` changes either the previous or written text. ZeroCode then uses the labelled content preview instead of showing a partially redacted diff. Delivery checks current authority under a short lease and drops private evidence if the bounded writer queue is full. Direct ACP, remote RPC, gateway and channel adapters do not receive this evidence.

The local client reader places private pairs in a separate inbox with the same five-minute lifetime, a limit of 64 KiB and 16 pairs per session, and at most 16 sessions. Its generic notification ring carries only opaque tokens. The reader clears pending payloads on expiry, quiesce, disconnect and shutdown. The owning pane consumes each token once and preserves the original deadline. ZeroCode holds each pair by its completed live entry occurrence for five minutes, with limits of 64 KiB and 16 pairs per session and eight sessions per pane. Expiry, disconnect, history replacement and disposal clear the private snapshots and derived rendering, selection and copy caches. The filename exclusions do not detect secrets in arbitrary readable files. Explicit copies, terminal scrollback, screen captures and operating-system memory remain outside this automatic lifetime; memory is not cryptographically erased. Eligible writes show red removed lines and green added lines with a temporary-local-view caption. An overwrite without private evidence has a prominent overwrite heading and a supplied-content preview labelled `diff unavailable`; creation and unknown calls retain `Content preview · not a diff`. ACP does not emit an input-only creation diff. Restored transcripts use the retained result, never the current filesystem. Older results cannot establish whether a target existed before the write.

File contents and media bytes are payloads, not memories. The filesystem owner
is the per-agent workspace policy described in
[Filesystem components](../agents/filesystem.md) and
[Runtime internals](../agents/internals.md). A file read can place content in a
tool result or prompt; a file write can create durable filesystem state; neither
automatically creates a memory row.

Inbound channel messages can carry `MediaAttachment` values with a file name,
bytes, and optional MIME type. `MediaKind` is derived from MIME type or file
extension. The low-level attachment loader reads caller-supplied paths verbatim,
so callers that accept untrusted paths must validate or constrain those paths
before loading.

For files and media, reviewers should look for:

- workspace policy enforcement before reads and writes;
- path validation when a path came from a user, HTTP request, channel payload,
  or tool argument;
- bounded byte handling and clear failure behavior for missing or unreadable
  files;
- explicit summaries or references when large/binary payloads enter prompts;
- no silent copy from attachment or file content into long-term memory.

## Logs and observability

Observer events and runtime logs help explain what happened. They should not
become hidden payload stores. Memory recall events carry a scrubbed/truncated
query summary and counts. Memory store events carry bounded category and backend
identifiers.

Tool-call observability needs extra care because the sinks do not share one
payload contract. Current typed tool-call observer events can carry full
arguments and credential-scrubbed full result output, and OTel forwards those
values into span attributes. Do not describe that path as "summaries" unless the
code actually bounds or summarizes it. New telemetry should prefer bounded
identifiers, counts, durations, success flags, and operator-useful summaries.
Put raw content in logs or observer events only when the feature explicitly
requires it and the privacy boundary is documented.

## Reviewer checklist

For memory, payload, history, file, or media changes, answer these before
reviewer sign-off:

- What is the canonical owner of the data?
- Is it current-turn only, session-persistent, filesystem-persistent,
  memory-persistent, or log-persistent?
- Which agent, session, channel, or workspace scope limits access?
- Can a caller widen memory recall beyond the configured allowlist?
- Can autonomous jobs see chat-origin conversation memory?
- What bounds tool output, file bytes, media bytes, and prompt size?
- Does trimming or truncation make loss visible instead of silent?
- Are provider-visible payloads separated from durable memory writes?
- Are logs and observer events scrubbed and bounded?
- If the PR changes a generated or derived payload, does it update the source
  owner rather than hand-editing generated output?

## Source pointers

Canonical docs:

- [Runtime state and persistence](./runtime-state-and-persistence.md)
- [History management](../agents/history-management.md)
- [Runtime internals](../agents/internals.md)
- [Relationship memory](../tools/relationship-memory.md)
- [Tool receipts](../security/tool-receipts.md)

Key code entry points:

- Memory trait and entry shape: `crates/zeroclaw-api/src/memory_traits.rs`
- Memory factory and agent scoping: `crates/zeroclaw-memory/src/lib.rs`,
  `crates/zeroclaw-memory/src/agent_scoped.rs`, and
  `crates/zeroclaw-memory/src/agent_scoped_markdown.rs`
- Memory tool registry and examples: `crates/zeroclaw-tools/src/lib.rs`
  (`MEMORY_TOOL_NAMES`), `crates/zeroclaw-tools/src/memory_store.rs`, and
  `crates/zeroclaw-tools/src/memory_recall.rs`
- Prompt recall and injection: `crates/zeroclaw-runtime/src/agent/memory_inject.rs`
  (recall policy plus the `[Memory context]` renderer), injected engine-side in
  `crates/zeroclaw-runtime/src/agent/turn/mod.rs`; the per-turn memory handle is
  threaded through `crates/zeroclaw-runtime/src/agent/loop_.rs`
- History trimming and tool-result payload shaping:
  `crates/zeroclaw-runtime/src/agent/history.rs`,
  `crates/zeroclaw-runtime/src/agent/history_trim.rs`, and
  `crates/zeroclaw-runtime/src/agent/turn/results_collect.rs`
- Tool and provider message shapes: `crates/zeroclaw-api/src/tool.rs` and
  `crates/zeroclaw-api/src/model_provider.rs`
- Channel attachments: `crates/zeroclaw-api/src/channel.rs` and
  `crates/zeroclaw-api/src/media.rs`
