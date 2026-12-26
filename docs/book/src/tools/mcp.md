# MCP

ZeroClaw is an MCP client: it connects to external [Model Context Protocol](https://modelcontextprotocol.io) servers and exposes their tools to the agent. Each MCP tool is namespaced as `<server>__<tool>` (for example `filesystem__read_file`), so tools from different servers never collide.

## Configure MCP

MCP support is enabled by default, but no external MCP tools are exposed until at least one server is configured under `mcp.servers` and an agent is granted that server through its `mcp_bundles` (see Per-agent server scoping below). Configure through the gateway, zerocode, or `zeroclaw config set`:

```sh
zeroclaw config set mcp.servers.filesystem.command npx
```

Set `mcp.enabled = false` to disable MCP tool loading without removing server definitions.

## Per-agent server scoping (`mcp_bundles`)

A `[[mcp.servers]]` entry only *defines* a server. Which servers an agent actually connects to is decided by that agent's `agents.<alias>.mcp_bundles`, and the model is secure by default: omission is not a grant.

- An agent with no `mcp_bundles` connects to **no** MCP servers, even when `mcp.servers` is non-empty.
- A bundle `[mcp_bundles.<alias>]` names the servers it grants by their `mcp.servers` `name`, with an optional `exclude` list. An agent's grant is the union of the servers across every bundle it references, minus any name excluded by any of those bundles (deny wins).
- An unknown bundle alias, or a bundle server name that matches no configured server, grants nothing. Both fail closed and are reported as non-fatal warnings by config validation, so a typo narrows an agent's access instead of widening it.

```toml
[[mcp.servers]]
name = "filesystem"
command = "npx"

[mcp_bundles.files]
servers = ["filesystem"]

[agents.assistant]
mcp_bundles = ["files"]   # connects to `filesystem`; an agent without this gets no MCP servers
```

- Bundle changes take effect on **session restart**. The resolver (`Config::mcp_servers_for_agent`) runs at session/agent construction time; editing `[mcp_bundles.*]` or `agents.<alias>.mcp_bundles` while a session is live does not change that session's connected servers. End and restart the affected sessions to pick up new grants.

This is the *connection* boundary (which servers an agent talks to at all). The `allowed_tools` / `excluded_tools` controls below are the per-tool *capability* boundary applied on top of whatever a granted server exposes.

## Local configuration control bridge

The optional Unix/Python stdio server at
`scripts/mcp/config_control.py` lets an explicitly granted agent manage this
installation through the existing gateway configuration API. It adds no
runtime configuration writer: the gateway remains responsible for validation,
atomic commits, encrypted credential persistence, publication and reload status.
The bridge's connection URL selects the gateway to administer; update that
argument if the gateway's address or path prefix changes.

The script uses Python's standard library and needs no pip packages. It is
separate from the Cargo binary: copy it to a stable local application directory,
or keep its checkout path available, before configuring the MCP command.
Refresh a separately installed copy when updating the checkout; rebuilding the
Cargo binary does not update that copy.

It exposes `list`, `get`, `create_alias`, `set`, `patch` and `status`, namespaced
by the MCP server name. Reads use the API's masked property metadata. Mutations
return saved paths rather than submitted values. `patch` accepts the gateway's
`add`, `replace`, `remove` and `test` operations, using dotted paths or JSON
Pointers. A `test` operation can protect a read-modify-write change from a
concurrent editor. Use `create_alias` to create a named MCP server or another
entry that requires the gateway's explicit map-key operation before setting
its fields. Set leaf properties such as `mcp.servers.filesystem.command` and
`mcp.servers.filesystem.args`; a server alias path is not a writable whole-object
property. Lost mutation responses are reported as uncertain and are
never retried automatically; read the current value before deciding what to do.

Do not use a gateway pairing token for this bridge. A pairing token resolves to
the shared operator, so it would make every configuration path model-writable.
Configure an `oidc.<alias>` provider and a non-administrator permission profile
whose `config_write_paths` covers only the settings this agent may change.
Authenticate the bridge with a token from that provider and name the provider
explicitly; the gateway enforces the profile's current Config grants and path
selectors on every request. See [Authentication & principals](../security/authentication.md)
for the provider and IdP requirements.

The following example uses an IdP service client and permits updates to one
schema-backed runtime leaf. Replace the issuer, audience, client ID and leaf
with the operator's own values; the exact path is part of the trust boundary.
Do not grant a `runtime_profiles.assistant.*` prefix: the runtime profile also
contains delegation limits, action budgets, tool elicitation, deduplication
exemptions, and tool-filter groups.

```toml
[oidc.config_control]
issuer = "https://idp.example.com"
audience = "https://zeroclaw.example.com"
service_clients = ["config-control-client"]
service_profile_map = { "config-control-client" = "mcp_config_writer" }

[permission_profiles.mcp_config_writer]
admin = false
grants = { config = ["read", "update"] }
config_write_paths = ["runtime_profiles.assistant.max_context_tokens"]
```

Obtain an access token for that service client from the IdP and store it in an
owner-only regular file outside the repository (mode `0600`). Do not paste it
into chat, command arguments or the MCP server's configuration.

The operator must arrange for an external token refresher to replace the file
before the token expires, keeping the same owner and permissions. The bridge
rereads the file for each request, including deferred writes. If the gateway
returns HTTP 401, the job fails. Refresh the token and check the job status
before submitting a new request.

Configure the server and grant its bundle only to the intended agent.
Merge the bundle into any existing grants.

```toml
[[mcp.servers]]
name = "config_control"
transport = "stdio"
deny_delegate_inheritance = true
command = "python3"
args = [
  "/path/to/zeroclaw/scripts/mcp/config_control.py",
  "--gateway-url", "http://127.0.0.1:42617",
  "--auth-provider", "oidc.config_control",
  "--token-file", "/private/config-control.token",
  "--state-dir", "/private/config-control-state",
]
tool_timeout_secs = 60

[mcp_bundles.config_admin]
servers = ["config_control"]

[agents.assistant]
mcp_bundles = ["config_admin"]
```

The endpoint must use an explicit loopback IP and port; proxy environment
variables and HTTP redirects are disabled. The bridge accepts only an
`oidc.<alias>` provider selection, sends it in
`X-ZeroClaw-Auth-Provider`, and never falls back to native pairing. Token
material is read from its private file on each API call, so rotating the file
does not require a bridge restart. Expiry and revocation are enforced by the
gateway's OIDC policy.

The profile, not this script, is the authorization boundary. Keep
`admin = false`; do not grant `config_write_paths = ["*"]`; and do not include
authority-bearing paths such as `permission_profiles`, `users`, `oidc`,
`security`, `gateway.paired_tokens`, `gateway`, `risk_profiles`, agent tool or
channel configuration, or the bundle that grants this bridge. A broad or
authority-bearing selector is equivalent to giving the model operator access.
The side-effect-free `test` operation is supported, but `remove` and creation
still require the profile to hold the matching `delete` or `create` grant.

`deny_delegate_inheritance = true` is enforced by tool assembly. The direct
agent still receives the bridge, while bounded, independent, and spawned
subagents cannot receive its tools or the `tool_search` and aggregate MCP
capability tools that could expose them. This is required for authority-bearing
servers because tool allowlists and risk-profile exclusions are filters, not a
substitute for withholding the server at the delegation boundary.

Channel configuration writes can retire the channel generation that is serving
the requesting turn. To avoid cancelling their own caller, `set`, `patch` and
`create_alias` return `queued=true`, `saved=false` while a channel, Web or RPC
turn is active, admission is in progress, or an earlier write is waiting. A
detached worker waits for 15 seconds without that activity before calling the
gateway. Finish the requesting reply; do not poll or wait for the queued write
within that turn, since this prevents idle. Check `status` and read back in a
later turn. Queued patches are validated when they run, so rejection can occur
after the tool returns. Related edits should use one atomic patch, with `test`
operations to guard against intervening edits.

Saving and applying are separate. `status` reports the gateway's canonical
application/reload status and recent write requests. The bridge deliberately
does not expose the daemon reload operation: a narrow `config_write_paths`
credential must not gain the broader authority to apply unrelated on-disk
changes. Request a reload through the normal operator controls after reviewing
the saved value.

Idle detection reads the runtime admission coordinator across channel, Web and
RPC callers, including admission in progress and RPC provider/tool execution.
It uses `GET /api/config/activity`, whose scoped route requires `Config:Read`,
so probing idle does not load or reduce conversation history. It is a
point-in-time check rather than an admission lock, and does not prove that
every outbound voice delivery has completed. Request records in `--state-dir`
contain metadata only; queued
values pass through an anonymous pipe and remain in worker memory. A `saved`
record means the gateway acknowledged the write, not that every subsystem
applied it. Completed request metadata is retained for at most seven days and
100 records; active requests are never removed by retention. HTTP 408 or lost
mutation responses have an unknown outcome: read back before resubmitting.
Workers are not resumed automatically after a process or machine
restart; inspect status and read back before resubmitting uncertain changes.

After installing the bridge, reload the daemon and reconnect the affected
session to initialize its MCP tools. Example requests are "show your current
context settings" or "queue this runtime profile's context limit at 200."
Verify queued changes in a subsequent turn. Agent aliases remain
operator-defined; use `list` to discover the actual paths.

To roll back, remove the bundle from the agent and reload, revoke only this
bridge's OIDC service credential at the IdP, and remove its local token file.
Remove the dedicated profile and provider when they have no other consumers.
Changes already saved through the tool remain saved. Restore individual values
through the usual config controls if needed. Test the bridge without external
services using `python3 scripts/mcp/config_control_test.py`.

## Transports

A server is reached over one of three transports (the `transport` field):

| Transport | When to use | Required fields |
|---|---|---|
| `stdio` (default) | A local process you spawn (a Node.js or Python MCP server) | `command`, optional `args`, `env` |
| `http` | A remote server speaking MCP over HTTP POST | `url`, optional `headers` |
| `sse` | A remote server speaking MCP over HTTP + Server-Sent Events | `url`, optional `headers` |

`env` (stdio) and `headers` (http/sse) are stored as secrets; `headers` commonly carries the `Authorization: Bearer …` token for the upstream server.
For stdio, ZeroClaw copies only daemon variables on the shell tool's built-in allowlist (including `PATH`, home, locale, and temporary-directory variables), then applies the server's `env` entries.
Nothing else in the daemon's environment reaches the server. A server that relied on an inherited proxy or certificate setting (`HTTPS_PROXY`, `NO_PROXY`, `SSL_CERT_FILE`, `NODE_EXTRA_CA_CERTS`), on `DOCKER_HOST` or `XDG_RUNTIME_DIR`, or on a credential the daemon holds needs that variable listed in its `env`.

For `sse`, advertised message endpoints and redirects on the stream's GET
request must stay on the configured URL's origin: the same scheme, host and
effective port. Relative endpoints and same-origin absolute endpoints are
supported. Cross-origin endpoints, HTTPS downgrades and URLs containing
credentials are refused before headers or request content reach that
destination. Configure authentication in
`headers`, not URL userinfo. If a server uses a separate origin for messages,
serve that endpoint through the configured origin instead. This check binds a
destination to the configured origin; it does not restrict the operator's
initial URL or pin DNS addresses.

MCP POST requests for both `http` and `sse` return redirect responses without
following them. Configure the server URL and advertised message endpoint to
point directly to their final destinations.

Add a server through the gateway, zerocode, or `zeroclaw config set` (for example `zeroclaw config set mcp.servers.filesystem.command npx`). A stdio server needs `command` plus optional `args`/`env`; an http/sse server needs `url` plus optional `headers`. The per-field commands are in the field table below.

### Example: Parallel Search

[Parallel Search MCP](https://docs.parallel.ai/integrations/mcp/search-mcp)
provides public web search and page extraction without a Parallel account or API
key. Free access is rate limited. Its Streamable HTTP endpoint uses ZeroClaw's
`http` transport:

```toml
[[mcp.servers]]
name = "parallel"
transport = "http"
url = "https://search.parallel.ai/mcp"
headers = { "User-Agent" = "ZeroClaw" }

[mcp_bundles.web]
servers = ["parallel"]

[agents.assistant]
mcp_bundles = ["web"]
```

The `User-Agent` identifies ZeroClaw project-wide so Parallel can measure
aggregate integration usage to understand adoption and support it. Keep this
header on HTTP requests if the transport changes. Preserve existing headers;
if you already set a `User-Agent`, append `ZeroClaw` to its existing project and
HTTP client tokens instead of replacing them.

Merge these entries into your existing `config.toml`, using the alias of the
agent you want to grant access. Add `"web"` to that agent's existing
`mcp_bundles` list rather than replacing its other grants. If the `web` bundle
already exists, add `"parallel"` to its `servers` list. Keep `mcp.enabled = true`
and restart the affected session after changing grants.

The agent can then use `parallel__web_search` and `parallel__web_fetch`, subject
to its normal tool authorization and approval policy. Calls send queries,
requested URLs, and any supplied objective or context to Parallel. Once granted
access, the agent may choose these tools during its work. To revoke access,
remove `"parallel"` from every bundle granted to that agent, or add it to a
granted bundle's `exclude` list, then restart the session.

### Example: local code lookup with Sem

[Sem](https://github.com/Ataraxy-Labs/sem) provides code-entity lookup and
source context through a local stdio server. Install the Sem CLI on the
ZeroClaw host first (this example was checked with Sem 0.27.0). Replace both
absolute paths with the installed executable and a trusted Git checkout:

```toml
[[mcp.servers]]
name = "sem"
transport = "stdio"
command = "/absolute/path/to/sem"
args = ["mcp"]
env = { SEM_REPO = "/absolute/path/to/checkout", SEM_LOCAL = "1", SEM_MCP_NO_SHARED = "1", SEM_NO_NETWORK = "1", SEM_NO_TELEMETRY = "1" }

[mcp_bundles.code_lookup]
servers = ["sem"]

[agents.assistant]
mcp_bundles = ["code_lookup"]
```

`SEM_LOCAL` disables Sem's MCP cloud client. `SEM_MCP_NO_SHARED` starts a
dedicated stdio server instead of reusing a shared daemon that may have started
with different settings. These flags and the CLI network/telemetry controls
do not restrict network access by commands exposed through the server.

Merge these entries into your existing configuration. Append `"code_lookup"`
to the intended agent's existing grants instead of replacing them, then
restart its session. Ask it to use `sem__sem_find` to locate a known function
and inspect its callers. For a checkout containing `parse_config`, an example
call uses `query: "parse_config"`, `mode: "context"`, and `token_budget: 1200`.
Check the returned source locations; static relationships may be incomplete.

This grants access to the server, **not only its lookup tools**. Sem 0.27.0
also exposes validation and command-running capabilities. Review the discovered
tools and apply the [authorization controls](#authorization-allowed_tools--excluded_tools)
before use. An `allowed_tools` list alone does not narrow MCP siblings because
of the `__` auto-admit rule below. Do not automatically approve the whole server.

Sem can write local index/cache data. `SEM_REPO` selects the checkout but is
not a filesystem sandbox; the process runs with the host user's permissions.
Use OS/container isolation when required. Returned source excerpts enter the
agent context and may reach its model provider even with Sem's MCP cloud client
and telemetry disabled. To disconnect, remove `"sem"` from the bundles granted
to the agent and restart the session.

### Example: public health & clinical lookup with Health Vietnam

[Health Vietnam](https://github.com/healthvietnam/healthvietnam.com) hosts a
zero-auth, read-only Streamable HTTP MCP server (`healthvn-medical-mcp`) exposing
12 tools covering evidence-based medical guide search, WHO Asia-Pacific clinical
calculators (`calculate_health_metric`), health hubs/knowledge graphs, medical
directory lookup, and healthcare jobs across 15 languages. It uses ZeroClaw's
`http` transport without API keys or headers:

```toml
[[mcp.servers]]
name = "healthvietnam"
transport = "http"
url = "https://healthvietnam.com/mcp"

[mcp_bundles.health]
servers = ["healthvietnam"]

[agents.assistant]
mcp_bundles = ["health"]
```

Merge these entries into your existing `config.toml` and append `"health"` to
the intended agent's `mcp_bundles` list, then restart the session.

These tools are educational and non-diagnostic. Never send personally
identifiable health information (PHI) or patient records over calls to a
public MCP endpoint. Because the `mcp_bundles` grant exposes all 12 read-only
tools on the server, review tool access with ZeroClaw's approval and
[authorization controls](#authorization-allowed_tools--excluded_tools) if you
want only specific `<server>__<tool>` calls auto-approved. To disconnect,
remove `"health"` from the bundles granted to the agent and restart the
session.

### Example: video and image generation with Magic Hour

[Magic Hour](https://magichour.ai/mcp) hosts a Streamable HTTP MCP server for
creating and editing video, images, and audio. It needs a Magic Hour account and
an [API key](https://magichour.ai/developer?tab=api-keys). Generations use that
account's credits.

```toml
[[mcp.servers]]
name = "magic_hour"
transport = "http"
url = "https://mcp.magichour.ai/?profile=core"
tool_timeout_secs = 600

[mcp_bundles.media]
servers = ["magic_hour"]

[agents.assistant]
mcp_bundles = ["media"]
```

Merge these entries into your existing `config.toml` and append `"media"` to
the intended agent's `mcp_bundles` list. Then store the key through the masked
prompt as `Bearer YOUR_API_KEY`, and restart the session:

```sh
zeroclaw config set mcp.servers.magic_hour.headers.Authorization
```

`?profile=core` lists the main creation, upload, account, and wait tools. The
[full list](https://docs.magichour.ai/integration/mcp-tools.md) at
`https://mcp.magichour.ai/` is several times larger, so pair it with
[deferred loading](#deferred-loading). The profile only shortens the list. It
does not limit what the key can do.

Start with `magic_hour__get_account_info`, which reads the credit balance.
Tools that create media spend credits, so leave them out of
`risk_profiles.<alias>.auto_approve` and list any that must always prompt under
`always_ask`. Prompts and any files you supply are sent to Magic Hour. When a
job runs longer than the timeout, call the matching `magic_hour__wait_for_*`
tool with the returned project ID instead of creating the media again. To
disconnect, remove `"magic_hour"` from the bundles granted to the agent and
restart the session.

## Editing servers

Three surfaces edit the same `[[mcp.servers]]` table:

- **`config.toml`**: hand-edit the keys documented below. The full table is round-tripped on save.
- **zerocode TUI** (`/config` -> `mcp.servers`): first-class per-field editor. The section shows one row per server, labeled with the server's `name`; enter a row to edit `transport`, `command` / `url`, `headers`, `env`, and `tool_timeout_secs` as individual fields. `+ Add` creates a new entry seeded with the name you supply; deleting from the alias list removes the entry. The `name` field is not edited inline because renaming the natural key mid-edit would invalidate in-flight references; use the dashboard or hand-edit `config.toml` to rename for now.
- **Web dashboard** (Config -> MCP servers -> a server): the same per-field surface as the TUI, one form per server.

`env` and `headers` are key/value maps, so both UIs show them as a container row followed by one row per entry (`env.GITHUB_TOKEN`, `headers.Authorization`, …):

- **Add an entry**: in zerocode, select the `env` (or `headers`) row showing `[+ Add entry]`, press Enter, type the name, press Enter, then type the value (input hidden) and press Enter. In the dashboard, use the name/value inputs and **Add entry** under the map. The entry is saved immediately and encrypted at rest.
- **Change a value**: edit the entry's own row like any other secret.
- **Remove an entry**: delete the entry's row (zerocode's delete-row key, or the dashboard trash button and then Save).

Values are never displayed; the container row lists only entry names. From the CLI, `zeroclaw config set mcp.servers.<name>.env.<KEY>` adds or replaces an entry, and setting it to an empty value removes it. The bare map path (`mcp.servers.<name>.env`) cannot be set directly. The same editor applies to every secret key/value map in the config (for example provider `extra_headers`).

## Server fields

Per-server fields (`[[mcp.servers]]`), generated from the schema:

{{#config-fields mcp.servers}}

`tool_timeout_secs` is an optional per-call timeout; it must be greater than 0 and is capped at 600 seconds.

### Custom CA trust

For an HTTP or SSE server whose certificate is issued by a private CA, set
`tls_ca_cert_path` to an absolute path containing one or more PEM-encoded CA
certificates. The configured certificates are added to the default trust store;
certificate-chain, expiry, and hostname verification remain enabled.

A relative, missing, unreadable, empty, oversized, non-regular, or invalid CA
file is a hard connection error for that server. The path must resolve to a
regular file no larger than 1 MiB. Symlinks are followed, so certificate
rotation and mounted-secret layouts that publish the bundle through a symlink
work as configured; the resolved file is validated after it is opened, and a
symlink that resolves to a directory, device, or FIFO is rejected. ZeroClaw
never disables verification or silently
falls back when this field is set. The configured server URL and any message
endpoint advertised by an SSE server must use `https://`; plaintext URLs and
downgrade redirects are rejected before request headers or content are sent.
The value is applied when the MCP session starts; restart the affected session
after changing it. Remove the field and restart the session to return to the
default trust store. Stdio servers ignore it.

## Remote server sign-in: OAuth (`oauth = true`)

Remote (`http`/`sse`) servers that require login can authenticate through OAuth
instead of a hand-managed `Authorization` header (config validation rejects
setting both). Set `oauth = true` on the
server; the transport then runs the authorization-code flow with PKCE (S256,
`state`-bound) against whatever the server itself advertises. Nothing is
hardcoded per provider: the protected-resource URL comes from the server's
RFC 9728 `WWW-Authenticate` / well-known metadata, the authorization server
endpoints from RFC 8414 metadata, and scopes are requested verbatim from
`oauth_scopes`. Setting `oauth` (or its sub-fields) on a stdio server is
rejected by config validation. Discovery follows the MCP contract in order:
the `resource_metadata` from a 401 challenge when present, then the RFC 9728
well-known path form, then the root well-known form, and, if no document was
found at all, one probe GET of the configured endpoint without an OAuth bearer to ask the
server for its challenge, followed by one `initialize` POST when that endpoint answers
405 (a streamable-HTTP endpoint may emit the challenge only over POST).

Configured non-`Authorization` routing headers are sent only to that exact resource endpoint during both probes, with the MCP Accept set, JSON content type on initialize, and no inherited session ID or bearer. Those configured headers stay off protected-resource and authorization-server metadata, registration, and token requests.

An advertised hint that fails the URL policy is reported, never fetched. Authorization-server documents are read from the
RFC 8414 well-known form or the OpenID Connect `openid-configuration` forms,
with issuer identity verified against the advertised identifier in every
case. An endpoint such as a login service hosted on a different origin than
the `issuer` its document declares is accepted (RFC 8414 permits it) after
the same URL and pinned-destination checks, with a warning naming both
origins. Only when the resource challenges but publishes no protected-resource
document anywhere does ZeroClaw accept authorization-server metadata hosted
by the resource's own origin, and only if that document declares exactly
that origin as its `issuer` (logged with a warning). An error status that is
not a challenge attests only that the origin spoke, so it does not unlock that
fallback; the warning names both parties, and every candidate miss stays in the
connect error when discovery ultimately fails. Each discovery pass
runs under a 45-second budget with a bounded issuer candidate list, so a
misconfigured metadata host cannot stall the rest of the connect queue.

First sign-in: ZeroClaw registers itself as a public PKCE client through RFC
7591 dynamic registration when `oauth_client_id` is unset; if the server has
no registration endpoint, set `oauth_client_id` to a client id you registered
there by hand as a **public** (no-secret, PKCE) client with token-endpoint
auth `none` (ZeroClaw never manages client secrets; the id is then used as-is
and dynamic registration is skipped). It prints the authorization URL and also
tries to open your browser; a failed browser launch is advisory only, the
printed URL is the fallback by design. The callback is awaited on an
ephemeral loopback port (`http://127.0.0.1:<port>/callback`, never a
non-loopback listener), waiting up to 5 minutes. The callback must carry
`state`; when the authorization server advertises RFC 9207 support, the
response must also carry a matching `iss`. If the browser runs somewhere
it cannot reach that port on this machine (ZeroClaw in a container, a
remote host, an SSH tunnel that rewrote the address), start the sign-in
as `zeroclaw mcp signin <server>` (see the pre-authorization note below):
its terminal also accepts the browser's final redirect URL pasted back.
Pasted URLs are judged by the same `state` and issuer rules as the
socket callback, and the token exchange always posts the original
`redirect_uri`, so the rewrite does not matter. A sign-in that starts
during an agent turn stays browser + listener only, because that process
needs the terminal for the conversation; use the explicit command for
unreachable-port topologies. The exchanged grant is bound to
the canonical resource URL (RFC 8707 `resource` is sent on every token
request), so a token minted for one MCP server is never replayed at
another.

Sign-in only runs from an **interactive** ZeroClaw. The entry point that
owns the human must declare the posture: the foreground `zeroclaw` run does,
while daemon workers, the gateway, the channel orchestrator, cron, eval, ACP,
delegated children, and streamed dashboard/RPC sessions never do, even when
their process owns a terminal. The declaration must also be true in fact:
both stdin and stderr attached to a terminal. Any assembly that fails either
test never prints a URL, never binds a callback port, and fails a first
sign-in with an actionable error naming `zeroclaw mcp signin <server>`
instead. Note in particular that `zeroclaw daemon` started in the foreground
of a terminal is not interactive by this rule: its turns answer channel and
dashboard traffic, so a sign-in attempted from one of them fails fast
instead of holding that turn up to the 5-minute wait. Unlike `zeroclaw agent`,
which takes the data-directory ownership lock and cannot run alongside a
running daemon, `zeroclaw mcp signin <server>` does not acquire that lock and
shares the profile store safely through its file lock.

Pre-authorization for a headless deployment: run `zeroclaw mcp signin
<server>` from any terminal that owns a TTY, before or while the daemon runs.
Pass `--no-browser` when no local browser exists on that host. On a container
that is `docker exec -it <container> zeroclaw mcp signin --no-browser
<server>`, where the command's own terminal and the pasted-URL fallback make
the flow work even when the browser cannot reach the container's callback
port. A daemon holding no live grant picks up a fresh sign-in on its next
connect; if the daemon already holds a live grant, restart it so the new
sign-in replaces the in-memory copy. `zeroclaw mcp status <server>` reports
the stored grant (issuer, client, scope, expiry) and `zeroclaw mcp signout
<server>` removes it; both stay usable even if `secrets.encrypt = false` was
set after signing in, so previously encrypted grants remain inspectable and
removable without creating plaintext tokens.

Token lifecycle: tokens are refreshed proactively before expiry and once per
401; a 401 challenge that advertises a different metadata location triggers
one metadata re-discovery per server and process (RFC 9728 §5.2), later ones
are treated as token noise. On the `http` transport the request is then retried exactly once when
the method is safe to replay (`initialize`, `tools/list`, resource/prompt
reads); a `tools/call`, and every POST on the `sse` transport (the request is
bound to stream bookkeeping there), is never replayed: the call fails as a
plain HTTP 401 error while the refreshed grant applies to your next call, so
a mutation cannot run twice. A refresh response that omits
`refresh_token` keeps the stored one (RFC 6749 §6). A terminal `invalid_grant`
clears the stored grant and asks for a new sign-in. If the authorization
server behind a stored grant changes (discovered issuer no longer matches the
issuer that minted it), ZeroClaw drops the grant rather than sending its
tokens to the new server. A stored profile written by a different sign-in is preserved by that verdict. If the new server minted the stored grant, ZeroClaw adopts it and can connect without asking you to sign in again. ZeroClaw does not call the
authorization server's revocation endpoint (RFC 7009) when it drops or replaces
a grant, so server-side sessions live out their own expiry; revoking at the
provider always wins on the next call, and client-initiated revocation is a
tracked follow-up.

Storage: grants (access token, optional ID token, refresh token, client id,
issuer, returned scope) live in the encrypted auth-profile store beside your
`config.toml`, keyed per MCP resource and optional `oauth_account` slot, and never appear in logs or errors. OAuth **refuses to run** without
encrypted secret storage: with `secrets.encrypt = false` the manager fails
closed with an actionable message instead of persisting plaintext refresh
tokens. While that sign-in exists every OTHER write to the profile store keeps
its tokens sealed even if `secrets.encrypt` is turned off afterwards: pasting a
provider token or logging out a different sign-in re-saves the same file, and a
signed-in MCP grant is written back encrypted rather than dropped into
plaintext. The requested `oauth_scopes` are sent verbatim; the scope string the
AS returns is stored but not subset-checked, so the AS is the authority on
what the token can do. A rotation the running daemon performs after you signed
the same resource in from another process (for example, `zeroclaw mcp signin`)
does not overwrite that sign-in, even at the same authorization server and under
the same `oauth_client_id`: the newer sign-in remains on disk, and the daemon
keeps its own rotated token in memory until restart.

Security posture (all enforced before any token leaves): MCP OAuth URLs must
use `https` except on loopback; discovery and metadata documents are fetched
with redirects disabled, and with `oauth = true` transport redirects must
stay on the configured origin (a bearer never rides a redirect, including a
same-host plaintext downgrade); DNS answers run through the crate-wide SSRF guard:
every answer must be globally routable unless the target's host is the
configured MCP host itself, cloud-metadata addresses (the whole IPv4
link-local band, the documented provider endpoints, and anything embedded
under the well-known `64:ff9b::/96` or a declared `security.nat64_prefixes`
translator) are refused in every case; the validated answers are then
pinned, closing the resolve-then-connect rebinding window; a private or
loopback target is trusted only when its host equals the configured MCP
host (the loopback spellings `localhost`, `127.0.0.1`, and `::1` count as
one identity). The confined-destination rule in the transport notes above
applies to OAuth servers too, and with `oauth = true` the configured SSE
URL must itself be scheme-safe (https, or loopback plaintext), so a
compromised server cannot move your session headers or bearer to another
host and cannot downgrade an OAuth token in transit. The MCP bearer rides
only to the configured origin; sign-in traffic itself goes to the
discovered authorization server, which may legitimately be a different
host. A runtime
HTTP proxy that would capture MCP traffic fails the connection closed rather
than routing it around the DNS pin. `oauth` is authentication only: it does
not change
`mcp_bundles`, tool risk profiles, `allowed_tools` / `excluded_tools`,
`auto_approve`, or `always_ask`.

### Example: Silpo (personal-account MCP server)

```toml
secrets.encrypt = true

[[mcp.servers]]
name = "silpo"
transport = "http"
url = "https://mcp.silpo.ua/mcp"
oauth = true
oauth_scopes = ["mcp:tools"]

[mcp_bundles.groceries]
servers = ["silpo"]

[agents.assistant]
mcp_bundles = ["groceries"]
```

**Warning:** this server fronts a personal grocery account. Its tools expose
personal data (addresses, order history, bonuses) and can mutate real state
(checkout, payment, cart). Those mutations remain fully subject to the normal
MCP capability and approval policy above: OAuth authenticates the connection,
it does not auto-approve anything. This exact shape was exercised against a
live Silpo account during development (interactive sign-in, encrypted grant
reuse on the next start, and tool reads through a headless daemon); CI still
exercises the flow against local mock servers only, so your first connection
is live on your machine through the interactive sign-in above.

### Trying the flow without a real server

Any local OAuth-capable MCP server works as a smoke test, e.g. one served at
`http://127.0.0.1:8000/mcp` (loopback is the one place plain `http` is
allowed):

```toml
[[mcp.servers]]
name = "localmock"
transport = "http"
url = "http://127.0.0.1:8000/mcp"
oauth = true
```

With the daemon stopped, run `zeroclaw agent` interactively: sign-in starts when the server's transport
connects (the bearer is fetched before `initialize`), typically at session
start; complete the browser step (or paste the printed URL) and confirm the
tool list resolves. Expected failure shapes:
no authorization URL printed and no browser opened → you are not in an
interactive session (both stdin and stderr must be TTYs; piping stderr into
a log disables sign-in); the callback
never arrives → an AS configured with a different redirect URI, or a personal
firewall blocking loopback listens (wait times out after 5 minutes);
`invalid_client` → the AS rejects dynamic registration, register a public
(no-secret) client by hand and set `oauth_client_id`; a later 401 loop or
`invalid_grant` → the
stored grant was revoked server-side; the grant is cleared and a fresh sign-in
is requested automatically. Changing the AS URL behind a stored grant likewise
signs the server out by design. To sign out, run `zeroclaw mcp signout
<server>`: it removes the stored grant, but the minted tokens are not revoked,
so they stay valid at the authorization server until they expire, and a
running daemon keeps its in-memory copy until then, so restart the daemon to
make the removal effective.

By default, aliases of one canonical URL share one grant, preserving the
original behavior for existing configurations. Set the optional
`oauth_account` field to keep independent accounts on the same MCP endpoint.
Configurations without the field keep their existing resource-keyed grants;
no migration or new sign-in is required.
Values use the lowercase alias grammar: 1-63 lowercase letters, digits, or single
underscores, starting and ending with a letter or digit.
**Rust API upgrade note:** this additive Rust API change is intentional.
Adding `oauth_account` is source-breaking for downstream Rust code that
constructs the public `McpServerConfig` with exhaustive literals. Those callers
must add `oauth_account: None` or use `..Default::default()`. Existing TOML
configurations need no changes.
Each distinct account has its own encrypted grant, live manager state, refresh
coordination, and sign-out operation. The account is a local credential slot,
not an OAuth protocol parameter, and does not change the RFC 8707 `resource`
sent to the authorization server.

For example, two Silpo accounts can be granted to different agents:

```toml
[[mcp.servers]]
name = "silpo_home"
transport = "http"
url = "https://mcp.silpo.ua/mcp"
oauth = true
oauth_scopes = ["mcp:tools"]
oauth_account = "home"

[[mcp.servers]]
name = "silpo_work"
transport = "http"
url = "https://mcp.silpo.ua/mcp"
oauth = true
oauth_scopes = ["mcp:tools"]
oauth_account = "work"

[mcp_bundles.groceries_home]
servers = ["silpo_home"]

[mcp_bundles.groceries_work]
servers = ["silpo_work"]

[agents.home_assistant]
mcp_bundles = ["groceries_home"]

[agents.work_assistant]
mcp_bundles = ["groceries_work"]
```

Run `zeroclaw mcp signin silpo_home` and `zeroclaw mcp signin silpo_work`
separately. Use a separate browser profile or incognito window when the identity
provider remembers only one account in its cookies. `zeroclaw mcp status` shows
the account slot, and `zeroclaw mcp signout <server>` removes only that slot.
An agent granted both servers can use both accounts; grant only the bundle for
the account it should access.

## Top-level fields

{{#config-fields mcp}}

## Deferred loading

`mcp.deferred_loading` is `false` by default, so configured MCP tools are included in the model context eagerly. Set it to `true` to place only MCP tool **names** in the system prompt; the LLM calls the built-in `tool_search` tool to fetch a tool's full schema before invoking it. This keeps the initial context window small when a server exposes many tools. Activated tools stay in that list, so activating a tool does not change the system prompt; the list changes only when the admitted tool catalog or access policy changes.

## Security and approval

MCP tool calls go through the same approval gate as every other tool, governed by the agent's risk profile (`risk_profiles.<alias>`). The `tool_search` discovery step is auto-approved so deferred MCP loading can work in non-interactive sessions, but tools discovered from MCP servers still follow the normal approval policy:

- At autonomy `level = full`, uncovered tool calls do not prompt (MCP tools included). A name (or `"*"`) in `always_ask` still prompts, including under Full.
- Otherwise, an MCP tool call prompts for approval unless its **prefixed** name (`<server>__<tool>`) is in the profile's `auto_approve` list. `auto_approve = ["*"]` approves everything; an exact entry like `auto_approve = ["filesystem__read_file"]` approves just that tool.
- `always_ask` is the inverse: a name (or `"*"`) there always prompts, overriding `auto_approve` and Full autonomy.

### Authorization: `allowed_tools` / `excluded_tools`

Approval gates *when* a tool call needs a human green-light. Authorization gates *whether* the agent can call a tool at all. The two are independent.

Keep the three MCP tool controls on their own axes:

| Control | Scope | Use it for |
|---|---|---|
| `tool_filter_groups` | Prompt/context exposure | Decide which MCP tool schemas are visible to the model for a turn. |
| `auto_approve` / `always_ask` | Approval policy | Decide whether a selected MCP tool call requires operator approval. |
| `allowed_tools` / `excluded_tools` | Capability policy | Decide which prefixed tool names the risk profile may use at all. |

For runtime-discovered MCP tools the capability contract has an MCP-specific exception:

- If the risk profile's `allowed_tools` is omitted or empty, no authorization constraint applies; every discovered tool (MCP or built-in) is reachable; an empty list is the legacy unrestricted state, not deny-all. For an explicit deny-all gate, set the sibling `deny_all_tools = true`: it denies MCP tools too (there is no `__` auto-admit under deny-all) and cannot be combined with a nonempty `allowed_tools`.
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

In addition to MCP **tools**, ZeroClaw exposes MCP **resources** and **prompts**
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
or `zeroclaw config set`, as shown under [Configure MCP](#configure-mcp)), naming
the resources you want the agent to always have on hand. The field defaults to
empty, so servers without it are unaffected.

Pinned content is read once per run (no live refresh) and is labeled
`trust="untrusted-external"` so the model treats it as data, not instructions.

### Embedded resource blobs in tool results

When an MCP `tools/call` result includes a content item shaped as
`type: "resource"` with a nested `blob` (base64), ZeroClaw does **not** dump that
base64 into the model context. Instead it materializes the bytes under the
session workspace `uploads/` directory (same shared helper and 10 MB limit as
ACP inbound `resource.blob`) and redacts the blob from the model-facing tool output, replacing it
with a `materialized` reference: a `[Document: …]` marker for
other document mimes, or the plain saved path for images and supported MP4
videos, with the visual media declared as an attachment on the tool result rather than
written into the text as a marker. This is
gated by content shape, not by tool name. Materialization does not auto-deliver
the file to ACP clients; the agent still calls `deliver_file` when outbound
delivery is needed. See [ACP `session/prompt` blob intake](../channels/acp.md#sessionprompt).

An embedded resource explicitly declaring `mimeType: "video/mp4"` is saved
with an `.mp4` extension and declared as a video attachment after its MP4
container header is checked. MIME matching is case-insensitive and ignores
parameters. The resource URI remains provenance; ZeroClaw does not fetch it.
Missing or misleading filename extensions cannot change the saved media type.
Other video formats keep document behavior. A malformed MP4 or Base64 payload
is redacted with an unavailable notice, leaving sibling content intact. Videos
share the existing 10 MiB per-file and aggregate budgets and 64-item result cap.

The [Qwen provider](../providers/catalog.md) sends current-turn
video attachments as `video_url` with a Base64 MP4 Data URL. It enforces its
smaller service byte budget at dispatch. Native tool videos are relocated into
a following user message with an external-output label tied to the originating
tool-result ordinal. The `tool_result_image_policy` setting only affects images.
For a native result with both an image and a video, `relocate` moves the image
with the video, `image_url` leaves the image in the tool message, and `omit`
drops the image with a notice. A video-only result keeps the tool content
as a string under all three settings.

Prompt-mode carriers use only their declared attachments. Marker examples
in tool text remain literal. Videos remain available during
later tool rounds of the same user turn and are omitted after the next user
turn. Unsupported Qwen models receive an unavailable notice instead of a video
part. Other providers continue their existing document/text behavior.

The isolated tests capture provider HTTP requests for video-only and mixed
image/video results under all three settings. They exercise MCP HTTP intake,
the real tool wrapper, native and XML agent turns, and next-turn omission.

```sh
cargo test -p zeroclaw-runtime --features test-util --test mcp_video \
  --config 'profile.test.package.zeroclaw-runtime.opt-level=1'
```

The command optimizes the runtime test code to reduce unwind table size.
The macOS linker can still warn about the 16 MiB compact unwind limit.

The opt-in ignored test `mcp_video_agent_to_real_qwen` uses the explicit
`ZEROCLAW_TEST_QWEN_API_KEY`, `ZEROCLAW_TEST_QWEN_ENDPOINT`, and
`ZEROCLAW_TEST_QWEN_VIDEO` environment variables. It runs an isolated MCP fixture
and makes paid Qwen requests. Run it through the live test entry point:

```sh
cargo test -p zeroclaw-runtime --features test-util --test live \
  --config 'profile.test.package.zeroclaw-runtime.opt-level=1' \
  mcp_video_agent_to_real_qwen -- --ignored --nocapture
```

Ordinary tests do not contact a real model.

The two other binary MCP content shapes are mapped as follows. A `type: "image"`
item (base64 `data` + `mimeType`) is materialized the same way and its content
item is rewritten to a text item carrying the plain saved path,
with the image declared as an attachment on the tool result, which the
multimodal pipeline lifts into a native provider image part; the item's
`annotations`/`_meta` and other non-binary fields are preserved. Only the raster
formats the vision pipeline accepts are materialized: PNG, JPEG, WebP, and GIF.
The on-disk extension is derived from the declared `mimeType` (canonicalized to
its case-insensitive essence, parameters dropped) when it names one of those
types, otherwise from sniffing the decoded bytes; the extension must match the
bytes because the loader prefers a path's extension over its magic. An image
whose type is neither a supported declared type nor a recognized supported
signature degrades to `[attachment unavailable: …]` and is not written. A
`type: "audio"` item is **not** materialized in this path, because no provider
resolves an audio path into content parts today, so its `data` is stripped to a
non-materializing `[audio attachment: <mime>]` placeholder. In every case the raw base64 never
reaches the model, including for a malformed image/audio item whose `data` is
empty or not a string.

Because the result comes from an untrusted server, two per-call bounds are
enforced before any payload is decoded, hashed, or written: at most **64**
materializable binary items (resource blobs plus valid image items) per
`tools/call` result, and an estimated aggregate decoded size of at most **10 MiB**
across all of them. A result that exceeds either bound has every such item
degraded to an `[attachment unavailable: …]` marker and writes nothing to disk,
so an array of many empty or tiny items cannot force per-item work. Each
individual payload is still bounded by the same 10 MB per-file limit.

Separate from these *decoded* budgets, each HTTP/SSE MCP server also has a
transport-level response-body cap, `max_response_bytes`, enforced on the raw
*encoded* wire bytes before the body is parsed so a server cannot force an
unbounded read. It is not the 10 MiB decoded limit above: it defaults to
**16,078,168 bytes**, the base64 expansion of the 10 MiB decoded aggregate plus
JSON-RPC envelope headroom, so a valid near-limit blob still reaches
materialization. Set `max_response_bytes` on a server to override it; `0` or
leaving it unset uses that default.

### Security

Resource and prompt content originates from the configured MCP server and is
treated as **untrusted**: it is provenance-wrapped, secret-scrubbed, and
length-bounded before entering context. Access to `mcp_resources` / `mcp_prompts`
and to specific servers is governed by your agent's tool access policy (risk
profile), and narrows correctly when delegating to subagents.

## Example: Build Remote Agent (`gbr`)

[Build Remote Agent](https://grokbuildremote.com/) is a pairing device: a phone
app spectates (and can inject into) this ZeroClaw host through free MIT
`gbr-agent`. Protocol `gbr/1`. Independent product by Linespotting AB. Not
affiliated with xAI or SpaceX.

Run `gbr-agent` on the **host**. Do not copy it into a sandbox. Attach only
loopback Bot API `http://127.0.0.1:8788` or stdio `gbr-mcp`. Phone is spectator
and veto. Never paste mailbox keys as plaintext in `config.toml`. ZeroClaw chat
channels are not `gbr/1`.

Loopback limits *network* exposure. It is **not** process authentication.
Another local process can call `:8788` unless you set `GBR_BOT_REQUIRE_KEY=1`
and give `gbr-mcp` the matching mailbox key through ZeroClaw secret-managed
MCP `env` (not a plaintext mailbox key in `config.toml`).

`gbr-mcp` logs tool-call arguments to `~/.gbr/logs/gbr-mcp-YYYY-MM-DD.jsonl`
at info, default retention 7 days. Secret redaction does not strip ordinary
inject text. For the safe baseline set `GBR_MCP_LOG_BODIES=0` on the `gbr`
server `env` in ZeroCode Config. Delete or disable those logs if you do not
want a second persistence surface outside ZeroClaw history.

Omission of `mcp_bundles` is not a grant: define the server **and** grant it.

Need **Node.js 20+** (`mcp/gbr-mcp` `engines.node >=20`). Pin GitHub Release
**v0.6.2** (checksum the installer, then the binary). Do not paste live
website `curl | bash`. See
[PINNED-INSTALL.md](https://github.com/LinespottingOrg/GrokBuildRemote-Agents/blob/v0.6.2/docs/PINNED-INSTALL.md).

Terminal 1 (leave this process running):

```bash
gbr-agent version    # need v0.6.2
export GBR_BOT_REQUIRE_KEY=1
gbr-agent pair
gbr-agent run
```

After pairing, obtain the mailbox key from the phone (Settings -> Bot API) or
from the host pairing file `~/.gbr/device.json` (`mailbox_key`). The pinned
`gbr-mcp` client reads `GBR_MAILBOX_KEY` from its options or process
environment; it does not load that pairing file. With `GBR_BOT_REQUIRE_KEY=1`,
a fresh shell that omits the key makes unauthorized Bot API requests.

Terminal 2 (MCP install and diagnose; `gbr-agent run` must already be up).
Paste the key into a silent prompt so the value is not stored in shell history:

```bash
git clone --branch v0.6.2 --depth 1 https://github.com/LinespottingOrg/GrokBuildRemote-Agents.git
cd GrokBuildRemote-Agents/mcp/gbr-mcp
node -v    # v20+
npm install --ignore-scripts
IFS= read -rs GBR_MAILBOX_KEY   # paste key, Enter; no echo, no history
export GBR_MAILBOX_KEY
export GBR_MCP_LOG_BODIES=0
node bin/gbr-mcp.js --diagnose
```

The source tag is pinned, but this release has no npm lockfile, so dependency versions are resolved at install time. `--ignore-scripts` prevents dependency lifecycle scripts from running during installation; it does not make the downloaded dependencies trusted or prevent their code from running when the MCP server starts.

The `export` lines above apply only to this diagnostic shell. They do not
configure the ZeroClaw-spawned `gbr` server. Define the server and grant it:

```toml
[[mcp.servers]]
name = "gbr"
command = "node"
args = ["/absolute/path/to/GrokBuildRemote-Agents/mcp/gbr-mcp/bin/gbr-mcp.js"]

[mcp_bundles.gbr]
servers = ["gbr"]

[agents.assistant]
mcp_bundles = ["gbr"]
```

Then set both `GBR_MAILBOX_KEY` and `GBR_MCP_LOG_BODIES=0` on that server's
`env` through ZeroCode Config (`/config` -> `mcp.servers` -> `gbr` -> `env`).
The mailbox key is a secret field: use the masked prompt (encrypted secrets
store) or a 1Password `op://vault/item/field` reference. Do not put the raw
key in `config.toml`. The CLI equivalent is:

```sh
zeroclaw config set mcp.servers.gbr.env.GBR_MAILBOX_KEY
zeroclaw config set mcp.servers.gbr.env.GBR_MCP_LOG_BODIES 0
```

All MCP environment values use ZeroClaw's masked secret prompt, so the
trailing `0` is not consumed as the value. Enter `0` at that prompt.

Restart the affected session after changing bundles or `env`. HTTP without MCP,
after `gbr-agent run` with `GBR_BOT_REQUIRE_KEY=1`:

```bash
IFS= read -rs GBR_MAILBOX_KEY
export GBR_MAILBOX_KEY
curl -sS -H "X-GBR-Key: $GBR_MAILBOX_KEY" http://127.0.0.1:8788/health
curl -sS -H "X-GBR-Key: $GBR_MAILBOX_KEY" http://127.0.0.1:8788/v1/sessions
```

Docs: [BOT-API.md](https://github.com/LinespottingOrg/GrokBuildRemote-Agents/blob/v0.6.2/docs/BOT-API.md)
