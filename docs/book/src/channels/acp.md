# ACP: Agent Client Protocol

**ACP** is a JSON-RPC 2.0 protocol over stdio that lets editors and IDEs drive a running ZeroClaw agent as a session host. Newline-delimited JSON, lightweight, streamable, easy to wire to a subprocess.

Think of it as "LSP for agents": the editor launches `zeroclaw acp`, sends prompts over stdin, and receives session updates on stdout.

## What you'd use it for

- An editor extension that offers an "ask the agent about this file" command
- A terminal multiplexer integration that opens a side pane with an agent session
- A CI runner that drives the agent programmatically without a full gateway setup
- Anything that wants agent sessions without HTTP and without binding a port

## Protocol shape: v1

All messages are JSON-RPC 2.0 (newline-delimited). ZeroClaw implements **protocol version 1**.

### `initialize`

Handshake. Returns server capabilities.

```json
→ {"jsonrpc":"2.0","id":1,"method":"initialize"}
← {"jsonrpc":"2.0","id":1,"result":{
    "protocolVersion": 1,
    "agentCapabilities": {
      "loadSession": true,
      "promptCapabilities": {"image": false, "audio": false, "embeddedContext": true},
      "mcpCapabilities": {"http": false, "sse": false},
      "sessionCapabilities": {"resume": {}, "close": {}}
    },
    "agentInfo": {
      "name": "zeroclaw-acp",
      "title": "ZeroClaw ACP",
      "version": "0.7.x"
    },
    "authMethods": [],
    "_meta": {
      "zeroclaw": {
        "defaultModel": "anthropic/claude-sonnet-4.6",
        "maxSessions": 10,
        "sessionTimeoutSecs": 3600
      }
    }
  }}
```

`loadSession: true` and `sessionCapabilities: {"resume": {}, "close": {}}` indicate that session persistence is active. If the SQLite store could not be opened at startup, all three are absent or false and `session/load`, `session/resume`, and `session/close` will return `SESSION_NOT_FOUND` errors.

`_meta.zeroclaw` carries ZeroClaw-specific extension fields not in the base ACP spec. Clients that only implement the base spec can ignore this object.

`promptCapabilities.embeddedContext: true` means clients may send embedded `resource` blocks with a base64 `blob` in `session/prompt` (see below). `image` and `audio` remain `false` for now. Native ACP Image/Audio ContentBlocks are not advertised yet.

