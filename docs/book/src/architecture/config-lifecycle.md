# Config lifecycle

Configuration is both an operator interface and a runtime contract. Treat it as
state with a clear owner, not as loose settings copied into whichever subsystem
needs them.

The canonical source is `zeroclaw_config::schema::Config`, loaded from
`config.toml`. User-facing config surfaces, the generated config reference, the
gateway config editor, env-var overrides, `zeroclaw config set`,
`zeroclaw config patch`, Quickstart, and RPC config methods all route through
that same typed schema.

For the build order, tracked-output rules, and drift checks that turn the typed schema into the config reference, see [Generated documentation pipeline](./generated-documentation-pipeline.md).

## What owns what

| Surface | Owner | Persistence boundary | Runtime apply boundary |
| --- | --- | --- | --- |
| Config schema | `crates/zeroclaw-config/src/schema.rs` plus `Configurable` derives | Code, not generated docs | New binary build |
| Generated reference | `cargo mdbook refs` / `markdown-schema` | `docs/book/src/reference/config.md` at build time | Documentation only |
| Bootstrap location | `ZEROCLAW_CONFIG_DIR`, `ZEROCLAW_DATA_DIR`, deprecated `ZEROCLAW_WORKSPACE` | Environment only | Before `Config` exists |
| Schema-mirror overrides | `ZEROCLAW_<lowercase_path>` with `__` for dots | In-memory only | Each `Config::load_or_init()` |
| Disk-only CLI config writes | Config and alias writes outside daemon-routed agent-alias paths | `save_dirty()` to `config.toml` | Next load/reload unless the current command uses the new in-memory value. A running daemon may commit authorization edits at save time; see [Saved vs applied](#saved-vs-applied) |
| Daemon-routed CLI agent mutations | With `agent-runtime`, agent-targeting `config set` / `config init` and agent-alias create, rename, and delete | Daemon RPC (`config/*` and `agents/delete*`) while running; guarded disk writes when offline | The daemon coordinates the mutation; agent-targeting `config patch` refuses while the daemon owns config |
| RPC and TUI config writes | `config/*` RPC methods used by zerocode | Admitted config commit: `save_dirty()` then publish | Published config pair and accepted authorization policy update before success; daemon-owned subsystems that need rebuilding still need reload |
| Quickstart apply | Shared web, CLI, and zerocode apply path | Staged apply completed as a config commit (supervised surfaces) | Web and RPC can signal daemon reload; standalone CLI applies on next load/reload |
| Gateway config writes | Config API handlers through `persist_and_swap()` | Admitted config commit: `save_dirty()` then publish | Published config pair and accepted authorization policy update before success; shared with RPC in a supervised run; other daemon subsystems apply after reload |
| Daemon reload | `/admin/reload`, RPC `config/reload`, or the in-process reload channel | Loads `config.toml` once under config-writer admission | Carries that exact candidate into replacement subsystems in the same PID |

Do not hand-edit the generated config reference. If a field, enum, alias
section, secret marker, or description is wrong there, fix the schema or the
generator and regenerate the reference.

## Setup guidance

The `config/list` RPC exposes optional per-field setup metadata from the current typed `Config`. A present `setup` entry identifies a required field under a covered contract; `missing` reports whether that contract considers its value empty. An absent entry means unknown requiredness, not optionality or readiness. The metadata is derived during introspection and is never persisted.

Route guidance shares the required-value checks used by `Config::validate`. Cloud TTS key guidance shares the trimmed-key accessor used by its constructors. Missing secret values are checked against typed values before display masking. Model-provider authentication remains conditional on the provider and authentication mode; setup metadata does not check external logins, executables, connectivity, or provider readiness.

In ZeroCode Config, confirming an alias name saves the entry before opening its fields. Cancelling the name form does not create an entry. Leaving the field editor afterward keeps the saved entry, and field edits retain their existing persistence behavior.

## Load order

Config load has a few distinct phases:

1. Resolve the install root from bootstrap env vars. This happens before any
   `Config` exists, so bootstrap names keep their uppercase form and do not use
   the schema-mirror grammar.
2. Read `config.toml`, run schema migration in memory, decrypt configured
   secrets, and record any malformed security-critical sections as degraded
   security.
3. Apply schema-mirror overrides to the in-memory config. In env vars,
   `__` maps to `.`, so `ZEROCLAW_providers__models__openai__api_key`
   targets `providers.models.openai.api_key`.
4. Validate and warn without locking the operator out of the gateway editor.

On a fresh install, defaults are saved before env overrides are applied. This
keeps env-injected secrets and local CI values out of the new file.

## Env overrides are not saved

Schema-mirror env vars are runtime injections. They land on the in-memory
`Config` at load time and are tracked in `env_overridden_paths` so the CLI,
dashboard, and quickstart can show the override marker.

Saving must mask these paths back to their pre-override disk or default value
before encryption. This matters most for secrets: if an operator has an
encrypted on-disk API key and temporarily boots with an env override for the
same path, an unrelated config save must not replace the real credential with
the env value or with a masked display string.

Review config changes with this invariant in mind:

- `ZEROCLAW_*` schema-mirror values affect the running process after load.
- They do not become durable config.
- Save paths must preserve encrypted secrets and external secret references
  unless the same path was intentionally edited.

## Credential inputs stay typed

Credential-like runtime values are still config values. API keys, OAuth tokens, endpoint URLs, and other provider/channel credentials should flow through the typed config schema, config secret handling, or schema-mirror `ZEROCLAW_*` overrides before a runtime constructor sees them.

Do not add ad-hoc `std::env::var("PROVIDER_API_KEY")` reads inside provider, channel, tool, transcription, TTS, memory, or gateway constructors. That creates a second credential source outside `Config`, bypasses env-override visibility, and can make CLI, gateway, RPC/TUI, quickstart, and reload behavior disagree.

If ZeroClaw intentionally supports a native environment bridge for an integration family, document that bridge at the integration boundary and map it into the same typed config value before construction. Otherwise, ecosystem-default shell names such as `ANTHROPIC_API_KEY`, `OPENROUTER_API_KEY`, or `QDRANT_URL` should be bridged by operators into the corresponding `ZEROCLAW_*` schema-mirror variable; see [Environment variables](../reference/env-vars.md#bridging-ecosystem-default-env-vars).

The configured legacy OpenAI STT section `[transcription.openai]` is a narrow
documented exception: `TRANSCRIPTION_API_KEY` and `OPENAI_API_KEY` can fill its
typed `api_key` field during config loading, before manager construction. These
aliases do not create the section or enable the provider on their own. The
bridge follows the same secret visibility and save-masking rules as other
environment overrides. See [Environment variables](../reference/env-vars.md#native-openai-stt-credential-bridge).

## Dirty paths and incremental writes

Most editing surfaces use `Config::mark_dirty()` plus `save_dirty()`, not a
full rewrite. `save_dirty()` writes only changed dotted paths, preserves
non-dirty entries and comments where possible, stamps the current
`schema_version`, and writes through an atomic temp-file replacement.

That path is also responsible for map-key sections. Creating an alias such as a
model provider, MCP server, skill bundle, or knowledge bundle must dirty the
right section so the alias survives a save and reload. A config edit that only
updates the in-memory dashboard state is not complete.

When reviewing a config write, check that:

- the edited path is marked dirty before persistence;
- map-key creates, renames, and deletes dirty the parent section or natural key;
- secret and env-overridden paths keep their save masking behavior;
- `schema_version` remains current after incremental writes;
- the changed value survives `save_dirty()` followed by reload.

## Full saves need load provenance

`Config::save()` refuses to overwrite an existing `config.toml` unless the in-memory value was populated from that exact file (`loaded_from`, set by `load_or_init` in both its existing-file and fresh-init branches, and by the loaders that re-read a config file before mutating it). A default-constructed, programmatically built, or repointed `Config` therefore cannot replace an operator's populated config with a near-empty snapshot.

Creating a missing file (first run) still succeeds: a value that never read a file gets exactly one create and must then reload or force, and `force_save()` is the explicit path for a verified intentional overwrite. When reviewing a code path that builds a fresh `Config` and expects to write it over an existing file, either load first or justify the `force_save()` call.

`force_save()` skips only the load-provenance check. Destination-path checks still apply. To replace an existing file, set `config_path` to the intended path with a nonempty parent directory. A bare filename such as `config.toml` is refused if its runtime-resolved destination already exists, preserving the existing safeguard against overwriting a file at an inferred destination.

## Saved vs applied

A successful save means the file changed. It does not always mean every runtime
component has adopted the change.

The daemon owns the long-lived subsystem graph: gateway, channel listeners,
scheduler, MQTT listener, session wiring, memory backend, provider factories,
and cost wiring. Before signalling the daemon loop, `POST /admin/reload`
strictly validates the on-disk config, including per-agent settings. A
rejected preflight returns HTTP 400 without stopping listeners, clearing the
pending-reload flag, or rewriting the file. Fix the reported setting and
retry. If the preflight outlasts `gateway.request_timeout_secs`, the gateway
returns HTTP 408 without scheduling a reload. This preflight does not change
cold-start recovery or other reload triggers.

After the signal, the daemon loop acquires the current generation's config
writer before loading `config.toml` for the cutover. After policy preparation
it closes generation write admission under the same writer, releases
serialization, and drains the retiring generation. Replacement uses that
exact loaded candidate, without a post-drain disk read. The PID stays the
same, but listeners briefly rebind. The new gateway listens on the host and
port in the loaded candidate, except where `--host`, `--port` or the environment
sets them. Failed required Goal, connection,
channel or lifecycle drain prevents replacement. If an otherwise successful
reload times out draining accepted local, WSS or in-process RPC work, it
shuts down without starting a replacement generation in that process.

Gateway config writes call `persist_and_swap()`: validate the staged authorization
policy, save to disk inside an admitted, serialized config commit, publish that
policy, publish the saved config and its revision as the new pair, and set
`pending_reload`, except for a new port that the running gateway takes at once
(see [Application status](#application-status)).
In a supervised run, the gateway and RPC context share the
daemon generation's config, accepted authorization authority, and process-wide
config write lock. A policy edit through either surface therefore reaches both
before the write returns success, without a daemon reload. See
[Authentication & principals](../security/authentication.md#the-model-in-one-pass)
for connection revalidation and the separate pairing-token revocation boundary.

The reload banner still tells the operator that channels, providers, scheduler,
or other daemon-owned components may be running from the previous subsystem
instance. Direct file edits, and CLI writes outside daemon-routed agent-alias
paths, do not use that in-process publication
path: they take effect at the next load, reload, or restart. These disk-only CLI
writes do not trigger a daemon reload after saving. With `agent-runtime`, supported
agent-alias mutations use the running daemon's RPC; agent-targeting
`config patch` refuses while the daemon owns config.

Authorization sections (`[users]`, `[permission_profiles]`, `[oidc]`,
`security.trust_daemon_uid`) are the exception: this configuration's running
daemon commits a `zeroclaw config set` or `config patch` edit to them and
publishes it at save time; when it does not, the CLI saves the file and
reports the edit pending reload, or fails without saving. See
[When authorization edits take effect](../security/authentication.md#when-authorization-edits-take-effect).

On Unix, direct edits to `pacing.step_timeout_secs`, `scheduler.max_tasks` and
`scheduler.max_concurrent` are another exception. The supervised daemon watches
the file it loaded and publishes a new value for these settings without a
reload. The setting has to be in the file already and not come from an
environment variable, and the other settings in the file have to stay as they
were when the daemon started watching it. The file and its directory must
belong to the daemon's user and not be writable by anyone else. If the daemon
can't use the file when it starts, it logs the reason and direct edits need a
reload.

If another writer has just changed one of the three and the file still holds
the older value, the daemon refuses that whole save. Save the file again with
the other writer's value, or with a new one, to publish it. The daemon reads
another writer's save within a few seconds. From then on it can't tell an old
editor buffer from a deliberate change back, so reopen the file before you edit
it.

A setting the file leaves out counts as the value the daemon started with. Once
another writer changes it, direct edits need a reload, or that setting put back
as it was.

A refused edit stays on disk, the running values stay in place, and the daemon
logs `Disk config change not applied` with the reason. Saving through the
dashboard, the CLI or RPC can also change the rest of the file. Direct edits
then need a reload, or the other settings put back as they were.

Standalone `zeroclaw gateway start` has no daemon supervisor. Its reload
endpoint returns a restart-required response because there is no outer daemon
loop to signal.

## Published pair and writer serialization

The supervised process keeps one canonical published pair: the `Config` together with its revision, an opaque authority epoch plus a checked sequence. Readers receive a read-only live handle (`zeroclaw_config::live::LiveConfigHandle`) and observe the config and its revision as one unit; that handle neither exposes mutation nor maintains a second config copy.

Every participating HTTP, RPC, TUI, Quickstart, pairing, and channel-identity writer admits through the daemon generation's `LiveConfigAuthority` (`begin_config_commit`). The commit acquires the process-wide config writer mutex once, then retains a generation config-write lease through publication and, for a Goal-policy-changing job, until its Goal drain completes. Waiting on the mutex does not hold a config-write lease. A separate agent-alias reservation, such as RPC Quickstart's reservation before admission, can still count toward generation drain. The irreversible phase (persist, then publish under a revision allocated before any disk I/O) runs retained, so a cancelled request cannot abandon a dispatched commit between the atomic file replacement and its publication. Commits fail closed once the generation is closing; a full reload starts a fresh authority with a fresh epoch (sequences compare only within one epoch).

The derived accepted authorization policy has its own publication and revision counter, separate from the config pair. HTTP config writes publish that policy before the config pair; RPC config writes publish it afterward. These existing orders do not provide one atomic visibility boundary for both publications, and the policy counter is not a `ConfigRevision` sequence.

Other boundaries worth naming:

- A committed publication is not rolled back when a later side effect fails. Quickstart publishes the committed config even when installing personality files subsequently fails. The CLI reports the saved alias and directs workspace-file recovery instead of rerunning Quickstart. Web and RPC still return the same error outcome used for refusal, without a distinct committed outcome, even though they signal reload after this partial success.
- The config migrate endpoint prepares a fully hydrated candidate (secrets decrypted, env overrides applied, strict validation) *before* replacing the file, so a candidate that cannot hydrate or validate is refused with the original file untouched. When upgrading a schema version it preserves the versioned pre-upgrade original separately from the restore backup used for the replacement.
- The `model_routing_config` and `proxy_config` tools still save independently loaded disk snapshots without config-commit admission or publication. `model_routing_config upsert_agent` uses dirty-path persistence so unrelated values and comments survive, but its other actions and `proxy_config` still write full typed snapshots. These non-participating writers can lose same-path concurrent edits or leave published readers stale. Migrating them into the participating writer contract remains separate work.
- Publication does not itself apply config to running subsystems. The application ledger records acknowledgements from existing RPC model-provider refreshes and from the gateway when it takes a new `gateway.port` without a reload. The daemon's cost tracker takes a `[cost]` edit made over RPC at once, without an acknowledgement. Most other daemon-owned components still require `/admin/reload`. New security overlays and channel handover behavior remain gated by [ADR-012](./decisions/ADR-012-generation-scoped-live-config-apply.md).

### Goal-policy cutover

In the Goal implementation candidate, participating HTTP/RPC writers compare
the actual current and prospective eligibility under their retained config
commit. A reduction transactionally cancels every affected nonterminal Goal
before any policy-driven worker fence, save or publication. The exact task,
session and epoch remain bound through checkpoint fencing and admitted-work
drain. Unrelated eligibility-preserving edits are inert; canonical task and
usage records remain the lifecycle and accounting authorities.

The retained job completes existing auth, alias, session, channel and comment
effects in their serialized order, releases the writer, then observes its
additional Goal drains while retaining the same generation config-write lease.
The job stays visible to generation drain until its Goal drain or closure
disposition completes. Cancellation of the requester does not cancel that job.
An abandoned cutover never spawns an unobserved cleanup or reopens
admission. Unresolved worker or launch duties remain retained and fail closed.
Independent cutover/restart closures cannot reopen one another.

Cancellation is irreversible even if a later save fails: the old config may
remain published while the affected Goals are already Cancelled. Successful
drain can release that job's closure under the unchanged old policy, allowing
a new explicit Goal; it cannot revive a cancelled task. Published eligibility
expansion, including Quickstart additions, stays execution-closed until owning
runtime replacement. Quickstart retains its committed personality-file outcome
while its caller publishes accepted auth under the same commit; only then is
writer serialization released for Goal drain; active cutovers retain generation
participation until completion or drop. Publication or a cleared reload banner
does not certify Goal policy as `applied_live`.

Fresh/replacement startup installs canonical recovery and reconciles persisted
Goals against the exact new config before Goal-capable gateway, RPC or channel
ingress and checked execution reopening. An unavailable registry, malformed
required identity or failed cancellation refuses startup instead of warning
and opening admission. Eligible recovery remains paused until explicit Resume.

## Application status

`GET /api/config/reload-status` preserves `pending_reload` and adds an `application` view from the live config authority. RPC `config/status` preserves onboarding readiness and adds the same view. The published revision contains an opaque epoch and sequence. Each record identifies the revision actually processed, a semantic path as field/key components, and the target instance. A dotted map key remains one component.

The daemon target reports `queued_for_reload` with `daemon_reload_required`, except for some edits to `gateway.port`. A daemon's gateway can take a new port without a reload if it listens on a loopback address with a fixed port, neither `--port` nor the environment sets that port, and it uses no TLS, tunnel, WebAuthn, dashboard OIDC sign-in or Claude Code runner. That has to be true of both the config it started with and the saved one, with the same `gateway.host` and `gateway.path_prefix` in both. If an edit then changes only the port, the gateway binds the new one before anything is saved:

| The gateway | Result |
| --- | --- |
| can't bind the new port, or is already stopping | The edit is refused and nothing is saved |
| switches to the new port, or already listens on it | Saved, `applied_live` |
| stops while the edit is being saved | Saved, `rejected`; the next start uses the saved port |
| isn't running, for example because its port was taken | Saved, `queued_for_reload` |

A daemon whose gateway couldn't bind its port keeps trying. If edits through the daemon have changed only the port since it started or last reloaded, the next attempt uses the new one within the same limits, and the record stays `queued_for_reload`.

Apart from that port, only an existing, selected RPC model-provider refresh can report `applied_live`, for its captured session incarnation. Its record is `pending` until the owning consumer acknowledges, and a refused instance update is `rejected`. Schema application metadata identifies potential existing refresh capability, not evidence that a running instance adopted a value. Unknown paths require reload. If changed-path extraction is unavailable, an empty path denotes a whole-config reload requirement with `change_scope_unavailable`.

The HTTP view contains daemon records only. RPC session records additionally require current session-read grants, the agent selector, authenticated principal ownership, connection ownership and the current live incarnation. Administrators and the shared operator retain the existing principal-ownership bypass. No config values, credentials, transcripts or provider error text enter these records. Removing or replacing a session retires its record at the guarded status-read boundary; an old callback cannot recreate it or acknowledge its successor.

The ledger keeps the latest observed change or attempt for each path and target, not a durable event history or an inventory of every subsystem. Retention is bounded by `record_limit`; `truncated` reports eviction. A missing record is not application evidence. An unrelated edit does not relabel earlier acknowledgements with the latest revision. A new authority after full reload starts a new epoch with no recorded live-change acknowledgements. Clearing `pending_reload` or returning a healthy response cannot change application outcomes. This slice adds no watcher delivery or watcher-health claim.

### Changing one agent's default model

With the supervised daemon running, select a configured V4 provider profile
for one agent. For example, if the installation already has an agent named
`research` and a profile named `custom.local`, run the following command.

```sh
zeroclaw config set agents.research.model_provider custom.local
```

The CLI sends a single `config/set` request. An idle session that inherits
the default can use the new profile immediately. A running session finishes
on its admitted profile and adopts the latest saved choice between turns.
An explicit session selection takes precedence. If a request is cancelled,
the next prompt can finish the handoff before using the model.

Check the session's record in RPC `config/status`. A successful save can
leave a session `pending` until it installs the change and reports
`applied_live`. A retry that saves the same value can advance the published
revision while the record still identifies the original change.

Each profile owns its endpoint and model ID. Two profiles can point to the
same endpoint and serve different models. Editing the shared profile itself,
changing routes or sending a batch can still return `SESSION_BUSY`. Direct
file edits and dashboard writes follow their existing reload rules.

## Reload access

Local reload is allowed from loopback. Remote reload requires both:

1. `gateway.allow_remote_admin = true`
2. pairing enabled and a valid unbound (shared-operator) paired bearer
   token; a token bound to a roster user is refused

Opting into remote admin while pairing is disabled is rejected rather than
treated as anonymous remote reload access.

Security-critical malformed config sections are allowed to degrade only when
the operator explicitly opts into degraded serving. Otherwise the process
refuses to serve because reset-to-default security posture may be weaker than
the file intended.

## Rollback and repair

Config writes use an atomic temp-file replacement and owner-only permissions.
When replacing an existing file, the writer creates a same-directory
`config.toml.bak` during the replace and removes it after a successful write.
Gateway writes also snapshot the pre-write file and best-effort restore it if
persistence fails before publishing the new pair.

The CLI's `zeroclaw config migrate` keeps the pre-migration file as
`config.toml.backup`, which the next CLI migration replaces. Dashboard migration
instead writes `config.toml.bak`; the next save can replace that copy, so it is
not a lasting downgrade backup. The first rewrite of a file at an older schema
version, whether a migration or a save from any surface, also copies it to
`config.toml.v<version>.backup` (for example `config.toml.v3.backup`). That
copy is owner-only, is written once and never replaced, and is the downgrade
path: an older binary reads it as is. A file already at that name counts only
when it holds exactly the bytes about to be rewritten; anything else there is
left alone and the copy goes to the first free numbered name
(`config.toml.v3-1.backup`, and so on). A copy an older build left readable
by others is made owner-only before it counts. On a filesystem without hard
links the copy is kept under a name of its own instead
(`config.toml.v3-<random>.backup`). It still holds every key the upgrade
retired, including plaintext secrets, so delete it once a downgrade is no
longer needed.

There is no general transactional rollback for a valid but undesired config
change after it has been saved and applied. Restore the previous `config.toml`
from backup, edit the field back through the CLI or dashboard, then reload or
restart according to the runtime boundary above.

Restoring config does not reconstruct Goals already cancelled by a policy
revocation. Preserve their audit records; after restoring valid policy and
replacing the runtime, request a new Goal explicitly if needed.

## Config-visible is not always runtime-supported

A field can be schema-visible before every runtime path consumes it. That is
acceptable only when the docs and review notes say so plainly.

For example, `knowledge_bundles` is schema-visible and appears in config
section APIs. A PR that adds or changes such a surface must be precise about
whether it only stores configuration, wires the runtime behavior, or completes
both.

When reviewing a PR that touches a schema-visible but not yet runtime-consumed
field, require the PR description to say whether runtime wiring is deferred, out
of scope, or completed by the same change.

## Reviewer checklist

For config-schema, env-var, default, or reload changes, ask:

- What is the source of truth for the new value?
- Is this creating duplicate state, or resolving from `Config` at use time?
- Does the generated reference come from code rather than hand-maintained
  prose?
- Are env overrides load-time only and masked during saves?
- Do CLI, gateway, RPC/TUI, and quickstart surfaces agree on the dotted path?
- Are credentials resolved through typed config or documented schema-mirror bridges rather than ad-hoc provider-native env reads?
- Does a save survive process reload, not just immediate in-memory rendering?
- Does the PR say whether users need reload, restart, migration, or manual
  rollback?
- If the field is only config-visible, does the PR avoid claiming runtime
  support?

## Source pointers

- Config schema and persistence: `crates/zeroclaw-config/src/schema.rs`
- Published pair storage and read-only handle: `crates/zeroclaw-config/src/live.rs`
- Live-config authority, commits, and lifecycle: `crates/zeroclaw-runtime/src/live_config_authority.rs`
- Env override grammar: `crates/zeroclaw-config/src/env_overrides.rs`
- Config CLI commands: `src/main.rs`
- RPC and TUI config methods: `crates/zeroclaw-runtime/src/rpc/dispatch.rs`
- Shared Quickstart apply path: `crates/zeroclaw-runtime/src/quickstart/mod.rs`
- Web Quickstart reload signaling: `crates/zeroclaw-gateway/src/api_quickstart.rs`
- Gateway config API and reload banner: `crates/zeroclaw-gateway/src/api_config.rs`
- Reload endpoint and access gate: `crates/zeroclaw-gateway/src/lib.rs`
- Gateway bearer auth helper: `crates/zeroclaw-gateway/src/api.rs`
- Generated reference pipeline: `xtask/src/cmd/mdbook/refs.rs`
