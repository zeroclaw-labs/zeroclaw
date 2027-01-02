# ZeroClaw v0.9.2

ZeroClaw v0.9.2 brings model changes without a restart, browser sign-in for hosted MCP servers, new chat channels and 19 new model providers across **634 commits** from **133 contributors**. It also enforces several safety settings that earlier releases accepted but did not apply. Before upgrading, read [Breaking Changes](#breaking-changes), or start with the short list in [Before you upgrade](#before-you-upgrade).

## In brief

Switch an agent's model without a restart. The current reply finishes, and the next one uses the new model.

Plus browser sign-in for hosted MCP servers, 19 new model providers, new team chat channels, and over 250 fixes.

## Before you upgrade

The config file format has not changed, but these setups need a change or a check. Each has exact steps under [Breaking Changes](#breaking-changes).

- **Agents that edit `SOUL.md`, `IDENTITY.md`, `config.toml`, `.env` or editor settings.** File tools now refuse to write these files unless you list them in `guardrail_exceptions` (#7821).
- **Agents that run high-risk commands, and every default Windows install.** An entry in `allowed_commands` is no longer enough. On Windows, commands such as `python`, `node` and `grep` stop working until you change the risk profile (#11061).
- **Agents that aren't confined to their workspace.** `/mnt`, `/media` and Windows drives are closed by default (#12136), and `allowed_roots` now limits where they can write (#7821).
- **MCP servers started by ZeroClaw.** They no longer see the daemon's environment variables. List what they need under `env` (#13326).
- **Spending limits with `mode = "warn"`.** The limit no longer stops the agent. Old config files can contain this line without you having added it (#12500).
- **Voice.** `piper` now speaks Piper's own protocol, so an OpenAI-style wrapper has to move to `openai` (#13532). OpenAI speech needs a `model` (#13546).
- **Chat history in JSONL files.** Dashboard and RPC chats need the SQLite store (#10412).
- **Precompiled `.cwasm` plugins.** Rebuild them for Wasmtime 48.0.12 (#13635).
- **Going back to v0.9.1 later.** Back up the data directory first. Secure remote connections and Matrix need an [extra step](#downgrading-to-v091).

## Highlights

- **Change an agent's model without a restart.**
  - `zeroclaw config set agents.<alias>.model_provider <provider>.<alias>` reaches the running daemon. A session that is answering finishes its turn on the old model and starts the next turn on the new one, with the conversation intact (#13336).
  - Prompt and tool limits (#13347), knowledge graph limits (#13348), cron and heartbeat timing (#13352), the rolling log cap (#13353) and a loopback gateway port (#13386) also apply while the daemon runs. On Unix, so do hand edits to three numeric settings in `config.toml` (#13356).
  - This covers ZeroCode and other sessions the daemon serves over RPC. Chat channels, and model changes made in the dashboard or by editing the file, still need a reload.
- **Sign in to hosted MCP servers.**
  - Set `oauth = true` on a remote MCP server. ZeroClaw finds its login service, opens your browser once, and keeps the tokens encrypted and refreshed (#12449).
  - The first sign-in needs a foreground `zeroclaw` run in a terminal on the same machine.
- **Four new chat channels.**
  - Microsoft Teams (#11194), Zulip (#12230, #13535), XMPP with optional OMEMO encryption on Linux (#11847), and iMessage and SMS through Sendblue (#10768).
  - The prebuilt archives do not include them. Use the `all-features` container image, the installer's `all` preset, or a source build with `channels-full` or the channel's own feature.
- **Nineteen model providers and ten web search providers.**
  - Each new model provider needs only a model name and an API key. The [full list](#providers-and-models) is below.
  - Gemini gains native tool calls, thinking, prompt caching (#13279) and streaming (#13475), and Azure OpenAI can sign in with a managed identity instead of a key (#13264).
- **The dashboard keeps more of your work.**
  - The last thing shown on each canvas comes back after a restart (#11428). Agents can have their own picture (#13594), and a Usage panel shows tokens and cache hits for the conversation (#13693).
- **Safety settings do what they say.**
  - `block_high_risk_commands` now blocks an allowlisted command too (#11061), a channel's `excluded_tools` takes effect (#11990), and `[cost.enforcement] mode` decides what happens at a spending limit (#12500).
  - MCP servers started by ZeroClaw no longer receive the daemon's environment variables (#13326).

## What's New

### Providers and models

- **Nineteen new provider slots** under `[providers.models.<slot>.<alias>]`, all OpenAI-compatible: `aiapi_network` (#13886), `aigrow` (#13592), `aimlapi` ([f8e3f3d](https://github.com/zeroclaw-labs/zeroclaw/commit/f8e3f3dd11)), `anubisrouter` (#13800), `atmorouter` (#13550), `commentllm` (#13695), `droprouter` (#13730), `gmicloud` (#13616), `gutsverse` (#13838), `hopscotch` (#13478, #13565), `inference_net` (#13142), `llmtr` (#12264), `martllm` (#13517), `oaklm` (#13893), `opper` (#11584), `sidehop` (#13590), `standardcompute` (#11721), `synap402` (#13574) and `trustedrouter` (#13057).
- **Gemini**
  - Native tool calls, thinking controls, thought signatures and prompt caching (#13279), with streamed replies for API keys and Code Assist sign-in (#13475).
  - `api_mode = "interactions"` uses Google's Interactions API (#13529).
  - `zeroclaw auth login --model-provider gemini --import <file>` stores an existing token file. Personal Google AI Ultra tokens (`oauth_mode = "per_user_quota"`) are part of a Google pilot limited to listed apps. **ZeroClaw is not on that list.** The import explains this and asks before it stores the token (#13480, #13581).
- **Azure OpenAI** — `auth_method` accepts `managed_identity`, `workload_identity` or `azure_cli`, so an alias can work without an API key (#13264, closes #7342).
- **Thinking levels reach OpenAI.** With `native_thinking = true`, an agent's thinking level sets the reasoning effort of OpenAI and Codex requests (#12059, closes #12054) and of other compatible models that accept one (#13125). Supported Claude 5.5 models follow the profile level too (#13481).
- **Anthropic** — Replies can be up to 32,000 tokens when `max_tokens` is unset, up from 4,096 (#12832). Thinking can be shown as short titles while the model works (#13599).
- **Sampling** — `top_p`, `top_k` and `min_p` are regular provider settings (#13506).
- **Compatible servers** — `reasoning_key` renames the field that carries reasoning, for vLLM servers that expect `reasoning` (#11642).
- **Qwen** — An MP4 file can go to a supported Qwen model, from a message (#12578) or an MCP tool result (#12579).
- **MiniMax** — Suggestions offer M3.1 Flash and M3 first (#11871).

### Web search and fetch

- **Ten new providers** for `[web_search] search_provider`: `aimlapi` ([f8e3f3d](https://github.com/zeroclaw-labs/zeroclaw/commit/f8e3f3dd11)), `codex` (uses a Codex subscription, #12844), `contextdev` (works without a key, #13528), `deepseek` (#12692), `duckduckgo-lite` (#13891), `exa` (#13608, closes #13558), `perplexity` (#13061, #13523), `searchapi` (#12938), `specstream` (#12994) and `tinyfish` (#13571). DuckDuckGo stays the default. Requests to Perplexity carry a header that names ZeroClaw. Keenable can receive the goal of a search along with the query (#13856, closes #13301).
- **Limit which addresses `web_fetch` may open.** `[web_fetch] provenance = "enforce"` accepts only links that came from outside the model, sites you named, and hosts in your `known_hosts_file`. `"record"` logs what would be refused. Off by default (#12882).
- **Choose the `web_fetch` user agent** with `[web_fetch] user_agent`. The model can't change it (#13846, closes #13844).

### Channels

- **Microsoft Teams** — Direct messages, group chats and team channels through an Azure bot. It needs a public HTTPS address (#11194). See the [setup guide](https://docs.zeroclaw.com/v0.9.2/en/channels/msteams.html).
- **Zulip** — Streams, topics and direct messages, with approvals by reaction. Requires Zulip 8.0 or later (#12230). Name the topics that belong to the agent and it answers there without a mention (#13535).
- **XMPP** — One-to-one text chats, with older-style OMEMO encryption on Linux (#11847).
- **Sendblue** — iMessage and SMS from any host. It polls by default, with webhooks as an option (#10768).
- **Telegram**
  - Open a bot to the public without giving strangers approval rights. `trusted_groups = ["*"]` admits every group and `trusted_dm_users` admits people in direct messages (#13255, closes #13253).
  - Voice replies are prepared while the text is still being written (#12276), and `send_transcript = true` sends back what the bot heard (#13106, closes #10932).
  - With `passive_group_context`, voice notes that don't mention the bot are kept as context, as text already was (#12201).
  - `register_commands = false` leaves the bot's command menu alone, for example when a large skill library exceeds Telegram's limit (#13787).
- **Telegram and Slack** can show the model's reasoning in draft messages with `stream_reasoning` (#11744, closes #11743).
- **Discord** — The built-in chat commands such as `/model` and `/new` appear in the slash command menu (#12771). Peer groups can say where messages to an outside person or bot should go (#12271).
- **Matrix** — `session_scope = "room_sender_thread"` gives each thread its own conversation (#12439, closes #8541). `owner_user_id` sends you a message when someone who isn't on the peer list writes to the bot (#12442).
- **Email** — `smtp_starttls = true` sends through servers that need STARTTLS, such as Office 365 (#11748, closes #11747), and `tls_ca_cert_path` trusts a private mail server's certificate (#11752, closes #11751).
- **WhatsApp Web** — Photos (#11259, closes #11255) and documents (#13563, #13736) are saved in the agent's workspace. Audio and video sent as files can be transcribed (#13563).
- **Nostr** — The bot can publish where it receives direct messages and sign in to relays that ask (#13552). It can also react privately when a message arrives (#11843).
- **Mattermost** can save inbound files for the agent (#13556). **DingTalk** shows Thinking and Done reactions (#13496). **WeChat** has an option for native text formatting (#13398). **Lark and Feishu** have configurable attachment limits (#13606).
- **All channels**
  - Choose the reaction emoji for working, done and failed (#11754, closes #11753).
  - `channels.tool_status_mode` sets how much tool progress appears in draft messages (#13674, #13718).
  - `approval_preview_chars` on a risk profile shows more of each argument in approval prompts, up to 500 characters (#13100, closes #12924).
  - `debounce_ms_by_alias` gives one inbox its own window to collect a photo and its caption (#13470).
  - Text sent with media arrives as its caption on WhatsApp and Telegram (#13121, closes #12214).
  - `message_progress_interval_secs` sends a short notice during long turns. Off by default (#11874, closes #11873).
- **Agents can send files to a known contact.** `send_via` accepts `attachments` when the contact's peer group sets `attachments_enabled = true` (#11997, closes #11996).

### ZeroCode, Dashboard and Web

- **ZeroCode**
  - A calmer layout with fewer frames and lists that use wide terminals (#13380).
  - Message times and response durations in the transcript (#11622, closes #11620).
  - Rename the open Chat session from the message box (#13615).
  - Choose from checkboxes where a setting takes a list of names (#11502). Raise the number of open conversations per pane from 8 to as many as 32 (#11731, closes #10665).
  - `file_write` shows what was removed and added (#11463).
- **Dashboard**
  - A guided editor for cron schedules (#10698, closes #10641).
  - Codex subscription limits in web chat (#12691, #13626) and in the Usage panel (#13693, #13741).
  - The chat usage view shows reasoning tokens, and how much of the input has a known cache count (#13822).
  - Voice controls for people who sign in through OIDC (#12459).
  - Store HTTP credentials tied to one HTTPS origin, for the HTTP request tool only (#12408, #12490).
  - A better fit on phones (#12207, #12206).
- **Gateway**
  - `[gateway] acp_webchat_cutover = true` moves dashboard chats to ACP, where a reply continues across a browser reload. Off by default. While it is off, the dashboard works as in v0.9.1. Turns written while it is on don't show after you switch back (#12654).
  - Chat clients can send `trim_context` to keep their own summary when old turns are dropped (#13090), and `consolidate_memory=false` to stay out of long-term memory (#13270, closes #13268).

### Sign-in and identity

- **Stay signed in on an enrolled device.** `[oidc.<alias>] device_refresh = true` lets the daemon hold an encrypted refresh grant, so ZeroCode renews its session without another browser sign-in. It needs `[secrets] encrypt = true` and is off by default (#13286, #13378, #13462, #13484).
- **Pair a device as a named person.** `zeroclaw gateway get-paircode --new --user <name>` gives the device that person's permissions instead of full operator access (#11286, closes #10573).
- **Pocket ID and similar providers** that leave the token type out of introspection answers now work (#13115).

### Runtime, Memory, Skills and Tools

- **Summaries instead of forgotten turns.** `context_compression.enabled = true` on a runtime profile asks the model to summarize the oldest turns when a conversation nears its limit. Off by default. It covers interactive CLI, ZeroCode and gateway sessions, not chat channels (#13123). It also runs before `max_history_messages` would drop old turns (#13652).
- **Reminders remember the conversation.** A `main` job scheduled from a chat runs with that chat's context, and the chat keeps what it said (#11441).
- **Cron** — Read past output with `zeroclaw cron runs` (#11935), spread out jobs that start together with `[scheduler] jitter_secs` (#13544), and turn off Slack link previews for one job (#13499).
- **`read_image`** lets an agent look at a picture it is allowed to read. The default profile runs it without asking (#13421).
- **Cheaper helpers.** `spawn_subagent` can run on one of your `[[model_routes]]` (#11577).
- **Search past conversations.** `sessions_search` lets an agent find a phrase across its own saved sessions, with the SQLite session store (#13804).
- **Session prompts** attach short instructions to one chat that survive long histories and restarts. Off by default, SQLite only (#10407). See the [guide](https://docs.zeroclaw.com/v0.9.2/en/agents/session-prompts.html).
- **Recover `SOUL.md` and `AGENTS.md`.** `zeroclaw identity-history --agent <alias>` can keep encrypted copies of earlier versions, then compare and restore them (#13538).
- **Memory**
  - MariaDB as an opt-in backend with keyword recall, in builds with the `memory-mariadb` feature (#12807, closes #4668).
  - MySQL 8 likewise, with `[storage.mysql.<alias>]` and the `memory-mysql` feature (#13762, closes #13761). A `mysql.<alias>` backend that reads `[storage.mariadb.<alias>]` keeps working with a warning.
  - `auto_recall = false` stops an agent from receiving memories at the start of each turn (#13318, closes #12891).
  - `keyword_recall_includes_global_rows` lets installs without embeddings find saved facts from any conversation (#13273).
  - `rerank_strategy = "external"` orders recalled memories with your own rerank server, and `inject_max_age_days` leaves out old ones (#13276).
  - The log records which memories each turn was given (#13276) and which ones it stored (#13271, closes #13269).
- **Shared SSH connections** for commands in one turn, on Linux, in builds with the `task-ssh-broker` feature (#11869, #12438).
- **MCP configuration bridge.** An operator can let one agent change chosen settings through the gateway (#12275).
- **Clearer refusals and recovery.** Shell policy refusals suggest a next step (#11983), and an interrupted reply says whether it is safe to repeat the request (#13584).
- **Throng** — The shell tool reports the verification evidence of Throng 0.6.0 runs ([0cbd7bc](https://github.com/zeroclaw-labs/zeroclaw/commit/0cbd7bc616), [b3a74ae](https://github.com/zeroclaw-labs/zeroclaw/commit/b3a74ae8ce)).

### Plugins

- **More than one registry.** `ZEROCLAW_PLUGIN_REGISTRY_URL` accepts a JSON array. A list replaces the default registry, and a name found in several needs `--registry <url>` (#12216).
- **Caller identity.** A plugin that opts in is told which agent is calling it (#13485).
- **The WIT interface files are the same as in v0.9.1.** The `.wasm` plugins you have keep working. Precompiled `.cwasm` files need a rebuild (#13635).

### Security

- **One place for file rules.** `[risk_profiles.<alias>.sandbox_policy]` sets what file tools and `git_operations` may read and write, with a built-in list of protected files (#7821). See [Breaking Changes](#breaking-changes). These rules do not confine programs that the shell tool starts.
- **Credentials stay out of logs and output**
  - Bot tokens, webhook URLs and proxy passwords are kept out of errors and logs (#13288, #13289, #13328).
  - Tool output is scrubbed of bearer headers, passwords in URLs and keyed query strings (#12553).
  - Voice Call and Gmail Push credentials are stored as secrets (#13329).
  - Shared executor events follow the tool I/O capture policy (#13002).
- **Approvals**
  - Prompts on Matrix (#12554) and Discord (#13559) show tool arguments as plain text, and cards accept only the actions they offered (#13482, closes #13427).
  - Tool descriptions no longer show the model an approval field it can't use (#12822).
- **Outside input** that could stop the daemon is refused or bounded (#13295), and splitting text in the middle of a multi-byte character no longer crashes it (#13296, #13297, #13298, #13299, #13300, #13223, #12174, closes #12173).
- **Sandboxes** — Landlock is reported as unavailable where the kernel doesn't enforce it (#13382). Sandboxed commands on macOS can read their toolchain settings but not the rest of your home folder (#12150, closes #12137). Firejail gets an input-device option that current versions accept (#13809, closes #11539). A Docker shell command that times out has its container removed (#12714).
- **Email** — Replies are built from Markdown only, and remote images need their host on `html_image_domains` (#11993, closes #11991). Subjects and reply IDs are cleaned (#12385).
- **Tools** — The Notion tool caps response size (#12386), browser delegation checks URLs in any letter case (#12383), Discord reactions check custom emoji (#12388) and Firejail refuses program names that start with a dash (#12387).
- **Permissions are checked again when a tool runs.** If you narrow an agent's access while it is working, supported built-in tools and delegated helpers follow the new limits (#13401).
- **Dependencies** — The bundled SQLite covers RUSTSEC-2026-0459 (#12322, closes #12320) with Matrix SDK 0.20.1, which also covers RUSTSEC-2026-0699 to -0704 (#13635). Wasmtime 48.0.12 covers RUSTSEC-2026-0691 to -0693 (#13635). The Linux desktop app's `zbus` 5.19.2 covers RUSTSEC-2026-0724, 0740 and 0741 (#13825). `anymap2` (RUSTSEC-2026-0319) is no longer a dependency. The certificate library `rcgen` moves to 0.14.12 (#13568) and the JPEG decoder to 0.5.17 (#13460).

### Performance

- The program is about 8 MB smaller than it would have been, because config types are read one way instead of several (#13836).
- Channel plugins get a message as soon as its HTTP request is answered, instead of up to half a second later (#13285, closes #13284).
- Codex requests keep prompt-cache affinity within a conversation (#11403) and a cron run (#13740). Notes about repeated tool calls (#13742) and activated tools (#12241, closes #11703) no longer change the system prompt. Chat channels put changing details after your message, so local servers can reuse more of their cache (#13670).
- `tool_search` ranks by the words that matter (#13715, closes #13673) and is 3 to 19 times as fast (#13724).
- Memory reranking no longer reloads system certificates on every call (#13725) or repeats similarity checks (#13440), and recall searches use a bounded number of words (#13717).

### Install, update and service

- **macOS** — The command-line archives are signed and notarized (#13408).
- **Docker Hub** — Release images are copied to `zeroclawlabs/zeroclaw`. GHCR stays the main registry (#13196).
- **Installer** — A failed prebuilt download stops with an explanation (#13409). Browser setup is offered only for builds that have the gateway (#13030), and previews check `--apps` names (#13609). On Windows, `setup.bat` no longer truncates or duplicates your `PATH` (#12148, closes #12121).
- **Service** — Each start leaves a line in `zeroclaw service logs` that says where the current log is (#13598, closes #10821). On Windows, helper programs stop when the daemon does (#11827, closes #8800). `zeroclaw service install --pass-env PATH,HOME` copies the variables you name into a systemd or launchd service. They are stored as plain text, so don't pass secrets (#13853).

### Documentation

- New pages for [scheduled jobs](https://docs.zeroclaw.com/v0.9.2/en/agents/scheduled-jobs.html) (#13143), session prompts, Microsoft Teams, Zulip, XMPP and the [stability tier of each crate](https://docs.zeroclaw.com/v0.9.2/en/maintainers/stability-tiers.html) (#13882, closes #13881).
- The comparison with OpenClaw and Hermes Agent is up to date (#13173), and now covers voice, hardware, sandboxes and built-in tools (#13639). Setup guides and generated CLI links are corrected (#12522).
- Guides cover embedding query prefixes (#12735), WhatsApp voice notes (#11056), what Keenable keeps (#13156), a Tsubasa provider recipe (#11674), output budgets for custom providers (#13857, closes #13788) and settings that have no effect (#13144). MCP examples cover Health Vietnam (#13527) and Magic Hour (#13688).

### For Rust library users and contributors

- **The agent loop, turn runner and tool registry move to `zeroclaw-kernel`** (#13464). Skills move to `zeroclaw-skills` (#13617). `zeroclaw-runtime` re-exports the moved modules. The A2A protocol has its own `zeroclaw-a2a` crate (#11712).
- **Groundwork that isn't active yet**
  - Goal Mode task records, settings and policy (#11878, #11879, #11880).
  - A password sign-in provider (#11264).
  - The desktop automation protocol (#13010).
  - A shared live voice session (#12913) and the session engine for a speech-to-speech channel (#10430).
  - A client for uploading files to Gemini (#13597).
- **Generation budgets.** A caller can cap provider requests across retries and failover with `GenerationAttemptBudget` (#12369). Memory consolidation uses it and checks the model's output before storing it (#12083).
- **Smaller seams.** Announcement delivery (#13243), CLI capabilities (#13242), provider wiring (#13334), cron tools (#13425), SOP (#13424) and skills (#13422) no longer depend on the core tool registry or build concrete providers themselves. Runtime defaults are defined once (#12824).

## Bug Fixes

| Area | Fix |
|---|---|
| Providers | `timeout_secs` is honoured by Kilo CLI (#13370), Bedrock (#13366), Azure OpenAI (#13365), GitHub Copilot (with `max_tokens`, #13225) and slow Codex streams (#13367). Ollama (#13545, closes #13207), llama.cpp, vLLM, SGLang, LM Studio and Osaurus (#13834, closes #13779) wait 600 seconds when it is unset. OpenRouter streams honour a value above 300, and the error names an idle stream (#13657) |
| Providers | Token counts are complete for OpenAI (#13710, #13711), Azure OpenAI (#13745), Bedrock (#13746), Gemini (#13749), Kimi (#13750), OpenRouter (#13840) and providers that report hidden reasoning (#11670, closes #11613) |
| Providers | OpenRouter streaming errors are shortened and cleaned like other errors (#13712) |
| Providers | Copilot tool calls are read from every part of a reply (#13743) |
| Providers | A rate limit on the last available provider is retried (#13625) |
| Providers | OpenAI reasoning models accept a configured `max_tokens` on Chat Completions (#13835), and Kimi Code accepts follow-ups after a streamed tool call (#13649, closes #5600) |
| Providers | Embedding requests to OpenRouter carry the same headers naming ZeroClaw as chat requests (#13860) |
| Providers | Gemini tool schemas drop conditional keywords its API rejects (#13624) |
| Providers | An unfinished image marker reaches Bedrock once (#13729, closes #13728) |
| Providers | `doctor` checks a provider at its configured address (#13363, closes #13361) |
| Speech | Piper works with its own HTTP server (#13532, closes #13472) |
| Speech | ElevenLabs errors name the invalid setting (#13751), and a self-hosted Whisper server receives the language hint (#13757) |
| Speech | Markdown and emoji are left out of spoken replies (#13636) |
| Runtime | Tool calls that follow a question to you wait for your answer (#13854, closes #13847) |
| Runtime | Commands and text that contain JSON reach the tool whole (#13850, #13858) |
| Runtime | A repeated tool call stops before it runs again (#11868, closes #11866) |
| Runtime | A tool call pasted into prose isn't shown as text (#10446), and the model is told it didn't run (#11299) |
| Runtime | The rest of a reply keeps streaming after a bracket that isn't a tool call (#13672) |
| Runtime | Tool arguments given one level too high are kept (#13463, closes #13458) |
| Runtime | Helper agents don't receive the caller's instructions (#12231) or a model switch they can't use (#13541, closes #13539) |
| Runtime | The agent can read the rest of a workspace file that was cut in its prompt (#11772) |
| Runtime | Stopped turns record the attempts already paid for (#12825, closes #12815), and usage events carry cost (#11535, closes #8539) |
| Runtime | An interrupted request is kept for recovery, and an agent can't stop its own service from a scoped command (#11213) |
| Runtime | The log shows reported context use and trimmed messages (#10597) |
| Runtime | A request larger than the model's context window is explained more clearly when no window is configured (#11910, #13828) |
| Runtime | Install suggestions stay out of scheduled runs (#13551) |
| Shell | Commands started by the agent see a custom config directory (#13428, closes #13259) |
| Shell | PowerShell commands may contain `@` in an argument (#12485, closes #12005), and quoted heredoc text is read as data (#13407) |
| Tools | Tools return an error for an argument of the wrong type instead of ignoring it: `git_forge` (#13684), Pushover (#13681), Jira (#13682), git stash (#13680), A2A and `llm_task` (#13701), Composio (#13700), `ask_user` and escalation (#13697), LinkedIn (#13696), knowledge (#13690), Microsoft 365 (#13689), `http_request` (#13679) and `content_search` (#13726) |
| Tools | `http_request` shows response header values again (#13704), and fetch limits count bytes (#13716) |
| Tools | Web pages in GBK, Shift_JIS and other encodings are readable (#13839), and DuckDuckGo results show `&` and quotes as typed (#13812) |
| Tools | `git_operations` reports renames and real file paths (#13806), including names with spaces (#13807), and keeps `\|` in commit subjects (#13805). `file_edit` says when line endings are the problem (#13837) |
| Tools | `sessions_history` finds dashboard chats (#13676), and `cron_add` accepts null optional fields (#13677) |
| Tools | `.env` values keep working with a comment after them (#13631) |
| Tools | The calculator reports overflow as an error (#13505), `image_info` reads WebP sizes (#13518), and snow forecasts are formatted (#13514) |
| Tools | Coding CLIs that can't run in the selected sandbox are left out (#13614, closes #9915), and a hanging `agent-browser` is reported as a timeout (#13600, closes #10757) |
| Tools | A message to a Discord user ID without a route explains what to configure (#12116) |
| Tools | Tools read an older or partly broken `config.toml` the way the daemon does (#13294) |
| Memory | Recalled memories stay out of sessions saved with `--session-state-file`. Files saved by earlier versions keep what they have (#13629) |
| Memory | Autosaved messages no longer overwrite each other (#12508, closes #12002), and a fact isn't filed as a preference (#13785) |
| Memory | Quiet chats kept in JSONL files stay out of the archive (#13796) |
| Memory | Snapshots keep lines that look like headings (#13811, closes #13309), `memory_export` compares times across UTC offsets (#13671), and reindexing sends only shared notes to the embedding service (#13780) |
| Memory | Listing covers all entries, not only the newest 1,000 (#13375). Markdown listing reads only the requested category (#13449) and the agent's own workspace (#13510) |
| Memory | `/new`, `memory clear` and consolidation leave other agents' entries alone (#13374, #13547, closes #13308, #13376, #13224) |
| Memory | `memory clear` refuses a key and a category together (#13628) |
| Memory | A cleared memory isn't restored by the next reindex (#13399, closes #13379), and a replaced one isn't overwritten in silence (#13310) |
| Memory | A failed Qdrant write keeps the old note (#13381, closes #13377) |
| Memory | Quotas hold when several writers run at once (#13307, #13423, closes #13412), allow edits at the limit (#13393) and count bytes (#13394) |
| Memory | Time comparisons work across UTC offsets (#12720, #12859, #13497, closes #13495, #13739) |
| Memory | Your own message no longer takes a recall slot (#13317, closes #13182), and `search_mode` works per query (#13708, closes #13612) |
| Memory | Live recall settings reach connected chats (#12036, closes #12022) |
| Memory | Session names with dots are found again after a restart (#13483, closes #13395) |
| Memory | UTF-16 daily logs can be read and extended (#13503, closes #13389) |
| Memory | Reindex reports what it did (#13442, #13512), a disabled store says so (#13437), and purges are reported accurately (#13438, #13439, #13516) |
| Memory | A changed embedding service doesn't leave old vectors behind (#13391), ties keep their order (#13630), and datasheet sections keep their headings (#13392) |
| Memory | Backend labels point to the right config sections (#13445) |
| Knowledge | Filters apply before the result limit (#13441) |
| Channels | Long replies are split to fit Nostr (#13543), WeCom (#13734) and WhatsApp Cloud (#13735) |
| Channels | A dropped or refused message is no longer reported as sent (#10600), also on DingTalk (#13737) |
| Channels | Text before a tool call arrives in multi-message mode (#13247, closes #12998), with its spacing intact (#12992) |
| Channels | Completed tool results survive a timed-out turn (#11911), and parallel helpers stop with it (#13325, closes #13324) |
| Channels | `/new` reads the workspace files again (#13705), and typing indicators stop after a reload (#13721, closes #9198) |
| Channels | Messages with pacing on keep the bot's identity and direct-message status (#13727, closes #13632) |
| Channels | A message added while a chat is being reloaded is kept (#13605, closes #12279) |
| Channels | The cost of deciding whether to reply is recorded (#12814, closes #8831, #10782) |
| Channels | The trimmed-history marker stays in step (#13145, closes #13119), and state files survive a reload (#13542, closes #13540) |
| Channels | One Telegram chat finishing no longer stops the typing indicator in another (#13922) |
| Channels | Telegram recovers from stalled requests (#13519, closes #11608), stops retrying hopeless transcriptions (#11601, closes #10863) and accepts `/command@bot` (#13752) |
| Channels | Matrix approvals appear in the thread (#12224), and the quoted original is removed from replies while quotes you write are kept (#13753, #13792, closes #13791) |
| Channels | Slack code blocks survive splitting (#13707), and `<`, `>` and `&` arrive as typed (#13755) |
| Channels | Email saves attached documents (#11746, closes #11745), notices mail that arrives while it is busy (#11763, closes #11761), marks handled mail as read (#11762, closes #11760) and reads time zones (#13709) |
| Channels | Nostr delivers messages sent while the bot was down (#13359) and ignores reactions (#11844) |
| Channels | iMessage ignores tapbacks (#13703), Reddit answers the right comment (#13702), and Bluesky replies stay in the thread (#13713) |
| Channels | WhatsApp Web explains why a voice note wasn't transcribed (#11765, closes #11764) |
| Channels | Lark accepts larger images sent as files (#13589) and attachments inside posts (#13675). DingTalk reads text sent with a picture (#13759) |
| Channels | WeChat keeps each login with its own account (#13384), and Forgejo pull request mentions are received (#13311, closes #13305) |
| Channels | Discord counts a reply that pings the bot as a mention (#13841), and Mattermost counts `@bot.` (#13826) |
| Channels | Telegram names the document a reply refers to (#13859), and WhatsApp Web can send a requested voice reply in a text chat (#13662) |
| Channels | Lark shows names in place of `@_user_1` (#13754) and keeps code blocks whole across cards (#13829). DingTalk reads voice messages (#13869) |
| Channels | X (Twitter) no longer answers old mentions after a restart (#13890) |
| Channels | Channel checks no longer post a test message to WeCom groups (#13661, closes #9665) |
| Channels | A final reply isn't sent again when `send_via` already delivered the same text to the same place, and a failed Telegram voice message is reported (#13659, closes #9718) |
| Channels | Attachment paths are checked before the file system is touched (#13215, closes #12126) |
| Cron | The scheduler keeps polling while jobs run (#12511, closes #12489) |
| Cron | Cron tools deliver to Nostr (#13720), and heartbeats to Feishu (#13820) |
| Cron | Reminders name the account they came from (#13504) and say whether they were delivered (#13520, closes #13493) |
| Cron | `HEARTBEAT_OK` on its own stays quiet (#13524, closes #13521), and a new store waits for another writer (#11905, closes #11904) |
| Sessions | A session no longer stays "running" after a lost write (#12979, closes #12619), and messages keep their original times (#11676, closes #11420) |
| Dashboard | Save all and Discard all update the open form (#12039, closes #12021, #12318, closes #12288) |
| Dashboard | Fast clicks and failed requests no longer mix up memory search (#13086), agents (#13228), SOP runs (#13230), workspace previews (#13085), skill drafts (#13087) or logs (#12959, closes #12958) |
| Dashboard | A refused steering message doesn't end the turn (#13507) |
| Dashboard | Dictation doesn't send a draft you're editing (#12634, closes #12632) |
| Dashboard | A generated title doesn't land on a reset chat (#13281, closes #13246), and empty chats stay out of the list (#13666, closes #13663) |
| Dashboard | The Sessions list updates when a chat turn ends (#13793), and new SOP steps get their own number (#13723, closes #13722) |
| Dashboard | Settings menus stay above the Save bar in WebKit browsers too (#13916, #13925) |
| Dashboard | Choosing a model or provider alias closes the menu and keeps focus in the field (#13949) |
| Dashboard | Tab closes the suggestions. Enter keeps what you typed unless you chose a suggestion with the arrow keys. Save applies the change (#13963) |
| Dashboard | Alias renaming, deletion previews and the SOP trigger tooltip now show readable text (#13951) |
| Dashboard | The reload banner names a command that exists when you're connected from another machine (#13936, closes #13898) |
| Dashboard | A suggested alias is always free (#13770) |
| Dashboard | Plugin settings open (#13003), and speech providers can be deleted (#13459) |
| Gateway | Start-up messages show `https` when the gateway serves TLS (#13362), and reload notices appear only for real changes (#13579) |
| ZeroCode | Code in bold or italic text is styled (#13570), and file links no longer redraw the screen constantly (#13489, closes #13486) |
| ZeroCode | The SOP tab appears only when the daemon supports it (#13640), and signing in again renews the device's stay-signed-in grant (#13821) |
| ZeroCode | Clicks no longer reach a session behind the quit or reload question (#13781) |
| RPC and ACP | A rejected video no longer blocks later messages (#13818) |
| RPC and ACP | A plan that can't be saved is reported (#11572, closes #11020) |
| RPC and ACP | Reconnecting while an agent is answering returns you to the same conversation instead of starting a second copy, and a conversation open in another dashboard tab says so and offers **Retry** (#13651) |
| Config | A save or a new pairing no longer drops settings that couldn't be read (#13292) |
| Config | New installs create `~/.zeroclaw` private to you, so hand edits apply live under a `0002` umask (#13921) |
| Config | `config set` checks a value before writing it (#10499), and user and permission edits reach the running daemon at once (#11313, closes #10876, #11323), on Windows too (#11805, closes #11325) |
| Config | Migration reads `[channels_config]` in version 2 files (#13212, closes #13152) |
| Config | `knowledge_bundles` warns that nothing uses it (#13220, closes #12035) |
| CLI | `models set` doesn't keep the old model's context window (#12764), and A2A peers can be edited (#12846, closes #12606) |
| CLI | Reports piped to `head` or `grep` end quietly (#13646), and a second daemon explains what is already running (#13656), in your language when a translation is available (#13908, closes #13896) |
| CLI | Regional locales such as `fr_FR` use the language's translation (#11774, closes #11773) |
| Quickstart | Only channels in your build are offered (#13691) |
| Quickstart | ZeroCode lets you name a channel, so a second Telegram bot can be added (#13650) |
| Quickstart | Required credentials are asked for (#12865, closes #12773), and a missing editor doesn't stop setup (#12890) |
| Migration | OpenClaw memory goes to a configured agent (#13183, closes #13172) |
| Migration | Old version 2 files keep an agent's model and key (#13815) and Feishu reminders (#13817) |
| SOP | Every step field is saved (#13293), proposals wait for other edits (#13436), and updates work for names in any script (#13443) |
| SOP | Channel votes count towards approval (#13782), and a rolled-back AMQP start stays cancelled after a restart (#13784) |
| SOP | `sop list` shows files that failed to load (#13601, closes #9786), and `sop validate` warns about unknown step keys (#12877, closes #9901) |
| SOP | A rolled-back start is forgotten (#12343, closes #11944), and a full manifest needs no separate description (#13444) |
| MCP | A failed remote connection is replaced (#12061, closes #10807), and notifications before a reply are skipped (#13450, closes #13426). A login that couldn't be removed is reported (#13783) |
| Plugins | A plugin channel keeps its running instance when a typing update is interrupted, instead of being configured again (#13939) |
| Plugins | If the plugin manager refuses a removal and cleanup fails, the error names the recovery entry left on disk (#13945) |
| Plugins | WebSocket connections try at most eight addresses in total (#13808, closes #11953) |
| Hardware | The Arduino sketch refuses invalid pin writes (#13773) and overlong commands (#13765). Reflash the board to get this |
| Skills | The built-in guide reads your settings first (#13260) |
| Logs | Events are no longer dropped when the queue is full (#13251, closes #13248) or at exit (#13252, closes #13249), and leftover temporary files are removed (#12796) |
| Metrics | OpenTelemetry metrics leave out per-call values (#13320, closes #13319), and the cost ledger tells a missing cache count from zero (#13758) |
| Windows | `git worktree add` reports success, and `guardrail_exceptions` accepts Windows paths (#13827) |
| Windows | Directory errors and platform regressions are fixed (#13490) |

## Breaking Changes

The config file still uses `schema_version = 4`, and there is nothing to convert by hand. Back up `config.toml` and the data directory before upgrading. The items most likely to affect you are in [Before you upgrade](#before-you-upgrade). If you use Matrix, also back up its store in `~/.zeroclaw/state/matrix`. Going back needs a separate step for the [certificate ledger](#downgrading-to-v091) and for Matrix.

### Removed and retired

- **The Lucid memory backend is retired** (#12521, closes #9644). `memory.backend = "lucid"` and `[agents.<alias>.memory] backend = "lucid"` are read as `sqlite`, and `[storage.lucid.<alias>]` is dropped, each with a warning. Your memories are already in the SQLite database. Only the extra results from the external `lucid` program stop.
  1. Run `zeroclaw config migrate` to write the change to disk. The next save does it otherwise.
  2. If you select Lucid through `ZEROCLAW_memory__backend` or `ZEROCLAW_agents__<alias>__memory__backend`, change the value to `sqlite`. Environment values are not rewritten, and the agent one stops startup.
  3. Replace `--memory lucid` with `--memory sqlite` in scripts.

### File and shell access

- **File tools can no longer write a built-in list of protected files** (#7821), in the workspace or anywhere else. The list covers:
  - shell and Git settings: `.bashrc`, `.bash_profile`, `.zshrc`, `.zprofile`, `.profile`, `.gitconfig`, `.gitmodules`, `.git/config` and `.git/hooks/`
  - project settings and secrets: `.env`, `.mcp.json`, `.claude/agents/`, `.vscode/` and `.idea/`
  - ZeroClaw's own files: `config.toml` (any file with this name, including `.cargo/config.toml`), `.secret_key`, `auth-profiles.json`, `IDENTITY.md`, `SOUL.md` and `shared/skills/`

  `git_operations` refuses an operation that would replace a protected file, such as a checkout that overwrites `.env`. **An agent that edits its own `SOUL.md` or `IDENTITY.md` stops being able to.**
  - The refusal doesn't mention the setting. To allow one file, list it: `guardrail_exceptions = ["SOUL.md"]` under `[risk_profiles.<alias>.sandbox_policy]`. The list can't be turned off as a whole.
- **`allowed_roots` now limits writes on profiles that aren't confined to the workspace** (#7821). With `workspace_only = false` or `level = "full"`, a non-empty `allowed_roots` allows writes only in the workspace, `/tmp` and the listed folders. Before, it only added folders. The first start warns and names the profile.
  - Add the folders the agent writes to. To lift the limit, remove `allowed_roots`.
- **`block_high_risk_commands` applies to allowlisted commands** (#11061, closes #11058). With the setting on, which is the default, a high-risk command such as `rm` is refused even when `allowed_commands` names it.
  - **On Windows this affects a default install.** PowerShell treats most command names as high risk, so 18 of the 27 commands allowed by default are blocked, including `python`, `node`, `grep`, `find` and `where`.
  - To run them, set `block_high_risk_commands = false` on that risk profile. The usual approval prompts still apply. Remove any `"*"` from `allowed_commands` first, because the two together also lift the shell syntax checks.
- **More folders are forbidden by default** (#12136, closes #12134, #12140, closes #12124, #12937, #7821). This matters for profiles that aren't confined to the workspace. A saved `forbidden_paths` list keeps its own entries, and Quickstart saves one, so add the new folders yourself if you want them closed.
  - Linux and macOS add `/mnt`, `/media`, `/run` and the zsh and bash startup files.
  - Windows adds every drive root, network shares, `%APPDATA%` and `%LOCALAPPDATA%`.
  - A workspace inside one of these folders still works. To open another one, add the narrowest folder you need to `allowed_roots`, which now also limits writes as described above. If the agent only reads there, use `allow_read` under `sandbox_policy` instead. To watch a whole WSL drive such as `/mnt/c` with the filesystem channel, set `allow_broad_roots = true`.
- **`cmd.exe` no longer runs scripts from the current folder by name** (#12314, closes #12118). On Windows, a bare command is refused while a script with the same name sits in the folder the shell starts in. A command written as a path needs an `allowed_commands` entry with that path, in PowerShell too.
  - Replace `allowed_commands = ["build.cmd"]` with `allowed_commands = [".\\scripts\\build.cmd"]` and run `.\scripts\build.cmd`. PowerShell still refuses `.bat` and `.cmd` files.
- **Agent shells skip zsh and bash startup files** (#12937, closes #12138). Aliases, functions and variables set in `.zshenv`, `BASH_ENV` or `ENV` are not available.
  - Set what a command needs in the command itself, or list variables that aren't secret in `shell_env_passthrough`.
- **`python3 -` and `node -` can't run a program from a quoted heredoc** (#13407). Save the program as a script and run that.
- **The Docker runtime refuses to start inside a host sandbox** (#12714), because it could not remove a timed-out command's container from there. `sandbox_backend = "auto"` can pick one.
  - With `runtime.kind = "docker"`, set `sandbox_backend = "docker"` on the risk profile.

### Approvals and tools

- **MCP servers started by ZeroClaw get a short list of environment variables** (#13326, closes #12143). They receive `PATH`, the home folder, locale and temporary folders, and nothing else from the daemon.
  - Add what a server needs to its `env` table. Common ones are API keys, `HTTPS_PROXY`, `NO_PROXY`, `SSL_CERT_FILE`, `NODE_EXTRA_CA_CERTS`, `DOCKER_HOST` and `XDG_RUNTIME_DIR`.
- **MCP requests don't follow redirects** (#12061). Point the server URL, and the message address an `sse` server announces, at the final location.
- **A channel's `excluded_tools` now works** (#11990, closes #11989). It was documented but had no effect. Such a channel also can't start work that outlives the turn, such as cron jobs. The list also applies to an agent that a plugin wakes from the channel (#13801).
  - Review these lists. `[channels] restricted_channels_allow_detached_work = true` allows that work without the channel's limits.
- **Auto-approved scheduling tools no longer approve the command inside** (#13262, closes #13250). With `cron_add` or `cron_run` in `auto_approve`, a medium-risk command still needs approval. Answer Yes or Always when asked.
- **Helpers refuse tools their caller lists in `always_ask`** (#12409, closes #11138). This covers bounded delegation. Remove the tool from the caller's list, or use independent delegation.

### Models, memory and cost

- **`[cost.enforcement] mode` takes effect** (#12500, closes #12477). Until now every exceeded limit stopped the turn. `mode = "warn"` now lets calls continue past `daily_limit_usd` and `monthly_limit_usd`.
  - **Releases before v0.8.0 wrote `mode = "warn"` into `config.toml` on their own.** To keep stopping at your limits, delete the line or set `mode = "block"`, which is the default. `route_down` still stops the turn, because switching models isn't built yet.
- **Unknown memory backends stop with an error** (#11209, closes #11208). A typo in `memory.backend` used to store memories in Markdown files.
  - Check with `zeroclaw config get memory.backend`. If a typo sent your notes to Markdown, set it to `markdown` to keep using them.
- **OpenAI speech needs a `model`** (#13546, closes #13132). ZeroClaw no longer assumes `tts-1`, which OpenAI retires on 2027-01-06.
  - Set `providers.tts.openai.<alias>.model`. For another server that speaks this API, use its model name. `zeroclaw doctor` names aliases that lack one.
- **`piper` speaks Piper's own HTTP API** (#13532). The default address is `http://127.0.0.1:5000/synthesize`. An OpenAI-style wrapper such as openedai-speech has to move to the `openai` family:

  ```toml
  [providers.tts.openai.<alias>]
  uri = "http://127.0.0.1:8000/v1/audio/speech" # your wrapper's full speech URL
  model = "tts-1"                               # the model name your wrapper serves
  api_key = "..."                               # required, even if the wrapper ignores it
  response_format = "wav"                       # if the wrapper needs WAV
  ```

  - Then change `tts_provider` from `piper.<alias>` to `openai.<alias>` on the agents that use it.
- **Anthropic replies cut off at the limit end with an error** (#9447). A one-shot CLI command exits with a non-zero status. Raise `max_tokens`. When it is unset, the limit for Anthropic's own API is now 32,000 tokens (#12832), so long replies can cost more.
- **`context_compression.enabled = true` starts working** (#13123). It had no effect before. It now makes one extra model call for each summary. Set it to `false` to keep plain trimming.
- **A profile with `native_thinking = true` sets OpenAI's reasoning effort** (#12059, #13125). Cost and speed can change, and direct agent and RPC turns skip the response cache. Set `native_thinking = false` to keep the global setting.
- **The repeated-pattern check waits longer** (#11778). It warns after eight alternating cycles, not four. Set `pacing.loop_detection_ping_pong_min_cycles = 4` for the old value.

### Plugins

- **Precompiled `.cwasm` plugins must be rebuilt for Wasmtime 48.0.12** (#13635). This affects runtime-only builds. `.wasm` files and the standard builds that compile them are unchanged.

### Channels and sessions

- **Email in active mode marks handled mail as read** (#11762) and ignores automatic mail, newsletters and mailing lists, even from allowed senders (#11750, closes #11749).
- **Enabled Lark, QQ, DingTalk and WeCom channels need their credentials** (#12865). Config validation fails if one is missing. Fill in the fields it names or set `enabled = false`.
- **Draft messages show "Thinking" in place of the tool count** (#13674). For the old line, set `tool_status_mode = "detailed"` under `[channels]`.
- **Chat sessions belong to one agent, and need the SQLite session store** (#10412). JSONL stores are refused for RPC and dashboard chat.
  - If you set `session_backend = "jsonl"` under `[channels]`, change it to `"sqlite"`, the default. Your history is imported.
  - If an old chat is refused because nobody owns it, run `zeroclaw migrate session-ownership --list`, then `zeroclaw migrate session-ownership --claim <key> --agent-alias <alias>`.
  - WebSocket clients choose the session ID in the query string. IDs may contain only letters, digits, `_` and `-`. A saved chat whose ID has other characters stays on disk but can't be reopened.

### Commands, installer and API clients

- **`install.sh` stops when a prebuilt download fails** (#13409). It no longer compiles from source instead. Pass `--source` to compile, for example `bash -s -- --source` in a pipe.
- **`zeroclaw memory clear`** refuses `--key` together with `--category` (#13628), and refuses a `--key` that several agents share (#13547).
- **`zeroclaw migrate openclaw` needs `--agent <alias>`** when several agents are configured (#13183).
- **`zeroclaw config set` refuses a value that fails validation** (#10499). To change settings that depend on each other, use `zeroclaw config patch`.
- **Voice Call `auth_token` and Gmail Push `webhook_secret` can't be read back** (#13329). Scripts that set them need `--no-interactive`. Set each one again to encrypt it.
- **SOP saves are refused when `SOP.md` can't hold a value** (#13293), such as a line break in a step title. The error names the step.
- **ACP clients** — `file_write` no longer sends a creation diff or `rawInput.newText`. Read `rawInput.path` and `rawInput.content` (#11463).
- **RPC clients** — `memory/store` returns an error when the agent's memory is off (#13437), and the `lucid` memory kind is gone (#12521).
- **Metrics and logs** — OpenTelemetry LLM metrics drop `zeroclaw.turn_id` and `duration_s` (#13320). Executor events may leave out `input`, `output` and `error` (#13002).
- **MCP login logs** — `newer_kept` becomes `different_kept` or `declined`, and `failed` is new (#13783). Update log filters.
- **Delegated config writers** need a grant on `web_search.codex_auth_profile` to replace the whole `web_search` section (#12844).

### Downgrading to v0.9.1

`config.toml` needs no change. v0.9.1 reads a config saved by v0.9.2 and ignores the settings it doesn't know. **It doesn't enforce them either, including `sandbox_policy`.** Point agents back to a provider that v0.9.1 has.

1. Stop the daemon and back up `config.toml` and the data directory.
2. **If you use `[wss]`, for example for ZeroCode from another machine,** take the certificate ledger back. v0.9.2 moves `<data_dir>/tls/ledger.db` from version 4 to 5 on first use (#13286). It keeps every certificate and discards stored device refresh grants. v0.9.1 starts, but refuses secure connections and the certificate commands until you run this, with your data directory in place of `<data_dir>`:

   ```sh
   db="<data_dir>/tls/ledger.db"
   # Only a version 5 ledger is changed. All three steps happen together or not at all.
   if [ "$(sqlite3 -readonly "$db" 'PRAGMA user_version;')" = 5 ]; then
     sqlite3 -bail "$db" "BEGIN IMMEDIATE; DROP TABLE refresh_grants; DROP TABLE refresh_provider_bindings; PRAGMA user_version = 2; COMMIT;"
   else
     echo "Not a version 5 ledger; nothing changed."
   fi
   ```

   Certificates and revocations are kept. People sign in again when their access token expires.
3. **If you use Matrix,** restore the store you backed up before the upgrade. Matrix SDK 0.20 may leave a store that v0.9.1 can't read (#12322). See [Store backup and SDK upgrades](https://docs.zeroclaw.com/v0.9.2/en/channels/matrix.html#store-backup-and-sdk-upgrades).
4. Install v0.9.1 with `zeroclaw update --version 0.9.1 --force`, then start the daemon.

### Rust library users

- **`ChatRequest` has a `thinking_level` field, and `ThinkingParams` has `native_level`** (#12059). Set `thinking_level` to `None` for unrelated requests, or use `..` when matching. For `default_budget_tokens()`, import `zeroclaw_config::scattered_types::ThinkingLevelBudget`.
- **A2A types move** (#11712). Replace `zeroclaw_api::a2a_wire` with `zeroclaw_a2a::wire`. `A2aHttpClient::new` takes a peer source, a timeout and a route cache.
- **Public structs gain fields.** Update literals of `SendMessage` (#11997, #13499, #13496), `ChannelMessage` (#13496), `AgentMemoryConfig` (#13318), `PacingConfig` (#11778), `TaskRecord` (#11878), `CronJobPatch` and `AgentRunOverrides` (#11441), and of `Config`, `ChannelsConfig` and `RiskProfileConfig` (#10407, #11879). `SendMessage::inline_attachments: true` keeps the earlier behavior.
- **Register a provider factory before using the runtime** (#13334). `RuntimeCapabilities::config_backed` and the older `agent::run` adapters panic without one.
- **Smaller type changes** — `MemoryPreamble` needs a `placement` (#13670), `WebFetchConfig` gains `user_agent` (#13846), and `WebSearchProvider` gains a variant (#13891). Quickstart helpers take a function that says which channels are available (#13691). Scoped broadcast hooks now all receive events (#13648).
- **Use the `DelegateTool` that the tool registry builds** (#13401). One built separately with a running config is refused with "missing policy scope".
- **Unused functions are gone:** `DelegateTool::with_originator_chain` (#13411), `SessionStore::insert_for_prompt` (#13364), `SessionStore::history_slice_from` (#13479) and `load_skills_with_open_skills_settings` (#13360). Use `insert_for_prompt_authorized` for the second.
- **SOP handles are opaque** (#13424). Pass `.map(Into::into)` to `all_tools_with_runtime*` and `Agent::from_*`. `StreamError` gains `AnthropicIncomplete` (#9447).
- **Lucid types are gone** (#12521), including `LucidStorageConfig` and `MemoryBackendKind::Lucid`.

## Known issues

**About this release**
- **ZeroClaw is not on Google's list of apps for the personal Google AI Ultra pilot** (#13581). `oauth_mode = "per_user_quota"` depends on Google's rules for that pilot.
- **Signing in to an MCP server needs a terminal on the machine that runs ZeroClaw** (#12449). There is no way yet to sign in from the dashboard or a container.
- **`route_down` doesn't switch models at a spending limit** (#12626). It stops the turn. `warn` writes to the log but shows nothing in the chat (#12628).
- **One-time codes for `gated_actions` and the emergency stop's tool and domain freezes don't apply to tool calls yet, and there is no `forbidden_commands` setting** (#13331). Use the risk profile's approvals and `allowed_commands`.
- **Upgraded installs: hand edits to `config.toml` don't apply live while its folder is group-writable** (#13356). Earlier versions created `~/.zeroclaw` that way on systems with a `0002` umask. New installs get a private folder (#13921), but ZeroClaw doesn't change the mode of an existing one. The log names the folder and the command: run `chmod 700 ~/.zeroclaw` and restart, or reload the daemon after an edit.
- **The speech-to-speech channel and Goal Mode have settings but don't run yet** (#10430, #11879).
- **XMPP encryption is the older OMEMO version and works on Linux only.** Its keys are stored in a private file that isn't encrypted (#11847).

**Open reports**
- **`custom` entries give up after 120 seconds** when `timeout_secs` is unset. Set it for slow local models.
- **The Firejail sandbox can refuse to start** (#11538). Commands in it fail with an invalid directory error.
- **The Linux AppImage may not start on Wayland** (#13591).
- **The dashboard's tool permissions list can be out of date after a daemon reload** (#13698). A new browser tab shows the current list.
- **Messages added to a chat by another writer can be lost** when the running turn rewrites the transcript (#13620).

**Sign-in and accounts**
- **The documented dashboard sign-in tests used v0.9.0 pre-release builds.** Okta and Microsoft Entra ID have configuration options but are outside the tested set. See [Identity providers](https://docs.zeroclaw.com/v0.9.2/en/security/identity-providers.html).
- **No per-provider certificate authority yet.** An issuer's certificate must chain to a CA the daemon already trusts.
- **A provider outage when a session is verified again signs dashboard users out** (#12096).
- **The CLI's gateway admin commands don't work when the gateway serves TLS itself** (#12091).
- **A scoped account's dashboard chat ends with its connection.** The transcript is kept, but the dashboard can't reopen it.

**ZeroCode** (carried from v0.9.0)
- **Signing in to a second daemon with `zerocode login` cuts the first daemon's manual connection off from its credentials.** Re-run `zerocode login` for the first daemon, or set `[connection.wss].uri` back by hand.
- **The connection editor can show and edit the wrong TLS settings when the URL lacks its trailing slash.** Type the URL with its trailing slash, or re-run `zerocode login`.

**Desktop**
- **Plugins aren't confirmed to run in the notarized macOS desktop app** (#11829).

**Dependencies**
- **Dashboard development** — The npm audit still flags `postcss-selector-parser` 6.0.10 through the Tailwind typography plugin used to build CSS, and `js-yaml`, which only development tools use (#12548).
- **Accepted advisories** include RUSTSEC-2026-0594 for `cookie` 0.16.2 in optional browser automation (#12693) and the maintenance advisories for `chrono` and `chrono-tz` (RUSTSEC-2026-0543 and RUSTSEC-2026-0555).

**Plugins** (carried from v0.8.7)
- **Only HTTP refusals write a `plugin_egress_denied` record.** The host does not log refused WebSocket or socket connections this way (#11304).
- **A plugin channel that never reaches its service can stay quiet** at the default log level, with its `/health` component left at `starting`.
- **Package lock files created before v0.8.7 keep their mode** (#11360).
- **A reinstalled package can meet configuration it refuses, and installing over an installed package is refused** (#10162).
- **Registry packages have no versioned WIT compatibility check yet.**

**Channels** (carried from v0.8.7)
- **Slack doesn't show "is thinking…" in ordinary channel threads** (#11416).

## Binary size

These are local `x86_64-unknown-linux-gnu` builds of v0.9.1 and the v0.9.2 source before the version bump (`8933b91e61`), using Rust 1.100.1. Sizes are in bytes. Published archives use target-specific build flags and may differ.

The report omits deltas because it could not verify the enabled Cargo features for every compiled dependency. The standard distribution has the same feature list in both releases.

```text
before  3dfe4a2932fc  clean
after   8933b91e610c  clean
profile                      before         after        delta   delta %  binary
agent-runtime              43310584      42190840            -         -  not comparable: comparison_inputs missing Cargo enabled-feature evidence -> missing Cargo enabled-feature evidence
foundation                 18512344      15945384            -         -  not comparable: comparison_inputs missing Cargo enabled-feature evidence -> missing Cargo enabled-feature evidence
root-default               52721784      52548728            -         -  not comparable: comparison_inputs missing Cargo enabled-feature evidence -> missing Cargo enabled-feature evidence
standard-distribution      81850152      82429320            -         -  not comparable: comparison_inputs missing Cargo enabled-feature evidence -> missing Cargo enabled-feature evidence
```

## Contributors

- @8000cabbage
- @Aarlington
- @AbderrhmanAbdellatif
- @abhijeet117
- @abhinavmathur-atlan
- @abunet
- @afonsojramos
- @al-global-tech
- @AlexanderShirokih
- @Alix-007
- @alucryd
- @ameencaslam
- @andrewmadson-pplx
- @anubisrouter
- @arturict
- @atbe
- @atheerium
- @atmorouterdev
- @atorenherrinton
- @Audacity88
- @b84330808
- @bynguts
- @CastelloBrancoTecnologia
- @chbgdn
- @ChesterFishmansWork
- @chuenchen309
- @CjS77
- @cloudswave
- @CodePlato3721
- @ConYel
- @cqkking
- @cyrinux
- @danperks
- @deepa-wagent
- @devinhuang2001
- @Felixkw12
- @Franklin-Qi
- @Fryuni
- @fuadsn
- @gabsferreira
- @GaijinSystems
- @ggettert
- @guglielmo-io
- @henrikdukefoss
- @hermeticvm
- @hmziqrs
- @hotairbag
- @IftekharUddin
- @Internet-viewer
- @jamg26
- @JaredStivala
- @jasen215
- @jeremynsl
- @joalvaradon
- @JordanTheJet
- @jperla
- @jstar0
- @jxxralf
- @KeithZhai
- @KimGLee
- @kingstar001
- @kkkhs
- @kmsquire
- @knowhycodata
- @kolinabir
- @kstanghere
- @ktwu1997
- @KunalSiyag
- @LaurensBosscher
- @Leon-SK668
- @like-a-freedom
- @Lil-Clanky
- @linhongyu510
- @Lookoff-AIMLAPI
- @lumpen-mya
- @magnus919
- @manelsen
- @Matoo125
- @Mattbusel
- @MENGUEDAVIS
- @meriororen
- @metalmon
- @Mnilax
- @mov-xound-glitch
- @Nicfox77
- @nickludlam
- @NiuBlibing
- @octo-patch
- @Parikalp-Bhardwaj
- @paul356
- @pederbe
- @pgqihere
- @philchacko
- @pluginmd
- @PSA-Team-source
- @qirh
- @quangnguyenn98
- @rarean
- @REL-mame
- @RO-mix
- @robpalumbowow
- @RonaldPaguay
- @runshouse
- @RustLangLatam
- @sanketpatel32
- @shakeebshams
- @shaojunying
- @skuti-is
- @Specstreamai
- @stanGSA
- @surferttt
- @tammyztian
- @theonlyhennygod
- @tidux
- @tmielika
- @tunglambk
- @ump45nose
- @vadelma-agent
- @VladimirLewisII
- @vrurg
- @vyahhi
- @w33ble
- @wadeling
- @weare-linkrra
- @wenhaozhao
- @winsphinx
- @wray-lee
- @wromansky
- @xuexiaowengh
- @yakumo-hx
- @yanchenko
- @zhek
- @ztripez

## Full Changelog

https://github.com/zeroclaw-labs/zeroclaw/compare/v0.9.1...v0.9.2
