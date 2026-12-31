# Runtime internals

This page is the architecture-depth companion to the rest of the Agents
section: how the runtime enforces per-agent permissions, scopes memory, and
attributes logs. For configuring and running agents, start at
[Agents](./overview.md); for the schema-level field reference, see
[Config](../reference/config.md); for live setup steps, see
[Multi-agent setup](./multi-agent-setup.md).

## Permissions model

Each agent's effective `SecurityPolicy` is built by `SecurityPolicy::for_agent(config, alias)`:

1. Start from the agent's risk profile (`[risk_profiles.<profile>]`).
2. Set the boundary to the per-agent workspace dir (`<install>/agents/<alias>/workspace/`).
3. Walk `[agents.<alias>.workspace.access]`:
   - `Read` → sibling's workspace lands in the read-only allowlist.
   - `Write` → sibling's workspace lands in the write-only allowlist.
   - `ReadWrite` → sibling's workspace lands in the read-write allowlist.
4. If `[agents.<alias>.workspace.unrestricted_filesystem]` is `true`, flip `workspace_only` off.

The read-only allowlist is honored by `file_read` and other read-side tools, including `git_operations` status, diff, log, branch, stash-list, and worktree-list commands. Worktree list returns only entries whose worktree path resolves and whose Git metadata can be validated through the applicable read grant. The read-write allowlist gates `file_write`, `file_edit`, write-classified `git_operations` commands (including worktree add/remove/prune), and the shell tool's path-touching invocations. A write-only sibling workspace is not available to `git_operations`: Git must read repository metadata before any operation. Worktree targets and linked-worktree `.git`/`gitdir`/`commondir` metadata must be within the applicable grant. `git_operations` rejects symlinks anywhere in that metadata instead of following them, even when their eventual target would otherwise be allowed. Git invocations discard inherited `GIT_*` variables; configure commit identity in repository or global Git configuration rather than environment variables. Read-only commands suppress repository-configured executable integrations and mailmap identity resolution; their fixed log format also uses raw author fields, so those commands never read `.mailmap` or `mailmap.file`. They prohibit Git transport and disable implicit promisor-object fetches, so a read that needs an unavailable partial-clone object fails instead of launching repository-selected transport. Write commands retain ordinary Git hooks and filters when the operator grants read-write access, and apply the configured per-agent sandbox boundary. With `[runtime] kind = "docker"`, write-classified `git_operations` commands are rejected before any write-classified Git command is launched because Git does not enter the runtime container; read-classified commands are unchanged, and the shell tool remains the in-container command path. In native runtime mode, a no-op sandbox therefore does not confine Git. Only the Landlock backend extends that sandbox to configured sibling roots; other sandbox backends can reject writes outside the agent workspace, mount the workspace read-only, omit the workspace, or hide global Git configuration. See [Sandboxing](../security/sandboxing.md) for backend behavior. POSIX device files (`/dev/null`, `/dev/zero`, `/dev/random`, `/dev/urandom`) are always readable so shell idioms keep working without per-agent config.

`file_upload` and `file_upload_bundle` require read access to each file before
sending it. `file_edit` requires both read and write access because it reads the
existing content before replacement, including when it returns a match
diagnostic. A `Write` grant still permits `file_write` to deposit content, but
does not permit uploads or edits that inspect existing content.

SubAgent spawns enforce the rule that a child cannot escalate beyond its parent. The validator's full axis list and the budget-sharing behavior are documented at [Delegation → Permission inheritance](./delegation.md#permission-inheritance).

## Repeated tool calls

Configured Agent turns use the root `[pacing]` policy, refreshed from live config at the start of each turn. With loop detection enabled, identical successful calls and results receive at most one advisory per turn; polling and changing results can continue. Identical completed failures reach a correction at `loop_detection_max_repeats`, which defaults to three. The next provider request receives that correction and may make one further identical retry. If it fails identically without another useful completed call in the round, the turn returns a visible stop reason and preserves every completed result. A successful retry or changed approach can continue, and a new user turn starts with a fresh retry budget.

This result-aware guard uses `loop_detection_enabled`, `loop_detection_max_repeats`, and `loop_ignore_tools`. Tool identity and ignore matching use the executed tool's canonical name, so an activated tool's short alias and full name share one retry budget. The legacy channel detector retains its window, no-progress and elapsed-output checks; `loop_detection_min_elapsed_secs` does not delay Agent failure recovery.

Approval denials, hook cancellations and unavailable tools do not count as executed failures. Standalone Agent builders without full or live config retain disabled pacing. Legacy channel loop detection is unchanged.

## Single-tool rounds

Single-tool rounds request at most one native tool call per provider response. The existing agent loop executes that call, records its result, and asks the provider for the next response within the same user turn. The model may narrate between calls, but narration is not required or generated by ZeroClaw.

This mode is off by default. In ZeroCode Config, set `runtime_profiles.<profile>.single_tool_rounds` to `true` and select that profile with `agents.<alias>.runtime_profile`. An unset value or `false` keeps batch behavior. The setting is independent of `parallel_tools`, which controls execution concurrency for an admitted batch rather than how many calls the provider may return.

