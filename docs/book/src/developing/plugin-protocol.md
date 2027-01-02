---
type: reference
status: accepted
last-reviewed: 2026-09-07
relates-to:
  - FND-001
  - ADR-003
  - crates/zeroclaw-plugins
---

# Plugin Protocol

This document defines the protocol between ZeroClaw's plugin host and WASM
plugin components.

## What a plugin is

A plugin is a self-contained WebAssembly component that ZeroClaw loads at
runtime to add a capability the core binary does not ship. It lives in its own
directory under `~/.zeroclaw/plugins/`, alongside a manifest that names it and
declares what it provides. ZeroClaw discovers it on startup, verifies it, and
wires its exported functions into the running agent so they behave like
built-in capabilities: a tool plugin shows up to the model as just another
callable tool (`WasmTool` implements the same `Tool` trait a native tool does),
a channel plugin behaves as a messaging channel, a memory plugin as a storage
backend.

A plugin can provide one or more of the capabilities defined in
`PluginCapability` (`crates/zeroclaw-plugins/src/lib.rs`): a callable tool, a
messaging channel, a memory backend, an observability backend, or a bundle of
markdown skills. The skill case is special: it ships no WASM at all, just a
`skills/` directory of markdown, which is why it is the one capability that
omits the compiled component.

### Why build one

- **Extend without forking.** Add a tool or channel without modifying the
  ZeroClaw source tree or waiting on a release; the plugin is yours and loads
  from your install directory.
- **Native behavior.** A loaded plugin is not a second-class add-on. The bridge
  implements the same runtime traits the built-ins use, so a plugin tool is
  offered to the model, attributed, and invoked exactly like a first-party one.
- **Language choice.** The contract is WIT and the WASI Component Model, not a
  Rust API. Any language that compiles to a `wasm32-wasip2` component can
  implement a world. The worked guide below is Rust because that is the path
  with the most support today, but the boundary itself is language-agnostic.
- **Sandboxed by default.** The host loads each plugin into a WASI context with
  no filesystem preopens and no ambient network. A plugin cannot quietly reach
  the host; it gets exactly the host functions wired into its world and nothing
  more. Outbound HTTP, raw sockets, and WebSocket are the network surfaces that
  can be opened, and each is governed in two layers: the manifest grant
  (`http_client`, `socket_client`, or `websocket_client`) selects whether the
  adapter links that *surface*, and the operator's per-instance
  `plugins.entries.<key>.egress_hosts` grant selects the *reach*, shared by all
  three. The tool and channel adapters link the surfaces; memory currently
  withholds them. With no egress grant the reach is deny-all, so a linked
  surface alone sends nothing.
- **Verifiable provenance.** Manifests can be Ed25519-signed, and an operator
  can require signatures from trusted publishers before any plugin loads.

### What a plugin cannot do (today)

These are real limits of the current host, not style preferences. Know them
before you design around a capability that is not there.

- **`logging`, typed config, instance-scoped secrets and durable state,
  `http_client`, and host-fed inbound are wired.** Of the permissions a
  manifest can declare, `config_read` exposes the plugin's own schema-validated
  public config. A tool or channel schema can designate secrets withheld from
  public config and resolved in authorized service calls. `state_read` and
  `state_write` gate encrypted, compare-and-swap state owned by the exact
  admitted instance. An `http_client` grant is necessary for outbound
  `wasi:http`, but it is not sufficient: the capability adapter must link that
  host surface (tool and channel do; memory intentionally remains HTTP-free
  until its network boundary has component-level coverage), and the operator
  must grant destinations through `egress_hosts`. Without that grant every
  destination is refused before a packet leaves or a name is resolved.
  `socket_client` and `websocket_client` link the `sockets` and `websocket`
  imports on the same terms: the same grant, address-class rules, and
  per-instance connection budget. A grant names hosts, not ports: with
  `socket_client`, a granted host is reachable over raw TCP on any port, so
  grant only hosts the plugin may speak any protocol to. Filesystem and
  memory-access permissions are still accepted by the manifest schema but
  inert: their host functions are not yet registered in the linker. See
  Permissions and Host imports below.
- **No ambient host network or filesystem.** The WASI context has no preopens and
  no ambient network, so a plugin cannot open raw sockets or read host files
  through ambient WASI. A tool or channel plugin with an `http_client` grant
  gets outbound `wasi:http`, and one with `socket_client` or
  `websocket_client` gets host-mediated TCP/TLS/STARTTLS or WebSocket
  connections, all reaching only the destinations its operator egress grant
  lists; memory plugins currently get none of these. No plugin can listen.
  Channel plugins that must receive inbound traffic do not open a listener
  themselves: the host runs the listener and feeds messages through the
  `inbound` import, which the plugin drains from its `poll-message` export.
