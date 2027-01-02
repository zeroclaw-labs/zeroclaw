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

## Coexistence and isolation

Agents run side by side from one install. Each one keeps its own workspace,
memory, and identity (see [Filesystem components](./filesystem.md)), so by
default nothing one agent does leaks into another. They share only what their
config references share, a provider, a channel, a bundle.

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

## Trying native Turso memory

The standard `dist` and `all` builds include Turso. SQLite remains the default;
choosing Turso does not migrate an existing store. Start with a **fresh test install**.
If building from source with Cargo defaults, add `--features memory-turso`.
In that install's existing config, select Turso both for the shared store and for
its participating agents. For example, for an already configured `scribe`:

```toml
[memory]
backend = "turso"
embedding_provider = "none"
search_mode = "bm25"

[agents.scribe.memory]
backend = "turso"
```

To check a fresh install, have `scribe` store a note with a distinctive word.
Exit, start a new `scribe` process, and recall that word. The original note
should come back; a second Turso agent without a read grant should get no hit.

The same binary can create either Turso journal mode. Under `[memory]`, omit
`turso_journal_mode` or set it to `"mvcc"` for overlapping writes; set it to
`"wal"` for a single writer at a time. Both use `synchronous=FULL`. To compare
them, use separate fresh data directories. Reopen each store with its original
mode: changing the setting does not convert a store or change SQLite's journal.
When namespace or category quotas are enabled, both modes serialize quota-checked
writes so two writers cannot claim the last slot. An active entry keeps its slot
in each unchanged scope, even after a limit is lowered.

This preview pins native Turso `0.9.0-pre.6`, enables native full-text
search, and stores data under `<data_dir>/turso-memory/`. It is for one running
ZeroClaw process at a time. The normal build still defaults to SQLite. No
storage alias, remote service, or session-backend change is needed. A binary
without the feature rejects a Turso agent turn; it does not write the note to
Markdown or SQLite instead. With agents configured, both `gateway start` and
`daemon` open the selected Turso store before serving requests. If it cannot be
opened, startup fails rather than accepting requests with memory disabled.
The preview is intentionally not in quickstart.

A named agent can mark its own shared notes as replaced by another active
note it owns. A read grant does not allow this write. The old note stays in
history, linked to the replacement’s ID, but leaves recall. To preserve that
history, writing to a superseded key returns an error. Update the active note
or use a new key instead.

Use the agent's `memory_store` and `memory_recall` tools, then exit and recall
from a new process. Agent grants, the memory policy and optional audit wrapper
still apply. To try hybrid recall in a **separate fresh test store**, set these
three embedding fields and the search mode under `[memory]`:

```toml
embedding_provider = "custom:http://127.0.0.1:8766"
embedding_model = "all_minilm_l6_v2"
embedding_dimensions = 384
search_mode = "hybrid"
```

The model ID and vector width above are examples. Set them to the model served
by your credential-free, OpenAI-compatible loopback endpoint and its output
width. ZeroClaw does not install the model. If the model requires a query
prefix, set `embedding_query_prefix`; it applies to searches, not documents. Only shared notes are embedded. Hybrid recall
scores eligible vectors exactly in Rust and merges them with native keyword
results; no vector index or background backfill. To repair missing embeddings
without rewriting notes, stop every ZeroClaw process using this test store and
run `zeroclaw --config-dir <test-config-dir> memory reindex` with the embedding service available.
This operator command processes active shared notes across agents, not private
notes or the full-text index. Repairs commit one at a time: if interrupted, rerun
the same command. It skips already embedded notes, does not replace a newer
revision, and reports incomplete inference as an error. Three consecutive inference
failures stop the pass early rather than repeatedly calling an unavailable model.
Keyword and embedding preview
stores have distinct schemas: do not toggle an existing store between modes.
An embedding store must reopen with the same endpoint, model ID and dimensions.
To change models, embed the notes from text in a fresh store, even when the
old and new models have the same output width.
Typed memory, SQLite row retention and other bulk CLI operations are unsupported.
Do not use it for irreplaceable notes: switching back to SQLite does **not**
move Turso writes, and this preview has no supported live backup or migration.
