# Multi-agent setup walkthrough

This is the operator-side companion to the [Agents section](./overview.md). Follow it to add a second agent to an install, configure cross-agent memory access, and put both agents in a peer group on the same channel.

Background: each agent has its own workspace dir at `<install>/agents/<alias>/workspace/`, picks one memory backend at creation (immutable), and is gated by a `[risk_profiles.<profile>]` entry.

Throughout this walkthrough the existing single agent is called `primary` (substitute whatever your install actually uses) and the new agent being added is `researcher`.

## Prerequisites

- A configured `[agents.primary]` entry with a working `model_provider`, `risk_profile`, and at least one channel binding.
- A `[risk_profiles.<name>]` entry the new agent will inherit. Reusing `primary`'s profile is fine for most uses; pick a stricter alias (e.g. `hardened`) if the new agent has a different trust surface.

## Add a second agent

Add another agent through the gateway dashboard, zerocode, or `zeroclaw config set`. The runtime creates `<install>/agents/<alias>/workspace/` on first agent-loop entry. On every start the agent loop injects the workspace identity files that exist into the system prompt: `AGENTS.md`, `SOUL.md`, `TOOLS.md`, `IDENTITY.md`, `USER.md`, then `BOOTSTRAP.md` (first run only) and `MEMORY.md` (main session only). `HEARTBEAT.md` is also a workspace personality file but it is read by the heartbeat engine, not injected into the prompt. The dashboard's personality editor exposes `SOUL.md`, `IDENTITY.md`, `USER.md`, `AGENTS.md`, `TOOLS.md`, `HEARTBEAT.md`, and `MEMORY.md` for editing. Create and edit those files to give the agent its persona. (`BOOTSTRAP.md` is a first-run scaffold the agent reads once and removes; the editor does not expose it.)

In ZeroCode's native Code sessions, personality text stays fixed after the first
prompt build that loads personality files or a valid AIEOS identity. Edits and
deletions, including removal of `BOOTSTRAP.md` after the first-run ritual, take
effect after `/reload-context` or in a new live agent. After the ritual finishes,
run `/reload-context` while no turn is running to remove the bootstrap
instructions from the current prompt. This explicit reload preserves the
provider's cache prefix until you choose to change it. A changed prompt may
reduce cache reuse on the next request.

A failed personality-file read or a reload that loses all previously captured
personality files reports an error and keeps the previous context. An initial
build with neither personality files nor a valid AIEOS identity does not cache
that empty result, so the next build tries again. The snapshot lives only in the
`Agent` instance and is not saved with session history. Resuming a session in a
fresh agent, such as after a daemon restart, reads the files again. The CLI loop
and channel prompt paths keep their existing file-loading behavior.