- **A 32-bit boundary.** The target is `wasm32-wasip2`. Guest memory is a 32-bit
  address space and the component ABI lowers offsets as 32-bit regardless of
  host word size. Large values (for example a channel attachment's raw bytes)
  cross the boundary by value. See the 32-bit address space section for why this
  is an upstream-toolchain constraint, not a flag this repo can flip.
- **One tool per tool plugin.** The `tool-plugin` world exports a single `tool`
  interface with one name and schema. A plugin that needs to expose several
  tools ships several components, or a different world.
- **Experimental, unfrozen contract.** `wit/v0` carries no `.frozen` marker yet,
  so the interfaces can still change before the first stable release. Pin to a
  version and expect to recompile across a WIT bump.

## Architecture

ZeroClaw plugins are WebAssembly components defined by WIT interfaces under
`wit/v0/` and hosted through direct `wasmtime` (`crates/zeroclaw-plugins`). A
plugin is compiled to a WASI Preview 2 component (`wasm32-wasip2`) that exports
one of the plugin worlds (`tool-plugin`, `channel-plugin`, `memory-plugin`) and
imports the host interfaces declared by that world in `wit/v0/`.

The host lives in `crates/zeroclaw-plugins/src/component.rs`. It holds one
async-enabled `wasmtime::Engine`, generates the world bindings with
`wasmtime::component::bindgen!` from `wit/v0`, and wires a sandboxed WASI p2
surface into each world's linker. Per-store host state (`PluginState`) carries a
`WasiCtx` built with no preopens and no network, plus the `ResourceTable` WASI
requires, its host-issued scope, and typed live service handles. Every world
imports `logging`; tool imports `secrets`, while channel imports `config`,
`secrets`, and `inbound`. A granted `http_client` permission additionally
attaches and links `wasi:http`.
The world declarations and the admitted scope remain the canonical contracts
for that surface (see Host imports).

The three world bridges map each WIT world onto the runtime's native traits:

| World | Bridge module | Runtime surface |
|-------|---------------|-----------------|
| `tool-plugin` | `runtime.rs`, `wasm_tool.rs` | `zeroclaw_api::tool::Tool` |
| `channel-plugin` | `wasm_channel.rs` | channel trait |
| `memory-plugin` | `wasm_memory.rs` | memory backend trait |

Tool plugins use a fresh store per call (stateless). Channel and memory plugins
hold a warm store guarded by an async mutex for the lifetime of the plugin.

Tool plugins are discovered and registered end to end: the runtime walks
`channel_plugin_details()`'s tool counterpart and builds a `WasmTool` for each.
The channel host adapter (`WasmChannel`, its grant-gated `wasi:http` surface
behind the host-owned egress policy, point-of-use config services, and host-fed
`inbound` queue) is complete and covered by a real-component egress test, and
`PluginHost::channel_plugin_details()` exposes the wasm-backed channel plugins
to register. The runtime now resolves an explicitly declared
`[channels.plugin.<alias>]` binding, constructs its `WasmChannel`, and registers
it from the configured alias; that alias-aware construction and runtime config
resolution landed in
[#10146](https://github.com/zeroclaw-labs/zeroclaw/pull/10146). A channel can
also opt into the generic gateway-owned POST webhook ingress described below;
vendor tunnels, polling clients, and other transports remain follow-ups. The memory bridge
(`WasmMemory`) is in the same position one step earlier: the adapter implements
the full `Memory` trait against the `memory-plugin` world, but the host does not
yet expose a memory counterpart to `channel_plugin_details()` and the runtime
does not yet construct a `WasmMemory` as a configurable backend.

## Plugin structure

A plugin is a directory containing:

```
my-plugin/
  manifest.toml    # Plugin metadata and permissions
  plugin.wasm      # Compiled WASM module (optional for skill-only plugins)
```

Plugins are discovered from `~/.zeroclaw/plugins/` (configurable via
`plugins.plugins_dir` in config).

## Registry search and install

The local plugin install path remains the source of truth for installed
plugins. A registry is only a JSON index used at command time to discover and
download a plugin archive:

```bash
zeroclaw plugin search calendar
zeroclaw plugin install team-calendar
zeroclaw plugin install team-calendar@0.2.0
zeroclaw plugin search calendar --registry https://example.invalid/registry.json
zeroclaw plugin install team-calendar --registry https://example.invalid/registry.json
```

`zeroclaw plugin search` fetches registry metadata and matches the query against
plugin names and descriptions. It does not install, enable, or execute plugin
code.

The fetched index is cached. `zeroclaw plugin list` reads that cache and shows
one package row alongside the host-admitted installed record, without fetching
or treating registry metadata as proof that code was installed.

`zeroclaw plugin install <name>` resolves the name from the registry, downloads
the selected zip archive, verifies the optional SHA-256 digest, safely extracts
the archive, and then hands the extracted plugin directory to the same
admission path a local install uses. Admission (`PluginHost::admit_source`)
parses and signature-checks the manifest, validates its shape and config,
refuses a name that is already installed, and reads the component once: the
path must stay inside the package with no symlink on it, the read is capped at
64 MiB and refused from the file's metadata when it is larger, and the
optional `wasm_sha256` digest is checked. The CLI then runs the install-time
load check against those admitted bytes: the same instantiation the
daemon performs at startup, so a component built against a drifted WIT fails
at install with its full diagnostic instead of being skipped silently later.
`plugin install --no-verify` skips the load check entirely (nothing is
compiled) and prints a note; it does not bypass admission. A host built
without a WASM backend has nothing to instantiate against and installs without
the check. Installation (`PluginHost::install_admitted`) then persists the
admitted manifest bytes and writes the admitted component bytes, so what
was verified is byte for byte what the daemon will load. Local path installs
follow the same sequence:

When no version is pinned, ZeroClaw chooses the last matching entry in the
registry index, so registry publishers should order repeated names
intentionally.

```bash
zeroclaw plugin install ./my-plugin
zeroclaw plugin install ./my-plugin/manifest.toml
```

`zeroclaw plugin update` replaces an installed package through the same
admission (`PluginHost::admit_update`) with the identity decided the other way
round: the named package must be installed, and the source must carry its
name. The CLI refuses authority the new manifest adds unless `--allow` accepts
it, runs the same load check with no way to skip it, and
`PluginHost::update_admitted` builds the replacement in a staging directory
before renaming it into the installed package's place. The operator-facing
contract is in [Updating a plugin](../plugins/index.md#updating-a-plugin).

```bash
zeroclaw plugin update team-calendar
zeroclaw plugin update team-calendar@0.2.0 --registry https://example.invalid/registry.json
zeroclaw plugin update --all
zeroclaw plugin update my-plugin --from ./my-plugin
```

The default registry URL is:

```text
https://raw.githubusercontent.com/zeroclaw-labs/zeroclaw-plugins/main/registry.json
```

For private or staged registries, use `--registry <url>` per command or set
`ZEROCLAW_PLUGIN_REGISTRY_URL`.

Registry entries use this shape:

```json
{
  "plugins": [
    {
      "name": "team-calendar",
      "version": "0.9.2",
      "description": "Schedule meetings on a team calendar",
      "author": "Example Team",
      "capabilities": ["tool"],
      "url": "https://example.invalid/team-calendar-0.2.0.zip",
      "sha256": "sha256:<hex digest of the zip>"
    }
  ]
}
```

The archive must contain either a root-level `manifest.toml` or one nested
plugin directory containing `manifest.toml`. Archives with traversal paths,
absolute paths, Windows drive-prefixed paths, or more than one manifest are
rejected before install. Downloads are capped while streaming, so a server
without `Content-Length` cannot force ZeroClaw to buffer an oversized archive.
Extraction is also capped, so a compressed archive cannot expand without bound
in the temporary install area.

Registry requests are bounded in time. Connecting to the registry or archive
host may take at most 10 seconds, and a response may go at most 30 seconds
without delivering data, both before its headers arrive and between reads of
its body. Fetching the index must finish within 30 seconds, and downloading an
archive within 30 minutes. A stalled registry or archive host therefore fails
`zeroclaw plugin search` or `zeroclaw plugin install` instead of leaving it
waiting, while a slow archive download that keeps delivering data is limited
only by the 30-minute bound.

Search is unauthenticated discovery. Install is the security boundary: registry
installs use the configured plugin signature policy and trusted publisher keys,
the same as local plugin installs through `PluginHost::install`.

### Skill-only plugin layout (markdown bundle)

A plugin whose only capability is `skill` ships skills under a `skills/`
directory in [agentskills.io](https://agentskills.io) format and omits
`wasm_path`:

```
my-toolkit/
  manifest.toml              # declares the skill capability, no wasm_path
  README.md                  # optional bundle-level overview
  skills/
    design-review/
      SKILL.md
      scripts/
      references/
    code-review/
      SKILL.md
    data-analysis/
      SKILL.md
      references/
```

Each `SKILL.md` must include YAML frontmatter with `name` and `description`
fields; the runtime rejects bundles whose skills omit either at discovery time
rather than at first invocation. Skills register under plugin-namespaced IDs
of the form `plugin:<plugin-name>/<skill-name>` (e.g.
`plugin:my-toolkit/design-review`) to avoid collisions with user-authored
skills and between bundles.

## Manifest format

{{#include ../_snippets/plugin-manifest-fields.md}}

### Capabilities

`capabilities` is a non-empty list of `PluginCapability` values, defined in
`crates/zeroclaw-plugins/src/lib.rs` (serialized `snake_case`). Each value
selects the WIT world the plugin exports (`tool`, `channel`, `memory`), names an
observability backend (`observer`), or marks a markdown-only skill bundle
(`skill`). Read the enum for the canonical set; it is the source of truth and
this page does not restate it.

A manifest must declare at least one capability. `wasm_path` is required for
every capability except a plugin whose only capability is `skill`, which carries
no WASM payload and is rejected at discovery if it omits a valid `skills/`
bundle (`validate_manifest_shape` in `host.rs`).

### Permissions

`permissions` is a list of `PluginPermission` values, also defined in
`crates/zeroclaw-plugins/src/lib.rs`. Read the enum for the canonical set.

Be aware of the gap between declared and enforced: in the component host today
`config_read`, `http_client`, `socket_client`, `websocket_client`, `state_read`,
`state_write`, `agent_dispatch`, and `caller_identity` have behavioral effect. Requesting
`config_read` requires a `config_schema`, and declaring that schema without the
permission is also rejected. Before a tool or channel component is used, the
host resolves its effective grant, materializes the plugin's operator values to
typed JSON, and validates the complete object. `runtime.rs` strips any
caller-supplied `__config` before injecting validated non-secret values into a
tool call; direct top-level string properties marked `x-secret: true` are
omitted from public config and read through the host-scoped `secrets` import.
Tools receive that service during `execute`. Channels receive public config
through `config.get` and secrets through `secrets.get` during `configure` and
operational calls, while instantiation and static metadata discovery remain
unavailable. `http_client` is a necessary grant, not a complete authority
decision: the capability adapter must also construct the HTTP context and link
`wasi:http`, and the host-owned egress policy must permit the destination. The
tool and channel adapters link the surface after grant validation; the memory
adapter deliberately does not, so granting `http_client` to a memory scope adds
no network surface. For tools and channels the surface still reaches nothing
until the operator lists destinations under
`plugins.entries.<key>.egress_hosts`; the policy refuses every other host. A
granted host that resolves to a loopback, private, or link-local address is
still refused unless the operator also lists it under
`plugins.entries.<key>.egress_allow_private`, a carveout that relaxes the
address class for an already-granted destination and never grants one (see
[Plugins](../plugins/index.md) for the operator side). The state permissions
independently gate the `state.get` and `state.put`/`delete` imports for tool
and channel service frames. Package, capability, and binding come only from the
admitted host scope; a guest supplies no namespace. `agent_dispatch` gates the
tool world's `dispatch` import (`plugins-wit-v0-dispatch`): requesting it alone
grants no targets, and every `dispatch.wake` call requires the operator's live
`plugins.entries.<key>.dispatch_agents` allowlist (default empty; `"*"` permits
any enabled agent) plus the per-instance `dispatch_rate_per_min` ceiling
(default `30`). The remaining variants
(`file_read`, `file_write`, `memory_read`, `memory_write`) are accepted by the
manifest schema but are not yet wired to a host import: declaring them grants
nothing on its own. They reserve the names for the host functions that will
gate them (see Host imports below).

## WIT interfaces

The plugin contract is the set of WIT files in `wit/v0/`, package
`zeroclaw:plugin@0.1.0`. Every item is gated behind
`@unstable(feature = plugins-wit-v0)` until the package stabilizes; see
`wit/VERSIONING.md` for the compatibility rules. The interfaces below are
summarized for orientation; the `.wit` files are authoritative for the exact
signatures.

### Worlds

`wit/v0/` defines three worlds, bound by `bindgen!` in `component.rs`. Each
imports `logging` (host) and exports `plugin-info` plus its primary interface:
`tool-plugin` exports `tool`, `channel-plugin` exports `channel`, and
`memory-plugin` exports `memory`. Tool also imports `secrets` and `state`;
channel imports `config`, `secrets`, `state`, and `inbound`. Tool and channel
additionally import `sockets` and `websocket` behind their own features
(`plugins-wit-v0-sockets`, `plugins-wit-v0-websocket`), and `tool-plugin`
additionally imports `dispatch` behind `plugins-wit-v0-dispatch`; the host
links each only for an instance holding the matching grant, so a component that
imports one without the grant fails to instantiate. The required
(no-default) exports for each
world are listed in the world's doc comment in its `.wit` file.

### `tool` interface

The host reserves the top-level JSON field `__agent`. It always removes an
argument supplied under that name. During `execute`, a tool with the
`caller_identity` permission receives `__agent` as a string when the host has
bound an effective agent alias to the call; otherwise the key is absent. The
alias is case-preserving and identifies the executing agent, including in a
nested turn, not the registry owner, delegator, session principal, or sender
in the prompt. Do not add it to the model-facing parameter schema or accept a
user-supplied fallback. A tool that requires identity should reject calls
without it and must target a host that implements this contract. The permission
does not grant wake dispatch or expand any tool or principal policy.

`wit/v0/tool.wit` defines the single-tool surface. The host calls `name`,
`description`, and `parameters-schema` once at load time, then dispatches
`execute` per invocation:

```wit
record tool-result {
    success: bool,
    output: string,
    error: option<string>,
}

name: func() -> string;
description: func() -> string;
parameters-schema: func() -> json-string;
execute: func(args: json-string) -> result<tool-result, string>;
```

`parameters-schema` returns a JSON Schema string presented to the LLM for tool
calling. `execute` receives JSON-encoded arguments matching that schema and
returns a `tool-result` or an error string. `json-string` is a `string` type
alias from `wit/v0/types.wit`; callers produce valid JSON, receivers parse it.

### `channel` and `memory` interfaces

`wit/v0/channel.wit` and `wit/v0/memory.wit` define capability-gated surfaces.
The host calls `get-channel-capabilities` / `get-memory-capabilities` once at
load time, and for each unset flag it uses the Rust trait default instead of
calling the plugin. A plugin must still export every function (a stub returning
the documented default value is sufficient); the host simply never calls the
ones whose flag is absent. The default each unset flag resolves to is documented
inline in the WIT next to the `*-capabilities` flags, which is the source of
truth for both the flag set and its defaults.

### Capability flags

Optional methods are advertised through `flags channel-capabilities` and
`flags memory-capabilities`. Because flags are a bitmask, new optional methods
can be added to a `vN/` package without a breaking change, paired with a new
`@since` function. Removing or renaming a flag, function, field, or variant case
is breaking and requires a new `vN+1/` directory.

## Host imports

Host functions are imported by the plugin and provided by the runtime. Every
world's linker wires `logging` (via the host impl in `component_logging.rs`,
linked alongside `add_wasi` in `component.rs`). Tool and channel link the
instance-scoped `secrets` service. Channel also imports `config` for its typed
public object and `inbound` for the host-fed message queue it drains from
`poll-message`. The tool and channel adapters link outbound `wasi:http` only
after the admitted scope grants `http_client` (`PluginStoreSpec::with_granted_http`
and `add_wasi_http` in `component.rs`), and both compose the host-owned reach
policy (`PluginStoreSpec::with_egress_policy`) so the guest never gets
Wasmtime's unrestricted default hooks. Memory withholds both the context and
the linker surface. The filesystem and memory-access permissions remain inert: the
host functions that would gate them are not yet wired into the linker. A
plugin's ambient authority is the WASI context (no preopens, no ambient network)
plus exactly the host imports its grants and adapter opt-ins jointly enable.

ZeroClaw-owned imports share a fixed safety budget per host-dispatched service
frame. The canonical ceiling is `MAX_HOST_CALLS_PER_FRAME` in
`crates/zeroclaw-plugins/src/component.rs`. On exhaustion, logging becomes a
no-op, inbound polling reports empty, and public-config, secret, state, or
dispatch calls return `unavailable`. A new frame resets the budget. This
ceiling is fixed host policy, not duplicated operator configuration.

### `dispatch`

`wit/v0/dispatch.wit` is imported by the `tool-plugin` world behind the
`plugins-wit-v0-dispatch` feature and linked only when the instance holds
`agent_dispatch`. It lets a tool enqueue an asynchronous, non-blocking wake
turn for a configured agent alias:

```wit
wake: func(target-agent: string, prompt: string) -> result<_, dispatch-error>;
```

Every call passes five host-owned checks before spawning a turn:

1. **Frame and budget:** only `ToolExecute` frames with remaining host-call
   budget may call `wake`; static metadata exports and exhausted frames return
   `unavailable`.
2. **Prompt and target grammar:** `target-agent` must be a non-empty,
   unpadded 1–64 byte ASCII `[A-Za-z0-9_-]` alias; `prompt` must be non-empty,
   at most 1024 UTF-8 bytes, and free of ASCII control characters other than
   `\n` and `\t`. Violations return `invalid-request`.
3. **Hop-depth ceiling:** woken turns (and detached child tasks they spawn,
   such as peer-agent messages or background delegations) carry a task-local hop
   depth capped at `MAX_PLUGIN_WAKE_DEPTH` (`2`), refusing deeper wake chains
   with `access-denied`.
4. **Live operator grant:** the runtime reads `plugins.entries.<key>.dispatch_agents`
   and `dispatch_rate_per_min` from live config on every call (default empty
   target list and `30` wakes/min; `"*"` allows any enabled agent). Targets
   outside the grant return `access-denied`; disabled or missing agents return
   `unknown-agent`. A grant that names an agent follows that agent when it is
   renamed and is removed when the agent is deleted; a `"*"` grant is left as
   it is.
5. **Coalescing and rate limit:** wakes for an `(instance, target)` pair already
   running a plugin wake turn coalesce into at most one pending follow-up turn
   (retaining the latest prompt, caller attribution and the caller's live config, so a follow-up queued after a reload reads the new policy). The first pending
   wake reserves one token before returning success; later overwrites share
   that reservation. An exhausted bucket returns `rate-limited` immediately.
   A wake is accepted onto a pair only once a worker owns it: a wake that
   arrives while another wake is still being admitted and registered waits for
   that claim to settle, re-resolves the live grant and target (so an operator
   edit made while it waited applies), then coalesces or claims the pair
   itself, so a failed claim never drops a wake that already returned success. The follow-up
   is admitted at the target's lifecycle generation from when the wake was
   accepted (read before the grant, so a target deleted between the two reads
   is refused rather than paired with the next generation), then the live grant and the target's enabled flag are re-checked
   on the config it was admitted with; an idle wake applies the same check to
   its admitted config before registering a task. A follow-up the operator no
   longer permits (target revoked, disabled, removed, or deleted and replaced
   under the same alias, or re-admission refused) is cancelled and the next
   pending wake is drained, rather than releasing the pair with accepted wakes
   still queued. A follow-up
   whose durable `TaskRecord` registration fails transiently is not dropped: it
   returns to the pending slot (unless a newer wake has already replaced it)
   and is retried with capped exponential backoff, re-checking the live grant
   and target before each attempt. Coalescing still keeps only the latest
   pending prompt: an accepted wake that a newer wake replaces before its
   follow-up starts never runs on its own, so `ok` does not promise a turn per
   call. The finished turn's lifecycle lease is released as soon as the turn returns, before its
   terminal write or any follow-up registration is retried, so an idle target
   stays deletable while the worker waits for the store.
   Idle pairs also spend from the per-instance continuous token bucket, admit
   against `AgentExecutionCapability`, record a durable `TaskRecord`, and run
   under `InternalPrincipal::PluginTool`.

**Success means in-process acceptance, not durable delivery.** `wake` returning
`ok` means this process accepted the wake. A wake that claims an idle pair has
a durable `TaskRecord` before it returns, but a wake coalesced onto a running
turn exists only in memory until its follow-up registers. If the process exits
first, that prompt is lost and the per-instance rate bucket starts fresh on the
next boot. Boot recovery marks a registered task abandoned by the previous
process `Lost`, but it cannot replay its prompt. A plugin that needs delivery
across restarts must keep its own record and wake again.

**Woken turns keep the caller's headless SOP step scope.** A wake issued from
inside a headless SOP step carries that step's tool scope into the woken turn,
as `send_message_to_peer`, `delegate` and `spawn_subagent` do, so the target
cannot call tools the step excludes. Each wake carries its own caller's scope,
including a coalesced follow-up.

**Woken turns keep the caller's channel restriction.** A wake issued from a turn
on a channel instance that sets `excluded_tools` carries that list into the
woken turn, as background delegation does, so the target cannot call the tools
the channel excludes. The list is the one read when the calling turn was
admitted.

**Restricted principals do not receive dispatch-capable tools.** A wake carries
the caller's identity into the target turn as attribution, but not the caller's
live agent and tool selectors. A tool instance holding `agent_dispatch`
therefore reports `requires_unrestricted_principal`, like `send_message_to_peer`.
Non-admin RPC sessions and other restricted principal postures withhold it even
when their tool selectors name it. Plugins without `agent_dispatch` are not
affected. This restriction stays in place until `dispatch.wake` can enforce the
caller's live authority in the target turn.

### `inbound`

`wit/v0/inbound.wit` is imported by the `channel-plugin` world. A channel plugin
runs with no listener of its own, so the host runs the listener (a webhook
server, a vendor tunnel, a polling client) and enqueues each received message.
The plugin drains the queue from its `poll-message` export by calling
`inbound-poll`, with `inbound-pending` available to drain in batches:

```wit
inbound-poll: func() -> option<host-inbound-message>;
inbound-pending: func() -> u32;
```

The host side owns an `InboundQueue` per channel; `WasmChannel::inbound` hands a
clone to the listener task so enqueued traffic is visible to the plugin's drain.

### Channel webhook ingress

A channel component can add `webhook-ingress` to its returned
`channel-capabilities` and implement `webhook-path` plus `parse-webhook`. The
host then mounts a GET/POST route at `/plugin/<path>`. The path is a runtime
claim, not config: it must contain 1–64 ASCII letters, digits, hyphens, or
underscores. The channel instance is rejected when the claim is empty, invalid,
or duplicated. All claims are resolved before the daemon replaces its route
map, so manifest iteration order cannot select a winner and a failed rebuild
cannot publish a partial generation. Publication carries a generation lease;
a retiring older channel supervisor cannot clear a newer route set.

Webhook ingress requires the component's effective `config_read` grant. For
each request, the gateway passes a typed `webhook-request` containing the HTTP
method, raw query, lowercase UTF-8 headers, and exact body bytes to
`parse-webhook` in a disposable configured store. The guest resolves
its current scoped config and secrets in that call, verifies platform
authenticity, and returns `webhook-response.messages`, `webhook-response.reply`,
or a typed `unauthorized` / `bad-request` rejection. Cancelling or timing out the HTTP
request drops that disposable store; it never strands the warm store used by
polling and outbound channel calls.

A verified challenge returns `reply(body)`: the gateway responds with HTTP 200
and that text, without sender authorization, idempotency, or agent delivery.
The host accepts at most 4096 UTF-8 bytes at both the component and HTTP
boundaries; excess returns the fixed `502 invalid webhook response`. Method
and query come from the request fields, never reserved headers. A message's
channel name has no response-control meaning. `HEAD` and other unsupported
methods return `405` with `Allow: GET, POST` before reaching the component.

The unauthenticated edge remains host-governed:

- The canonical trusted-forwarded-aware webhook rate limiter runs before route
  lookup. Request bodies use the gateway's 64 KiB ceiling, each route has a
  64-request queue, and parse plus delivery has a 10-second deadline.
- Public responses are fixed: success is `200`; guest authentication and
  payload rejections are opaque `401` and `400`; host, component, or downstream
  failures are opaque `503`; timeout is `504`; queue or rate saturation is
  `429`. Guest and Wasmtime diagnostics are bounded, attributed, and remain in
  host logs; guest diagnostics must never contain credentials or raw secrets.
- After guest authentication, the host stamps the admitted `plugin.<alias>`
  identity and resolves `[peer_groups.*].external_peers` for that channel live.
  Plugin sender matching is exact (`"*"` remains the explicit allow-all entry).
  Denied senders never reserve an idempotency key or reach the channel queue.
  The same live, default-deny gate applies to messages returned by
  `poll-message`, so every plugin inbound bridge shares one host policy.
- Non-empty guest message IDs are deduplicated in a namespace derived from the
  route. An in-flight duplicate waits for the owning delivery to commit or roll
  back; generation-scoped ownership tokens prevent a stale owner from erasing
  a replacement reservation. Failed or cancelled delivery rolls back, so a
  provider retry can become the new owner.

This changes the unfrozen experimental `wit/v0` channel world. Every channel
component, including one that does not serve webhooks, must be rebuilt against
the WIT shipped by the target host and export the documented capability-gated
stubs. The frozen-version compatibility window does not apply yet.

### `logging`

`wit/v0/logging.wit` is imported by all three worlds. Plugins call `log-record`
to emit structured events back to the host:

```wit
log-record: func(level: log-level, event: plugin-event);
```

The call is fire-and-forget: it returns nothing and the host
(`component_logging.rs`) absorbs all errors, so a failed log write can never
crash plugin execution. Delivery is asynchronous: the import hands the record
to a bounded host-side queue drained by a dedicated thread and returns without
blocking, so a slow or wedged log consumer can never hold a guest export past
`plugins.limits.call_timeout_ms`. Deferral does not change what an event
means: each record captures the host span current at the guest call site and
is written inside that scope, so agent/channel/tool attribution and the
terminal label match inline emission. The bound is a real memory bound, because
the event fields are unbounded strings copied to host memory outside the
guest's `max_memory_mb` ceiling: a record whose guest-controlled bytes exceed
64 KiB is dropped rather than truncated, and queued records draw on a fixed
8 MiB aggregate byte budget that is released only after a record is written.
A full queue, an over-cap record, or an exhausted budget all drop the newest
record; the drain thread reports the accumulated drop count after each write
and on an idle wake, so the loss stays observable even when no accepted
record ever follows the rejected ones. `plugin-action` and `plugin-outcome` mirror the closed
`Action` / `EventOutcome` taxonomies in `zeroclaw-log`; there is no escape-hatch
variant on purpose. Do not call `wasi:logging` directly, plugin events would be
formatted inconsistently and would not reach all of the destinations
`zeroclaw_log` writes to.

### `config`

`wit/v0/config.wit` is imported by the channel world. It returns the current
schema-validated, non-secret object as JSON:

```wit
get: func() -> result<json-string, config-error>;
```

The object preserves the types declared by `config_schema`; properties marked
`x-secret: true` are omitted. The service is available during `configure` and
operational channel exports. It returns `access-denied` when the admitted
instance lacks the effective `config_read` grant. Calls during component
initialization or static metadata discovery, resolver or validation failure,
and host-call budget exhaustion return `unavailable` without exposing internal
detail.

`config.get` is point-of-use access, not a load-time snapshot. A compliant
channel plugin **must** call it in each operation that uses config and must not
retain its returned object in warm guest state. This is a plugin conformance
rule: after returning JSON to trusted guest code, the host cannot prevent a
malicious component from copying it.

### `secrets`

`wit/v0/secrets.wit` is imported by the tool and channel worlds. The guest
supplies only a top-level property name:

```wit
get: func(name: string) -> result<string, secret-error>;
```

The host derives package, capability, binding, and effective grants from the
admitted `PluginInstanceScope`; none are guest inputs. Only direct top-level
string properties marked `x-secret: true` in the manifest schema are readable.
Tools can read them while the host dispatches `execute`. Channels can read them
during `configure` and operational calls such as send, poll, webhook parsing,
health, and capability-gated actions. Component initialization and static metadata exports
return `unavailable` without resolving config. Within one channel service frame,
every `config.get` and `secrets.get` uses one resolved canonical config revision;
that frame is dropped on every exit path. A compliant plugin therefore observes
a same-binding public/secret rotation together on its next operation.
`access-denied`, `not-found`, and `unavailable` deliberately reveal no resolver
or schema detail. Successful reads return plaintext to the trusted guest. The
service prevents public injection and cross-instance selection; it is not an
egress proxy that keeps the value hidden from plugin code. A compliant channel
plugin **must** resolve secrets at each point of use and must not retain a second
copy in warm state. The host cannot enforce non-retention after returning the
plaintext.

Secret property names use the same portable plugin-local grammar as state keys:
1–128 ASCII bytes containing only letters, digits, `_`, `-`, or `.`. URI, path,
namespace, control, and non-ASCII syntax is rejected during manifest admission.

### `state`

`wit/v0/state.wit` is imported by the tool and channel worlds. It provides
encrypted durable byte values owned by the exact admitted package, capability,
and binding:

```wit
get: func(key: string) -> result<option<state-entry>, state-error>;
put: func(key: string, value: list<u8>, expected-revision: option<u64>)
    -> result<u64, state-error>;
delete: func(key: string, expected-revision: u64) -> result<_, state-error>;
```

`state_read` permits `get`; `state_write` permits `put` and `delete`. `none` on
`put` is an absent-key compare-and-swap, while `some(revision)` must match the
current revision exactly. Writes return the new revision. Revisions are opaque
and never reused within an instance, so a key deleted and recreated cannot
satisfy a stale compare-and-swap. Keys use the portable
plugin-local grammar above and cannot select another instance. State is
available only during tool execution and channel service frames; static calls,
host-call budget exhaustion, storage/key failures, and integrity failures return
closed errors. Fixed per-instance entry, value, and total-size quotas return
`quota-exceeded` rather than partially committing a write.

The runtime stores one authenticated envelope per value in
`data/plugin-state.db`, encrypted with the install's existing `.secret_key`.
The database contains only keyed blind indexes and `enc2:` ciphertext. Missing
or replaced install keys fail closed and are never silently regenerated while
durable rows exist. Back up the database and `.secret_key` together.

### `sockets`

Host-mediated outbound TCP. `connect` takes a host, port, mode, and optional
TLS profile, and returns a `connection` resource:

- `plaintext`: raw TCP. Reachable wherever the operator granted the host;
  there is no separate plaintext exception (ADR-014).
- `direct-tls`: TLS is established before `connect` returns.
- `start-tls`: the connection starts in a negotiation phase where only
  `send-negotiation` and `receive-negotiation` work. `upgrade-tls` commits the
  stream to TLS in place; failure closes it, and there is no plaintext retry.

The host resolves the destination once, dials only the checked addresses, and
holds the instance's connection lease until the resource is dropped. TLS
verifies against the same roots as plugin HTTPS unless the request names a TLS
profile. `receive` never blocks; it returns `idle` when nothing is buffered.
Failures are the typed `socket-error` cases.

### `websocket`

Host-mediated outbound WebSocket. `connect` takes a plaintext (`ws`) or TLS
(`wss`) WebSocket URL,
extra headers, offered subprotocols, and an optional TLS profile, and returns a
`connection` resource with `send`, `receive`, `close`, and
`negotiated-subprotocol`. The host owns DNS, the destination decision, TLS, the
upgrade handshake, and bounded queues; headers that belong to the handshake
(`Host`, `Connection`, `Upgrade`, `Sec-WebSocket-*`) are refused. `receive`
never blocks, and once the terminal `closed` or `failed` event has been
drained it returns the `closed` error rather than `none`. Dropping the resource closes the socket and releases the
connection lease.

A refused `sockets` or `websocket` connect reaches the guest only as its typed
error. The host also logs the same WARN record a refused `wasi:http` request
produces, with `error_key` `plugin_egress_denied`: it names the instance
(`plugin`, `capability`, `binding`), the `transport` (`http`, `socket`, or
`websocket`), the requested host, and the reason. When the fix is a grant in
`egress_hosts` or a private-address carve-out in `egress_allow_private`,
`remedy` holds the exact `zeroclaw config set` command, carrying every entry
the instance's grant already has; other refusals, such as a name that did not
resolve, carry none. A connect refused because the instance's connection
budget is spent logs `plugin_egress_connection_limit` instead. A TLS failure
after the destination was authorized, such as a missing profile secret, is not
an egress refusal and is not recorded this way. Every refused attempt is
logged, so a plugin that retries should back off rather than reconnect in a
tight loop.

### TLS profiles

A `sockets` or `websocket` request may name a TLS profile the operator
configured on the instance (`[[plugins.entries.tls_profiles]]`). A profile
selects which certificate authorities to trust and, optionally, a client
certificate for mutual TLS, read from the instance's `x-secret` properties. It
never grants a destination: the request must first pass `egress_hosts`, and
the profile must also cover the host. Naming a profile on a plaintext
connection is an invalid request. The properties a profile references are
host-only: `secrets.get` returns `access-denied` for them, so the plugin never
holds the private key it authenticates with.

The host builds each connection's TLS configuration when that connection
opens, from the configuration revision of the service frame that opens it, and
the connection owns it. The frame's transient material is paired only with an
authorization derived from matching canonical configuration inputs. If policy,
profile references, or material changes between those views (including while
DNS is pending), opening the connection fails closed rather than combining
revisions. The comparison covers the instance's whole configuration entry (its
grants, its TLS profiles, and every config value) and the deployment's NAT64
prefixes and connection limit, so any such edit made while a frame runs fails
that frame's later connections that use a custom CA or client identity. A
later frame resolves rotated material; already-open connections are unchanged. Egress grants remain checked on each request, so a removed
profile or grant refuses the next connection. System roots are the exception: a profile that keeps them,
and a connection without a profile, use the roots plugin HTTPS trusts, which
are read once per process. A connection that is already open keeps the
identity it presented in its handshake until it is dropped or closed. Dropping
it, or cancelling the call that is still opening it, releases the
configuration together with the connection lease.

Authenticated operators can manage the values for existing profile bindings
under **Config → Storage → Secrets → Plugin TLS credentials**. The panel
lists the plugin instance, property, TLS profiles, destination hosts, and
whether the property is configured. Enter a new PEM value to set or replace
it. Saving requires secret encryption and an initialized encryption key.

Deleting a value can interrupt connections that depend on its TLS profile.
Deletion affects the current ZeroClaw configuration. Upstream credential
revocation and backup retention are separate operations.

### Per-plugin config (`__config` and `config.get`)

**Permission:** `config_read`

A plugin does not read process environment variables. Its manifest must pair
`config_read` with a Draft 2020-12 `config_schema`; either one without the other
is an invalid manifest. The schema root must be an object with a `properties`
map and `additionalProperties = false`. Each top-level property must declare
one of `string`, `boolean`, `integer`, `number`, `array`, or `object`, directly
or through a package-local JSON Pointer. Tool and channel consumers may set
`x-secret: true` on a direct top-level string property; nested, false, or
non-boolean markers and secret non-string properties are rejected.
Unknown keys, malformed encodings, and constraint violations reject the
instance before values are delivered to guest code.

The operator's canonical `plugins.entries.<instance-key>.config` values remain
a secret-marked string map in memory and are encrypted when persisted. The host
derives the versioned `zpi1_…` entry key from the full package, capability, and
binding identity; this lets different packages and capability worlds safely
reuse aliases such as `main`. The admitted package manifest selects the schema.
A `string` value is stored directly; `boolean`,
`integer`, and `number` values use JSON scalar text such as `"true"`, `"4"`,
or `"0.5"`; `array` and `object` values use JSON text such as
`'["urgent","ops"]'` or `'{"region":"us-east"}'`. The host materializes and
validates the complete data into typed JSON for each use, then partitions every
property exactly once. For a tool, non-secret values are injected under the
reserved `__config` key:

```json
{
  "prompt": "a sunset",
  "__config": {
    "retry_limit": 4,
    "enabled": true,
    "labels": ["urgent", "ops"]
  }
}
```

The omitted `api_key` is read explicitly with `secrets.get("api_key")` if its
schema marks it secret. `runtime.rs` strips any caller-supplied `__config`
before injecting the public section, so the section cannot be spoofed. Tool
public injection and secret reads within one `execute` frame share one resolved
live-config revision; the frame is dropped on success, error, trap, panic, or
cancellation. A channel's `configure` export has no config parameter. It calls
`config.get` for the public object and `secrets.get` for secret properties, as
does each later operational export that uses configuration. Both imports within
one call share one resolved revision. The host drops that materialized view on
success, error, trap, panic, or cancellation. Public config and credential
changes within the same logical binding are therefore available together on the
next operation when the compliant guest resolves both at point of use.

When the manifest requests `config_read` but the host does not effectively
grant it, resolution substitutes an empty object and validates that object
before guest code runs. A schema with required fields fails closed during
construction. If the empty object is valid, tools omit the empty `__config`,
while channel `config.get` and `secrets.get` return `access-denied`. A plugin
only ever sees its own section.

Channel static metadata exports cannot call either config service and are read
once at load. Changing a bot/account identity or any config-derived capability,
self-handle, mention, or multi-message delay therefore requires channel
lifecycle reconstruction; ordinary public config and credential rotation for
the same logical binding does not.
Tool and channel are the current config consumers. The memory world has no
config import yet, so memory plugins must not request `config_read` until that
ABI and runtime wiring land.

### Declared egress (`[egress]`)

**Applies to:** any plugin requesting a transport permission (`http_client`)

A manifest may carry an optional `[egress]` table naming the destinations the
plugin declares it needs:

```toml
[egress]
hosts = ["api.example.com", "*.cdn.example.com"]
```

Entries use the strict egress grammar: exact hosts or explicit `*.suffix`
patterns, with no allow-all form. Invalid grammar rejects the whole manifest at
discovery and at install. The table is part of the canonical manifest bytes, so
a signed manifest covers it and changing it requires re-signing.

This is an attestation of intent, never a grant. The allowlist the host
enforces is the operator's `plugins.entries.<instance-key>.egress_hosts`, on the
same `zpi1_…` row that carries the instance's private `config` map, resolved
from live config per request rather than snapshotted into the store. A
component shipping its own `[egress]` table without an operator grant reaches
nothing. On this release the grant alone governs that check: the declaration is
not additionally intersected with it at request time, so declaring a host
neither grants it nor bounds a grant the operator authored. Intersecting the
two is later rollout work under
[#8850](https://github.com/zeroclaw-labs/zeroclaw/issues/8850).

What the declaration buys is the install ceremony. `zeroclaw plugin install`
seeds it into the `[[plugins.entries]]` row it creates, so a first install of a
plugin that declares its destinations works without the operator transcribing
hosts, and the seeded values are printed. It never extends a row that already
exists: an upgrade whose declaration grew prints the difference plus the exact
`zeroclaw config set` command, and the operator applies it. `zeroclaw plugin
update` seeds nothing at all, not even into a row it creates, and prints the
same difference. `zeroclaw plugin list` reports the same gap as a standing
diagnostic. Declare the destinations your code actually contacts, and treat a
growing declaration as something every operator has to approve on every
upgrade.

A channel instance's row is created when an operator binds its alias, with
`zeroclaw plugin bind <package> --channel-alias <alias>` or with
`zeroclaw plugin install <source> --channel-alias <alias>`, and the declaration
is seeded into it only on an explicit `--egress declared`. `--egress none`
binds with an empty grant instead, and a bind that would create the row with
neither flag refuses and lists your declared hosts. For a channel instance the
declaration counts with `websocket_client` or `socket_client` as well as
`http_client`.

If reinstall finds an unsupported pre-typed-config row keyed by the package
name, install refuses before creating the derived `zpi1_…` row and prints the
same ordered update steps as `plugin list`. The package install rolls back and
the old private config and both egress lists stay untouched until the operator
updates the beta configuration and retries.

Plugins whose destination is deployment configuration (a self-hosted Gitea, a
LAN Nextcloud) should declare nothing here. The operator authors that grant
directly on the instance row, and a manifest that declares nothing is never
reported as having lost destinations.

## WASI Component Host

The host (`crates/zeroclaw-plugins/src/component.rs`) compiles and instantiates
components against a single async `wasmtime::Engine`. How a `.wasm` file is
loaded depends on the build's execution backend:

- **`plugins-wasm-cranelift`**: a JIT backend is present, so `load_component`
  compiles a `.wasm` component on load via `Component::from_file`.
- **No JIT backend** (`plugins-wasm-pulley` or runtime-only): there is no
  compiler in the binary, so `load_component` deserializes the file directly via
  `Component::deserialize_file`, treating it as a precompiled `.cwasm` produced
  by a matching wasmtime. A mismatched artifact is rejected by deserialize's
  version check.

Both backend features pull in `plugins-wasmtime`; the load path keys off whether
the cranelift compiler is in the build, not off pulley.

### Execution and allocation limits

Every guest export runs under per-call resource limits the host applies to the
store. The engine enables fuel metering, and each call is given a fresh fuel
budget so a runaway or malicious component traps instead of hanging the host.
The host also applies a wall-clock deadline around the complete export future,
including time awaiting async host imports such as `wasi:http`; periodic fuel
yields ensure uninterrupted guest computation cannot starve that timer, and
guest-reachable host imports never block the executor (log records are handed
to a bounded queue and written by a dedicated host thread), so the deadline
stays observable while host work runs. A
store-wide limiter bounds the sum of linear memory bytes, the sum of table
elements, and the instance count. Allocation budgets last for the store's
lifetime and are shared by all its memories and tables, including initial
allocations. Reservations remain charged if the allocator subsequently fails.
These limits do not cover host allocations, Wasmtime bookkeeping, or virtual
address reservations. The tool world gets a fresh store per execute. Warm
channel and memory stores receive fresh fuel before each call, while retaining
their allocation budgets.

The five bounds are operator-tunable and every value is validated as non-zero:
`plugins.limits.call_fuel` (default 1,000,000,000 instruction units),
`plugins.limits.call_timeout_ms` (default 30,000 milliseconds),
`plugins.limits.max_memory_mb` (default 256), `plugins.limits.max_table_elements`
(default 100,000), and `plugins.limits.max_instances` (default 64). A store can
only be built with explicit limits, so no load path can construct an
unsandboxed plugin. Guest `wasi:http` request options may end a call sooner but
cannot extend the host deadline. An interrupted warm store is never resumed,
and neither a channel nor a memory backend reuses a store whose call failed
inside Wasmtime: after a guest trap, exhausted fuel, or a failed host import,
Wasmtime refuses every later call into the store, and a result it could not
lift skips the export's post-return cleanup. Channels recreate the instance
from host-owned inputs on the next call, waiting when traps and missed
deadlines, other than in approval and choice prompts, outrun a rebuild budget
of three at once and one per five minutes after that. Memory instances remain
unavailable until their owner rebuilds them, and later calls that reach the
plugin fail with the error a missed deadline leaves. A rebuilt memory instance
starts empty, because the memory world gives a plugin no storage outside its
own instance. The canonical fields and defaults live in the
[Config reference](../reference/index.md).

### 32-bit address space (wasip2 is wasm32)

The plugin target is `wasm32-wasip2`, and the host engine is built with fuel
metering enabled (`Config::consume_fuel(true)`) without `wasm_memory64`. The
plugin boundary is a fixed 32-bit format, and that has consequences worth
stating plainly:

- **The guest address space is 32-bit.** A plugin runs in a wasm32 linear
  memory. Large values cross the boundary by value: a channel plugin's
  `media-attachment` carries its full bytes as a `list<u8>`, and `wit/v0/channel.wit`
  already notes this can be several megabytes and leaves a resource-handle model
  to a future revision. Within that 32-bit space the host applies an explicit
  per-store memory ceiling from `plugins.limits.max_memory_mb` (default 256),
  so a guest is bounded by the smaller of the wasm32 address space and that
  ZeroClaw-configured cap.
- **The component ABI lowers offsets as 32-bit regardless of host word size.**
  Even on a 64-bit host, list and string offsets in the canonical ABI are
  `i32`. `memory64` widens a guest's linear-memory addressing, not the
  component-model canonical ABI, so enabling it would not make WIT-level fields
  64-bit.
- **There is no 64-bit wasip2 target to bind against.** `wasm32-wasip2` is the
  only WASI Preview 2 target in rustc and LLVM today; a plugin cannot be
  compiled to a 64-bit p2 component, so there is nothing for the host to load
  even if the engine enabled `memory64`.

This is an upstream-toolchain constraint, not a host limitation that a flag in
this repo can lift. When a 64-bit p2 target and a wider component ABI land
upstream, the `bindgen!` seam regenerates against them and field widths are
revisited in the WIT under the `wit/VERSIONING.md` window. Until then, treat the
plugin boundary as 32-bit by construction.

## Signatures

Plugin manifests may carry an Ed25519 signature
(`crates/zeroclaw-plugins/src/signature.rs`). The signature is base64url-encoded
over the canonical manifest bytes (the parsed TOML with only the exact root
`signature` and `publisher_key` entries removed); the publisher's public key is
hex-encoded. Nested schema properties with those names remain signed. The host
enforces one of three modes from `plugins.security.signature_mode`:

| Mode | Unsigned plugin | Untrusted or invalid signature |
|------|-----------------|--------------------------------|
| `strict` | rejected | rejected |
| `permissive` | loaded with a warning | loaded with a warning |
| `disabled` | loaded | not checked |

Verification runs at both discovery and install. Discovery skips a plugin that
fails its policy rather than aborting the whole host; install returns the error.

## Writing a plugin in Rust

A plugin is a `cdylib` crate that targets the component model. Generate the
guest bindings from the same `wit/v0` package the host uses, implement the
exported world, and compile to `wasm32-wasip2`. For the full worked
walkthroughs from empty crate to installed plugin, see the
[plugin guides](../plugins/index.md); the notes below cover the
build and install mechanics.

### Building

<div class="os-tabs-src">

#### sh

```sh
# Install the WASI Preview 2 target (once)
rustup target add wasm32-wasip2

# Build the component
cargo build --target wasm32-wasip2 --release
```

</div>

The output component is at `target/wasm32-wasip2/release/<crate_name>.wasm`.
Copy it alongside your `manifest.toml`. For a runtime-only host build with no JIT
backend, precompile the component to a `.cwasm` with a matching wasmtime and ship
that instead, since such a host deserializes rather than compiles on load.

The host's tool-plugin tests do not depend on a published artifact:
`crates/zeroclaw-plugins/tests/fixtures/tool-fixture` is an in-tree component
built from source at test time, and `reference_plugin.rs` and
`reference_plugin_e2e.rs` drive it through the same `PluginHost`,
`config_schema`, and config-resolution paths the daemon runs. If the fixture
cannot be built, those tests fail.

### Installing

<div class="os-tabs-src">

#### sh

```sh
# Copy to plugin directory
zeroclaw plugin install /path/to/my-plugin/

# Or manually
cp -r my-plugin/ ~/.zeroclaw/plugins/my-plugin/
```

</div>

## Configuration

Operator values currently enter through generic string-map storage: edit
`[[plugins.entries]]` in TOML, or use `zeroclaw config set` once the instance's
entry exists. A tool install seeds its default-binding entry. A channel key
depends on its configured alias, so a channel instance's entry is seeded when
that alias is bound, by `zeroclaw plugin bind <package> --channel-alias <alias>`
or by `zeroclaw plugin install <source> --channel-alias <alias>`. The
alias-aware construction that resolves a channel's typed config from that
configured alias landed in
[#10146](https://github.com/zeroclaw-labs/zeroclaw/pull/10146).
`zeroclaw plugin info <package>` prints every key the package owns, for
migration and later edits: the tool binding's, and one per bound alias when the
installed version owns instance state and an instance can be named by that
alias. Each such bound alias also gets that instance's readiness, with or
without a key line: required keys set or missing, the config and egress
verdicts, and whether the runtime will admit it.
Schema-driven forms and inline field help are not
implemented yet. The current surfaces are:

- **The CLI** handles plugin lifecycle with `list`, `search`, `install`,
  `bind`, `remove`, `info`, and `migrate`. `zeroclaw config set` writes
  individual raw plugin values; it does not interpret the plugin's schema.
- **zerocode** can edit ZeroClaw's static plugin-host settings, but does not yet
  generate per-plugin fields from `config_schema`.
- **The web gateway** is read-only for plugins: `GET /api/plugins` reports the
  loaded plugins and whether the system is enabled.
- **The host** validates `config_schema` when admitting the package and
  validates/materializes operator values again before guest use.
- **The manifest schema**, for plugin authors, is the sole type and validation
  contract at the guest boundary. Define every supported key and constraint
  there; do not duplicate that contract in a host runtime config struct. Guest
  code should deserialize the host-validated JSON into its native typed struct.

The static config schema supplies the generic storage and secret-marking path,
not a dynamic per-plugin editor. The plugin config types in
`crates/zeroclaw-config/src/schema.rs` carry `#[prefix = "plugins"]`,
`#[prefix = "plugins.entries"]`, and `#[prefix = "plugins.security"]`, and the
`Configurable` derive turns each prefixed field into a generic config path.
Secret fields (a plugin entry's `config` map is marked `#[secret]`) encrypt at
rest under the adjacent `.secret_key`. The canonical fields,
defaults, and the `signature_mode` values for host configuration live in the
[Config reference](../reference/index.md); that schema is the source of truth,
while each plugin manifest is the source of truth for its private config shape.

### Build features

The plugin host is a compile-time opt-in. The binary-level features in the
workspace `Cargo.toml` select whether plugins are built in at all and which
execution backend ships:

- `plugins-wasm` is the umbrella that pulls the plugin host and its runtime
  integration into the binary. Every backend feature below implies it, so
  enabling any execution backend (e.g. `--features plugins-wasm-cranelift`)
  always carries the plugin host and its CLI surface; a backend-only build
  cannot silently produce a binary without the `plugin` subcommand. The
  umbrella alone is equivalent to `plugins-wasm-runtime-only`: no JIT, so
  only precompiled `.cwasm` components load.
- `plugins-wasm-runtime-only` is the smallest and fastest to start: no JIT, so
  components are deserialized from a precompiled `.cwasm`.
- `plugins-wasm-cranelift` adds the Cranelift compiler, so a `.wasm` component
  is compiled on load. It is the only feature that includes a compiler, and
  the only one that can load the `.wasm` components the plugin registry
  publishes.
- `plugins-wasm-pulley` compiles in wasmtime's Pulley interpreter. ZeroClaw
  never selects Pulley as a compilation target, so on hosts with a native
  Cranelift backend the feature changes nothing: alone it behaves like
  `plugins-wasm-runtime-only`, and with `plugins-wasm-cranelift` it compiles
  native code. On hosts without a native backend, such as 32-bit ARM,
  wasmtime targets Pulley by itself.

These delegate to the `zeroclaw-plugins` crate features
(`plugins-wasmtime`, `plugins-wasm-cranelift`, `plugins-wasm-pulley`) that wire
up `wasmtime`. The load path keys off whether the Cranelift compiler is in the
build, as described under WASI Component Host. Read the feature comments in the
workspace `Cargo.toml` for the authoritative descriptions.

### Plugin support per release artifact

The standard distribution feature set (`cargo generate features --selection
dist`, resolved per target from the registry in the workspace `Cargo.toml`)
carries `plugins-wasm-cranelift` on the seven 64-bit desktop and server targets
and excludes it on 32-bit ARM and the experimental Android target. Which
artifact carries the host, and what proves it:

| Artifact | Plugin host | Accepted package | Proof |
|---|---|---|---|
| CLI archives for x86_64 and aarch64 Linux (glibc and musl), aarch64 and x86_64 macOS, x86_64 Windows | Cranelift compiler, `.wasm` compiled on load | `.wasm` component built against the release's `wit/v0` | the release executes a plugin from each archive on its own platform (the `plugin-smoke` job) before `publish` and `docker` run |
| CLI archives for armv7 and arm (ARMv6) Linux | none: `plugin` is not a command | none | the registry's per-target policy, pinned by an xtask test |
| CLI archive for aarch64-linux-android (experimental) | none | none | the same policy |
| GHCR `latest`, versioned, and `debian` images | Cranelift: they repackage the x86_64 and aarch64 Linux glibc archives | `.wasm` | inherits the archive smoke; nothing runs inside the image |
| GHCR `dist` variant, AUR package, Nix flake package, `setup.bat` source build | Cranelift: source builds from the generated distribution list | `.wasm` | none |
| GHCR `all-features` image | Cranelift, Pulley, and runtime-only all compiled in | `.wasm` | none |
| GHCR `minimal` and `default-features` images | none | none | |
| Desktop bundles (dmg, deb, AppImage, msi, setup exe) | Cranelift: the standard sidecar build uses the target's generated `dist` features (plus `embedded-web` on macOS) | `.wasm` | source wiring in `scripts/desktop/prepare-kernel.sh`; desktop bundles have no plugin smoke gate |
| `cargo install zeroclaw` and the `install.sh` source build | none by default; opt in with `--features plugins-wasm-cranelift` | `.wasm` with the opt-in | |
| Homebrew core | formula-owned, outside this repository | | |

Limits that hold for every artifact with the host:

- `wit/v0` is unstable. A plugin must be built against the WIT shipped with
  the release that runs it (`wit/VERSIONING.md`); the manifest carries no host
  or WIT version, so a mismatch surfaces at the install-time load check.
- Compiling a component needs memory that becomes executable after it is
  written. Environments that forbid that, such as systemd units with
  `MemoryDenyWriteExecute=yes` or SELinux `execmem` denials, refuse every
  plugin load while the rest of the binary runs normally.
- Official registry packages are unsigned today, so under
  `signature_mode = "strict"` none of them install.
- Every tool call compiles the component again; there is no compilation cache.
- The runtime defaults stay closed. An installed tool or skill package
  contributes nothing until the operator sets `plugins.enabled` and
  `plugins.auto_discover`. Once both are set, every build of the tool
  registry compiles and instantiates each admitted tool component and
  queries its name, description, and parameter schema under the package's
  declared permissions and egress policy; approval gates `execute` only. A
  channel package runs once `plugins.enabled` is set, the operator declares
  it under `[channels.plugin.<alias>]`, and an enabled agent lists
  `plugin.<alias>` among its channels; for a package that mirrors a native
  channel through `provides`, activation under `[channels.<provides>.<alias>]`
  is recorded but not constructed yet. Each plugin tool call still needs
  operator approval unless the agent's risk profile pre-approves it
  (`auto_approve`, including the `*` wildcard, or `level = "full"`) or the
  operator answered Always for that tool earlier in the same CLI session or
  channel turn; tools in `always_ask` prompt every time.

### Interrupted installation recovery

`zeroclaw plugin remove <name>` can recover an unloaded, empty or structurally
incomplete package directory that holds only what an install writes: a
manifest naming that package, the component file at `wasm_path` with the
folders on its way, and, for a skill plugin, a `skills/` tree of folders and
files. Signature-policy refusals, healthy packages, loaded aliases, symlinks,
uninspectable contents, and directories holding anything else remain
protected. Recovery claims a single directory generation before admission and
deletion; it never uses a stale verdict to recursively delete a replacement at
the package name.

Install, migration, and recovery coordinate through a persistent hidden OS
lock under the plugins root. Only install, update, migrate, remove, and
listing what an interrupted update displaced open that root and its lock, so
a host that only discovers plugins, such as one the daemon keeps, holds
nothing in the plugins directory. On Windows an open root pins the plugins
directory and its ancestors against rename until its host drops. A process
that cannot take the lock within 60 seconds gives up and names the lock file.
Any account that can read that file can hold the lock, so the plugins
directory is treated as one account's state: on Unix the lock and each
transaction lease are created readable and writable by their owner only
(mode `0600`). A lock another
account created, for example with `sudo`, cannot be opened, so install,
update, migrate and remove fail at once and name it; remove that file while
nothing is installing. Where the operating system or filesystem offers no
file locking, install, update, migrate and remove refuse. New
staging directories use unique generations and an OS-held lease, rather than a
PID as ownership evidence. Recovery cleans an abandoned protocol stage only
while recovering an actual final package, or while finishing the delete of one
an earlier remove had judged. An install cleans the abandoned protocol stages
of the package it installs before it stages its own, skipping any it cannot
clear. It first refuses a source that lies inside one of that package's
stages, compared by directory identity rather than path spelling, because the
source's `skills/` tree is copied after the clean; nothing is cleaned then.
Legacy PID-only stages without proof of abandonment are retained, and
`plugin remove` prints their paths; they do not prevent a new install from
using fresh staging.

A refused claimed package is restored without overwriting a concurrent
occupant. If restoration cannot complete, the error names its retained hidden
transaction location. Preserve that directory, resolve the reported conflict,
and retry `plugin remove`: retry restores the package before applying normal
admission policy. A claim whose delete had begun is marked, and a retry
finishes that delete instead of restoring it. A hidden transaction is never, by its name alone, evidence
that a healthy package can be deleted. Filesystem namespace changes and
unsupported locking refuse recovery safely. Package moves require an atomic
rename that refuses every existing destination, including an empty directory.
Where the platform or filesystem cannot provide it (other Unix platforms such
as FreeBSD, an NFS mount without no-replace support, or Linux before 3.15),
installation and recovery refuse the move. A failed claim leaves the final
entry unmoved. An install refused this way removes the copy it staged and
says the move is unsupported; any other failed publication, and a failed
restoration, retains the package in its hidden transaction and reports that
path. No plain replacing rename is used.
