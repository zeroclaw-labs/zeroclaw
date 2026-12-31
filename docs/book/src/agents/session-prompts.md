# Persistent session prompts

Persistent session prompts are short, durable instructions attached to one Chat
or ACP session, including ZeroCode Code. They help an agent retain the task or operating constraints that must
survive a long conversation, history compression, or a daemon restart.

Each session has its own collection. Chat uses the SQLite session backend.
Native ACP and ZeroCode Code use the separate ACP SQLite database. Identical
session IDs in those databases never share attachments.

## Chat session lifecycle

Resetting or deleting a Chat session removes its attachments atomically
with its chat history.

Reopening the same Chat session under a different configured agent preserves
its history and prompt attachments; changing agent attribution is not a session
reset. The next agent receives the same continuity context. Approval governs
attachment mutations, not consumption: switching from an agent whose policy
is `disabled` to one whose policy is `required` does not retroactively confirm
the inherited text. Reset or delete the session before handing it to another
agent if that context should not follow it. This does not switch the agent
inside a running turn; ACP sessions retain their separate agent-binding rules.

Durable TTL cleanup also removes attachments atomically with an expired
session; history-only clearing does not remove them.

Each admitted primary turn is bound to the durable owner's incarnation, not
just its reusable session key. Reset or deletion invalidates that binding. A
late prompt read or mutation from the old turn fails instead of recreating a
deleted owner or accessing a replacement session with the same key. An empty
session may acquire its owner at admission before its first message; daemon
restart preserves the stored owner and attachments.

RPC operations also recheck the caller's current authority after waiting for
session or storage access. Losing permission while queued cannot authorize
attachment-owner creation, cancellation, or deletion. RPC deletion considers
the raw, `rpc_`, and `gw_` keys as candidates, but similar names and a shared
principal do not prove that two rows represent one session. If more than one
distinct candidate exists, deletion reports an ambiguity and preserves them.
SQLite checks this and deletes the one unambiguous row and its prompt attachments
in one transaction. JSONL sessions, which cannot enable this feature, apply the
same refusal to distinct files under their storage and authority guards.
An attachment-load failure before execution preparation leaves the session
idle and reports a failed turn to the client.

Custom `SessionBackend` implementations used by RPC or operator HTTP deletion
must implement the guarded `admit_session_deletion` operation and its
identity-bound handle; prompt storage also requires
`admit_session_prompt_owner_authorized`. The deletion authorization callback
receives all currently present candidates at once. An empty set means absence;
a present candidate with no principal is a legacy unowned session. Acquire one
current authority guard for the observation and hold it through classification
and each effect or commit. Forwarding decorators must retain the full candidate
set and handle; callbacks must not re-enter storage. Defaults refuse unsupported
effects.

JSONL session filenames do not preserve the spelling of the original session
key. To avoid deleting a different session, guarded RPC and operator HTTP
session deletion refuses files whose identity cannot be proved. The current
proof supports only an unchanged, underscore-free raw key in a native Linux
ext-family directory whose casefold flag is disabled. It also checks the exact
directory entry and refuses multiple hard links. Prefixed JSONL filenames,
including ordinary `rpc_` and `gw_` keys, and files on other or unverified
filesystems are refused. Live-only sessions can still be removed when storage
confirms absence. JSONL tracks resets and deletes across handles within one
process; it does not provide cross-process writer fencing or crash-atomic files.
The operator Dashboard deletes gateway sessions only; use the owning interface
to delete RPC or channel sessions.

`/new` attempts that same durable cleanup even when prompt injection is
currently disabled, provided a durable session backend is attached. If that
backend returns a deletion error, the command reports failure and leaves the
live session intact. Legacy JSONL cleanup can treat an inaccessible transcript
as absent and reset the live session while the old transcript remains on disk.
JSONL does not store prompt attachments. When no durable backend is configured and
prompt injection is disabled, `/new` retains the legacy ephemeral reset
behavior because that runtime has no attached durable owner it can clear. The
same behavior occurs if persistence is configured but its backend fails to
open at startup: with prompt injection disabled, `/new` cannot remove old
durable rows in that state. After the backend is available again, reset the
session before relying on those rows or their attachments being gone.

## Chat database tools, upgrades, and downgrades

Each attachment row records its owning session incarnation. Reads and writes
use that binding, not just the reusable session key. Deleting or recreating
session metadata through a connection without SQLite foreign-key enforcement
(for example, an external database tool) cannot pass bound attachments to the
replacement session. Leftover orphan or mismatched rows are removed when the
session backend next opens; a write also removes that key's non-current rows
in the same transaction as its owner check and update.