{{#config-where agents}}

## Recover workspace instructions

In a private terminal, choose a configured agent and run the following commands
with an agent-runtime build. Capture starts off. On first enable, store the
displayed recovery key outside the install and every agent's reach, then re-enter
it at the hidden prompt. Keep terminal recording and screen sharing off.
Losing the key makes existing versions unreadable.

```sh
zeroclaw identity-history --agent primary enable
zeroclaw identity-history --agent primary list
zeroclaw identity-history --agent primary restore 1
```

Use a version number from the list, which shows the newest entries first with
UTC timestamps. Enter the recovery key to compare the current file with that
version. Review the escaped diff for secrets and unwanted instructions before
confirming. Declining leaves the file alone. Restoring saves the current
contents first. To undo, list versions again and restore that new entry.
An intervening edit or purge invalidates the preview. Run the comparison again.
Stop other editors during recovery since an external writer can still race the
final rename. Reload the live agent's context when ready.

Only a change to an existing workspace-root `SOUL.md` or `AGENTS.md` through
native `file_write` or `file_edit` in a persistent workspace qualifies. Dashboard
and RPC editor saves, shell commands, external edits, subdirectories and
memory updates do not create versions. Capture also requires an available
native `file_read` without a pending approval and a readable path that matches
the agent's read patterns. An authorized write without that read access
proceeds without history. Recovery checks the configured agent's current
read and write permissions. Keep both files as regular UTF-8 text files.

```sh
zeroclaw identity-history --agent primary disable
zeroclaw identity-history --agent primary purge
```

Disabling stops capture. Enable again with the same key to restore. Purge
asks for confirmation, deletes both files' history and the public key, and
leaves capture off. The current files stay intact. Purge before moving or
retiring a workspace. Agents sharing a canonical workspace and data directory
share one history.

The private journal under `<data_dir>/.zeroclaw-identity-history-v1/` holds
at most 1 MiB per workspace across both files, including encrypted data and
metadata. The oldest entries go first. Entries expire after 30 days. The daemon,
standalone agent and `zeroclaw channel start` check on startup and hourly,
even while idle or after capture is disabled. Access also checks expiry.
Offline time counts toward age. Memory retention is separate.
An overwrite that qualifies for capture requires both versions to be UTF-8
and at most 750 KiB each so that recovery can also save the displaced version.
If validation or preservation fails, the overwrite stops.
An interrupted replacement can leave a version identical to the current file.
Recovery never replays a write automatically.

The agent only needs the public key to encrypt versions. The local terminal
can reveal sensitive content, including in scrollback. Protect the data
directory with OS permissions and isolate untrusted shell processes from it.
An unrestricted process running as the operator could tamper with future
capture or delete history. Purge cannot erase backups or terminal copies.

## Bind a channel

Without a channel the agent has nowhere to listen. Bind one via the agent's `channels` list, then restart the daemon. The agent picks up its channel on next start.

## Cross-agent file access

An agent starts with its own workspace. The filesystem policy also allows reads from the shared skills directory and can grant access to additional roots. You can grant one agent access into another agent's workspace (configured via the gateway, zerocode, or `zeroclaw config set`). The grant lives in the `workspace.access` map of the agent that receives it; the modes are listed under [Workspace](./filesystem.md#workspace). `file_edit` reads the file before changing it, so it needs `read_write`. For example, to give `researcher` read and write access to `primary` and read access to `archivist`:

```toml
[agents.researcher.workspace.access]
primary = "read_write"
archivist = "read"
```

Effective behavior:

- `file_read` from `researcher` can read both `<install>/agents/primary/workspace/` and `<install>/agents/archivist/workspace/`.
- `file_write` and `file_edit` from `researcher` can write into `<install>/agents/primary/workspace/` but **not** `<install>/agents/archivist/workspace/`.

POSIX device files (`/dev/null`, `/dev/zero`, `/dev/random`, `/dev/urandom`) are always readable, no per-agent config needed.

## Cross-agent memory access

Same-backend only. To let `researcher` recall memories that `primary` wrote, both agents must use the same memory backend (e.g. both `sqlite`). The schema validator rejects entries that point at a sibling on a different backend; the runtime never sees a cross-backend allowlist by the time it builds the per-agent memory wrapper.

The legacy string form grants every category:

```toml
read_memory_from = ["primary"]
```

For least-privilege sharing, use one typed grant per source agent and list the
exact category names that may be recalled:

```toml
read_memory_from = [
  { agent = "primary", categories = ["core", "family"] },
]
```

An omitted `categories` field is unrestricted. An explicitly empty category
list is rejected, and unknown category names match nothing. Grants are
non-transitive: a sibling's own grants do not broaden the caller's view.
Category-scoped grants require a backend that preserves per-row categories;
the Markdown backend rejects them during validation and again at memory
factory construction.

The bound agent always sees its own rows; the allowlist is purely additive. There is no way to *hide* an agent's own rows from itself.

## Turn off automatic memory recall

By default every turn of an agent carries a `[Memory context]` block of recalled memories. To turn that block off for one agent, set `auto_recall` in its memory table:

```toml
[agents.researcher.memory]
auto_recall = false   # default: true
```

The agent then consults memory only when it calls the memory tools (`memory_recall`, `memory_store`, ...). Autosave and the workspace `MEMORY.md` in the system prompt are not affected, and other agents keep their own setting. `memory_recall_limit = 0` cannot express this: it means unlimited, not none.

## Peer group on a shared channel

Two agents become "peers" (each can address the other on a channel) only when **both** appear in the same peer group. See [Peer Groups](../channels/peer-groups.md).

`external_peers` lists humans or external bots the group expects on the same channel; the runtime accepts inbound from those usernames as cross-agent traffic. `ignore` is a per-group blocklist that subtracts from the resolved peer set every member sees, useful for excluding a specific bot account that's noisy.

The schema validator at config load enforces:

1. Every member's `channels` list includes the group's `channel` (an agent that doesn't listen there can't peer there).
2. Every member is a configured agent (no dangling references).
3. `read_memory_from` does not point at the agent itself.
4. Each source agent appears at most once in `read_memory_from`; combine all
   categories into that one grant.
5. `read_knowledge_from` names only configured siblings and never the agent itself.

If an existing knowledge database predates per-agent attribution, a single enabled
agent inherits it automatically. With multiple enabled agents, set
`knowledge.legacy_owner_agent` to the enabled agent that should own those rows;
until then the `knowledge` tool fails closed and is not registered.

## Inspect the install

Every configured agent lives under an `agents.<alias>` entry with its risk profile, model provider, memory backend, and channel set.

{{#config-where agents}}

> The `zeroclaw agents` lifecycle commands perform the full owned-state cascade only in builds with `gateway` and `agent-runtime` enabled, including the standard distributed binary. A reduced-feature CLI still changes config but prints that owned state was not cascaded. Use the gateway dashboard or a binary with both features enabled for the operations below when owned state exists.

## Rename an agent

Use the rename control for the agent under **Config > Agents** in the gateway dashboard, or run:

```sh
zeroclaw agents rename researcher analyst
```

Both surfaces rewrite references to the alias, persist the config, move the default per-alias workspace, and re-point owned memory, knowledge graph, cron, ACP, and session state. Custom workspace paths do not move because they are not derived from the alias. The reserved `default` alias cannot be renamed from or to.

Read any warnings in the response. The config rename commits before workspace and owned-state migration, so warnings identify a side effect that still needs attention. Once the old alias is removed, the gateway, RPC and CLI cannot retry the rename: old state and an existing destination cannot prove where a rename committed. Preserve the remaining state and investigate the warnings before recreating the old alias or removing the destination. Automated recovery of an incomplete committed rename is not supported. [Issue #10373](https://github.com/zeroclaw-labs/zeroclaw/issues/10373) tracks a shared recovery contract for all three surfaces.

## Delete an agent

Use the delete control under **Config > Agents**, or preview and apply the CLI operation:

```sh
zeroclaw agents delete researcher --dry-run
zeroclaw agents delete researcher --yes
```

1. Review the impact preview and clear every blocker it reports. Common config blockers are an enabled heartbeat owned by the agent, an enabled channel binding that no other enabled agent owns, and a permission profile that names the agent in `allowed_agents` (a `"*"` entry does not block). The preview also lists soft references that the cascade will remove automatically.
2. End any live ACP sessions. The dashboard includes them in its preview; the CLI verifies them when `--yes` executes, after the config-only `--dry-run` preview.
3. Confirm the dashboard deletion or run the CLI command with `--yes`. The operation removes the agent and soft references from config first, then runs the owned-state cascade.
4. Inspect `<data_dir>/agents/_deleted/<alias>-<timestamp>/` and the gateway logs before relying on the archive or cleanup result.

The owned-state cascade attempts to:

- move the configured workspace into the deletion archive;
- write exported memory, knowledge graph, cron, and ACP data under `cascade/`;
- purge the agent's memory and knowledge rows and cron jobs;
- remove its non-live ACP sessions;
- clear agent attribution from retained conversation sessions; and
- write `manifest.json` with counts and surfaced warnings.

These side effects are best-effort. An export or archive-file write can fail while later cleanup continues. Verify the applicable `workspace/`, `cascade/*.json`, and `manifest.json` entries instead of assuming the archive is complete. The CLI prints surfaced cascade warnings. The delete API also returns them, but the dashboard does not currently display them; dashboard operators must check the gateway logs as well.

> Do not replace this flow with direct TOML edits, `zeroclaw config set`, manual workspace deletion, or SQL deletion. Those paths do not run the gateway's reference and owned-state cascade.

There is no automated restore command. Keep the deletion archive until you no longer need it for inspection or manual recovery.

## Verify

Look at the merged log stream; every line should now carry `[<alias>]` or `[system]` prefixes:

<div class="os-tabs-src">

#### sh

```sh
zeroclaw daemon 2>&1 | grep '\[researcher\]'   # researcher's lines only
zeroclaw daemon 2>&1 | grep '\[system\]'       # boot/migration/scheduler lines only
```

</div>

On POSIX, an allowed `file_read /dev/null` succeeds with an empty result. To check a boundary, try reading a sibling file outside all of the agent's permitted roots and writing to a sibling for which its only grant is `read`. Both operations should be refused. Messages can include `Path blocked by security policy` and `Path escapes workspace directory`, depending on the check.
