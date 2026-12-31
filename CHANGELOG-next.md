# ZeroClaw v0.9.1

ZeroClaw v0.9.1 brings turn steering in ZeroCode, Telegram group trust and eight new model and web search providers across **533 commits** from **77 contributors**. It fixes a [shell path check](https://github.com/zeroclaw-labs/zeroclaw/security/advisories/GHSA-c465-588p-7gpc) and tightens checks for tools, webhooks and unattended runs. Before upgrading, read [Breaking Changes](#breaking-changes) for the removal of the Gemini CLI provider and tool, the move of IRC and Twitch to plugins, and the certificate ledger upgrade from version 2 to 4.

## In brief

Steer a running turn in ZeroCode. Your follow-up reaches the same turn between steps.

Plus trusted Telegram groups and topics, Antigravity CLI, eight new model and search providers, and over 250 fixes.

## Highlights

- **Steer a running turn in ZeroCode.**
  - Send a follow-up with Enter while work is in progress. ZeroCode passes it to the current turn between steps. It cannot interrupt a long tool call. If the request is refused or times out, the message returns to the queue or input box (#11621).
  - The sessions you had open come back when ZeroCode restarts, one list per window (#11727). F5 reloads the focused session without cancelling anything (#11457), and file paths in a local transcript open on click (#11633).
  - ACP clients can steer a turn with `_zeroclaw/session/steer` (#12651).
- **Telegram groups without a peer entry for every member.**
  - Use `trusted_groups` to let group members send messages. Tool approvals still require permission through a peer group (#12592, closes #12562).
  - A `chat_id:thread_id` entry trusts one forum topic. If you list topics without granting the whole group access, only those topics are active (#13089, closes #13088).
  - `rich_messages = true` sends headings, lists and tables through Telegram's rich-message API. Without it, tables stay intact in a preformatted block (#11862, closes #8415).
- **Antigravity CLI and eight more providers.**
  - `antigravity_cli` runs Google's Antigravity CLI (`agy`) with a Gemini API key, Agent Platform or Gemini Enterprise. It replaces `gemini_cli` (#12676, #12675).
  - Choose from four new model providers including LowRefusal (#13129), Obscurify.ai (#12085), bf16.ai (#12696) and Cheaper Inference (#11104).
  - Search the web with Firecrawl (#11680), Parallel without an account (#12406), Autom (#13117) or Sofya (#13256).
- **Dashboard conversations are easier to find and to start.**
  - Each conversation gets a short generated title after a turn or two. A rename always wins, and `[gateway] session_titles = false` turns titles off (#13174, closes #12968).
  - `/agent/<alias>?q=<text>` fills the message box and waits for Enter, and `/agent/<alias>/new` opens a fresh conversation, so a browser search keyword can open a question for an agent (#12898, closes #12897, #12908, #13221, closes #12899).
  - Paired browsers get microphone and speaker controls, with local speech recognition by default (#12269).
- **Tighter checks on tools and unattended work.**
  - Shell commands now apply the workspace path check to arguments containing `://` ([GHSA-c465-588p-7gpc](https://github.com/zeroclaw-labs/zeroclaw/security/advisories/GHSA-c465-588p-7gpc)).
  - Cron jobs, heartbeats and sub-agents follow the risk profile's approvals (#12809, closes #10968), MCP tool arguments go through the file policy (#12800, closes #12799), and `/webhook/gmail` refuses requests without its secret (#12792).
  - WebAssembly plugins run on Wasmtime 48.0.12, which addresses RUSTSEC-2026-0691, RUSTSEC-2026-0692, and RUSTSEC-2026-0693. The earlier 48.0.11 update covered 17 advisories, two of them critical (#13066).
- **More sign-in options for OIDC deployments.**
  - `[oidc.<alias>]` can request extra scopes for people (`scopes`) and for services (`service_scopes`) (#12497).
  - Okta and Microsoft Entra ID deployments can configure custom claim names and accept untyped access tokens under strict audience rules (#12498). See [Known issues](#known-issues) for testing limits.

## What's New

### Providers and models

- **Antigravity CLI** (`[providers.models.antigravity_cli.<alias>]`) runs `agy` over ACP, keeps each alias's sign-in in its own private state directory, and moves on to the next provider when `agy` reports a failed turn partway through an answer (#12676, #12675).
- **Four new model provider slots** accept a model name and an API key. Choose `lowrefusal` (#13129), `obscurify` (#12085), `bf16` (#12696) or `cheaperinference` (#11104).
- **Grok CLI** takes an `api_key` stored in the encrypted config, and works with the sign-in options Grok CLI 1.0 announces (#12677).
- **Anthropic**
  - `cache_ttl = "off"` places no automatic cache markers, for workloads that never reuse a prompt prefix (#10960).
  - Rust callers can set `output_config.effort` with the provider builder's `.effort()` (#12379).
- **Codex** — `zeroclaw auth usage --model-provider openai.<alias>` shows the subscription's five-hour and weekly usage and reset times (#12641).
- **Gemini** — `zeroclaw auth login --model-provider gemini` warns that personal Google accounts don't work with that login and risk suspension, and names the supported alternatives (#12676).

### Web search and fetch

- **Four new providers** — Firecrawl (`firecrawl`, #11680), Parallel (`parallel`, keyless and rate-limited, #12406, follow-ups in #12888), Autom (`autom`, with `autom_engine` for Google News, Bing, Brave, DuckDuckGo or Yahoo, #13117) and Sofya (`sofya`, #13256). DuckDuckGo stays the default.
- **SearXNG behind a private certificate authority** — `[web_search] searxng_tls_ca_cert_path` adds a PEM bundle to the trusted roots for that instance only (#12894).
- **`web_fetch` follows redirects to other hosts,** checking each hop against the same rules as the first request (#13135).
- **Search results are safer to hand to the model**
  - Each provider's reply is capped at 1 MiB, and a failed read no longer echoes the request URL (#13236).
  - Titles and excerpts stay on one line, so an excerpt can't pass itself off as another result (#13136).
  - Queries are no longer written to the log in plain text (#13138).
  - A rate-limited search tells the model not to retry in that turn (#13140).
  - A build without `tools-external` says that web search isn't compiled in (#12204, closes #12203).

### Channels

- **Telegram** — `trusted_groups` (#12592), forum topics in `trusted_groups` (#13089) and `rich_messages` (#11862), as described in the highlights.
- **Matrix**
  - Tap a check mark to approve a call, a repeat reaction to approve the tool for the session or a cross to deny it. The same permissions apply to typed answers and reactions (#12184).
  - The bot accepts room invites again from permitted peers and, where configured, only for rooms in `allowed_rooms` (#12495). Cancel outstanding invites from before the upgrade and send them again.
  - Messages dropped by the room and peer checks are logged at the default log level, so a misconfigured `allowed_rooms` is visible (#12733).
- **Email** — `quote_original = true` on `[channels.email.<alias>]` quotes the message being answered under the reply (#11939, closes #11938).
- **WhatsApp Web** — Poll votes come back to the agent as `[choice]` messages, and each poll's `vote_reply` says whether to record them, answer in the chat or answer the voter privately (#10988, closes #10987).
- **All channels**
  - `channels.min_in_flight_messages` and `channels.max_in_flight_messages` set how many messages are processed at once (defaults 8 and 64) (#11558).
  - `channels.provider_fallback_footer = "separate"` sends the fallback-provider notice as its own message after the reply (#12895).
- **Transcription** — Use custom HTTP endpoints and live WebSocket streaming for compatible speech services (#12912). A new `model` field supports local Whisper servers that require one (#11717).
- **IRC and Twitch** move to the `irc` and `twitch` registry plugins (#12443). See [Breaking Changes](#breaking-changes) for migration steps.

### ZeroCode, Dashboard and Web

- **ZeroCode**
  - Steering, restored sessions, F5 refresh and clickable file paths, as described in the highlights (#11621, #11727, #11457, #11633).
  - A helper agent's tool calls show in the waiting card while the parent turn waits for it (#11730).
  - Config shows readable labels, with Help for each field's full description and path (#11501, closes #11489).
  - Deleting or resetting config asks for confirmation first (#11510, closes #11487).
  - Settings pages show their real key hints, and the Keybindings page has a search field (#11505, closes #11492).
- **Dashboard**
  - Generated conversation titles, `?q=` links and `/agent/<alias>/new`, and paired-browser voice controls, as described in the highlights (#13174, #12898, #12908, #13221, #12269).
  - The agent drawer explains whether an agent's memory selector overrides, inherits or has no effect on the install-wide backend (#13053, closes #12969).
  - An operator can set, rotate and delete a plugin TLS profile's PEM value without the value ever being shown back (#12402).
  - OpenRouter balance reporting can be turned on and off in settings (#11846).
- **Gateway**
  - Gateway WebSocket approval requests can include a redacted copy of the tool's arguments. Other clients and oversized calls may omit this field (#12883).
  - `/ws/chat` clients that declare the capability can answer `ask_user` and `escalate_to_human` (#12886).
  - Non-streaming `POST /webhook` turns use `gateway.long_running_request_timeout_secs` (600 seconds by default) (#11931, closes #11930).
  - A streamed webhook request that sends `continue_on_disconnect: true` with its `X-Session-Id` keeps the turn running when the client disconnects (#11718).
- **ACP** — Sessions can be listed and renamed, and earlier dashboard chat history can be imported into the ACP store without duplicates (#12652). WebChat sessions get their agent's memory, MCP bundles and channels, and every ACP client can receive usage and budget notices (#12651).

### Sign-in and identity

- **Configurable OIDC scopes,** separately for sign-in and for headless service accounts (#12497).
- **OIDC issuers can use custom claims** in `jwks` mode (#12498). Set `client_id_claim` and `token_id_claim` to the names the issuer uses. Untyped access tokens require `require_at_jwt = false` and a strict audience match. Actor claims distinguish people from services.
- **Device sign-in and refresh grants.** This release adds support for refresh and revocation requests (#12716), encrypted storage of device refresh grants (#12717), tracking redemption attempts (#12805) and handing off grants during enrollment (#12986, #13265). Device sessions still require sign-in when access tokens expire. See [Breaking Changes](#breaking-changes) for the certificate ledger upgrade.

### Runtime, Memory, Skills and Tools

- **Memory watchdog for shell and skill commands** — `runtime_profiles.<alias>.shell_max_memory_mb` stops a command whose resident memory, with its children, crosses the threshold. Off by default (#11456).
- **Read only matching files** — `file_read_allowed_patterns` on a risk profile limits `file_read` to glob patterns such as `**/SKILL.md` (#11592).
- **Query prefix for embedding models** — `[memory] embedding_query_prefix` is added to recall queries only, for instruction-tuned embedding models (#11893, closes #11892).
- **Tool hints** — `runtime_profiles.<alias>.tool_elicitation = true` tells the model when a channel message matches a tool's registered phrases. Off by default (#10325).
- **Built-in skills per profile** — `runtime_profiles.<alias>.builtin_skills` decides whether agents get the built-in `zeroclaw` docs skill, and it's now off unless set (#13151, #13203).

### Plugins

- **Tool caller identity** — WASM tools can request `caller_identity` to receive the executing agent's alias in the host-reserved `__agent` field. Wake attribution uses the same call identity, rather than an inherited tool object's owner.
- **`dispatch.wake`** — An operator-authorized tool plugin can start an asynchronous turn on a target agent, with rate limits, a target allowlist and at most two hops. Experimental, behind `@unstable` in `wit/v0` (#12440).
- **The turn-completion WIT interface** is available for review. Delivery of these events remains pending (#12823).
- **`plugin info` and `plugin list --verify`** report packages that strict signature mode refused (#13102, closes #11817).

### Security

- Ratify and implement the canonical `sandbox_policy` filesystem contract (RFC #6996, #7821): one resolver feeding application-layer path guards, legacy-field compatibility mapping, always-on default write guardrails with per-entry exceptions, subagent/bounded-delegation narrowing over effective capability sets, and removal of inert network fields. Legacy `allowed_roots` now derives a real write allowlist under unrestricted profiles, with a one-time upgrade warning naming the affected profile and the restoring edit.
- **Shell path checks now cover arguments containing `://`.** The shell tool applies workspace and forbidden-path checks to those arguments. See [GHSA-c465-588p-7gpc](https://github.com/zeroclaw-labs/zeroclaw/security/advisories/GHSA-c465-588p-7gpc).
- **Dependency advisories**
  - Wasmtime 48.0.12 addresses RUSTSEC-2026-0691, RUSTSEC-2026-0692, and RUSTSEC-2026-0693. The earlier 48.0.11 update covered 17 advisories, including two critical ones (#13066). The 48.0.9 and 48.0.10 updates covered RUSTSEC-2026-0566 through -0573 and RUSTSEC-2026-0587 (#12577, #12610). Rebuild precompiled `.cwasm` components for 48.0.12. The `.wasm` format is unchanged.
  - Matrix SDK 0.20.1 addresses RUSTSEC-2026-0699 through RUSTSEC-2026-0704.
  - `serde_json` 1.0.157 for RUSTSEC-2026-0649 and RUSTSEC-2026-0650. The second let crafted JSON overflow the stack while parsing (#13126).
  - `lettre` 0.11.26 for RUSTSEC-2026-0665 to -0669, two of which allowed header and SMTP command injection in the email channel (#13237), after 0.11.24 for RUSTSEC-2026-0560 to -0565 (#12552, #12565).
  - `curve25519-dalek` 5.1.0 for RUSTSEC-2026-0620, used by Matrix and WhatsApp Web (#12811).
  - The `url` and `ruma` updates cover RUSTSEC-2026-0588, -0589 and -0592 (#12656). Changes also include `quinn-udp` 0.5.16 for RUSTSEC-2026-0538 (#12419), `zip` for RUSTSEC-2026-0548 (#12516, #12777) and `heapless` 0.9.4 (#12577).
  - The lockfile now includes `cookie` 0.18.3 (#12694). See [Known issues](#known-issues) for the older copy pulled in by optional browser automation.
  - The Rust lockfile replaces yanked `pin-project-lite` and `serde` releases (#12936, #13159). The desktop app uses Tauri 2.13.0 (#12914) and the dashboard uses React Router 7.18.7 (#12806).
  - The dashboard updates `brace-expansion`, Vite and `happy-dom` (#11282, #11936, #12012, #11853). See [Known issues](#known-issues) for remaining build and test dependencies.
- **Policy and approvals**
  - Unattended runs follow the risk profile's approvals (#12809, closes #10968).
  - Only the operator can set a shell tool call's `approved` flag (#12257, closes #12227).
  - `send_message_to_peer` checks the sender's autonomy level and action budget (#12168, closes #12167), and a peer turn started from a headless SOP step keeps that step's tool scope (#12170, closes #12169).
  - A delegate profile with `deny_all_tools` denies every tool, cron jobs can't turn scheduler tools back on, and `spawn_subagent` has a wall-clock limit (#12793).
  - A peer-group `ignore` wins across groups and ignores surrounding spaces (#12399, closes #12283, #12921, closes #12889).
  - Tools that route through a channel are offered only when that channel is enabled (#12885, closes #12649), and the gateway refuses turns for disabled agents and agents without a model or risk profile (#12344, closes #12289).
  - When bash runs a POSIX command, the command checks read it with bash's grammar (#11994).
  - A quoted `"*"` in `allowed_commands` is read the same way by every check (#12778).
  - Agent-scoped memory hides an entry that names no agent instead of showing it to every agent (#12951).
- **Files and paths**
  - `file_edit` and the dashboard's workspace browser work through directory handles, so a swapped symlink can't redirect a write (#12949, #12793).
  - Telegram and QQ read local attachments through the workspace handle (#12795).
  - Write-only workspace grants no longer allow uploads and edits (#12151, closes #12144).
  - `glob_search` applies the allowed-root check to `~/` and drive-letter patterns (#13120, closes #13116).
  - Unix credential files and macOS user-state directories are forbidden by default (#13076, closes #12139).
  - Agent-spawned zsh and bash commands skip user startup files (#12937, closes #12138).
    Native shell commands also remove inherited `BASH_ENV` and `ENV` startup hooks. Fresh default path policies forbid shell startup files. Existing serialized `forbidden_paths` lists are unchanged; add those entries manually if desired.
  - MCP tool arguments go through `forbidden_paths` and `workspace_only` (#12800, closes #12799).
  - The Windows private-directory check accepts the token owner as well as the user (#13097).
- **Network and untrusted input**
  - MCP tool descriptions are fenced, scrubbed and length-limited before they reach the prompt (#12950), and MCP SSE endpoints and redirects must stay on the configured origin (#12149, closes #12146).
  - Remote image fetches and LinkedIn uploads keep DNS pinning, the browser's `goto` is validated, and `git_operations` is hardened (#12791).
  - Response bodies are capped while they're read, not after (#12925, closes #12045).
  - Inbound WebP images and outgoing WhatsApp previews are decoded within the per-image memory cap (#12180, closes #9883, #12848).
  - A routing rule's API key no longer follows a `/models` switch to another profile's endpoint (#12701).
- **Gateway, secrets and audit**
  - `/webhook/gmail` refuses requests when `webhook_secret` is empty, and accepts Pub/Sub's `?token=` form (#12792).
  - Behind a trusted proxy, admin and SOP routes no longer treat a forwarded caller as local (#12792, #12281, closes #12280).
  - The authentication rate limiter and pending WebAuthn ceremonies are bounded, and WebAuthn credentials are scoped to their user and written atomically (#12792).
  - The API docs page pins its script with Subresource Integrity (#12115, closes #12053), and the dashboard keeps paired WebSocket credentials out of URLs (#12335).
  - On Unix, config, migration, OTP, audit and auth-profile files are created with owner-only permissions. A validator rejects reuse of a TOTP code within its window. Signed audit logs stay signed and environment overrides cannot force plaintext secret storage (#12794, #12790).
  - KiloCLI no longer inherits the daemon's whole environment (#12790).
  - ZeroCode runs `$EDITOR` without a shell and uses private temporary files, Canvas frames get their CSP before any supplied HTML, and the upgrade dialog opens only `http(s)` links (#12798).
  - Container images require pairing by default (#12788), and `zeroclaw estop` refuses to run while nothing enforces it (#12491).
- **Plugins** — A runtime-only build deserializes a precompiled `.cwasm` only when a trusted native-builder key signed it (#12789), and a component's memories and tables share its store budget (#12223, closes #12145).
- **Release builds** install the dashboard's npm packages without install scripts and build with a read-only token (#13202).

### Performance

- **Trace log** — A full rolling log is trimmed in batches instead of after every event (#13201), and the start-up check decodes only lines that could be in the old format (#13199, closes #13198). A failed trim no longer leaves a temporary file behind (#12643).
- **Provider streams** for Anthropic, OpenAI Responses and OpenAI-compatible providers reuse pooled HTTP connections (#12952).
- **Prompt caching holds more often** — Personality files are read once per session (#11698, closes #11696), skills load in a stable order (#12793), and GPT-6.2 system prompts are sent as developer input (#12591).

### Install, update and service

- **Installer**
  - The installer matches the exact asset filename in `SHA256SUMS` (#12953).
  - `--without-tui` skips ZeroCode on prebuilt installs (#12870).
  - `--dry-run` checks feature names (#13257, closes #13244), and source and uninstall previews change nothing (#12850).
  - A prebuilt release that can't be installed fails the run (#12847), and a fallback to a source build no longer ends with an error (#12863).
  - The installer warns when another `zeroclaw` earlier in `PATH` would still start (#12855).
  - `--without-gateway` is honoured after presets resolve (#12858), and 32-bit ARM source builds work without Prometheus (#12857).
  - The Windows installers verify the release checksum before extracting (#12166, closes #12122).
- **Update** — `zeroclaw update` follows semantic-version precedence, so a stable release no longer sees its own prereleases as newer (#13033), and musl installs fetch musl archives (#12163, closes #12156).
- **Service** — Systemd and OpenRC give the daemon time to finish in-flight work on restart (#11386).

### Documentation

- [Switching from Hermes Agent](https://docs.zeroclaw.com/v0.9.1/en/getting-started/switch-from-hermes.html) explains which files to copy and how to set up model keys, channels, MCP servers and scheduled jobs in ZeroClaw (#13200).
- **Providers** — Native tool calling for the `custom` slot (#11740), the Anthropic thinking profile example (#12739), a Rapid-MLX example (#12827), KiloCLI sign-in after its environment change (#12829), and the ZeroRouter sign-up link (#13148).
- **Configuration docs** — `workspace.access` goes on the agent that receives access and names whose folder it may enter (#12670). The Docker guide explains pairing defaults (#12801).
- **Guides** — Patching FreeBSD jails (#12871, #13018), SOP fan-in approvals (#12584), a local Sem repository lookup over MCP (#11915), the eval harness defaults (#12734) and trace-log migration at start-up (#12730).
- The docs and README link to zeroclaw.com (#13193).

### For Rust library users and contributors

- The RFC form asks authors to describe alternatives (#11078). The [RFC guide](https://docs.zeroclaw.com/v0.9.1/en/contributing/rfcs.html) explains when to start with an issue and when to open a PR directly (#11079).
- **Parts of `zeroclaw-runtime` move into dedicated crates.** These include `zeroclaw-i18n` (#13079), `zeroclaw-observability` (#13096), `zeroclaw-security` (#13190), `zeroclaw-service` (#13208) and `zeroclaw-tunnel` (#13219). Other modules move to existing crates (#13205, #13210, #13213, #13014, #13015, #13017, #13035, #13031). Most paths are re-exported. See [Breaking Changes](#breaking-changes) for `trust`, `routines` and `migration`.
- **More code is shared across crates.** This covers provider capabilities (#12444), incremental response parsing (#12445), per-turn accounting (#12650), `ProviderDispatch` (#13162), `strip_tool_call_tags` (#13163), ChaCha20-Poly1305 (#12015), the ACP CLI client (#12673) and the coding CLI working directory check (#13165). Two dependency cycles are gone (#13022).
- **Routine dependency updates** for the Rust workspace, the dashboard and the build image (#11842, #12682, #12711, #12723, #12806).
- **Groundwork in `zeroclaw-api`** — Chat request builders and explicit sampling inputs (#12446), literal text versus file references (#12821), and stream-scoped replay cursors (#12820).
- **Unused code and artifacts were removed.** Changes cover root modules (#12615, #12616), hardware tools, registry, setup prompt and datasheet tool (#12663, closes #12662, #12687, closes #12686, #12880, closes #12879), the uncompiled `glm.rs` provider (#12945), an unlinked desktop mobile entrypoint (#12589), unused helpers (#12732, closes #12722, #12760, closes #12740, #12587), dashboard strings (#12617) and old files and scripts (#12618), including the Raspberry Pi deploy script (#12622, closes #12621).

## Bug Fixes

| Area | Fix |
|---|---|
| Source builds | The version stamp refreshes after a commit on a branch with packed refs (#12471) |
| Release builds | Repeat packaging runs use separate staging directories (#12468). The web bundle hash handles filenames that need escaping (#12470) |
| Observability | Remove `zeroclaw.turn_id` and `duration_s` from OTel LLM metric attributes to prevent cardinality overflow. Both remain available on tracing spans; affected metric queries need updating (#13320). |
| Installation | The generated Windows guide reads the current prebuilt installer (#12571) |
| macOS | The release workflow retries notarization and stapling of the desktop installer (#12575) |
| Providers | Gemini honours `timeout_secs` (#13229) and `max_tokens` (#12851) |
| Providers | Telnyx honours the runtime proxy, `timeout_secs` and output caps, and never sends `max_tokens: 0` (#13227, #12866) |
| Providers | OVH honours a custom endpoint, `timeout_secs` and `max_tokens` (#13222) |
| Providers | Azure OpenAI honours output caps (#12861) and receives user images (#12874) |
| Providers | MiniMax M4 receives the configured reasoning effort (#13189) |
| Providers | Anthropic requests with thinking no longer fail after history is shortened (#12479) or after a reply cut off mid-thought (#12509) |
| Providers | Native Anthropic replies cut short by the output token limit are reported as incomplete. To allow longer replies, raise `max_tokens` on the provider profile (#9447) |
| Providers | Tool-result images reach the model on OpenAI Responses (#12105, closes #12104) and OpenRouter (#12780, closes #12774) |
| Providers | Replayed history pairs damaged tool results with the right call and name (#12781, #12704, closes #12665) |
| Providers | The model is told when a follow-up carries no new image (#11875, closes #11554) |
| Providers | Streamed tool arguments survive a chunk without an index (#12110), and a complete SSE stream that closes right after its end marker is accepted (#12277) |
| Providers | The OpenAI-compatible provider reads its proxy settings from the right key and decodes SSE across split characters (#12790) |
| Providers | Codex device-code login works (#12804), an empty stream is retried as a stream (#12073, closes #12072), a reused refresh token explains how to recover (#12538, closes #9492), and a provider over quota is skipped until its stated reset (#11895, closes #11894) |
| Providers | Bedrock honours `AWS_EC2_METADATA_DISABLED` (#11378) |
| Providers | Building a provider that refreshes an OAuth token no longer panics on the async runtime (#12954), and cached HTTP clients stay tied to their runtime (#12323) |
| Providers | Configured agent routes use the application's provider source (#12545, closes #12092), and stream set-up logs carry the provider and model (#11379) |
| Runtime | `memory_recall_limit` applies on the CLI, cron, the JSON webhook and channels (#12904), and `0` means up to 1,024 candidates instead of failing (#13109) |
| Runtime | Windows shell and skill commands receive `APPDATA` and `LOCALAPPDATA` (#12135, closes #12133) |
| Runtime | An image without a shell no longer offers `shell` and `schedule` to the model (#12195) |
| Runtime | Failed shell runs report their exit status and stderr (#12398, closes #12390) |
| Runtime | A turn stopped during an approval records the tool calls the model asked for (#12381) |
| Runtime | When malformed tool calls exhaust their retries, the turn ends as failed instead of completed (#11203) |
| Runtime | Identity sections stay at the head of direct-path system prompts (#12056) |
| Runtime | Delegated agents load the configured personality files (#12242, closes #12211), get the time of day (#12488) and keep `tool_call_dedup_exempt` (#12835) |
| Runtime | Older tool output left out of requests is also left out of the budget estimate and the final summary (#12506) |
| Runtime | Cron and gateway runs are attributed to their agent in the logs again (#11934) |
| Runtime | Managed SOP steps pick up live changes to a plugin's wake rate (#12902, closes #12901) |
| Runtime | A daemon socket path that's too long is explained when the CLI connects (#11860, closes #11818) |
| Tools | `delegate` refuses arguments it doesn't declare instead of ignoring them (#12679, closes #12666) |
| Tools | A dismissed `ask_user` choice reaches the agent as an answer (#11815) |
| Tools | `file_read` returns a usable error for a directory or unreadable file (#12424) |
| Tools | `glob_search` lists files under read-only and outside allowed roots (#12226, closes #3082 and #12225) |
| Tools | Deferred tool schemas come from the live tools, so descriptions follow config changes (#12007, closes #12006) |
| Tools | Background `send_via` calls need message content (#11859, closes #11858) |
| Tools | `agent-browser` waits are bounded by `browser.timeout_secs` (#10210, closes #9946) |
| Memory | SQLite returns all matches for an unlimited recall (#13025), and PostgreSQL accepts recall date ranges (#13026) |
| Memory | Markdown memory appends instead of rewriting, so concurrent saves aren't lost (#12004, closes #10797) |
| Memory | Markdown memory keeps multiline saves in one record (#12869), returns the newest entries first (#12853), keeps note lines through snapshot recovery (#12860), and dates suffixed daily logs correctly (#12761) |
| Memory | Agent-scoped Markdown memory ranks merged rows before cutting them to the limit (#13211) |
| Memory | A replaced fact stays out of current results and new snapshots (#12782, #12752) |
| Memory | Typed writes from named agents are saved (#12680, #12786) |
| Memory | Keyword recall still runs when the embedding model is down (#11897, closes #11896) |
| Memory | Embedding repairs leave notes edited during the repair alone (#12775) |
| Memory | Hygiene counts the core budget in bytes (#12750), and migrated sessions with colliding names still expire (#12757) |
| Memory | Qdrant compares recall timestamps as instants (#12026) |
| Channels | Slack Socket Mode (#13214, closes #13133) and DingTalk (#13226) detect silent stalls and reconnect |
| Channels | Discord runs chat commands written after the bot mention (#12770), and retries a failed gateway connection (#12763) |
| Channels | Mattermost delivers the first post in a new direct message (#12382, closes #10901) |
| Channels | WhatsApp Web keeps the caption of inbound media (#11757, closes #11257) and stops showing QR codes from a stopped listener (#11759, closes #11758) |
| Channels | A final reply of `NO_REPLY` isn't sent (#12893) or shown in live cron results (#11918, closes #11916) |
| Channels | Runtime-command and `/stop` replies aren't voiced (#12112, closes #10924) |
| Channels | The summary prompt after hitting the tool-iteration cap stays out of the transcript (#13131, closes #13130) |
| Channels | A tool result followed by another turn stays intact (#12188, closes #12187), and the trimmed-history marker is tracked correctly after a restart (#12812) |
| Channels | Reply pacing releases a recipient whose send was dropped (#13169, closes #13168), and polls wait their turn (#12528, closes #11050) |
| Channels | Webhook channels keep their conversation history (#12841) |
| Channels | The git channel lists every repository a GitHub App can see (#12984) |
| Gateway | `/health` answers while the gateway is still starting (#12768, closes #12766) |
| Gateway | An admin reload checks the config file first and keeps the old gateway running if it's invalid (#12779) |
| Gateway | Per-connection task records stay out of the INFO trace (#12499, closes #12476) |
| Gateway | Certificates issued during sign-in record the account's exact OIDC principal (#12534, closes #12333) |
| RPC and ACP | A config write or `session/configure` on a session mid-turn is refused as busy instead of waiting (#12642) |
| RPC and ACP | A Code pane's session is restored after a provider failure (#12345), and trimming a transcript keeps rows' creation times (#12839, closes #11675) |
| Dashboard | Focus returns to the message box after a reply (#11661, closes #11658) and after a reconnect (#13020, closes #12746) |
| Dashboard | Streaming no longer pulls a reader who scrolled up back to the bottom (#12741, closes #9562) |
| Dashboard | A turn that finishes while the browser is disconnected shows its answer (#12376, closes #12107) |
| Dashboard | A reloaded chat shows the prompt as typed, without the runtime's timestamp line (#12515, closes #12507) |
| Dashboard | The page recovers from a failed poll (#12864), and a failed Quickstart create can be retried (#12862) |
| Dashboard | Quickstart lists models from the provider URL entered (#12819) |
| Dashboard | Split view shows the selected chat (#12867) |
| Dashboard | Memory backend shown matches what the daemon uses, also in `/api/status` and `zeroclaw status` (#12803, closes #12802, #12530, closes #9896) |
| Dashboard | Cost bars measure against the configured limits (#12637, closes #12568), and agent cards show this month's spend (#12830, closes #12660) |
| Dashboard | Sign-in and sign-out stay consistent across tabs (#12533, closes #12106, #12535, closes #12108) |
| Dashboard | Saving one voice setting keeps settings changed elsewhere (#12635, closes #12633) |
| Dashboard | Pairing recovery shows the command to run, not a button that couldn't work (#12833, closes #12661) |
| Dashboard | Channels missing from the build show as unavailable, not failed (#13181, closes #13180), and the Overview channel list uses its card's height (#12631, closes #12630) |
| Dashboard | Scheduled tasks, SOP runs, agent skills, logs and workspace previews keep up with fast clicks and failed requests (#13034, #13024, #13021, #12854, #12852) |
| Dashboard | The context meter draws evenly on every platform (#12745, closes #12743). The model picker closes on Escape (#12375). The "Keep thinking collapsed" button shows a check (#12374) |
| Dashboard | The personality editor says channels read edited files at daemon start (#12182, closes #12175) |
| ZeroCode | Esc keeps a cancelling turn in Cancelling when late output arrives (#13179, closes #13178) |
| ZeroCode | `--agent` / `-a` opens Chat with that agent (#12189, closes #12186) |
| ZeroCode | Typing a full slash command and pressing Enter uses it as typed (#12873) |
| ZeroCode | Drafts and attachments survive a full queue (#12876) and a mistyped detach index (#13023) |
| ZeroCode | ZeroCode shows errors when listing saved sessions (#12872), and a double-click opens the row clicked (#12875) |
| ZeroCode | Concurrent config saves from two windows are both kept (#12349), and a broken `zerocode-config.toml` stops start-up instead of being replaced (#12336, closes #12330) |
| ZeroCode | Copy works on Linux desktops and reports failures (#11529, closes #11418). Clipboard temporary files are cleaned up on disconnect (#13032) |
| ZeroCode | Long Unicode paths in the file browser no longer close ZeroCode (#13027), and the context bar updates after a trim (#12074) |
| Config | Migration refuses to write a file with both `channels` and `channels_config` (#12981, closes #12944, #13161) and skips empty channel tables (#12946, closes #12943) |
| Config | An unversioned config whose only V3 sign is an IRC, Twitch or voice duplex alias still migrates as V3 (#12942, closes #12941) |
| Config | `config schema --path` prints that setting's schema and fails for an unknown path (#13218, closes #13192) |
| Config | `config migrate` shows warnings about retired `ZEROCLAW_*` variables (#12256, closes #12221) |
| Config | Validation warns when an agent's delegate targets can't be reached under its risk profile (#12262, closes #12199), and no longer calls the memory rerank settings inert (#12948) |
| Config | `TRANSCRIPTION_API_KEY` and `OPENAI_API_KEY` fill the legacy OpenAI transcription key (#12410, closes #7899) |
| Config | On Android, the secret key file is published safely (#11826, closes #11525), and `/system/bin/sh` works where canonicalizing it is refused (#12080, closes #12075) |
| CLI | `gateway get-paircode` exits non-zero when it fails (#12082, closes #11972) |
| CLI | A CLI-only build checks the local daemon for health (#12537, closes #12097) |
| CLI | `cron update --agent` saves the new agent (#12240, closes #12228) |
| CLI | `plugin` reports tool names reserved by built-ins (#12837, closes #12569) |
| CLI | `config set` value prompts follow the selected language (#12529, closes #11950) |
| SOP | A supervised run asks for approval before its first step that actually runs (#13104, closes #12514) |
| SOP | Cancellation is recorded as cancelled at the step limit (#12887, closes #10316) and on a gate timeout (#13167, closes #13166), and keeps a step that finished at the same moment (#12543, closes #11948) |
| SOP | Finished runs can't be reopened in SQLite (#12532, closes #11947), and proposals that are no longer pending can't change status (#13171, closes #13170) |
| SOP | Unusable decision answers fall back to the strict mode, and ignored answers are explained (#12237, closes #11124, #12540, closes #12513) |
| SOP | Steps run as another agent can use that agent's channels (#12060) |
| SOP | `sop list` warns when SOPs exist but the SOP runtime is off (#13072) |
| MCP | A tool call refused for an expired HTTP session is sent again on a new session (#11872) |
| MCP | A FastMCP result wrapper is sent as text alone (#12605, closes #12604) |
| Skills | Skill creation and skill review count tool calls made through prompt-mode tool syntax (#13008, #13009) |
| Skills | Learned skills go to the active agent's workspace (#12845, closes #12655), and an empty skill folder from a stopped attempt is reused (#12957, closes #12956) |
| Plugins | Legacy plugin migration holds the package lock (#13105, closes #11358) |
| Plugins | Windows keeps the system error code when recovery can't rename a file (#12526, closes #12484) |
| Parser | Quoted closing tags inside tool-call arguments stay text (#12787), and LFM `<\|tool_call_start\|>` tool calls are recognized (#12255) |
| Schema | Cleaned tool schemas keep constraints that sit beside `oneOf` and similar keywords (#13095, closes #13094) |
| Logs | Rolling and rotating logs handle damaged and incomplete rows (#12731, #12736), compare time bounds as instants (#12755), and refuse a rotation outside rotating mode (#12808) |
| Canvas | Empty unused canvases are dropped, so clearing frees a slot (#12250, closes #12205) |
| Hardware | The serial protocol checks integer bounds on GPIO arguments (#12475) |
| API docs | The OpenAPI document describes the plugin TLS update response (#13118) |

## Breaking Changes

The config file still uses `schema_version = 4`. Review retired settings before saving the file or running `zeroclaw config migrate`. The [certificate ledger](#downgrading-to-v090) has its own version and needs a separate step if you downgrade.

### Removed and retired

- **IRC and Twitch move to plugins** (#12443). This removes the built-in channels and the `channel-irc` and `channel-twitch` Cargo features. Loading the config drops `[channels.irc.<alias>]` and `[channels.twitch.<alias>]` with a notice. The next save or `zeroclaw config migrate` removes those sections from disk.
  1. Before saving, note your channel settings. Use a build with the WebAssembly plugin host. The 32-bit ARM and experimental Android archives omit it.
  2. Run `zeroclaw plugin install irc` and `zeroclaw plugin bind irc --channel-alias <alias>`. For Twitch, use `twitch` in both commands and add `--egress declared` when binding.
  3. Configure the keys shown by `zeroclaw plugin info` and enter your password or OAuth token again. For IRC, include the server in the instance's `egress_hosts`. In channel assignments and peer groups, replace `irc.<alias>` or `twitch.<alias>` with `plugin.<alias>`.
  4. **Protect any config backups.** The `config.toml.backup` created by `config migrate` can contain the old credentials. Once the plugin delivers messages and you no longer need to roll back, remove obsolete copies. See the [channel migration guide](https://docs.zeroclaw.com/v0.9.1/en/channels/overview.html#moving-from-the-built-in-irc-or-twitch-channel).
- **The `gemini_cli` model provider is retired** (#12676). A `[providers.models.gemini_cli.<alias>]` entry fails validation and prevents startup for agents that use it. The dashboard and `zeroclaw doctor` show the migration message.
  - Move the alias to `[providers.models.antigravity_cli.<alias>]` with `working_directory` and either an `api_key` or `auth_method = "agent_platform"`. Alternatively, use `[providers.models.gemini.<alias>]` with an API key. Update `model_provider` references, remove the old provider section and run `zeroclaw doctor`.
- **The `gemini_cli` coding tool is removed** (#12678). Enabling it fails validation. The empty `tool-gemini-cli` Cargo feature produces a build warning.
  - Set `enabled = false` under `[gemini_cli]` or delete that section. Choose `claude_code`, `codex_cli` or `opencode_cli` and drop `tool-gemini-cli` from build feature lists.
- **Unknown `runtime.kind` values now stop config loading** (#13108, closes #13107). The `cloudflare` option has been removed. Previously a typo such as a misspelled `docker` could silently select `native` and run commands on the host.
  - Set `runtime.kind = "docker"` for a container or `"native"` to run on the host. Omitting the key selects `native`.
- **The gateway's voice duplex protocol and `[channels.voice_duplex]` are removed** (#12940, closes #12939). ZeroClaw warns when it drops that section or ignores `ZEROCLAW_channels__voice_duplex__*` overrides. Voice calls, wake words and dashboard voice input still work as before.
  - Remove those overrides and any `voice_duplex.<alias>` channel assignments. Remove or retarget peer groups that name `voice_duplex` or `voice_duplex.<alias>`. Run `zeroclaw config migrate`.

### Checks that can stop a working setup

- **Sandbox policy is now enforced at the application layer immediately (RFC #6996, #7821).** `sandbox_policy` on a risk profile is the canonical filesystem model: `deny_read`/`allow_read`/`deny_write` are checked by file, search, and Git tools even when no OS sandbox backend is active. Three intentional narrowing changes ship with it:
  - **Default write guardrails are always on.** A default deny-write list (shell configs, Git control surfaces, `.env`, `.mcp.json`, editor/agent control directories, and ZeroClaw's own `config.toml`, `.secret_key`, `auth-profiles.json`, `IDENTITY.md`, `SOUL.md`, `shared/skills/`) blocks writes that previously succeeded. There is deliberately no switch that disables the whole list; relax one entry at a time with `sandbox_policy.guardrail_exceptions = [".vscode/settings.json"]` (a non-empty list emits a WARN).
  - **Legacy `allowed_roots` now derives a write allowlist.** A profile with `workspace_only = false` (including `Full` autonomy) and a non-empty `allowed_roots` previously meant "extra roots, writes unrestricted elsewhere"; the canonical resolver now confines writes to the workspace, `/tmp`, and the listed roots. The first start after upgrade warns once, naming the profile; to restore the old behavior, remove `allowed_roots` or set an explicit `sandbox_policy.allow_write`.
  - **Explicit `allow_write` is authoritative over `workspace_only`.** `workspace_only` now scopes only the implicit workspace grant; an explicit canonical `allow_write` (including an explicit `[]`) replaces it — name `"."` in the list to keep the workspace writable.
  - Network-shaped `sandbox_policy` fields (`allowed_domains`, `denied_domains`, `allow_unix_sockets`, raw `bubblewrap_args`) are rejected at parse time instead of being silently ignored; they return with the separately reviewed network-policy RFC.
  - Rollback for a blocked write: add the specific path to `guardrail_exceptions`, or revert the deployment — no persisted-data migration is involved.
- **Unattended runs follow the risk profile's approvals** (#12809). On a supervised profile, cron jobs, heartbeats and `spawn_subagent` children cannot call tools outside `auto_approve`. An `always_ask` tool requires a person to approve it.
  - Review the tools required for each job and add only those intended for unattended use to `risk_profiles.<alias>.auto_approve`.
- **The built-in `zeroclaw` documentation skill is off by default** (#13203, closes #13197).
  - To keep it, set `builtin_skills = true` in the relevant `[runtime_profiles.<profile>]`.
- **MCP tool arguments now follow the file policy** (#12800). The default policy can reject local paths and `file:` URIs outside `workspace_dir`. For `stdio` servers, relative paths start at the server's `working_dir`, or ZeroClaw's process working directory if unset.
  - For a server that works on workspace files, set `working_dir` to an absolute directory inside the workspace.
- **MCP SSE message endpoints and redirects must stay on the configured server's origin** (#12149). Credentials in URLs are refused.
  - Serve the message endpoint through the configured origin and move credentials into `headers`.
- **Gmail webhook requests need a non-empty `webhook_secret`** (#12792). Without it, `/webhook/gmail` returns HTTP 401. When `gateway.trust_forwarded_headers = true`, forwarded remote callers no longer count as local on `/admin/shutdown`, `/admin/reload` and `/admin/sop/*`.
  - Configure the shared secret and send it in the `Authorization` header using the Bearer scheme. Pub/Sub push subscriptions also support the `token` query parameter. Run local admin calls from the gateway host.
- **Disabled channels no longer send cron or one-off messages** (#12502, closes #12008).
  - Set `enabled = true` on each instance that should keep sending.
- **Telegram and QQ can only send local attachments from inside `workspace_dir`** (#12795). Slack Socket Mode interactive actions require a user on the channel allowlist.
  - Configure the workspace directory and keep outbound files inside it. Check the Slack allowlist for people who need to use interactive buttons.
- **Write-only workspace grants no longer allow uploads or edits** (#12151).
  - Use `file_write` for deposit-only workflows, `Read` for uploads and `ReadWrite` only for files that must be both read and edited.
- **The default Unix policy restricts more credential and history files** (#13076). These include `~/.netrc`, package-manager credentials, Docker and Kubernetes config, shell history and macOS directories containing keychain, browser, mail and message data.
  - Review any workflow that relies on these locations. Limit exceptions to the specific subtree needed.
- **`glob_search` applies the allowed-root check to `~/…` and `C:\…` patterns** (#13120). A pattern outside the workspace and all allowed roots is refused.
  - For a folder intended for search only, use `allowed_roots_read_only` in the risk profile and write the pattern under that folder.
- **Remote image fetches and LinkedIn media uploads require a direct connection** (#12791). The relevant operation fails when a runtime proxy is set for `tool.http_request` or `tool.linkedin`.
  - Review routing for those service keys. Use direct connections only where network policy permits.
- **Higher detection sensitivity now means stricter filtering** (#12794). This affects leak detection and prompt guard. The `proxy_config` tool no longer changes the running process's environment, and a validator rejects reuse of a TOTP code within its validity window.
  - Recheck any sensitivity values tuned against the previous behavior. For live proxy routing, use `scope = "zeroclaw"` or `"services"`. To change proxy environment variables, update the service manager and restart.
- **KiloCLI receives a limited environment** (#12790). ZeroClaw forwards `KILO_*` and standard process settings but excludes provider keys such as `OPENAI_API_KEY`.
  - Run `kilo auth login` as the account that runs ZeroClaw and configure the provider in Kilo (#12829).
- **Config validation catches three more problems.**
  - When web search is enabled, an unknown `[web_search] search_provider` fails validation (#13137). Use a listed name or remove the key to select DuckDuckGo.
  - `runtime_profiles.<alias>.eval.enabled = true` is refused because scoring was never active in normal turns (#13113). Remove the override or set it to `false`.
  - A decimal `ZEROCLAW_…` override set to `inf`, `NaN` or an out-of-range number stops config loading (#12560, closes #12559). Remove it or set a finite value in range. Existing values in `config.toml` still load and can be replaced.
- **`zeroclaw estop` now exits with an error** (#12491). The command's state never stopped the running process. Existing `[security.estop]` keys still parse.
  - Update scripts to stop ZeroClaw through the service manager or `SIGTERM`.
- **New containers using the image's built-in config require pairing** (#12788). Mounted `config.toml` files are unaffected.
  - Run `docker compose exec zeroclaw zeroclaw gateway get-paircode` and exchange the code at `/pair`.
- **The Windows `setup.bat` verifies the release checksum and no longer falls back to a source build automatically** (#12166).
  - Keep `setup.bat` and `scripts/install_windows_prebuilt.ps1` together from the same checkout. Choose `--dist` explicitly to build from source.
- **Runtime-only builds have stricter requirements for precompiled `.cwasm` plugins** (#12789, #13066). Components must match Wasmtime 48.0.12 and carry a signature from a trusted native builder. The config file cannot set those trust keys yet.
  - Use a build with `plugins-wasm-cranelift` to run registry `.wasm` plugins. The 32-bit ARM and experimental Android archives omit that feature.
- **`agent-browser` actions time out after 60 seconds by default** (#10210).
  - Increase `browser.timeout_secs` if an action legitimately takes longer.

### Downgrading to v0.9.0

- **The issued-certificate ledger moves from schema version 2 to 4** (#12717, #12805). On first open, the daemon upgrades `<data_dir>/tls/ledger.db` in place, keeping certificates and revocations. A v0.9.0 daemon refuses to open the newer ledger.
  - Before downgrading, stop the daemon and back up the ledger. To restore version 2, replace `<data_dir>` with the data directory and run `sqlite3 "<data_dir>/tls/ledger.db" "DROP TABLE refresh_grants; PRAGMA user_version = 2;"` as described in the [ledger migration guide](https://docs.zeroclaw.com/v0.9.1/en/zerocode/secure-transport.html#upgrading-an-existing-issued-cert-ledger). This discards stored device refresh grants. Enrolled devices retain their certificates and sign in again when their access tokens expire.
- **SOP stores keep finished runs closed** (#12532). Opening `runs.db` installs the guard automatically. Older processes can still read the database but get a SQLite constraint error if they attempt to reopen a finished run. Update any such writers sharing the file.

### Rust library users

- **Six module paths leave the `zeroclaw` library** (#12616). The CLI keeps the corresponding commands.
  - Import `auth` from `zeroclaw_providers`, `peripherals` from `zeroclaw_hardware` and `platform`, `sop` and `verifiable_intent` from `zeroclaw_runtime`. Add the owning crates as direct dependencies.
  - For the removed `zeroclaw::commands` module, replace `zeroclaw::commands::eval::run` with `zeroclaw_eval::run_suite`. Use `zeroclaw self-test`, `zeroclaw update`, `zeroclaw sop` or `zeroclaw peripheral` for commands with no library equivalent.
- **Three paths leave `zeroclaw_runtime`** (#13205). With `agent-runtime` enabled, import `trust` and `routines` from `zeroclaw`. OpenClaw migration now lives in the CLI. Use `zeroclaw migrate openclaw`.
- **Drop retired variants and imports.** These include `RuntimeKind::Cloudflare` (#13108), `ModelProviderKind::GeminiCli` and `OptInTool::GeminiCli` (#12676, #12678), `ChannelsConfig::voice_duplex`, `VoiceDuplexConfig`, `zeroclaw_api::vad` and the `gateway-voice-duplex` feature (#12940).
  - For the retired hardware tools, registry and setup helpers (#12663, #12687, #12880), remove imports of `zeroclaw_hardware::rpi` and matches on `TransportKind::Uf2`. Import `HardwareConfig` and `HardwareTransport` from `zeroclaw_config::schema`. Board tools come from `zeroclaw_hardware::peripherals::create_peripheral_tools`.
  - In place of `ResolvedThinking` and `resolve_thinking_from_message` (#12732), use `parse_thinking_directive`, `resolve_thinking_level`, `apply_thinking_level_with_config` and `clamp_temperature`. For the removed skills directory initializer (#12760), get the path with `skills_dir` and create the directory yourself.
- **Proxy methods and approval requests change.** `ProxyConfig::{apply_to_process_env, clear_process_env}` are now `unsafe fn` (#12794). Call them only during single-threaded startup. When constructing `TurnEvent::ApprovalRequest`, supply the new `arguments` field. When matching, include it or use `..` (#12883).

## Known issues

**Sign-in and accounts**
- **The documented dashboard sign-in tests covered Keycloak, self-hosted Zitadel and Authelia on v0.9.0 pre-release builds.** Okta and Microsoft Entra ID have new configuration options (#12497, #12498) but are outside that tested set. Logto sign-in for people requires an RFC 8707 `resource` parameter that ZeroClaw does not send. See [Identity providers](https://docs.zeroclaw.com/v0.9.1/en/security/identity-providers.html).
- **No per-provider certificate authority yet.** An issuer's certificate must chain to a CA the daemon already trusts.
- **A provider outage when a session is verified again signs dashboard users out** (#12096).
- **The CLI's gateway admin commands don't work when the gateway serves TLS itself** (#12091).
- **A scoped account's dashboard chat ends with its connection.** The transcript is kept, but the dashboard can't reopen it.
- **Device sessions still require sign-in when access tokens expire.** This release adds refresh grant storage, with automatic refresh still pending.

**ZeroCode** (carried from v0.9.0)
- **Signing in to a second daemon with `zerocode login` cuts the first daemon's manual connection off from its credentials.** Re-run `zerocode login` for the first daemon, or set `[connection.wss].uri` back by hand.
- **The connection editor can show and edit the wrong TLS settings when the URL lacks its trailing slash.** Type the URL with its trailing slash, or re-run `zerocode login`.

**Desktop**
- **Plugins aren't confirmed to run in the notarized macOS desktop app** (#11829).

**Dependencies**
- **Dashboard development** — The [npm audit](https://github.com/zeroclaw-labs/zeroclaw/actions/runs/48957814218) still flags `ws` 8.21.3 through the test dependency `happy-dom` and `postcss-selector-parser` 6.0.10 through the Tailwind typography plugin used to build CSS (#12548).
- **Accepted advisories** include RUSTSEC-2026-0459 for bundled SQLite (#12320), RUSTSEC-2026-0594 for `cookie` 0.16.2 in optional browser automation (#12693) and the maintenance advisories for `chrono` and `chrono-tz` (RUSTSEC-2026-0543 and RUSTSEC-2026-0555).

**Plugins** (carried from v0.8.7)
- **Only HTTP refusals write a `plugin_egress_denied` record.** The host does not log refused WebSocket or socket connections this way (#11304).
- **A plugin channel that never reaches its service can stay quiet** at the default log level, with its `/health` component left at `starting`.
- **Package lock files created before v0.8.7 keep their mode** (#11360).
- **A reinstalled package can meet configuration it refuses, and installing over an installed package is refused** (#10162).
- **Registry packages have no versioned WIT compatibility check yet.**

**Channels** (carried from v0.8.7)
- **Slack doesn't show "is thinking…" in ordinary channel threads** (#11416).

## Binary size

These are local `x86_64-unknown-linux-gnu` builds of v0.9.0 and the v0.9.1 source before the version bump, using Rust 1.98.0. Sizes are in bytes. Published archives use target-specific build flags and may differ.

The report omits deltas because it could not verify the enabled Cargo features for every compiled dependency. The standard distribution also dropped `tool-gemini-cli`.

```text
before  6c78ba59bce6  clean
after   df0243849a40  clean
profile                      before         after        delta   delta %  binary
agent-runtime              39687576      43636280            -         -  not comparable: comparison_inputs missing Cargo enabled-feature evidence -> missing Cargo enabled-feature evidence
foundation                 18239528      18676976            -         -  not comparable: comparison_inputs missing Cargo enabled-feature evidence -> missing Cargo enabled-feature evidence
root-default               49072056      53111448            -         -  not comparable: comparison_inputs missing Cargo enabled-feature evidence -> missing Cargo enabled-feature evidence
standard-distribution      77960680      82363272            -         -  not comparable: features -tool-gemini-cli; comparison_inputs missing Cargo enabled-feature evidence -> missing Cargo enabled-feature evidence
```

## Contributors

- @8000cabbage
- @Aarlington
- @abunet
- @adept
- @afonsojramos
- @aiapienthusiast
- @AlexanderShirokih
- @Alix-007
- @aloneangel45
- @alucryd
- @ArmanAvanesyan
- @Audacity88
- @CastelloBrancoTecnologia
- @Chang-Hai
- @chbgdn
- @cwahn
- @dannyward630
- @DiegoASantos
- @drbparadise
- @dylanlangston
- @FiendSaws
- @Flandern1211
- @Franklin-Qi
- @GaijinSystems
- @georgeatparallel
- @ggettert
- @gorootde
- @hmziqrs
- @iceHub82
- @IftekharUddin
- @ikotera
- @joalvaradon
- @jokemanfire
- @JordanTheJet
- @josselinlbe
- @JuampiHernandez
- @jxxralf
- @kkkhs
- @kmsquire
- @ktwu1997
- @LaurensBosscher
- @Leon-SK668
- @Lil-Clanky
- @m-ridha
- @MannXo
- @mov-xound-glitch
- @Nicfox77
- @nickludlam
- @NiuBlibing
- @octo-patch
- @pederbe
- @perlowja
- @r-ocket
- @raullenchai
- @REL-mame
- @RO-mix
- @rs545837
- @RustLangLatam
- @sanketpatel32
- @skuti-is
- @SovereignTechnology
- @SwenChan
- @tidux
- @tmielika
- @tonydavis629
- @tw-360vier
- @ump45nose
- @vadelma-agent
- @vrurg
- @vvzvlad
- @wenhaozhao
- @winsphinx
- @wray-lee
- @Yuaneen
- @yusufgurdogan
- @zhek
- @ztripez

## Full Changelog

https://github.com/zeroclaw-labs/zeroclaw/compare/v0.9.0...v0.9.1
