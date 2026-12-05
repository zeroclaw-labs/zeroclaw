# Running agents

Because there is no privileged "the agent," every command that drives an agent
names which one. Agents coexist; you address one by its alias.

## Addressing an agent

On the CLI, the agent alias is required, there is no default agent:

<div class="os-tabs-src">

#### sh

```sh
zeroclaw agent -a <alias> -m "hello"
```

</div>

The alias is the `<alias>` half of an `[agents.<alias>]` block. For the full CLI
surface and every flag, see the generated
[CLI reference](../reference/cli.md).

## Native-language aliases

For example, name an agent `审核助手` with the TOML key `[agents."审核助手"]`. Use the same spelling in agent references, CLI arguments, and dotted config paths such as `agents.审核助手.enabled`.

New aliases use up to 63 UTF-8 bytes. Start with a letter or decimal digit and end with a letter, digit, or combining mark. Hyphens and underscores can appear inside the name. Pick names that are distinct after Unicode normalization and case folding. Use a different name if the alias is reserved or contains spaces, formatting characters, or path separators.

### Repairing legacy agent aliases

Before upgrading or after moving an install, use the target ZeroClaw version to run `zeroclaw --config-dir <install> config check-agent-aliases`. Run it against the destination filesystem, with the service's environment and account. Add `--json` for automation. Environment-created entries and fields overridden by the service environment appear in the report. Exit 0 means the alias and workspace inspection passed, exit 1 identifies an alias that needs repair, and exit 2 means the check is incomplete. An unused agent without a workspace can produce exit 2. ZeroClaw checks the actual directory when it opens or creates it.

An existing alias can carry a portability warning and still work on its current filesystem. Keep its exact spelling when editing references. If the check reports an ambiguous identity, it shows the affected aliases and paths. Resolve the ambiguity before using those agents:

1. Stop the service and its supervisor. Take a recoverable backup of the config, workspaces, and relevant session, memory, or scheduler stores. Include separately mounted workspaces or external stores that the affected agents use.
2. Choose a distinct portable alias. Check the exact references in the config, including peer groups, delegates, workspace grants, and permission profiles. Inspect service environment overrides too. If two names already resolve to the same directory, establish which agent owns that data or restore separately known data from a backup before moving anything.
3. On an install where the source ownership is clear, `zeroclaw agents rename <old> <new>` can rewrite supported references and move the agent's default workspace. Read the output for warnings and verify durable state separately. When the source is ambiguous, repair the config and workspace mapping offline with the backup available. Preserve custom workspace overrides when they still point to the intended location. Check retained sessions before resuming them. For example, an ACP session keeps its saved working directory after its owning alias changes. If that path no longer resolves to the intended workspace, start a new session there and keep the original state in the backup.
4. Rerun the preflight against the same install before restarting. After restart, check the exact alias in `zeroclaw agents list` and inspect a known file in its workspace through an authorized connection.

## Coexistence and isolation

Agents run side by side from one install. Each one keeps its own workspace,
memory, and identity (see [Filesystem components](./filesystem.md)), so by
default nothing one agent does leaks into another. They share only what their
config references share, a provider, a channel, a bundle.

Cross-agent workspace grants apply once the target has a workspace directory. If you set a grant before that directory exists, initialize the target workspace and reopen the granting agent's session so it picks up the grant.

There are two ways one agent reaches another, each separately gated:

- **Messaging** on a shared channel: two agents can address each other only
  where they share a [peer group](../channels/peer-groups.md).
- **[Delegation](./delegation.md)**: an agent can hand a task to another agent only when **both**
  conditions hold, its own risk profile's `delegation_policy.mode` is `allow`
  (the default is `forbidden`), **and** the target agent shares the **same risk
  profile**. Delegation never crosses trust tiers, an agent on a hardened
  profile cannot delegate to one on a permissive profile. The shared risk
  profile is itself the allow-list: the delegate roster offered to the model is
  exactly the other agents on the caller's profile, and only when delegation is
  permitted. See [Delegation & SubAgents](./delegation.md) for the full gate
  behavior and the exact refusal messages.

When an agent needs a one-off helper instead of an existing peer, it spawns an
ephemeral [SubAgent](./delegation.md) that inherits its identity and
security policy for a single task, then disappears.

## Agents in zerocode

[zerocode](../zerocode/overview.md) is the terminal UI for driving agents. Two
panes put an agent in front of you:

- The **Code** pane runs an agent against your working tree for coding tasks.
- The **Chat** pane is a conversational view of an agent.

Both panes drive a specific agent, and zerocode can give each agent its own
colour palette so you can tell them apart at a glance, see
[Per-agent themes](../zerocode/themes.md#per-agent-themes-code--chat-panes). The
**Config** pane is the preferred place to add and wire agents without editing
files by hand.

## Operating multiple agents at once

`zeroclaw daemon` brings up every enabled agent together, each answering on its
own channels. Adding an agent is additive: define a new `[agents.<alias>]`
block, wire its references, and it joins the running set, the existing agents
are untouched.

For the runtime internals, the permission model, the memory model, and the
agent loop, see [Runtime internals](./internals.md).
