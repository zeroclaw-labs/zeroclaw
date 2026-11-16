# MCP

Neuro is an MCP client: it connects to external [Model Context Protocol](https://modelcontextprotocol.io) servers and exposes their tools to the agent. Each MCP tool is namespaced as `<server>__<tool>` (for example `filesystem__read_file`), so tools from different servers never collide.

## Configure MCP

MCP support is enabled by default (`mcp.enabled = true`), but **omission is not a grant**. An agent sees MCP tools only after it is granted a server through `agents.<alias>.mcp_bundles` (see Per-agent server scoping below). The catalog builtin (`aiworkers`) shows up for `/mcp` with an empty `[[mcp.servers]]` table — you do not copy command/url into TOML.

Set `mcp.enabled = false` to disable MCP globally: the supervisor never spawns, and the agent card hides MCP the same way as “no grant”.

Custom servers still go under `mcp.servers`:

```sh
neuro config set mcp.servers.filesystem.command npx
```

## Sleep / wake

A host-wide supervisor owns process liveness (one stdio child or HTTP session per canonical server name). Grants are **not** cached there: every turn re-reads `Config::mcp_servers_for_agent`.

| State | What happens |
|---|---|
| No grant on any agent | Hidden: no tools, no MCP button on the agent card (web + Telegram) |
| Grant via `/mcp` | Stopped: schema may be primed, process is not held |
| `tools/list` or `tools/call` | Wake: handshake, then idle |
| Idle 5 minutes, or last grant revoked | Sleep: stdio child killed (`kill_on_drop`); HTTP transport dropped. Schema cache stays |

The 5-minute idle is a code constant (`MCP_IDLE`), not a TOML key. Two agents sharing `aiworkers` share one process. A call in flight holds a refcount so idle cannot kill mid-tool.

## `/mcp` — the only on-switch

Until an agent has a grant, MCP is hidden from the model **and** from the agent card. Enable it with:

- Telegram `/mcp` — sends the grant/token card (not a wall of text). `/mcp <name>` grants that server; the stdio secret stays on the Mini App button on the same card.
- Web chat `/mcp` / `/mcp <name>` — same: grant + secret status in the chat. That chat status **is** the MCP page for the web UI.

After a grant the MCP block/button comes back so you can turn it off. The next agent turn picks the grant up — **no `/restart`**.

## Built-in catalog

Neuro ships a small catalog of MCP servers. They are **off by default**.

| Name | Transport | Auth |
|---|---|---|
| `aiworkers` | stdio (`aiworkers-mcp`, else pinned `uv`/`uvx`) | `AIWORKERS_API_KEY` via Telegram Mini App, or the model-provider key |

The catalog in `neuro-config` is the source of truth for launch defaults (command/url). Operator overlays live in `[[mcp.servers]]` (secret values, optional command/url override). Granting a builtin does **not** copy command/url into TOML.

Activation: `/mcp aiworkers`. Tap Token on the card (Mini App, same auth as the provider-key form). The field accepts either an `awp_` token minted at `https://t.me/aiworkersbot?start=mcp`, **or** nothing at all — an empty field reuses the `aiworkers` model-provider key (`providers.models.aiworkers.<alias>.api_key`), the same key already used for LLM calls. The secret is **host-wide**; agents differ only by grant.

The Mini App button needs a public origin. `mcp.oauth_public_base_url` wins when set; otherwise the gateway's own `gateway.host`/`gateway.port` is used, so a phone on the same network can still open the form.

Stdio spawn looks up `aiworkers-mcp` on `PATH`, then `uvx` / `uv` on `PATH`, then a one-shot official `uv` install into `{data_dir}/libexec/uv`. The launch rewrite is in-memory; it never writes `command` into config.toml. HTTP builtins download nothing.

## Per-agent server scoping (`mcp_bundles`)

A catalog entry or a `[[mcp.servers]]` row only *defines* a server. Which servers an agent actually connects to is decided by that agent's `agents.<alias>.mcp_bundles`, and the model is secure by default: omission is not a grant.

- An agent with no `mcp_bundles` connects to **no** MCP servers, even when the catalog or `mcp.servers` is non-empty — and the MCP UI stays hidden.
- A bundle `[mcp_bundles.<alias>]` names the servers it grants by catalog ID or `mcp.servers` `name`, with an optional `exclude` list. An agent's grant is the union of the servers across every bundle it references, minus any name excluded by any of those bundles (deny wins).
- An unknown bundle alias, or a bundle server name that matches no catalog entry and no configured server, grants nothing. Both fail closed and are reported as non-fatal warnings by config validation, so a typo narrows an agent's access instead of widening it.

```toml
[[mcp.servers]]
name = "filesystem"
command = "npx"

[mcp_bundles.files]
servers = ["filesystem"]

[agents.assistant]
mcp_bundles = ["files"]   # connects to `filesystem`; an agent without this gets no MCP servers
```

- Grants resolve from live `Config` on each turn (`Config::mcp_servers_for_agent`). A `/mcp` grant is visible on the **next** agent turn without a daemon restart. WebSocket sessions constructed at `session/new` pick up the grant on the next session.

This is the *connection* boundary (which servers an agent talks to at all). The `allowed_tools` / `excluded_tools` controls below are the per-tool *capability* boundary applied on top of whatever a granted server exposes.

## Transports

A server is reached over one of three transports (the `transport` field):

| Transport | When to use | Required fields |
|---|---|---|
| `stdio` (default) | A local process you spawn (a Node.js or Python MCP server) | `command`, optional `args`, `env` |
| `http` | A remote server speaking MCP over HTTP POST | `url`, optional `headers` |
| `sse` | A remote server speaking MCP over HTTP + Server-Sent Events | `url`, optional `headers` |

`env` (stdio) and `headers` (http/sse) are stored as secrets; `headers` commonly carries the `Authorization: Bearer …` token for the upstream server.

### OAuth for custom HTTP servers

A custom HTTP/SSE server that returns `401` + `WWW-Authenticate: Bearer resource_metadata=…` uses OAuth 2.1 authorization code + PKCE. Neuro does **not** spawn a local MCP process for it.

```toml
[mcp]
oauth_public_base_url = "https://your-public-neuro-host"

[[mcp.servers]]
name = "remote-fs"
transport = "http"
url = "https://mcp.example.com/v1/mcp"

[mcp_bundles.files]
servers = ["remote-fs"]

[agents.1]
mcp_bundles = ["files"]
```

`oauth_public_base_url` is the public origin the authorization server can reach. HTTPS is preferred; plain HTTP is accepted when TLS is not terminated yet:

- `GET {origin}/mcp-oauth-client.json` — Client ID Metadata Document
- `GET {origin}/mcp/oauth/callback` — browser redirect after sign-in

Tokens are stored in `<config-dir>/mcp-oauth.json` (encrypted when `[secrets] encrypt = true`). They are **not** copied into `mcp.servers.*.headers`. Without `oauth_public_base_url`, login uses loopback `http://127.0.0.1:19847/callback` (browser on the same machine as Neuro).

There is no built-in catalog entry that needs this path — the catalog ships `aiworkers` only, which authenticates with a pasted token. OAuth applies to servers you add yourself.

Add a server through the gateway, zerocode, or `neuro config set` (for example `neuro config set mcp.servers.filesystem.command npx`). A stdio server needs `command` plus optional `args`/`env`; an http/sse server needs `url` plus optional `headers`. The per-field commands are in the field table below.

## Editing servers

Three surfaces edit the same `[[mcp.servers]]` table:

- **`config.toml`**: hand-edit the keys documented below. The full table is round-tripped on save.
- **zerocode TUI** (`/config` -> `mcp.servers`): first-class per-field editor. The section shows one row per server, labeled with the server's `name`; enter a row to edit `transport`, `command` / `url`, `headers`, `env`, and `tool_timeout_secs` as individual fields. `+ Add` creates a new entry seeded with the name you supply; deleting from the alias list removes the entry. The `name` field is not edited inline because renaming the natural key mid-edit would invalidate in-flight references; use the dashboard or hand-edit `config.toml` to rename for now.
- **Web dashboard**: currently renders `mcp.servers` through a JSON-array editor. A migration to the same per-field surface the TUI uses is planned; until then the dashboard remains a usable but coarser editor.

## Server fields

Per-server fields (`[[mcp.servers]]`), generated from the schema:

{{#config-fields mcp.servers}}

`tool_timeout_secs` is an optional per-call timeout; it must be greater than 0 and is capped at 600 seconds.

## Top-level fields

{{#config-fields mcp}}

## Deferred loading

`mcp.deferred_loading` is `false` by default, so configured MCP tools are included in the model context eagerly. Set it to `true` to place only MCP tool **names** in the system prompt; the LLM calls the built-in `tool_search` tool to fetch a tool's full schema before invoking it. This keeps the initial context window small when a server exposes many tools.

## Security and approval

MCP tool calls go through the same approval gate as every other tool, governed by the agent's risk profile (`risk_profiles.<alias>`). The `tool_search` discovery step is auto-approved so deferred MCP loading can work in non-interactive sessions, but tools discovered from MCP servers still follow the normal approval policy:

- At autonomy `level = full`, no tool call prompts (MCP tools included).
- Otherwise, an MCP tool call prompts for approval unless its **prefixed** name (`<server>__<tool>`) is in the profile's `auto_approve` list. `auto_approve = ["*"]` approves everything; an exact entry like `auto_approve = ["filesystem__read_file"]` approves just that tool.
- `always_ask` is the inverse: a name (or `"*"`) there always prompts, overriding `auto_approve`.

### Authorization: `allowed_tools` / `excluded_tools`

Approval gates *when* a tool call needs a human green-light. Authorization gates *whether* the agent can call a tool at all. The two are independent.

Keep the three MCP tool controls on their own axes:

| Control | Scope | Use it for |
|---|---|---|
| `tool_filter_groups` | Prompt/context exposure | Decide which MCP tool schemas are visible to the model for a turn. |
| `auto_approve` / `always_ask` | Approval policy | Decide whether a selected MCP tool call requires operator approval. |
| `allowed_tools` / `excluded_tools` | Capability policy | Decide which prefixed tool names the risk profile may use at all. |

For runtime-discovered MCP tools the capability contract has an MCP-specific exception:

- If the risk profile's `allowed_tools` is empty or omitted, no authorization constraint applies; every discovered tool (MCP or built-in) is reachable. The TOML config does not distinguish an omitted field from `allowed_tools = []`; both deserialize to the same "no authorization constraint" state at the risk-profile level. If you need an explicit deny-all gate, do it on the caller-supplied per-run `allowed_tools` (cron jobs and other narrowers pass that list in directly) or via `excluded_tools` covering the specific tools you want blocked.
- If `allowed_tools` is non-empty, any MCP tool whose name contains `__` (the `<server>__<tool>` convention) is auto-admitted into the effective allow-list without being listed there individually. Non-MCP built-ins still need an exact entry.
- `excluded_tools` always subtracts, including from the auto-admitted MCP set. To block a single MCP tool like `filesystem__write_file` while keeping the rest of the `filesystem` server reachable, put it in `excluded_tools`.

The rationale: before this exception, every agent that pinned an `allowed_tools` list to lock down its built-in surface would silently lose every MCP tool, even ones the operator explicitly configured. The cost is that the deny-list is now the operator's primary lever for blocking destructive MCP capabilities under an allow-list-pinned profile.

If you want the strict pattern from before this change, where you only admit MCP tools you list explicitly with no `__` auto-admit, combine an explicit `allowed_tools` entry with an `excluded_tools` entry per destructive sibling you need blocked:

```toml
[risk_profiles.assistant]
allowed_tools = [
  "file_read",
  "filesystem__read_file",
]
# Block the destructive sibling that would otherwise be auto-admitted via
# the `__` exception above.
excluded_tools = [
  "filesystem__write_file",
]
auto_approve = [
  "filesystem__read_file",
]
```

The MCP `__` auto-admit exception is scoped to the **risk profile**'s `allowed_tools` only. Caller-supplied per-run allow-lists, like a cron job `allowed_tools` or any other narrowed invocation that passes an explicit list into the runtime, are still treated as strict explicit-list intersections, with no `__` auto-admit on top. A cron job that narrows itself to `allowed_tools = ["cron_add"]` will not surface `filesystem__write_file` to the model even when the agent's risk profile would otherwise auto-admit it via the `__` convention; the per-run narrowing remains a reliable capability boundary regardless of how many MCP servers are configured.

`auto_approve` alone does not hide a tool from the model; it only answers the approval question after the model selects that tool. Use `tool_filter_groups` to reduce prompt noise and `allowed_tools` / `excluded_tools` to enforce a capability boundary.

See [Autonomy levels](../security/autonomy.md) for the full per-profile field surface, and the [Config reference](../reference/config.md#mcp) for every MCP field and default.

## MCP Resources and Prompts

In addition to MCP **tools**, Neuro exposes MCP **resources** and **prompts**
from connected servers.

### Tools

Two built-in tools are available (subject to your agent's tool access policy):

- `mcp_resources`: `action: "list"` (optional `server`, `cursor`) lists
  resources; `action: "read"` with `uri` (prefixed `<server>__<uri>`) returns
  contents.
- `mcp_prompts`: `action: "list"` lists prompts; `action: "get"` with `name`
  (prefixed `<server>__<name>`) and optional `arguments` returns the rendered
  prompt messages.

Servers that do not advertise resource/prompt capabilities are skipped, and calls
against them return a clear "does not support" error.

### Pinning resources into context

Each MCP server entry accepts an optional `pinned_resources` field: a list of
resource URIs to read once at startup and inject into the system prompt. Set it
through the same config surfaces used to define the server (the gateway, zerocode,
or `neuro config set`, as shown under [Configure MCP](#configure-mcp)), naming
the resources you want the agent to always have on hand. The field defaults to
empty, so servers without it are unaffected.

Pinned content is read once per run (no live refresh) and is labeled
`trust="untrusted-external"` so the model treats it as data, not instructions.

### Security

Resource and prompt content originates from the configured MCP server and is
treated as **untrusted**: it is provenance-wrapped, secret-scrubbed, and
length-bounded before entering context. Access to `mcp_resources` / `mcp_prompts`
and to specific servers is governed by your agent's tool access policy (risk
profile), and narrows correctly when delegating to subagents.