At backend open, migration and reconciliation are automatic, transactional,
and idempotent. An unbound legacy row is attached to its key's current owner
only if that metadata exists; genuine orphans are deleted. Adoption preserves
valid content without rotating the owner, but cannot prove the row's original
lifetime. A legacy row that survived an earlier external delete-and-recreate
cannot be distinguished from valid retained context. Reset affected sessions
if that historical uncertainty is unacceptable. Already-bound mismatches are
stale, not legacy, and are removed rather than adopted.

A release without session-prompt support ignores the attachment table. Its
history clear does not remove attachments or rotate their owner, so retained
attachments can become active again after upgrading. Its deletion or expiry
may leave rows behind, but bound leftovers do not become visible to a new
owner and are removed at the next backend open. Before downgrading, reset or
delete sessions whose attachments must not return. After upgrading again,
reset sessions that were history-cleared while downgraded before resuming
their conversations.

Turning the feature off stops injection and tools; it deletes no stored
attachments. Do not run different binary versions concurrently against the
same session database. Legacy unbound writes are hidden until open-time
reconciliation and do not carry the current lifetime guarantee.

## Enable the feature

Both settings default to off. For native ACP and ZeroCode Code, enable:

```toml
[acp]
session_prompts_enabled = true
```

Restart the server and reopen the session after changing this setting.
ACP needs its native store even when Chat persistence is off. If the store
is unavailable, enabled session creation fails. Failure to load a collection
stops the turn before provider dispatch.

ACP stores attachments as children of the session row in `acp-sessions.db`.
Restart, load, resume, close, stop, disconnect and idle eviction retain them.
A terminal kill also retains them but prevents further use. Existing durable
row deletion cascades to attachments. Closing a Code pane does not erase them.
If the original agent is missing or disabled, the native ACP fallback agent
can resume ordinary history without receiving the original attachments or
access to the prompt tools. Restore the original agent to use them again.
This feature adds no ACP reset or delete command. To stop injection and tool
access without erasing the rows, disable the setting and restart the server.

In Code, ask the agent to set a prompt, inspect the exact one-time confirmation
and approve only the intended text. A list shows the change immediately.
The model receives the new system section on the next top-level turn.
Code continues to exclude long-term memory and never promotes the transcript
to memory. WebChat rows in the ACP database do not opt in through this setting.

For Chat, enable durable SQLite sessions and opt in separately:

```toml
[channels]
session_backend = "sqlite"
session_persistence = true
session_prompts_enabled = true
```

The default full built-in selection includes these tools when the prerequisites
above hold. With minimal tools, select their names explicitly:

```toml
[tools]
optional = ["session_prompt_list", "session_prompt_set", "session_prompt_delete"]
```

Selection does not enable the feature or grant execution permission. It controls
the mutation/list tools, not injection of already-stored prompts into an enabled
primary turn. Reload after changing tool selection.

RPC Chat sessions may set the `session/new` parameter `exclude_memory: true`
without losing these tools or their attached prompts. That option disables
long-term memory, not durable Chat-session metadata. ACP uses its own
setting regardless of the Chat configuration.

The gateway's operator WebSocket chat also requires gateway session persistence:

```toml
[gateway]
session_persistence = true
```

If `channels.session_prompts_enabled = true` but
`gateway.session_persistence = false`, WebSocket chat turns fail closed with
`SESSION_PROMPT_LOAD_FAILED` before provider dispatch on that path; they do not
proceed without the attached prompts. This combination is not rejected globally:
channel-only deployments, such as Matrix, can use persistent session prompts
without gateway session persistence. Enable gateway persistence and restart
the gateway before using the operator WebSocket path.

Scoped signed-in dashboard chats use the daemon's RPC Chat path instead. They
use its configured session backend and refresh their configuration at each
turn; the gateway persistence setting above does not select their backend.
Each scoped chat opens a fresh core session and closes it when the socket
closes. Closing does not delete its durable history or prompt attachments,
but a later scoped chat uses a different session. Scoped dashboard accounts
cannot reset or delete those sessions through the dashboard session endpoints.
Remove an attachment with `session_prompt_delete` while its chat is open, or
have an authorized operator remove the session. Expiry cleanup also removes it
when that cleanup is configured and runs; do not assume expiry is enabled.