The server always responds `protocolVersion: 1`. If you send a client-side `protocolVersion: 0`, you still get `1` back, v0 clients will see parse errors on the new message shapes; see [version compatibility](#version-compatibility) below.

### `session/new`

Open an isolated agent session.

**`agentAlias`** names which configured `[agents.<alias>]` entry to use. It may be omitted when a process, connection, or configured default supplies the alias, or when exactly one agent exists. Otherwise, multi-agent installations must send it explicitly. The alias accepts the camelCase `agentAlias`, the snake_case `agent_alias`, or the short `agent` form.

When starting standalone stdio ACP, the command may carry **`--agent <alias>`**. When connecting through the **gateway WebSocket** endpoint, the connection URL may instead carry **`?agent=<alias>`**. These values are process- or connection-scoped defaults, not config changes. Alias resolution for `session/new` follows this precedence:

1. explicit `agentAlias` / `agent_alias` / `agent` in the `session/new` params
2. standalone `--agent <alias>` or gateway `?agent=<alias>`
3. `[acp].default_agent`
4. sole configured `[agents.<alias>]` entry when exactly one exists
5. error when no alias can be resolved

Every resolved alias, regardless of which step selected it, must name an **enabled, dispatchable** agent. Unknown aliases and configured-but-disabled agents fail `session/new` with `-32602 INVALID_PARAMS`. A blank or whitespace-only process or connection default is treated as absent and falls through to the next step. Restore operations ignore both defaults so launcher or transport input cannot rebind persisted session ownership.

The optional **`cwd`** parameter (aliases: `workspaceDir`, `workspace_dir`) pins the per-session file-access boundary, it becomes the `workspace_dir` inside the `SecurityPolicy` that all file tools enforce. It does **not** relocate the agent's own persistent state: per-agent plaintext state (`MEMORY.md`, `IDENTITY.md`, `SOUL.md`) lives in the resolved **agent workspace** (`agent_workspace_dir(<alias>)`, i.e. `[agents.<alias>]` workspace), which remains an additional permitted root; shared SQLite stores and cron state live under `config.data_dir`. None of these is a single daemon-level `workspace_dir`.

```json
→ {"jsonrpc":"2.0","id":2,"method":"session/new","params":{
    "agentAlias": "myagent",
    "cwd": "/path/to/project"
  }}
← {"jsonrpc":"2.0","id":2,"result":{
    "sessionId": "s-ab12cd",
    "workspaceDir": "/path/to/project"
  }}
```

`cwd` is canonicalized on intake, `../` traversal cannot escape the intended root. An explicit `cwd` is honored exactly as the session boundary, including a narrower subdirectory under the agent's workspace.

If `cwd` is **omitted**, the server uses the resolved agent's workspace directory (`[agents.<alias>]` workspace), not the daemon's launch directory. The one special case is a `cwd` that canonicalizes to the install root itself: clients such as Thunderbolt send `.` as a placeholder, which resolves to the daemon's working directory. That lone placeholder is treated as "no meaningful cwd" and also falls back to the per-agent workspace, so uploads and the tool sandbox stay out of the daemon root. Any other explicit path, including one below the install root, is pinned as given and never widened.

### `session/prompt`

Send a prompt. The response is a sequence of `session/update` notifications streaming back, terminated by the `session/prompt` result.

The `prompt` parameter accepts either a plain string or an array of content parts:

- **String:** `"prompt": "Summarise the changes in the last commit."`
- **Array:** each element is a text part `{"text": "..."}` or an ACP resource block:
  - **Text resource:** `{"type": "resource", "resource": {"uri": "file:///path/to/file.rs", "text": "<file contents>"}}`. Editor `@`-notation attachments with inline text.
  - **Blob resource:** `{"type": "resource", "resource": {"uri": "file:///path/to/report.pdf", "mimeType": "application/pdf", "blob": "<base64>"}}`. Binary embeds (PDF, DOCX, images, etc.). ZeroClaw decodes the blob, writes it under `{session.workspaceDir}/uploads/` (SHA-named), and surfaces a marker in the agent prompt (`[Document: …]` or `[IMAGE: …]` for `image/*`). Maximum decoded size is **10 MB**; invalid base64 or oversize blobs return `INVALID_PARAMS`.

Parts are joined with double newlines in the order they appear. Blob intake is store-agnostic (it does not call RPC `file/attach`). The same materialization helper is used when MCP tool results contain `resource`+`blob` content (see [MCP embedded resource blobs](../tools/mcp.md#embedded-resource-blobs-in-tool-results)).

```json
→ {"jsonrpc":"2.0","id":3,"method":"session/prompt","params":{
    "sessionId": "s-ab12cd",
    "prompt": "Summarise the changes in the last commit."
  }}
← {"jsonrpc":"2.0","method":"session/update","params":{
    "sessionId": "s-ab12cd",
    "update": {"sessionUpdate": "agent_message_chunk", "content": {"type":"text","text":"The last commit..."}}
  }}
← {"jsonrpc":"2.0","method":"session/update","params":{
    "sessionId": "s-ab12cd",
    "update": {"sessionUpdate": "tool_call", "toolCallId": "tc-1", "title": "git log -1 --oneline",
               "kind": "execute", "status": "pending", "rawInput": {...}}
  }}
← {"jsonrpc":"2.0","method":"session/update","params":{
    "sessionId": "s-ab12cd",
    "update": {"sessionUpdate": "tool_call_update", "toolCallId": "tc-1",
               "status": "completed", "rawOutput": "..."}
  }}
← {"jsonrpc":"2.0","id":3,"result":{
    "sessionId": "s-ab12cd",
    "stopReason": "end_turn",
    "content": "The last commit introduces..."
  }}
```

`stopReason` is `"end_turn"` on normal completion and `"cancelled"` when the turn was interrupted by `session/cancel`. The ACP completion signal is `stopReason`; ZeroClaw also includes the current final `content` string for existing clients.

Errors:

| Code | Meaning |
|---|---|
| `-32000` `SESSION_NOT_FOUND` | No active session with the given `sessionId` |
| `-32002` `SESSION_BUSY` | A prompt turn is already in flight for this session, wait for it to complete or cancel it first |
| `-32600` `INVALID_REQUEST` | Gateway WebSocket prompt with a missing or null `id`, or a `jsonrpc` value other than `"2.0"` |
| `-32602` `INVALID_PARAMS` | Missing or malformed `sessionId` / `prompt` |
| `-32603` `INTERNAL_ERROR` | Agent task panicked or turn failed |

### `session/update` notifications (agent → client)

ZeroClaw sends four kinds of `session/update` notification during a prompt turn. The discriminant is the `sessionUpdate` field inside `update`:

| `sessionUpdate` value | When emitted | Key fields |
|---|---|---|
| `agent_message_chunk` | Each streaming text token | `content.type = "text"`, `content.text` |
| `agent_thought_chunk` | Internal reasoning tokens (when enabled) | `content.type = "text"`, `content.text` |
| `tool_call` | Tool call initiated | `toolCallId`, `title`, `kind`, `status: "pending"`, `rawInput` |
| `tool_call_update` | Tool call completed | `toolCallId`, `status: "completed"`, `rawOutput`, `content[]` |

`toolCallId` on `tool_call` and `tool_call_update` are stable and correlated, the update completing a call carries the same `toolCallId` as the one that opened it.

The `name` field on `tool_call_update` is a ZeroClaw extension (not required by the base ACP spec). Clients can use it for display; it's safe to ignore.

#### Delivering files to the client (`deliver_file`)

When the agent should hand a workspace file back for download or preview, it calls the **`deliver_file`** tool (`path`, optional `mimeType`, optional `title`). On completion, ZeroClaw emits a normal `tool_call_update` whose `rawOutput` / `body` stay small (a short human summary, **no** base64 dump and **no** machine trailer; every delivery field travels structurally on the typed tool artifact). The standard `tool_call_update.title` carries a human-readable chat label: the caller's `title` (any prose, e.g. `"Quarterly report"`) or the filename by default. The `content` array additionally includes a standard ACP embedded resource:

```json
{
  "type": "content",
  "content": {
    "type": "resource",
    "resource": {
      "uri": "attachment://deliver/9f2c1a7b0e4d5f6a3b8c2d1e0f4a5b6c7d8e9f0a1b2c3d4e5f60718293a4b5c6d.pdf",
      "mimeType": "application/pdf",
      "blob": "<base64>"
    }
  }
}
```

The `uri` is an opaque, content-addressed identity: `attachment://deliver/<sha256>.<ext>`, the full hex SHA-256 digest of the file's bytes. It is URI-safe and collision-resistant at the full 256-bit digest strength, and is never derived from the caller-supplied filename. The same full digest is the on-disk `uploads/` storage name, so distinct content never aliases one file or one uri. The same `uri` is carried structurally on the tool result (JSON field `uri`) and on the typed tool artifact; there is no machine trailer in the model-facing text. Before embedding the blob, the ACP layer re-reads the file and recomputes this hash, refusing to attach when it no longer matches; a swap between the tool's validation and delivery is detected, not trusted. Clients such as Thunderbolt materialize the outbound blob and build a citation ref-map keyed by that uri; agents must copy the returned `uri` into `<widget:document-result fileId="…">` / `[N]` citations and must not invent prefixes. The **chat display name** is the standard `tool_call_update.title` (the caller's `title`, else the filename). There is **no** `filename` field on the ACP `resource` object, and the `title` is display-only, never the on-disk name.

The file must stay inside the session workspace (same jail as `file_read`); oversize files (>10 MB) are rejected by the tool.

### `session/request_permission` (agent → client, outbound request)

When a tool requires user approval (via `always_ask` in the autonomy config, or the `ask_user`/`escalate_to_human` tools), ZeroClaw issues a **JSON-RPC request** from agent to client. The client must reply with a result before the tool call proceeds.

```json
← {"jsonrpc":"2.0","id":"zc-out-0","method":"session/request_permission","params":{
    "sessionId": "s-ab12cd",
    "options": [
      {"optionId": "allow-once",  "name": "Allow once",  "kind": "allow_once"},
      {"optionId": "allow-always","name": "Always allow","kind": "allow_always"},
      {"optionId": "reject-once", "name": "Reject",      "kind": "reject_once"}
    ],
    "toolCall": {
      "toolCallId": "approval-...",
      "title": "Approve shell?",
      "kind": "execute",
      "status": "pending",
      "rawInput": {"tool": "shell", "summary": "git status --short"},
      "content": [{"type": "content", "content": {"type": "text", "text": "git status --short"}}]
    }
  }}
→ {"jsonrpc":"2.0","id":"zc-out-0","result":{
    "outcome": {"outcome": "selected", "optionId": "allow-once"}
  }}
```

The server-issued id is an opaque string prefixed `zc-out-`. Echo the entire id on the response. Gateway ids also distinguish requests from different turns so a reattached socket can answer a pending request.
Correlation is directional: each peer matches responses only against its own
pending-request map, so the same textual id may be in flight independently in
both directions.

Response shape:
- `{"outcome": {"outcome": "selected", "optionId": "<id>"}}`, user picked an option
- `{"outcome": {"outcome": "cancelled"}}`, user dismissed the prompt

If the client never replies (crash, network drop, user closes IDE), the request times out after `sessionTimeoutSecs` and the tool call is denied.

`ask_user` uses the same `session/request_permission` mechanism, mapping the question's `choices` to permission options. Free-form (no-choices) `ask_user` is not supported until the [ACP elicitation RFD](https://github.com/zed-industries/agent-client-protocol/blob/main/docs/rfds/elicitation.mdx) lands. Calling `ask_user` without `choices` on an ACP session fast-fails with a clear error.

### `session/cancel` _(ZeroClaw extension)_

Abort an in-flight `session/prompt` turn. This method is a ZeroClaw extension,
not part of the base ACP spec. If ACP later standardizes a conflicting
`session/cancel`, ZeroClaw will move its extension to `_meta/session/cancel`.

`session/cancel` interrupts the turn and keeps the session open. The prompt returns `stopReason: "cancelled"` with any text streamed before the interruption. Both `session/stop` and `session/close` cancel an active turn and wait for it to finish before ending the session, including after a gateway reconnect.

The canonical parameter is `sessionId`; `session_id` is accepted as a compatibility alias.

```json
→ {"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":"s-ab12cd"}}
← {"jsonrpc":"2.0","method":"session/update","params":{
    "sessionId": "s-ab12cd",
    "update": {"sessionUpdate": "agent_message_chunk", "content": {"type":"text","text":"partial..."}}
  }}
← {"jsonrpc":"2.0","id":3,"result":{
    "sessionId": "s-ab12cd",
    "stopReason": "cancelled",
    "content": "partial...\n\n[turn cancelled via client]"
  }}
```

If no turn is active for the session, the cancel is a noop, it succeeds silently without error. This follows ACP notification semantics: notifications must not produce errors.

### `session/stop` _(ZeroClaw extension)_

Cleanly end a session. Not in the base ACP spec: ZeroClaw-specific. If a future ACP spec revision adds `session/stop` with different semantics, this will be renamed `_meta/session/stop`.

```json
→ {"jsonrpc":"2.0","id":4,"method":"session/stop","params":{"sessionId":"s-ab12cd"}}
← {"jsonrpc":"2.0","id":4,"result":{"sessionId": "s-ab12cd", "stopped":true}}
```

### `session/update` (client → server) _(ZeroClaw extension)_

ZeroClaw also accepts inbound `session/update` (and the legacy `session/event` alias) notifications from the client for custom event injection. Not in the base ACP spec: ZeroClaw-specific. If the ACP spec later defines an inbound `session/update` with different semantics, this will be renamed `_meta/session/update`.

## Session persistence

ZeroClaw automatically persists ACP sessions to SQLite. No configuration is required, the store opens at `<workspace_dir>/sessions/acp-sessions.db` whenever `zeroclaw acp` starts or a gateway WebSocket ACP connection is accepted. If the file cannot be created (read-only filesystem, bad permissions), the server falls back to in-memory-only sessions and `loadSession` reports `false` in the `initialize` response.

What is persisted:

- Session metadata: `sessionId`, `workspaceDir`, `created_at`, `last_activity`
- Finalized conversation history: the agent's post-turn `ConversationMessage` history, including partial output retained after cancellation or failure, written atomically after the turn reaches a terminal outcome

Standalone `zeroclaw acp` and gateway WebSocket ACP persist terminal turn state. They do not write the in-progress checkpoints described below, so a process exit during a turn can retain only history that was finalized before the exit.

ACP stores failures and cancellations as distinct transcript roles. A successful answer that quotes an old failure marker keeps its attachments. A tool call that matches the old cancellation marker stays a tool call. On reload, clients see the failure notice in the current language and the original attachment. The next provider request omits rejected media and client cancellation notices. Text the model wrote before cancellation stays intact.

The first open of an unversioned database recognizes the old marker shapes once. Older rows cannot distinguish an exact imitation from a real event, so those rows keep their previous interpretation. Back up the database before upgrading if you may need to roll back. Older versions do not recognize the new roles.

Sessions survive process restarts. A session created in one `zeroclaw acp` invocation can be loaded or resumed in a later one, as long as the same `workspace_dir` is in use (and therefore the same `acp-sessions.db` file).

Sessions are not automatically deleted. `session/close` removes the live owner but retains ACP history so the session can be loaded or resumed.

### ZeroCode / daemon RPC checkpoints

ZeroCode uses the separate [daemon RPC interface](../architecture/rpc-socket.md). For an ACP-mode RPC session, the daemon saves the accepted prompt, assistant text, tool calls, and tool results before sending their corresponding updates to the client. If the process stops during a turn, the next supported RPC resume recovers that checkpoint once and appends an interruption marker to the client-visible transcript.

Provider replay uses a separate safe projection: it keeps partial assistant text, omits the synthetic interruption marker and unmatched or ambiguous native tool exchanges, and limits each persisted tool-result payload to 16 KiB at a UTF-8 boundary plus a truncation marker. Thinking events and approval prompts are not checkpointed. Automatic trimming also stores the owner-selected retained provider context and its checkpoint frontier without deleting or renumbering the original visible transcript.

A completed turn finalizes the visible transcript and retained provider context atomically. If a cancelled or failed turn has no terminal message delta to finalize, the daemon keeps its checkpoint for recovery and removes the live owner rather than discarding the accepted prompt or earlier saved progress. A later supported resume can then recover that checkpoint normally.

Daemon RPC also provides `session/kill`, which records a durable tombstone so the session cannot be resumed, and `session/delete`, which removes the selected ACP history and checkpoint. Both methods first cancel an active turn and wait for its finalization before changing durable state. If the durable operation fails, the RPC returns an error, but cancellation is not undone. An idle live session remains available; hard cancellation can remove an active live owner, leaving its saved history and checkpoint available for recovery once storage is working. These two methods are not served by standalone or gateway WebSocket ACP.

### Reconnecting to a gateway session

Only one gateway WebSocket can own a live ACP session at a time. If another connection still owns it, an authorized `session/load` or `session/resume` returns `-32602` (`Session already active`).

When another connected operator owns the session, the gateway includes `error.data.code = "SESSION_ALREADY_ACTIVE"` in this error. The same signal applies to `session/new` with a WebChat ID already open in another operator tab. The dashboard pauses automatic reconnects for that conversation. Close the other tab, then select **Retry** to open the same conversation here.

After a disconnect, the gateway releases each session as soon as its own requests finish. You can resume an idle session while a prompt in another session from the same socket is still running.

If the socket disconnects during a prompt, an authorized connection for the same principal can use either method to take over the live session while the prompt is still running. The gateway checks access to the session and its agent before transferring ownership. The new connection keeps the same agent. To answer a pending approval, call `_zeroclaw/session/reattach` after taking over the session. `session/load` also replays saved history. Use `session/resume` if the client already has that history.

### `session/load` _(ZeroClaw extension)_

Restore a previously persisted session with **full history replay**. The server seeds the agent with the stored conversation history, then streams that history back to the client as a sequence of `session/update` notifications before returning. The client receives the same update stream it would have seen had the session never ended.

```json
→ {"jsonrpc":"2.0","id":5,"method":"session/load","params":{"sessionId":"s-ab12cd"}}
← {"jsonrpc":"2.0","method":"session/update","params":{
    "sessionId": "s-ab12cd",
    "update": {"sessionUpdate": "agent_message_chunk", "content": {"type":"text","text":"The last commit..."}}
  }}
← ... (remaining stored messages replayed as session/update notifications)
← {"jsonrpc":"2.0","id":5,"result":{}}
```

After `session/load` returns, the session is active and ready to accept `session/prompt` calls.

When restoring a persisted session, the server reuses the stored owner alias only if that agent is still dispatchable. Otherwise it falls back through the operator-controlled `[acp].default_agent` → sole-agent chain, skipping any disabled aliases along the way. Standalone `--agent` and gateway `?agent=` are `session/new` defaults only and do not rebind restore.

`session_id` is accepted as a snake_case alias for `sessionId`.

Errors:

| Code | Meaning |
|---|---|
| `-32000` `SESSION_NOT_FOUND` | No record exists for the given `sessionId` in the store |
| `-32001` `SESSION_LIMIT_REACHED` | `max_sessions` active sessions already in flight |
| `-32012` `FORBIDDEN` | The session is killed or the connection lacks access |
| `-32602` `INVALID_PARAMS` | Session is already active on this or another connection. Close it on the owning connection first. |
| `-32603` `INTERNAL_ERROR` | SQLite read failure |

### `session/resume` _(ZeroClaw extension)_

Restore a previously persisted session **without history replay**. The agent is seeded with the stored conversation history so it has full context for the next turn, but no `session/update` notifications are emitted. Use this when the client already has the history from a previous connection and only needs the agent state restored.

```json
→ {"jsonrpc":"2.0","id":5,"method":"session/resume","params":{"sessionId":"s-ab12cd"}}
← {"jsonrpc":"2.0","id":5,"result":{}}
```

After `session/resume` returns, the session is active and ready to accept `session/prompt` calls. Same errors as `session/load`. Restore alias selection follows the same dispatchable-owner fallback rules as `session/load`.

**Load vs. resume:** use `session/load` when reconnecting after an unexpected disconnect and the client needs to rebuild its UI from the stored history. Use `session/resume` when the client already has the history (e.g., it stored it locally) and only needs the server-side agent state restored.

### `_zeroclaw/session/list`

List active and closed saved sessions visible to the connection. The list excludes killed sessions and sorts by most recent activity. The method takes no parameters. Each entry includes `sessionId`, `name` (which can be null), `agentAlias`, `workspaceDir`, `messageCount`, `createdAt`, and `lastActivity`.

```json
→ {"jsonrpc":"2.0","id":8,"method":"_zeroclaw/session/list","params":{}}
← {"jsonrpc":"2.0","id":8,"result":{"sessions":[]}}
```

### `_zeroclaw/session/rename`

Set the display name of a saved session. Provide its `sessionId` and a `name` of 1–200 characters after trimming surrounding whitespace. Invalid parameters return `-32602` `INVALID_PARAMS`. A missing, killed, or inaccessible session returns `-32012` `FORBIDDEN`.

```json
→ {"jsonrpc":"2.0","id":9,"method":"_zeroclaw/session/rename","params":{"sessionId":"s-ab12cd","name":"Release notes"}}
← {"jsonrpc":"2.0","id":9,"result":{"sessionId":"s-ab12cd","name":"Release notes"}}
```

### `session/close` _(ZeroClaw extension)_

Closing a session cancels any active turn and removes the session from the connection's active set. Only the current owner unregisters the ACP back-channel. If a new connection has taken over, a queued `session/close` or `session/stop` on the old connection leaves the new owner's channel and lease intact. SQLite retains the session history for later `session/load` or `session/resume` calls.

```json
→ {"jsonrpc":"2.0","id":6,"method":"session/close","params":{"sessionId":"s-ab12cd"}}
← {"jsonrpc":"2.0","id":6,"result":{}}
```

`session_id` is accepted as a snake_case alias for `sessionId`.

Returns `SESSION_NOT_FOUND` (`-32000`) if the session is not currently active (it may still exist in the store).

**Close vs. stop:** `session/close` deactivates the session while preserving its persistent record for later reload. `session/stop` also removes the session from memory but has the same effect on the store. Neither deletes the SQLite record.

## Configuration

{{#config-fields acp}}

`default_agent` is consulted when `session/new` omits `agentAlias` and more than one agent is configured; if it is absent and exactly one `[agents.<alias>]` entry exists, that agent is auto-selected.

When running `zeroclaw acp` as a subprocess, the command starts the server unconditionally. Add `--agent <alias>` when a launcher entry should default alias-less new sessions to one configured agent without modifying `[acp].default_agent`. When running as a daemon, the gateway exposes ACP over WebSocket at `/acp` with no additional config required. Gateway clients may append `?agent=<alias>` to that URL so each configured agent can be addressed from a spec-vanilla one-agent-per-endpoint client; authentication (`Authorization`, `Sec-WebSocket-Protocol`, or `?token=`) is enforced before the connection is upgraded, and the query parameter grants no access beyond selecting among already-configured agents.

## Running

**As a subprocess (typical IDE integration):**

<div class="os-tabs-src">

#### sh

```sh
zeroclaw acp

# Default alias-less new sessions to one agent for this process only.
zeroclaw acp --agent fable
```

</div>

The binary reads stdin, writes stdout, exits on EOF.

**Via the daemon gateway (remote or same-host):**

Start the daemon normally. The gateway always exposes ACP over WebSocket at `/acp`, no extra config flag is required. Clients connect directly: for multi-agent installs, use a URL such as `ws://127.0.0.1:8080/acp?agent=myagent` so `session/new` can omit `agentAlias`, or through `zeroclaw-acp-bridge`, which bridges the stdio ACP protocol to the gateway WebSocket:

<div class="os-tabs-src">

#### sh

```sh
zeroclaw-acp-bridge
```

</div>

The bridge reads the gateway address and auth token from the same config as the daemon. When the daemon runs with a non-default config directory (e.g. `--config-dir /tmp/zeroclaw`), point the bridge at the same directory:

<div class="os-tabs-src">

#### sh

```sh
zeroclaw-acp-bridge --config-dir /tmp/zeroclaw
# or equivalently:
zeroclaw-acp-bridge --config-dir=/tmp/zeroclaw
```

</div>

You can also supply the bearer token directly via `ZEROCLAW_ACP_BRIDGE_TOKEN` if you prefer not to rely on the cached token file.

### Dashboard sign-in and turn reattachment

When pairing is required, `/acp` also accepts same-origin dashboard sign-in cookies. An explicit pairing token takes precedence. Administrators have operator access. A scoped account must set `?agent=<alias>` and have permission to chat with that agent. It can open one live ACP session per socket, with a shared limit of four conversations across ACP and `/ws/chat` per sign-in, and an 8 MiB frame and message limit. A detached turn keeps its conversation slot while it runs. A replacement socket from the same sign-in can send `?agent=<alias>&resumeSession=<id>` to reuse that slot for the same session, including when all four slots are occupied.

Scoped ACP sessions use the signed-in principal's tool grants. The WebChat surface enables the principal's own memory plane. MCP bundles, external channel handles, and turn steering are reserved for operator access. A sign-out, expiry, or grant change closes the connection and cancels its running turns.

After reconnecting, first restore the session with `session/resume`, then call `_zeroclaw/session/reattach` with `sessionId` and, if known, the last `turnId` and `afterSeq`. A cursor applies only to the turn that issued it. Set `activeOnly` to omit a completed turn or `acceptPartial` to accept the remaining events after older events have been discarded. The result reports `inFlight`, `replayed`, and, when a turn is found, `turnId` and `truncated`.

Turn notifications and successful prompt results carry `_meta.zeroclawTurn` in their `params` and `result`, respectively. Use its `sessionId`, `turnId`, and `seq` to track replay. A reattached socket receives `_zeroclaw/turn_complete` with the terminal result or error. The gateway sends `_zeroclaw/replay_gap` when a live replay reader falls behind. Reattach with the latest cursor to recover buffered events.

When `[gateway] acp_webchat_cutover` and `session_titles` are enabled, a successful saved turn can generate a title for an unnamed operator WebChat. The gateway sends the redacted opening user messages to the agent's summary provider, or to the model that served the turn if no summary provider is configured. A manual rename takes precedence. The socket receives `_zeroclaw/session/title` with only the `sessionId`. Refresh `GET /api/sessions` to read the title.

| WebSocket close code | Meaning |
|---|---|
| `4401` | Dashboard sign-in ended |
| `4403` | Dashboard grants or agent access changed |
| `4409` | Dashboard conversation budget exhausted |
| `1012` | Gateway stopped or reloaded |

## Version compatibility

ACP v0 clients (using the flat `{streaming, maxSessions, ...}` initialize response and `kind: "text"|"tool_call"` session/update shape) will see deserialization errors on connecting to a v1 server. The discriminants and envelope shapes changed in a breaking way. Upgrade steps:

- Use `sessionUpdate` (not `kind`) to discriminate `session/update` notifications.
- Parse `session/prompt` results as `{sessionId, stopReason, content}` (not `{finished, usage}`).
- Implement `session/request_permission` response handling: the approval mechanism moved from a server notification to a client-answered RPC.
- Drop the `systemPrompt` param from `session/new`, it is not read.

## Security

ACP inherits the running config's autonomy level. When `[autonomy] level = "supervised"`, medium-risk tool calls trigger approval via the ACP back-channel, a `session/request_permission` outbound request the client must acknowledge. In `full` mode, uncovered tool calls execute without approval and `workspace_only` is implicitly disabled (the agent can reach paths outside the session cwd); tools listed in `always_ask` still prompt through `session/request_permission` (or fail closed if the client cannot answer). `forbidden_paths` still apply.

The `cwd` from `session/new` becomes the `SecurityPolicy` workspace boundary used by all file and shell tools for that session. The agent's system prompt reflects that same effective session workspace: the prompt's "Working directory" is rendered from `SecurityPolicy.workspace_dir` (the session `cwd`, or the agent workspace when `cwd` is omitted), while the agent's identity and personality (`IDENTITY.md`, `SOUL.md`) are loaded from the separate agent workspace. The model therefore sees the directory its file and shell tools are actually rooted at.

**Two-root file authority.** Setting the session `cwd` scopes *file and shell tool* paths (read/write/list, shell launch CWD, and embedded-resource `uploads/`) to that directory. It does not make the session an exclusive jail: the resolved **agent workspace remains an allowed root**, so the agent's own resources (skills, identity, and per-agent state under `[agents.<alias>]`) stay reachable regardless of the session `cwd`. In other words, `workspaceDir` controls where *session file operations* are rooted, while the agent workspace continues to back the agent's own config-scoped resources. When `cwd` is omitted (or is the install-root placeholder), the two coincide because the session is rooted at the agent workspace itself.

## Memory

ACP sessions do not interact with the agent's persistent memory system. This is a deliberate design choice: ACP is for IDE-driven coding tasks, not long-term relationship building.

**What ACP sessions inherit** from the agent config: personality, skills, risk profile, runtime profile, model provider, and all non-memory tools.

**What ACP sessions exclude:**

- Memory tools (`memory_recall`, `memory_store`, `memory_forget`, `memory_export`, `memory_purge`) are not available
- Automatic memory recall (the context preamble built from long-term memory at each turn) is disabled
- Automatic conversation auto-save to the agent's memory store is disabled

**Session context** comes from the persisted conversation history in `acp-sessions.db`. Sessions are persistent, resumable, and deleteable, the session history serves as the working context, not the agent's long-term memory.

This separation ensures that ephemeral coding-assist conversations do not pollute the agent's long-term memory, and that unrelated knowledge from chat channels does not bleed into ACP sessions.

## Code reference

- ACP server: `crates/zeroclaw-channels/src/orchestrator/acp_server.rs`
- ACP back-channel: `crates/zeroclaw-channels/src/acp_channel.rs`
- Session store (SQLite): `crates/zeroclaw-infra/src/acp_session_store.rs`
- Gateway ACP-over-WebSocket endpoint: `crates/zeroclaw-gateway/src/acp.rs`
- Per-session path enforcement: `crates/zeroclaw-config/src/policy.rs` (`SecurityPolicy::from_config`), `crates/zeroclaw-runtime/src/agent/agent.rs` (`from_config_with_session_cwd_and_mcp`)
- OS-level sandbox detection/backends: `crates/zeroclaw-security/src/security/detect.rs`, `landlock.rs`, `bubblewrap.rs`, `seatbelt.rs`

## See also

- [Channels → Overview](./overview.md)
- [Tools → MCP](../tools/mcp.md): clients providing tools to the agent; ACP is the inverse
- [Security → Autonomy](../security/autonomy.md)
- [Security → Overview](../security/overview.md)