Only [supported provider routes](../providers/configuration.md#single-tool-round-support) activate the policy. If the selected route or any reachable fallback lacks support, ZeroClaw keeps batch behavior and displays a limitation notice once per turn. Under an active policy, a response containing multiple native or recovered tool calls fails before any of those calls execute or enter tool-exchange history. Usage from the rejected provider request still counts toward token and cost accounting. Streamed narration may already be visible; ZeroClaw does not replay a violating response.

Tool approval, receipts, cancellation, and iteration limits keep their existing behavior. Sequential calls can require more provider requests, increase latency, and reach `max_tool_iterations` sooner. To roll back, set `single_tool_rounds` to `false` or unset it in the selected runtime profile.

## Memory model

Each agent has its own `Arc<dyn Memory>` instance. The factory (`zeroclaw_memory::create_memory_for_agent`) dispatches by backend kind:

- **SQLite / Postgres**: shared install-wide store. The `agents` table maps alias → UUID, and the `memories` table carries `agent_id` referencing that UUID. The factory wraps the inner backend in `AgentScopedMemory`, which stamps the bound agent's UUID on every store via `store_with_agent` and filters every recall via `recall_for_agents` with the resolved allowlist. Structured grants can further filter each sibling to exact category names; the bound agent always sees all of its own categories.
- **Markdown**: per-agent dir. Each agent's `MarkdownMemory` writes to `<install>/agents/<alias>/workspace/MEMORY.md` and `memory/YYYY-MM-DD.md`. Because Markdown does not preserve per-row custom categories, the config validator and factory reject category-scoped grants for this backend; only unrestricted sibling grants are accepted. The wrapper still filters any direct peer construction defensively.
- **Qdrant**: shared collection, payload-keyed. The `agent_id` payload field is the per-agent attribution; `recall_for_agents` over-fetches and post-filters by payload.
- **None**: the runtime keeps a no-op backend. Explicit `memory/store` requests report that persistence is disabled. When auditing is enabled, the attempt is still recorded.

SQLite applies category and session filters before returning the full list of matching entries. `zeroclaw memory list` paginates that list by last update, newest first. An export or a batch clear can include matches beyond the first page.

`zeroclaw memory clear` accepts either `--key` (an exact key or unique prefix) or `--category`. Supplying both stops the command before deletion, even with `--yes`. Omitting both selects all entries for a batch clear.

An agent can recall a sibling’s shared notes. When automatic consolidation merges a duplicate update or fact, it chooses a merge target only from the writing agent’s own notes.

Cross-backend cross-agent memory is not supported: the schema validator at config load rejects `read_memory_from` entries that point at a sibling on a different backend. Category grants are exact-match and non-transitive; an unknown category matches no rows.

The knowledge graph (the `[knowledge]` tool store) follows the same attribution model on one install-wide SQLite file. Every node and edge carries the writing agent's alias in an `owner_agent` column; the tool binds the calling agent's identity at registration and scopes every action to rows that agent owns plus rows owned by aliases in the agent's `workspace.read_knowledge_from` allowlist. That allowlist is validated like `read_memory_from` (no self-reference, no dangling alias) but has no backend-compatibility rule because the knowledge store is a single shared file rather than a per-agent backend. A disabled but still configured sibling is a supported read source for its retained knowledge; the explicit grant remains directional and does not start that agent.

Pre-attribution rows have no owner and fail closed. Startup assigns them automatically when exactly one agent is enabled. In a multi-agent install, the tool remains unavailable until `knowledge.legacy_owner_agent` names an enabled agent. The runtime warns with the alias and assigned row count; remove the key after the initial migration so later unowned imports or rollback-written rows are not silently assigned to that alias. After assignment, normal allowlists control any sharing.

SQLite and Postgres update an existing key for the same owner in place. SQLite checks `memory.policy.max_entries_per_namespace` and `memory.policy.max_entries_per_category` independently in the write transaction. If you lower a limit below the current count, you can still edit active entries in that scope. Adding an entry or moving one into a full or over-limit scope requires a free slot. Read-only namespaces still reject updates. Postgres reports zero entries per scope during preflight and does not enforce these limits.

## Rename and delete lifecycle

Use the gateway dashboard's agent controls or the dedicated `zeroclaw agents` CLI for rename and delete. In the standard build with `gateway` and `agent-runtime` enabled, both surfaces run the initial reference and owned-state cascades; directly removing or re-keying `agents.<alias>` in TOML or through a generic config setter does not. A reduced-feature CLI still updates config references but warns that owned state was not cascaded, so use a build with both features enabled for lifecycle operations.

Both operations make the config change durable before running owned-state side effects. Rename rewrites config references first, then moves the default per-alias workspace and re-points memory, knowledge graph, cron, ACP, and session state. Delete first refuses hard references and live ACP sessions, then removes the config entry and soft references before attempting workspace archival; recoverable memory, knowledge, cron, and ACP export-before-purge; and session-attribution clearing. Inspection, listing, or archive-write failures retain the affected store for a repeated delete. While knowledge owned by the alias remains, or the knowledge store cannot be inspected, creating the alias again is refused, whether explicitly or through a property write that would create the agent, because the new agent's scope would otherwise read that knowledge. Residue in other stores does not block recreation, so retry the delete until it converges before creating the alias again. An environment override that names the alias is applied at config load without this check.

The post-persist side effects are best-effort and report surfaced failures, but archive-file write failures may appear only in gateway logs. Delete retries use the shared residue resolver. After a rename commits its config change, none of the lifecycle surfaces can safely retry with the old alias absent. The existing destination and old owned state do not establish where an earlier rename committed. Preserve the remaining state; there is no supported automated recovery for an incomplete committed rename. [Issue #10373](https://github.com/zeroclaw-labs/zeroclaw/issues/10373) tracks a shared committed-rename recovery contract across these surfaces. After deletion, verify the archive contents and logs before relying on the archive for recovery. Automated restore is not supported.

See [Multi-agent setup walkthrough](./multi-agent-setup.md#rename-an-agent) for the current controls, blockers, archive layout, and operator checks.

## Not supported today

1. Cross-backend cross-agent memory access (e.g. SQLite agent reading a Postgres agent's rows).
2. Automated restore from an agent deletion archive.
3. Per-agent secret namespacing: there is a single workspace-wide `SecretStore`.