An enabled configuration with another session backend is rejected. Prompt
attachments are not available to cron jobs, delegates, subagents, one-shot
requests, or auxiliary calls. The channel reply-intent classifier receives the
host prompt without the private attachment section, even when it uses a separate
provider; the primary request retains the complete section.
Turn-end [summary compaction](history-management.md#summary-compaction) also
omits private prompt sections and prompt-tool payloads from its summary input.

Independent transcripts started during a turn, including delegated agents,
subagents, inline runs, and SOP steps assigned to another agent, use their own system
prompt, without inheriting the parent's attached prompts. A same-agent inline
SOP step continues the primary turn's shared transcript without prompt-tool
access.
Unsupported prompt-tool calls are rejected before either dedicated or ordinary
approval, even when an inline step retains its parent's session identity.
Prompt-tool arguments and results are excluded from SOP step audit capture;
ordinary tool-call capture is unchanged.

## Agent tools

The current session receives three tools when the feature is enabled and
the tools are selected. Full selection includes them by default; minimal
selection requires their names as described above.

| Tool | Purpose |
| --- | --- |
| `session_prompt_list` | List the current session's attachments, including their contents. |
| `session_prompt_set` | Create or replace an attachment by symbolic ID. |
| `session_prompt_delete` | Remove one attachment by symbolic ID. |

`session_prompt_list` returns an error if its full JSON result exceeds the
configured `max_tool_result_chars` limit. It does not return a partial list.

These tools are direct-only: builtin/MCP skill aliases cannot target them,
and pipelines cannot execute them as child steps, even when their names are
explicitly included in the pipeline allowlist. Ordinary skill aliases and
pipelines remain available. Direct calls retain the approval and privacy
protections described below, including when mutation approval is disabled.

`session_prompt_set` accepts `id` and `content`. IDs must match
`[a-z][a-z0-9_.-]{0,63}`. A session may hold at most four attachments; each
content value is at most 2 KiB and their combined content is at most 8 KiB.

When `max_system_prompt_chars` is finite, `session_prompt_set` first checks
the proposed rendered collection against the largest captured host prompt for
the current primary turn. It rejects a collection that would not fit,
without writing it; the collection read, check, and update occur in one SQLite
transaction. This is best-effort admission, not the dispatch authority:
configuration or other turn inputs can still change after the snapshot is
computed. In that case, ZeroClaw fails the affected request before provider
dispatch rather than dropping attachments or truncating host context.

Same-agent SOP steps retain the primary transcript. If a later step's scoped
tool instructions exceed the budget, that step records a failure without
dispatching its request; the parent can continue on its intact prompt. Private
requests also recheck the limit after request-only host instructions are added.

If either the initial primary-turn check or a later request-only instruction
check prevents primary dispatch, the session cannot use its tools to repair the
collection. Best-effort admission does not reserve the later single-tool
instruction, so a collection accepted near the cap may still need this recovery.
Increase `max_system_prompt_chars` to recover access. For Chat, you can also
reset or delete the session to remove its attachments.

Changes take effect on the next top-level turn. The runtime appends a dedicated
`## Session Prompts` section to the host-built system prompt. Entries are JSON
encoded and marked as session continuity context; they cannot override system,
safety, authorization, tool, identity, or host instructions.

## Approval policy

Creating, replacing, and deleting an attachment require a one-time operator
approval by default. This gate is separate from ordinary tool approval and
cannot be bypassed by full autonomy, `auto_approve`, or an "always approve"
session allowlist.

The confirmation identifies the SQLite prompt domain, canonical session,
action, attachment ID, and, when setting content, the exact content and its
SHA-256 digest. If the active approval surface cannot show that binding, the
mutation is denied.

The preview visibly escapes control characters, Unicode format characters and
default-ignorable characters (including zero-width joiners, variation selectors
and Unicode tags) as `\u{...}`. Quotes, backslashes, newlines and tabs are also
escaped. This makes otherwise hidden proposed text inspectable; it can change
the displayed appearance of legitimate joined text or emoji. These encodings
apply to the session identifier and proposed content only in the confirmation:
stored content, its digest and later model context retain the original bytes.

Strict confirmations use literal previews on CLI, Matrix, Slack, Telegram,
Signal, Web and ZeroCode. They do not interpret proposed content as attachment
markers or rich-text instructions. Signal sends strict previews directly as
text, bypassing the media-marker processing used for ordinary messages and
approvals, so a proposed marker cannot upload a workspace file.
Slack and Telegram deny a confirmation that
cannot fit their message limit rather than truncating the proposed content.
Slack escapes mention/link control characters in strict previews. Telegram
uses preformatted text for proposed content, including an explicit preformatted
entity on its HTML-failure fallback. These are display encodings only: the
approved content and its digest remain unchanged. Ordinary approvals retain
their existing presentation.
Discord, Lark, Mattermost, WhatsApp Cloud, WhatsApp Web, direct ACP clients and channel
plugins cannot currently guarantee that literal preview and therefore deny
mutations when this policy is required. This does not disable ordinary tool
approval or change the separately configurable policy below. ZeroCode Code
uses the daemon RPC approval overlay, which supports one-time confirmation.

For Matrix, this guarantee covers the daemon's plain-text message: it does not
expand file markers, upload attachments, or format proposed text as rich text.
Client-side URL preview fetching is controlled by the Matrix client, not by
ZeroClaw. Disable link previews in the reviewing client if proposed URLs must
not be fetched before a decision.

The global setting is:

```toml
session_prompt_approval = "required" # default; the other value is "disabled"
```

An operator can override it for an existing risk profile:

```toml
[risk_profiles.trusted]
session_prompt_approval = "disabled"
```

`disabled` turns off only this additional content-bound confirmation. Existing
Read/Act authorization and ordinary risk-profile approval rules still apply.
This is an operator configuration decision; an agent cannot change the active
policy during a turn.

This mode is unsuitable where untrusted model or user input can create
attachments without the operator accepting that risk. With ordinary
auto-approval or full autonomy, prompt mutations may proceed without an
operator seeing the proposed content. Text influenced by a web page, file, or
inbound message can then persist in later system prompts across daemon
restarts until the attachment or owning session is removed.

Approval-policy changes follow the existing configuration-generation boundary:
RPC sessions, including scoped signed-in dashboard chats, refresh their
configuration at turn entry; operator WebSocket connections retain their
construction generation until reconnect, and channel runtimes require restart.
Reconnect or restart the affected surface after tightening this policy. Operator
WebSocket feature availability is checked separately on each turn; that check
does not refresh its approval policy. Update Web and
ZeroCode clients together with the daemon so strict requests do not display an
obsolete "always approve" action. The daemon rejects that action from older
clients without granting or consuming the pending one-time confirmation.

## Privacy boundary

Prompt content is opaque. It is sent to the model as part of the system prompt
and returned by an explicit `session_prompt_list` call, but it is omitted from
generic tool events, receipts, progress, telemetry, and observer records.
Generic completion records for these mutation tools are intentionally omitted,
including when an operator has selected `session_prompt_approval = "disabled"`
and ordinary auto-approval permits the call; this keeps the opaque content out
of generic sinks at the cost of less detailed completion visibility. The
explicit list result, provider request and dedicated operator confirmation are
the content-bearing surfaces. Durable session transcripts and retained/export
copies also replace
the prompt-mutation tool exchange with a redaction marker rather than storing
the opaque arguments or results. This redaction is the restart boundary: after
loading a retained transcript, the model does not recover the hidden tool
exchange from history, but the attached prompt collection itself remains
available through the session metadata and the next injected system prompt.

Private-result provenance survives the agent's typed history and later native
or text requests, including when a tool hook changed an ordinary call into a
prompt-tool call. The original call name does not make that result public.

Modifying `before_llm_call` hooks are not called for requests carrying attached
prompt text or session-prompt tool exchanges, including programmatically
registered handlers. Such requests dispatch as prepared: hook transformations,
model changes, and cancellation do not run. The void `on_llm_input` callback
still receives its masked export view; provider working history is not masked.
The same conservative export classifier governs this exclusion, so literal
attachment headings or, while the feature is enabled, invocation-like assistant
text can also skip modifying hooks. Host-marked private results remain excluded
after the feature is disabled. Ordinary requests and restored redaction
placeholders retain normal hook behavior. Alternative prompt-hook policies require a separate
architectural decision.

Avoid a standalone `## Session Prompts` heading in custom host prompt text,
including workspace files and skill or tool descriptions. Host tool-format and
prompt-framing updates treat the first
occurrence of this heading, preceded by a blank line, as the start of the private
attachment section. A matching heading in custom host text can therefore leave
later host instructions unchanged, even when session prompts are disabled. For
example, batch-tool instructions can remain alongside a single-tool instruction.
Diagnostic and export views also mask host text from that heading onward.
Dispatch still rejects disallowed multi-tool calls, but conflicting instructions
can cause a failed turn; a client may retry. Use a different heading in host text;
this limitation does not grant attachments higher priority than safety policy.

Masking does not remove content-derived fingerprints. Generic approval and
audit arguments can include the attachment's full `content_sha256`; LLM request
telemetry can include a truncated `system_sha256` covering the system prompt,
including its attachments. These hashes do not reveal the text directly, but
can help someone with access to those records confirm guessed, low-entropy
content. Do not treat this masking boundary as protection against such guesses.

Disabling prompt injection does not make previously sensitive exchanges public:
retained/export copies still redact host-marked results and their associated
assistant record. Ordinary unmarked conversation remains intact. Disabling the
feature stops subsequent attachment injection, but does not rewrite the active
provider's working history or retroactively remove earlier exchanges from it.

Export redaction can also omit ordinary tool results that share a result carrier
or call batch with a sensitive prompt tool. Restored transcripts do not recover
that omitted tool plumbing. The active provider history remains intact; this
conservative masking does not reconstruct a separate transcript for each tool.
