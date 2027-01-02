# Tools: Overview

**Tools** are the agent's hands. A tool is a capability the model can invoke mid-conversation, run a shell command, fetch an HTTP URL, open a browser, write a file, read a sensor. Every tool call is subject to [security policy](../security/overview.md). Successful executions can include a [tool receipt](../security/tool-receipts.md) when receipts are enabled.

Tools are not to be confused with `zeroclaw` CLI subcommands. CLI commands are for operators; tools are for the agent.

An agent gets its tools through the skill, knowledge, and MCP bundles it references; see [Agents](../agents/overview.md) for how bundles attach to an agent.
For the turn-level path from provider tool call to approval, dispatch, receipt,
observer event, and history entry, see
[Tool execution lifecycle](../architecture/tool-execution-lifecycle.md).

Before adding a built-in tool or replacing one with an external integration,
use the [Built-In Tool Inventory](../developing/tool-inventory.md)
to choose the smallest durable home. Working built-in integrations stay
available until a replacement is real, documented, and independently reviewed;
that replacement-first rule is the accepted
[RFC #6165](https://github.com/zeroclaw-labs/zeroclaw/issues/6165) policy,
recorded in the inventory's
[Replacement-First Policy](../developing/tool-inventory.md#replacement-first-policy)
section.

## Test and verification results

Direct Cargo, pytest, Python unittest, Jest and Vitest shell runs can return
structured test counts in `output_data.test_summary`. The sibling
`output_data.verification` object describes the evidence from those counts.
An empty or contradicted test result includes a local explanation. A passing
test result is evidence about the reported tests, not proof that the requested
task is complete. The actual exit status still decides shell success.

When a user has explicitly chosen Throng 0.6.0's local headless JSON mode
(`throng -p ... --json`), the shell also extracts its reported independent
proof gate, outcome and counts. It checks those fields against the process
exit code and ignores incomplete or malformed reports. No extra command,
model call, account or network connection is started by ZeroClaw.

An empty suite's explanation points to local test discovery. When an explicitly
selected Throng run fails independent proof, inspect the reported acceptance test
failures, correct the change and rerun local verification.

The unittest parser and verification evidence handling follow the
[Throng 0.6.0 runner and verdict contract](https://github.com/Mattbusel/throng/tree/v0.6.0).

## Minimal and full tools

To decide between full, minimal and shell-only setups, and what each costs per model call, see [Choosing a tool set](choosing-a-tool-set.md).

Configurations use **full** unless they select minimal: every built-in carried
by this binary and allowed by its existing configuration, prerequisites and
permission rules. Setup and config generation write `optional = ["*"]`. A file
without `[tools]`, or a `[tools]` section without `optional`, also loads full,
so upgrading to v0.8.6 keeps existing tool availability. Existing explicit
selections are preserved.

```toml
[tools]
optional = ["*"] # full; the default
```

**Minimal** is opt-in: eleven built-ins in Chat, or eight in Code/ACP, which
retains its exclusion of persistent-memory tools. Chat's eleven are `shell`,
`file_read`, `file_write`, `file_edit`, `glob_search`, `content_search`,
`memory_recall`, `memory_store`, `memory_forget`, `web_fetch`, and
`git_operations`. Existing policy can narrow either catalog.

```toml
[tools]
optional = [] # minimal
```

For minimal plus selected extras, use their callable names:

```toml
[tools]
optional = ["calculator", "cron_list", "sessions_history"]
```

The wildcard is a union with named entries: `["*", "calculator"]` has the same
selection as `["*"]`, with no duplicate tool. Full is not a fixed tool count;
configured integrations, runtime capabilities and policy determine the effective
catalog. It does not enable every integration. Selecting a tool does not install
a browser or vendor CLI, supply credentials, enable a disabled integration or
grant permission. Full also preserves Code/ACP's existing memory exclusion.

Selection happens before constructors run. An unselected tool contributes no
schema or tool-catalog prompt text. Risk profiles, caller narrowing, approval,
path/network policy and receipts still apply. Explicit MCP servers, skills,
plugins and peripherals retain their existing activation and authority paths.
Progressive schema disclosure is a separate feature, not part of these settings.

To select minimal, set `optional = []` in `[tools]`, or run:

```sh
zeroclaw config set tools.optional '[]' --no-interactive
```

Reload the daemon after changing selection. Config schema stays version 3.
`zeroclaw config migrate` records `optional = ["*"]` for an existing file
without `[tools]`; ordinary saves also retain selector intent.

### Builds and upgrade path

| Channel | Compiled capability | Runtime selection |
| --- | --- | --- |
| Release archive | Standard `dist` includes the native `tools-compat` adapters | Full by default; minimal and named extras work without another download |
| Desktop sidecar | The same target-resolved `dist` CLI, plus requested desktop features | The same minimal/full settings and prerequisites |
| Homebrew source build | Depends on the formula's feature selection; a Cargo-default build omits native adapters | Full includes only the adapters the formula carries; use the standard source build below when it omits them |
| Docker `dist` image | Standard `dist`, including native adapters | Baked configs omit `[tools]` and load full, the default; set `optional = []` for minimal |

One release matrix has ten target legs, with unchanged archive names. Android is
experimental and allowed to fail; publication requires the other nine targets.
There is no second compatibility archive matrix or dedicated `compat-tools`
image. The historical `all-features` Docker image remains broader than `dist`,
including additional channels and hardware features.

`dist` includes `tools-compat` (`tools-saas`, `tools-coding-cli`, `tools-external`).
`dist-compat` is a compatibility alias for the same build. Plain Cargo defaults
remain smaller: custom source builds can omit adapters. A compiled-out external
adapter named in `optional` gets a clear diagnostic; full selects only the
adapters this binary carries and reports nothing for the rest. Enabled
vendor/CLI sections retain their existing missing-feature diagnostic. Runtime
configuration cannot add compiled-out code. Build the standard selection to
recover it:

```sh
# From a source checkout; use the target you intend to run.
TARGET=x86_64-unknown-linux-gnu
FEATURES="$(cargo run --quiet --locked -p xtask --bin generate -- features --selection dist --target "$TARGET")"
cargo build --release --locked --bin zeroclaw --target "$TARGET" --no-default-features --features "$FEATURES"
# For a local Linux image, resolve features for its build target.
docker build -t zeroclaw-dist-local .
```

For a Homebrew installation whose formula omits adapters, run the standard
source-built binary alongside the package-managed binary and use its own
config, data and service paths. A config setting cannot change a bottle's
compiled features. Source users can also select individual existing `tool-*`
features or `tools-compat`; they still need the runtime selection.

Standard `dist` includes the plugin host and `plugins-wasm-cranelift` on the seven supported native
64-bit targets: GNU and musl Linux on x86_64 and aarch64, both macOS architectures,
and x86_64 Windows MSVC. ARMv6/ARMv7 omit Cranelift and Prometheus; experimental
Android omits Cranelift and WhatsApp Web. Cargo defaults do not include a plugin
host. Compiling the host leaves `plugins.enabled` and `plugins.auto_discover`
false; consent, trust, grants and configured activation still apply. Runtime-only
precompiled `.cwasm` support and Pulley do not replace portable registry `.wasm`
compilation. Target policy comes from `package.metadata.zeroclaw` in `Cargo.toml`.

Minimal is a runtime catalog selection. Standard `dist` still carries the
compiled native adapters, so minimal alone is not binary-size evidence for
[the tool extraction work](https://github.com/zeroclaw-labs/zeroclaw/issues/10998).
Container, Kubernetes and Nix defaults omit `[tools]` and load full like any
other configuration; set `optional = []` in them for minimal.

## Built-in tools

The following built-in capabilities are available when compiled and selected, which full does for all of them; the eleven-tool minimal set is listed above. This list is not the core set; see [Tiers and the retained core set](../developing/tool-inventory.md#tiers-and-the-retained-core-set) for the core set and the tier of each tool the runtime registry builds.

| Tool | What it does |
|---|---|
| `shell` | Execute a shell command in the workspace directory. Subject to command allow/deny lists |
| `file_read` | Read a file with line numbers; supports partial reads and base64 encoding for binary files (path must be inside the workspace unless autonomy permits otherwise). Image files are rejected; use `read_image` to view them |
| `read_image` | Load a png, jpeg, webp, gif, or tiff into visual context. png, jpeg, webp, and gif are attached directly. tiff is transcoded to png first, because the vision path does not accept it. The image is declared as an attachment on the tool result and sent to vision-capable models on the next call of this turn. Direct images and transcoded PNGs must fit the shared provider payload ceiling (7.5 MiB raw); TIFF input remains capped at 10 MiB. TIFF conversion stays in bounded turn-local memory and creates no scratch file. Use `image_info` for metadata only |
| `file_write` | Write a file (same path constraint) |
| `file_edit` | Replace an exact string match in a file with new content |
| `glob_search` | List files matching a glob pattern within the workspace, or under an allowed root with an absolute pattern |
| `content_search` | Search file contents by regex within the workspace (ripgrep with grep fallback) |
| `http_request` | HTTP GET/POST/PUT/DELETE/PATCH/HEAD/OPTIONS to allowlisted domains |
| `web_search_tool` | Web search. Provider is configurable: DuckDuckGo HTML (default, no key), DuckDuckGo Lite (no key), Brave, Tavily, SearXNG, Jina, Bocha, AnySearch, Serply, Parallel (no key required), Keenable (no key required; optional key lifts rate limits), Firecrawl, SpecStream, Autom, Sofya, SearchApi, TinyFish, Perplexity, DeepSeek, Context.dev (no key required), Exa, Codex (opt-in subscription), or AI/ML API |
| `web_fetch` | Fetch a page and return clean plain text |
| `browser` | Headless-browser automation. Opt-in: requires `[browser] automation_enabled = true`. See [Browser automation](./browser.md) |
| `memory_recall` | Search long-term memory for relevant facts, preferences, or context |
| `memory_store` | Store a fact, preference, or note in long-term memory |
| `sessions_search` | Search the calling agent's own past session messages by keyword. Arguments: `query` (required), `limit` (1 to 50, default 10), optional `session_key`, and optional `roles` (`user`, `assistant`, or `tool`). Returns a JSON array of matching messages newest first, each with session key, message id, role, creation time, and a content snippet of at most 300 characters. Backends without a searchable transcript index return an empty array; search failures return a tool error instead of an empty array |
| `ask_user` | Send a question to the active channel and wait for a reply. Supports optional `choices` for structured responses (inline keyboard on Telegram, numbered list on CLI). On ACP, `choices` are required: free-form ask awaits the ACP elicitation RFD. Parameters: `question` (required), `choices` (optional list), `timeout_secs` (default 600). |
| `escalate_to_human` | Send a structured escalation message with urgency routing. `high` / `critical` urgency additionally notifies any channels listed in `[escalation] alert_channels`. Parameters: `summary` (required), `context` (optional), `urgency` (`low`/`medium`/`high`/`critical`, default `medium`), `wait_for_response` (bool, default false), `timeout_secs` (default 600). On ACP, `wait_for_response: true` fails immediately if the channel cannot receive free-form replies (awaits ACP elicitation RFD). |

In **Config → Storage → Secrets**, operators can create, replace, and delete
**Username and password credentials** (HTTP Basic) and **API token
credentials** (Bearer or `X-API-Key`). Each alias is bound to one exact HTTPS
origin, including any non-default port. The tool's existing domain policy
still applies. The editor lists only aliases, types, and origins.
If a stored record cannot be read, other credentials remain visible. The
unreadable alias is listed separately with deletion as its only action; delete
and recreate it to restore access. Secret values and decoding errors are never
included in the catalog response.
Because an unreadable record's kind is unknown, its alias appears in both the
username/password and API-token tabs; these are the same record, not duplicates.
Replacing it or changing its grant returns **422**, which requires operator
repair rather than retrying. A temporary configuration-admission failure returns
**503** instead.

For example, register an API token as `INVENTORY_API` for
`https://inventory.example.com`. In chat, ask: “Read the inventory status at
`https://inventory.example.com/status` using `INVENTORY_API`.” The
`http_request` tool accepts a granted alias as its `credential` argument. New aliases require an explicit HTTP Request grant. The
operator enters the token in the editor, and the tool adds it to the request.
A username and password credential uses the same reference flow for a
service that accepts HTTP Basic. Browser form logins are outside this flow.

Credential records and grants must be changed through the dedicated operator
credential API. Generic gateway configuration writes and RPC configuration
writes (including `config/set`, `config/set-many`, and retained map mutations)
cannot change this catalog, even when a principal has a broader configuration
write selector. A rejected batch saves none of its changes.

Authenticated response redaction inspects decoded JSON strings in ordinary
JSON and wrapped or streamed replies, including JSONP and NDJSON, alongside
literal values in text. Malformed quotation runs are scanned in linear time. Undecodable quoted
spans and incomplete escaped tails are omitted rather than exposed.
This does not make remote content trusted instructions.

### Identifying direct page requests

By default, `web_fetch` sends `ZeroClaw/0.1 (web_fetch)` as its HTTP
User-Agent. To identify your deployment to the sites it visits, set a public
label in `config.toml`. Remove the key to restore the default.

```toml
[web_fetch]
user_agent = "DocsBot/2.0 (public index)"
```

Use 1–512 printable ASCII characters with no leading or trailing spaces.
Every site in a redirect chain receives the same label, so keep secrets and
personal details out of it. The setting applies only to direct page requests.
Search providers and the optional Firecrawl fallback use separate clients.
The tool still takes just a URL. A published change takes effect on the next
fetch. Reload after editing the file directly.

### DuckDuckGo HTML and Lite

On builds with `tools-external`, the default `duckduckgo` provider sends
search terms to `html.duckduckgo.com/html/`. To try the more compact Lite
page, select `duckduckgo-lite` in `config.toml` and reload.

```toml
[web_search]
search_provider = "duckduckgo-lite"
```

Lite sends the search terms to `lite.duckduckgo.com/lite/` and labels the
results `(via DuckDuckGo Lite)`. Both options use DuckDuckGo's
[non-JavaScript search pages](https://duckduckgo.com/duckduckgo-help-pages/features/non-javascript)
and require no API key. See [DuckDuckGo's privacy policy](https://duckduckgo.com/privacy)
for how it handles queries.

Both pages can rate-limit automated searches. ZeroClaw shares the same
request pacing across them and never retries a blocked query on the other
page. Set `search_provider = "duckduckgo"` to switch back to HTML.

You can test Lite from a source checkout with one public example query
to DuckDuckGo.

```sh
cargo test --locked -p zeroclaw-tools --features tools-external --lib duckduckgo_lite_live -- --ignored
```

### Parallel provider

To use [Parallel Unified MCP](https://docs.parallel.ai/integrations/mcp) for
`web_search_tool`, set `search_provider = "parallel"` under `[web_search]`
in `config.toml`. ZeroClaw sends queries to Parallel's keyless MCP endpoint,
where they may be retained and used to train Parallel's models under its
[Customer Terms](https://parallel.ai/customer-terms) and
[Privacy Policy](https://parallel.ai/privacy-policy). Searches return source
links and excerpts. Anonymous access is rate limited and requires no API key or
MCP bundle. The built-in tool calls only `web_search`.

### Context.dev provider

To look up public references without provisioning an API key, select
[Context.dev web search](https://docs.context.dev/api-reference/web-scraping/search)
in `config.toml` on a build with `tools-external`.

```toml
[web_search]
enabled = true
search_provider = "contextdev"
max_results = 3
```

Restart ZeroClaw and ask it to search for the Rust standard library documentation.
Each `web_search_tool` call sends the first 500 characters of the trimmed query and
the result limit to Context.dev. Keep private information out of queries.
The tool returns links, titles and available descriptions without fetching the
linked pages. [Anonymous access](https://docs.context.dev/keyless) is rate limited
and supports up to ten web results. A rate limit surfaces as a search error.
ZeroClaw does not retry the query with a different provider.

This example runs one public search from a source checkout without starting an agent.

```sh
cargo test -p zeroclaw-tools --features tools-external --lib contextdev_live -- --ignored --nocapture
```

The output should include `(via Context.dev)` and a numbered list of sources.
To switch back, restore your previous `search_provider` or remove the setting
to use DuckDuckGo.

### Codex subscription search (experimental)

Any main model can use `web_search_tool` to ask Codex for a cited answer:

```toml
[web_search]
search_provider = "codex"
codex_model = "gpt-6.2-astra" # Choose a hosted-search model available on your account.
codex_auth_profile = "research" # Existing ZeroClaw OAuth profile, not a provider alias.
timeout_secs = 60
```

Choosing the billed account is a separate permission: a delegated `web_search.*` config writer can tune search but cannot change `web_search.codex_auth_profile` or replace the entire section without an additional exact grant for the binding. This changes whole-section writes on upgrade even when Codex search is disabled. Existing delegates can still update non-billing fields individually. Administrators and unrestricted config writers retain access. After a change of billing profile, a retained search tool refuses lookups until rebuilt on reload; it cannot switch accounts mid-conversation.

Each tool call sends the explicit query (not chat history, workspace files, or other tools) to the native ChatGPT Codex endpoint. It reads only the named ZeroClaw Codex OAuth profile, never switches the active profile, and uses neither the Codex CLI nor a custom gateway. Subscription search requires a locally stored OAuth access token (plaintext or ZeroClaw-encrypted). It rejects a 1Password (`op://`) reference before invoking `op`, charging an action, or sending a request. The CLI and WebUI quota checks still report their own selected account, not the last search account. The lookup does not refresh an expired token. For the example above, refresh the research profile explicitly with `zeroclaw auth refresh --model-provider openai-codex --profile research`. If refresh cannot renew it (for example, the token expired before the stored expiry), sign in again with `zeroclaw auth login --model-provider openai-codex --profile research`. For login, use the short name (`research`), not the full ID (`openai-codex:research`). Login activates that profile; use `zeroclaw auth use` to restore the previous chat profile if needed. Search uses the `tool.web_search` proxy policy; quota checks continue to use `model_provider.openai`. A lookup consumes one action when the request is dispatched, even if the transport fails or the answer lacks citations. A local rejection (such as a missing profile) does not consume an action. OpenAI may perform multiple searches within one request. The reply is JSON text: `answer`, URL `citations`, and `additional_sources` (consulted URLs, not necessarily cited). Answers longer than 4,000 characters return the first 4,000 characters followed by `[excerpt truncated]`; the source lists still describe the full answer. `max_results` limits the combined source list (1–10), not upstream searches. No snippets or rankings are inferred. Missing auth, timeout, or missing evidence of a completed cited search is an error, not a fallback. Restore your previous `search_provider` to switch back.

When `web_fetch` checks link provenance, only the returned `citations` and `additional_sources` count as search results. Links mentioned solely in `answer` do not count. The same query-echo filter as for other providers applies; a result does not authorize its entire host.

### Keenable provider

Keenable is an explicit, opt-in backend for `web_search_tool`:

```toml
[web_search]
search_provider = "keenable"
# Optional; omit to use Keenable's keyless endpoint, rate limited per IP address.
keenable_api_key = "..."
```

Search queries, the configured result limit and a fixed
`X-Keenable-Title: zeroclaw` header are sent to
`https://api.keenable.ai/v1/search/public`. When `keenable_api_key` is
configured, ZeroClaw sends them to `https://api.keenable.ai/v1/search` instead,
with the key in an `X-API-Key` header. Keenable
[logs every request](https://docs.keenable.ai/data-privacy), with or without a
key, including the query, the results, and the caller's IP address and user
agent, and sets no fixed retention period. Queries may be retained and used to
improve Keenable's service and train its models under its
[Terms of Service](https://keenable.ai/terms) and
[Privacy Policy](https://keenable.ai/privacy). Keenable's zero data retention
option is an Enterprise agreement tied to an API key, so keyless requests are
never covered by it. Selecting this provider sends search queries to a
third-party service. It does not change the default provider and is not used as
an automatic fallback.

### AnySearch provider

AnySearch is an explicit, opt-in backend for `web_search_tool`:

```toml
[web_search]
search_provider = "anysearch"
# Optional; omit to use AnySearch's lower, rate-limited anonymous quota.
anysearch_api_key = "..."
```

Search queries and the configured result limit are sent to
`https://api.anysearch.com/v1/search`. When `anysearch_api_key` is configured,
ZeroClaw sends it only as a Bearer authorization header; without a key, no
`Authorization` header is sent. Selecting this provider therefore sends search
queries to a third-party service even in anonymous mode. It does not change the
default provider and is not used as an automatic fallback.

### Firecrawl provider

Firecrawl is an explicit, opt-in backend for `web_search_tool`:

```toml
[web_search]
search_provider = "firecrawl"
firecrawl_api_key = "..."
```

Search queries, the configured result limit and a fixed `origin` identifier
(`zeroclaw`) are sent to `https://api.firecrawl.dev/v2/search`. ZeroClaw sends
the key only as a Bearer authorization header, and the request asks for web
results only, so each result is a title, URL, and short description like the
other providers. Use `web_fetch` to read a full page; its optional Firecrawl
fallback is configured separately under `[web_fetch.firecrawl]` and uses its own
key. Selecting this provider
sends search queries to a third-party service. It does not change the default
provider and is not used as an automatic fallback.

### SpecStream provider

[SpecStream](https://specstream.ai/docs) is an explicit, opt-in backend for
`web_search_tool`:

```toml
[web_search]
search_provider = "specstream"
specstream_api_key = "..."
```

The key can also come from `ZEROCLAW_web_search__specstream_api_key`. Search
queries and the configured result limit are sent to
`https://api.specstream.ai/v1/web-search` with the fast speed tier, which costs
$1 per 1,000 searches. ZeroClaw sends the key only as a Bearer authorization
header and does not follow redirects. Each result is a title, URL, and short
snippet like the other providers. Selecting this provider sends search queries
to a third-party service under SpecStream's
[Terms](https://specstream.ai/terms) and
[Privacy Policy](https://specstream.ai/privacy). It does not change the default
provider and is not used as an automatic fallback.

### Exa provider

[Exa](https://docs.exa.ai) is an explicit, opt-in backend for
`web_search_tool`:

```toml
[web_search]
search_provider = "exa"
exa_api_key = "..." # set via the CLI so it is stored encrypted
# exa_search_type = "lite" # optional; default "auto"
```

The key can also come from `ZEROCLAW_web_search__exa_api_key`, and the
search type from `ZEROCLAW_web_search__exa_search_type`, which wins over
the file value when set. Search queries
and the configured result limit are sent to `https://api.exa.ai/search`, with
the key only in the `x-api-key` header, and redirects are not followed. Each
result is a title, URL, and highlights snippet like the other providers.
`exa_search_type` defaults to `"auto"` (live retrieval, full parameter set);
`"lite"` is the cheaper cache-only tier, which never fetches a page live and
rejects `contents.summary`, `outputSchema`, `subpages` and freshness
parameters. Selecting this provider sends search queries to a third-party
service. It does not change the default provider and is not used as an
automatic fallback.

### Autom provider

[Autom](https://autom.dev) is an explicit, opt-in backend for `web_search_tool`
that returns search engine results as structured JSON, with one key for several
engines:

```toml
[web_search]
search_provider = "autom"
autom_api_key = "..."
# Optional: google (default), google_news, bing, brave, duckduckgo, or yahoo.
autom_engine = "google"
```

Search queries are sent to the engine's endpoint under `https://api.autom.dev/v1/`
(for example `/v1/google/search` or `/v1/bing/search`). ZeroClaw sends the key
only in the `x-api-key` header, and the request carries only the query: no
paging or locale parameters. Each result is the title, link, and snippet of an
organic result, plus the publication date when the engine reports one (Google
News). `autom_engine` and `autom_api_key` are read from `config.toml` on each
search, so an accepted config edit takes effect on the next search without a
restart; a `ZEROCLAW_web_search__autom_engine` or
`ZEROCLAW_web_search__autom_api_key` override wins over the file. An unknown
`autom_engine` value fails the search instead of falling back to another
engine. Selecting this provider sends search queries to a third-party
service. It does not change the default provider and is not used as an
automatic fallback.

### Sofya provider

Sofya is an explicit, opt-in backend for `web_search_tool`:

```toml
[web_search]
search_provider = "sofya"
sofya_api_key = "..."
```

Create a key at <https://sofya.co/dashboard>; the API is documented at
<https://sofya.co/docs>. Search queries and the configured result limit are sent
to `https://sofya.co/v1/search`. ZeroClaw sends the key only as a Bearer
authorization header, and the request asks for snippets only, so each result is
a title, URL, and short description like the other providers. Sofya uses the
query to answer the request and does not keep it afterwards, except in request
logs kept up to 30 days ([privacy policy](https://sofya.co/privacy)). Selecting
this provider sends search queries to a third-party service. It does not change
the default provider and is not used as an automatic fallback.

### SearchApi provider

[SearchApi](https://www.searchapi.io/docs/google) is an explicit, opt-in backend for
`web_search_tool` that returns Google web results as structured JSON:

```toml
[web_search]
search_provider = "searchapi"
searchapi_api_key = "..."
```

Search queries and the configured result limit (`num`, at most 10) are sent to
`https://www.searchapi.io/api/v1/search` with `engine=google`. ZeroClaw sends
the key only as a Bearer authorization header. Each result is the title, link,
and snippet of an organic Google result; some links are Google redirect URLs
(`google.com/goto?url=...`) and are returned as SearchApi reports them. A query
Google has no results for is reported as no results, not as an error. Selecting
this provider sends search queries to a third-party service. It does not change
the default provider and is not used as an automatic fallback.

### TinyFish provider

[TinyFish Search](https://docs.tinyfish.ai/tinysearch/api/search) is an explicit,
opt-in backend for `web_search_tool` that returns ranked web results with title,
URL, and snippet:

```toml
[web_search]
search_provider = "tinyfish"
tinyfish_api_key = "..."
```

Search queries (at most 2,000 characters) are sent to
`https://api.search.tinyfish.ai`. ZeroClaw sends the key only in the `X-API-Key`
header, plus an `X-TF-Client-Name: zeroclaw` header that carries no user data.
The API has no result-count parameter, so results are trimmed locally to
`max_results`. Selecting this provider sends search queries to a third-party
service. It does not change the default provider and is not used as an
automatic fallback.

Live check, with `TINYFISH_API_KEY` exported:

```bash
cargo test -p zeroclaw-tools --features tools-external --lib tinyfish_live -- --ignored --nocapture
```

### Perplexity provider

Perplexity is an explicit, opt-in backend for `web_search_tool`:

```toml
[web_search]
search_provider = "perplexity"
perplexity_api_key = "..."
```

Search queries and the configured result limit are sent to
`https://api.perplexity.ai/search`, the
[Perplexity Search API](https://docs.perplexity.ai/api-reference/search-post).
ZeroClaw sends the key only as a Bearer authorization header. Each result has a
title and URL. A snippet appears when available. A query longer than 8192
bytes is shortened to at most 8192 UTF-8 bytes.

The
[Search Addendum](https://www.perplexity.ai/hub/legal/perplexity-api-terms-of-service-search)
to the Perplexity API terms governs this endpoint. It defines Search Data as
"Input and Output". It says that Perplexity "may retain, copy, distribute and
otherwise use Search Data". The stated purpose is "its lawful business
purposes, including the improvement and development of products and
services". It also says that
the customer "shall not submit Personal Data" without written authorization
from Perplexity. Do not put personal data in queries when this provider is
selected.

Selecting this provider sends search queries to a third-party service. It does
not change the default provider and is not used as an automatic fallback. This
key is separate from any `[providers.models.perplexity.<alias>]` model
provider key.

### DeepSeek provider

Select the provider in `config.toml`. If you list optional tools individually, include `web_search_tool` in `[tools].optional`.

```toml
[web_search]
search_provider = "deepseek"
```

Set `[web_search].deepseek_api_key` through ZeroClaw's secret configuration or inject it with `ZEROCLAW_web_search__deepseek_api_key`. Reload a running daemon to apply the provider selection.

ZeroClaw sends search queries of up to 128 Unicode characters to DeepSeek, which charges for successful searches that return results. See the [DeepSeek Search and Fetch guide](https://api-docs.deepseek.com/guides/search/) for billing details.

### AI/ML API provider

The [AI/ML API Toolbox](https://docs.aimlapi.com/quickstart/mcp) is an explicit,
opt-in backend for `web_search_tool`. It uses the same key as the `aimlapi`
model provider:

```toml
[web_search]
search_provider = "aimlapi"
aimlapi_api_key = "..."
```

Search queries and the configured result limit are sent to
`https://tools.aimlapi.com/v1/tools/run`, which runs the Toolbox web search
tool and returns a title, URL and snippet per result. ZeroClaw sends the key
only as a Bearer authorization header to that host and does not follow
redirects. Each search is billed per run to the AI/ML API account that owns the
key. Selecting this provider sends search queries to a third-party service. It
does not change the default provider and is not used as an automatic fallback.

Additional first-party built-ins, included in full but not in minimal:

| Tool | Notes |
|---|---|
| `cron_*` | Manage scheduled jobs: `cron_add`, `cron_list`, `cron_remove`, `cron_update`, `cron_run`, `cron_runs` |
| `schedule` | Shell-only one-shot/recurring scheduling |
| `memory_export`, `memory_purge` | Long-term memory management |
| `spawn_subagent`, `delegate` | Run a subtask in a child agent |

When you supply both `namespace` and `session_id`, `memory_purge` deletes matching memories in the namespace first, then any remaining memories in the session. If the session purge fails, the first deletion still takes effect. The error includes the namespace, the number of memories already removed and the session failure.

Selected tools also retain these prerequisites:

| Tool | Enabled by |
|---|---|
| `knowledge` | `[knowledge].enabled = true`. Stores structured relationship memory; see [Relationship memory](./relationship-memory.md) |
| Hardware probes | `--features hardware`: GPIO reads/writes, device discovery, firmware flashing |
| `sop_*` tools | Registered when the SOP runtime is enabled (`sop.sops_dir` set to a non-empty value; unset by default, which disables it; the documented value is `shared/sops`): run and inspect SOPs |
| `discord_search` | Registered when a Discord alias has `archive` enabled |

## Sending files with send_via

`send_via` sends an extra message to another channel during a turn (`target`
plus `body`). An immediate send leaves the ordinary reply’s modality unchanged.
If the channel confirms that the same body already reached the same recipient
and thread in the same form, ZeroClaw skips the duplicate reply. Telegram
checks the Bot API result for text and voice messages. DingTalk checks its
webhook result. Channels without confirmation still send the ordinary reply.

Immediate mode also accepts `attachments`, a list of file paths:

```json
{
  "target": "client_mail",
  "body": "The report you asked for is attached.",
  "attachments": ["out/report.pdf", "out/figures.zip"]
}
```

The `attachments` list is off until the operator allows it. All of these must
hold, or the call is refused and nothing is sent:

- The call is an immediate send. A routing instruction (no `body`) cannot carry
  files.
- The target channel can deliver files. Email (IMAP/SMTP), Slack and Matrix
  can; every other channel, including plugin channels, is refused by name.
  The channel's own limits still apply: Slack takes at most 8 files of up to
  20 MiB each and refuses empty files, and it refuses the whole send before
  posting anything when a file breaks those limits.
- The peer group the target resolves to sets `attachments_enabled = true`
  (see [Peer groups](../channels/peer-groups.md)). The default is `false`.
- Every path passes the same read policy as `file_read`: relative paths resolve
  from the workspace, `..` components are refused, symlinks are resolved before
  the check, the file must be inside the workspace or a readable allowed
  root, and it must match `file_read_allowed_patterns` when that list is set.
  Runtime configuration files such as `config.toml` are refused by path;
  a copy or hard link inside the workspace is not recognised.
  Each path must name a regular file.
- The call stays within the limits in `[tools.send_via]`:

```toml
[tools.send_via]
max_attachments = 10                       # files per call
max_attachment_bytes = 10485760            # 10 MiB per file
max_total_attachment_bytes = 20971520      # 20 MiB per call
```

An unknown key or a wrong value in this table is handled like a broken
security section: the defaults may be looser than a limit you tightened, such
as `max_attachments = 0`, so the daemon refuses to start until the table is
fixed, or until it is started with `--allow-degraded-security`. The same
applies when this table is set and a mistake elsewhere in `[tools]` drops the
whole `[tools]` table.

Sizes are checked on the bytes actually read. Every file is checked and loaded
before the message is sent, so one refused file means no message and no partial
delivery. A failure in the channel itself after sending has started, such as a
network error halfway through an upload, can still leave part of the message
delivered. The limits are read from the live configuration on every call, so a
change applies to the next send and to the limits the tool advertises to the
model, without rebuilding the tool registry.

`send_via` messages are sent with inline attachments off. Several channels
(among them Slack, Matrix, Telegram and Discord) normally turn file markers such
as `[FILE:/path]` or `[IMAGE:/path]`, or a message that is only a file path,
into uploads. For a `send_via` message the built-in channels do not: markers
and bare paths in `body` are delivered as plain text and never become uploads.
Files go through `attachments` only. Ordinary replies keep their channel's
marker handling.

A plugin channel receives `body` as written, with no inline-attachments flag,
because the plugin interface does not carry one. A plugin that turns markers
into media still does so for a `send_via` message. A plugin runs in its own
sandbox with no access to host files, so it cannot upload a file from the
workspace this way.

## Built-in schema discovery

Enable `deferred_builtin_tools` on the agent's runtime profile through the ZeroCode Config editor to reduce the built-in tool catalog sent to the model. It defaults to `false`, which preserves eager schema loading. The setting is independent of MCP's `deferred_loading` option.

When enabled, permitted `shell`, `file_read`, `file_write`, `file_edit`, `memory_recall`, and `memory_store` schemas remain visible. Other enabled built-ins appear in a compact discovery list. The model uses `tool_search` with keywords or `select:<tool_name>` to retrieve full definitions. Selected schemas appear in subsequent native-tool requests; text providers receive the definition in the search result. A selected tool stays in the discovery list, so selection alone does not change the system prompt; the list changes only when the admitted catalog or access policy changes.

Discovery never grants permission or changes tool approval. Agent policy, principal restrictions, and caller allowlists still apply, including after a session narrows its tools. Built-in executables stay in the existing scoped registry, so memory routing does not retain a separate stale tool instance. If policy does not admit `tool_search`, remaining built-in schemas stay eager. Tool-listing endpoints still list the complete admitted registry.

## Extension protocols

Beyond built-in tools, ZeroClaw supports the **[MCP](./mcp.md)** (Model Context Protocol) extension surface. Connect any MCP server (Claude Code's filesystem, Playwright, your own) and the agent picks up its tools at startup.

For IDE-side integration where an editor drives ZeroClaw as a subprocess, see [ACP](../channels/acp.md): Agent Client Protocol lives under channels since it's an inbound session-management surface, not a tool the agent invokes.

## Authoring a tool

Implement the `Tool` trait in `zeroclaw-api`:

```rust
#[async_trait]
pub trait Tool: Send + Sync + Attributable {
    fn name(&self) -> &str;
    fn description(&self) -> &str;
    fn parameters_schema(&self) -> serde_json::Value;   // JSON Schema for args
    async fn execute(&self, args: serde_json::Value) -> anyhow::Result<ToolResult>;
}
```

Every `Tool` is also `Attributable`, so a tool call's log emissions and audit traces carry the same `<kind>.<alias>` attribution the rest of the runtime uses.

Register via the runtime's tool factory. See [Developing → Plugin protocol](../developing/plugin-protocol.md) for the full pattern.

## Describing tools to the model

The memory consolidator also uses an internal
[`extract_consolidation` envelope](../architecture/memory-payload-lifecycle.md#consolidation-extraction).
It validates structured output without registering or executing a tool action.
It does not enter the ordinary approval, execution, or receipt lifecycle.

Tool descriptions are [Mozilla Fluent](https://projectfluent.org/) strings: one per tool, localised per locale. This keeps tool descriptions terse in the model's context window while allowing UI localisation.

Source of truth: `crates/zeroclaw-i18n/locales/en/tools.ftl`. Translations are generated and maintained via `cargo fluent fill --locale <code>` (see [Maintainers → Docs & Translations](../maintainers/docs-and-translations.md)).

## Risk and approval

Every tool invocation is classified by risk:

- **Low** (read-only, no side effects): `file_read`, `memory_recall`, `http_request GET` to allowed domains
- **Medium** (mutates local state): `file_write`, `shell` with known safe commands
- **High** (destructive or remote side effects): `shell` with unknown commands, `http_request POST` to unconstrained URLs

The [autonomy level](../security/autonomy.md) determines what each risk tier can do without operator approval. Default (`Supervised`): low runs, medium asks, high blocks.

When receipts are enabled, successful executions receive a [tool receipt](../security/tool-receipts.md). Denied, blocked, replaced, failed, or interrupted calls do not receive receipts.

## Disabling tools on non-CLI channels

The schema has no per-channel `tools_allow` / `tools_deny` field. Tool gating lives on the agent's risk profile (`[risk_profiles.<alias>]`):

- `excluded_tools` removes the listed tools from every non-CLI channel (Discord, Telegram, Bluesky, Matrix, Slack, etc.) while leaving the local CLI untouched. The granularity is binary (CLI vs non-CLI), not per-channel. It also subtracts from the agentic-delegate allow-list resolved at runtime, which is the only way to block individual `<server>__<tool>` MCP names that would otherwise be auto-admitted by the rule below.
- `allowed_tools` is an allowlist. Omitted and an explicit empty list (`allowed_tools = []`) mean the same legacy state: no authorization constraint. A nonempty list is a closed set for built-ins (and, via the MCP exception below, auto-admits namespaced MCP tools). An empty list does **not** mean deny-all; for that, set the sibling `deny_all_tools = true`, which denies built-ins, MCP tools, and skill-defined tools alike. Setting both `deny_all_tools = true` and a nonempty `allowed_tools` is a configuration error rejected at load.
- **MCP exception**: when `allowed_tools` is non-empty, runtime-discovered MCP tools (any name containing `__`, the `<server>__<tool>` convention) are auto-admitted into the effective allow-list without having to be listed there individually. This keeps the post-#7464 eager-MCP default usable for agents that already pin an explicit allow-list. To block individual MCP tools, list them in `excluded_tools`.
- The MCP exception is scoped to the **risk profile**'s `allowed_tools` only. Caller-supplied per-run allow-lists (cron job `allowed_tools`, narrowed delegate invocations, etc.) are still treated as strict explicit-list intersections. A job that narrows itself to `allowed_tools = ["cron_add"]` will not surface runtime-discovered MCP wrappers it did not name, even when the agent's risk profile would auto-admit them.

If you need finer-grained gating under Full autonomy, put sensitive tools in the per-profile `always_ask` list: they still prompt (or fail closed) even when `level = "full"`. Dropping the profile to `read_only` or `supervised` is only required when you want the whole risk-tier matrix, not when you need a handful of exceptions.

See [Autonomy levels](../security/autonomy.md) for the full set of per-profile fields.

## OpenAI-compatible image generation

The optional `image_gen` tool uses its existing fal.ai configuration by default.
To select an OpenAI-compatible Images API, reference a named image provider:

```toml
[image_gen]
enabled = true
provider = "openai.local"

[providers.image_gen.openai.local]
uri = "http://127.0.0.1:9000/v1"
model = "example/image-model"
api_key_file = "/run/secrets/image-api.key"

# Optional provider-specific defaults, only when supported by this service:
[providers.image_gen.openai.local.extra_body]
seed = 42
```

Include `image_gen` in `[tools].optional`, or select `"*"`. Endpoint, image model,
credentials, and optional request defaults belong to the image provider profile,
separately from chat and speech providers. The URI is the API base; the client
appends `/images/generations`. HTTPS or HTTP on a literal loopback IP is accepted
by default. For a trusted self-hosted HTTP endpoint on another host, explicitly
set `allow_insecure_http = true` in that named image provider profile. This
permission applies only to its configured endpoint and sends its Bearer token
without TLS; use a trusted network or an encrypted transport. It cannot be
selected through tool arguments. Redirects remain refused, and credentials,
query parameters and fragments remain forbidden in the provider URI.

Use an absolute path to a regular key file of at most 16 KiB, including any
trailing newline. The tool reads it on each request. If no file is configured,
`api_key_env` names the token environment variable, defaulting to
`OPENAI_API_KEY`. Credentials are not exposed as tool arguments. The endpoint
and selected model must already be ready; this tool does not load models.

By default the tool requests `response_format = "b64_json"` so services that
normally return a download URL send the image inline. Set
`omit_response_format = true` in the named provider profile only if the
service rejects this field and already returns a base64 PNG. In that mode,
leave `response_format` out of both profile and tool extras. If a service
returns only a URL, the tool cannot save the image and does not automatically
repeat the potentially billable request.

The tool sends standard `model`, `prompt`, `size`, and `n = 1` fields. Omit `size`
for `1024x1024`, or supply a string containing `WIDTHxHEIGHT`, `auto`, or an
existing aspect-ratio preset. The provider validates supported dimensions.
Optional tool `extra_body` parameters override
provider-specific defaults, allowing settings such as seed, steps, guidance,
or negative prompt when the service supports them. Extras cannot override
model, prompt, size, count, streaming, endpoint, or authentication. If supplied,
`response_format` must be `b64_json` and `output_format` must be `png`.

The endpoint must return one static PNG in `data[0].b64_json`. The PNG file
can contain at most 16,777,216 pixels and occupy at most 20 MiB after base64
decoding. The tool bounds JSON before parsing and validates the PNG pixel data
before saving the attachment under the workspace `images/` directory.
URL responses, multiple images, edits, and streaming are not supported.

Run `zeroclaw providers list --category image_gen` to list image profiles.
For example, `zeroclaw providers rename image_gen openai local studio`
renames the example profile to `openai.studio`.
Renaming the selected profile through the CLI, gateway or RPC also updates
`image_gen.provider`. To delete it, select another profile first or clear
`image_gen.provider` to return to fal.ai. Clearing the setting changes where
future image prompts are sent. After a live configuration reload, a running
channel uses the selected endpoint, credential source, model, and request
defaults together on its next generation. Requests already in progress keep
their original settings.

Malformed size or extra parameters and explicit endpoint request rejections
return an unsuccessful tool result, allowing the agent to correct the request.
Transport errors, request timeouts and uncertain server outcomes still propagate
rather than automatically replaying a potentially accepted image generation.
The tool reports actual dimensions from the returned PNG header; compatible
providers may adjust requested sizes to their model's supported grid. Record
provider-specific size limits and supported extras in local tool notes.

## See also

- [MCP](./mcp.md)
- [Tool execution lifecycle](../architecture/tool-execution-lifecycle.md)
- [ACP](../channels/acp.md)
- [Browser automation](./browser.md)
- [Security → Overview](../security/overview.md)

### HTTP credential grant scope

A granted alias can be used against its exact HTTPS origin with any method and
path by every agent, channel, cron job or delegated run authorized to call
`http_request`. This initial HTTP slice does not provide per-agent or per-operation
grants; the broader contract is tracked in RFC #12422. Response redaction covers
literal and JSON-decoded values only. A service that echoes a credential
URL-encoded or HTML-escaped can expose that value; authorize only trusted origins.
Grant changes require the revision returned by the list API; refresh after a
conflict. Changing the origin or credential kind clears the grant. Delete remains
available when the encryption key is missing, including for unreadable aliases.

Authorization `Token` records require a binary supporting that scheme. Before
rolling back to an older binary, revoke and delete Token aliases or explicitly
replace them with a supported scheme. An older binary cannot interpret the Token
record; retain a compatible encrypted configuration backup for rollback.

Aliases controlled by `ZEROCLAW_http_request__scoped_credentials__<alias>` cannot
be changed through the editor, including revocation, replacement and deletion.
The API rejects these requests with 423 and the editor explains that no change
was saved. Change or remove the override in the daemon environment and restart
the daemon before editing the alias. A rejected revocation leaves the effective
grant unchanged; it does not revoke access.

The editor also compares the saved alias with the daemon's admitted record
immediately before persistence. If an operator rotated, removed or changed that
alias directly in `config.toml`, the editor refuses the conflicting mutation with
409 instead of restoring its stale in-memory value. Reload the daemon's
configuration before editing that alias again. The comparison checks both the pre-write snapshot and the original document read
by the incremental writer. If the newer file is unreadable, the editor refuses
the mutation and preserves that file for recovery. No credential values are
returned in conflict responses.
Direct file edits must still avoid overlapping an active configuration save,
because the file writer does not provide atomic compare-and-swap against external
writers.
