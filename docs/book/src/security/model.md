# The security model

ZeroClaw's security model gates what the agent is allowed to do at runtime. There are six layers. From outer to inner:

## Channel pairing and access control

Before a message from a channel reaches the agent, the channel's pairing and allow-list are checked. `allowed_users`, `allowed_chats`, IP allowlists for webhooks, all enforced at the channel adapter, before the runtime sees the event.

Docs: each channel's page under [Channels](../channels/overview.md).

## Autonomy level

The coarse-grained knob. Three settings:

- **ReadOnly**: the agent can observe (read files, query memory, fetch URLs it's allowed to fetch) but cannot write or execute commands.
- **Supervised** (default): low-risk ops run; medium-risk ask the operator; high-risk block.
- **Full**: uncovered tools skip approval gates; `always_ask` still prompts or fails closed. `workspace_only` is implicitly disabled. `forbidden_paths`, `forbidden_commands`, and the OS sandbox still enforce.

Docs: [Autonomy levels](./autonomy.md).

## Workspace boundary and path rules

The agent operates within a configured workspace directory. `file_read`, `file_write`, `shell` (for commands that touch the filesystem), and MCP tool/resource/prompt calls (`McpToolWrapper`, `mcp_resources`, `mcp_prompts`) refuse paths outside it unless `workspace_only = false`, as well as `forbidden_paths` entries regardless of `workspace_only`. For `stdio` MCP servers, relative path arguments are resolved against the server's configured `working_dir` (or ZeroClaw's process working directory when `working_dir` is unset, typically the user's home directory under a Linux systemd service, `/` or the Homebrew var directory under macOS launchd, and `/zeroclaw-data` in Docker), not blindly assumed to be relative to `workspace_dir`. Under `[[mcp.servers]]`, set `working_dir` (absolute path) to the agent workspace for filesystem servers so relative reads land in the workspace, and set `enforce_path_policy = false` for non-filesystem servers or stdio servers whose `path` arguments are not local paths (such as REST, browser, database, remote-shell, or GitHub API integrations).

**Per-session sandbox roots (ACP and gateway WebSocket):** When a session is opened via ACP (`session/new` with a `cwd` parameter) or via the gateway WebSocket (connect-time `cwd` parameter), that path becomes the `SecurityPolicy` workspace boundary for all file and shell tools for the lifetime of the session. The daemon's global `workspace_dir` remains the data directory for memory, identity, cron, and other persistent state. The model is: `session cwd` = project boundary the agent can touch; `workspace_dir` = where ZeroClaw stores its own files. Note: the agent's system prompt currently reflects the daemon's `workspace_dir` rather than the session `cwd`; enforcement is correct but the model's self-reported location may differ.

**Important:** the `cwd` parameter changes which directory on the **ZeroClaw host** the agent is sandboxed to, it does not affect which machine tools run on. Tool use (shell commands, file reads/writes) always executes on the machine running ZeroClaw. If you connect to a remote ZeroClaw instance over the gateway WebSocket, tool calls operate on the remote machine's filesystem, not on your local machine. For localhost-only deployments this distinction does not matter, but remote setups should account for it.

Beyond the workspace, `forbidden_paths` has platform-specific defaults:

- Unix system roots: `/etc`, `/root`, `/home`, `/usr`, `/bin`, `/sbin`,
  `/lib`, `/opt`, `/boot`, `/dev`, `/proc`, `/sys`, `/var`, and `/tmp`.
- Unix user credential paths: `~/.ssh`, `~/.gnupg`, `~/.aws`, `~/.config`,
  `~/.netrc`, `~/.git-credentials`, `~/.npmrc`, `~/.docker`, `~/.kube`,
  `~/.cargo/credentials.toml`, `~/.cargo/credentials`, `~/.pypirc`, `~/.gem`,
  `~/.terraform.d`, `~/.azure`, `~/.zsh_history`, and `~/.bash_history`.
- Unix macOS user-state roots: `~/Library/Keychains`, `~/Library/Cookies`,
  `~/Library/Application Support`, `~/Library/Group Containers`,
  `~/Library/Containers`, `~/Library/Messages`, `~/Library/Safari`,
  `~/Library/Mail`, and `~/Library/LaunchAgents`.
- Windows: the defaults resolve `SYSTEMROOT` / `ProgramFiles` / `ProgramData`
  from the environment (with English `C:\…` fallbacks) and forbid both profile
  data roots as a whole: `%APPDATA%` and `%LOCALAPPDATA%`. Inside them the named
  secret trees are also listed on their own (`%APPDATA%\gnupg`,
  `%APPDATA%\GitHub CLI`, the DPAPI and Credential Manager trees, and
  Chromium/Edge `User Data` under `%LOCALAPPDATA%`), while the Unix spellings
  `~/.ssh`, `~/.aws`, `~/.gnupg` and `~/.config` stay forbidden because they can
  still hold credentials under the Windows user profile (WSL or Git Bash
  layouts, relocated tools). Because the roots themselves are denied, a
  `workspace_dir` of `~` cannot read AppData, and a workspace pointed at the
  AppData root is denied by the equal-depth tie. Forbidding `%LOCALAPPDATA%` as
  a whole also covers the default `%TEMP%` (`%LOCALAPPDATA%\Temp`) and per-user
  installs under `%LOCALAPPDATA%\Programs` while `workspace_only = false`;
  point the workspace and tools at another directory, or narrow those entries in
  `security.forbidden_paths`, if an agent has to use either tree.

Absolute allow and forbidden entries use component-prefix specificity: the
most specific matching entry wins, with forbidden winning an equal-depth tie.
This lets a nested forbidden subtree block part of the workspace or an allowed
root without making broad defaults such as `/home` override a narrower
operator-configured allow. A narrower `allowed_roots` entry remains the
operator opt-in for a permitted subtree, while an equal-or-more-specific
forbidden entry still denies it.

## Shell command policy

For shell invocations:

- `allowed_commands`: if non-empty, shell only runs commands whose basename is in this list. Under the Windows shells a bare name never matches an executable written as a path, and `cmd.exe` refuses a bare name that a file in its working directory would run instead; see [Sandboxing](./sandboxing.md#shell-binary)
- `forbidden_commands`: explicit denylist (`rm -rf /`, `shutdown`, kernel operations)
- `validate_command_execution`: a pattern-matching pass that looks for dangerous flags, pipelines, and argument shapes

The validator runs *before* the command hits the shell. A blocked command surfaces as a tool error the model sees and can react to.

## OS-level sandbox

When a sandbox backend is available, tool invocations run inside it. `sandbox_backend = "auto"` resolves one when the sandbox is created:

| Platform | Auto-detected order |
|---|---|
| Linux | Landlock (only when compiled with `sandbox-landlock`) → Firejail |
| macOS | Bubblewrap (only when compiled with `sandbox-bubblewrap`) → Seatbelt (`sandbox-exec`) |
| Windows | No OS-level backend |

Docker comes after the platform list and only when the runtime kind is neither `native` nor `docker`, so the native runtime never falls back to it. When no backend is available, the native runtime uses application-layer security only (`none`), while the Docker runtime keeps its container boundary (`docker-runtime`).

The sandbox confines filesystem access to the workspace and removes access to the parent process's secrets. Network handling varies by backend; see [Sandboxing](./sandboxing.md#network).

Docs: [Sandboxing](./sandboxing.md).

## Tool receipts

Tool receipts provide HMAC evidence that a successful tool call and its result passed through the runtime. When receipts are enabled, successful tool outputs receive an HMAC-SHA256 receipt over the call and result, and the receipt is fed back into the conversation with the tool result.

Receipts help catch fabricated tool claims. They are not a chained or durable audit log today: receipt keys are ephemeral, receipts are not cross-signed with the conversation hash, and persistent receipt storage is still future work.

Docs: [Tool receipts](./tool-receipts.md).

## Additional gates

Beyond the six layers:

- **OTP gating**: `[security.otp] gated_actions = ["shell", "browser", "file_write"]` requires a one-time code before each listed action. Useful for remote-access scenarios.
- **Emergency stop**: with `security.estop.enabled = true` the daemon owns the emergency-stop state, and `zeroclaw estop` (engage, `status`, `resume`) talks to that running daemon over the local RPC socket. With no daemon reachable the command fails and changes nothing.
  - **What it refuses.** While a stop is engaged the daemon refuses new tool calls. `kill-all` refuses every tool call, scheduled shell job, scheduled agent job, heartbeat tick, plugin wake turn, SOP capability step and SOP agent step that runs outside a turn; a SOP agent step driven inside a turn is part of that turn, and its tool calls are refused; `--level tool-freeze --tool <name>` refuses the named tools, including when they are reached through a pipeline or a skill alias. A tool name may only use letters, digits, `_` and `-`, so a tool named with other characters (a gateway node tool is `node:<id>:<capability>`) cannot be frozen by name; `kill-all` covers it. Freezing `shell` also refuses scheduled shell jobs, but not SOP capability steps. A scheduled agent job is refused only under `kill-all`; a tool freeze leaves it running, with the frozen tools refused one by one. A refused scheduled shell or agent job is deferred, not run and not recorded when the stop refuses an attempt, the first or a retry after a backoff: a one-shot job stays enabled and a recurring job keeps its schedule, so both run again from their first attempt once the stop is lifted. An attempt that already ran and failed before the refusal is not recorded as a finished run; a manual trigger still reports that attempt's output and that the retry was not attempted. A manual `cron/trigger` is one explicit request and reports the refusal to the operator, recording it in the run history. A SOP capability step or SOP agent step the stop refuses is not deferred: it is recorded as a failed step with the refusal as its output and goes through the SOP's own failure handling like any failed step, so it does not wait for the stop to be lifted. A `forge.comment` step the stop refuses leaves no attempt marker, because the stop is asked once, immediately before the marker is written; a step that was admitted always has one, and a replay of an attempt that was never confirmed is still refused. A heartbeat tick the stop refuses is deferred: it makes no model call, starts no MCP server and records no run, and the next tick asks again. Under `kill-all`, a plugin's `dispatch.wake` call is answered `unavailable` before it is accepted, and a woken turn that begins while `kill-all` is engaged is refused, such as a follow-up queued behind a running woken turn for the same plugin instance and agent (wakes queued meanwhile are merged, and only the latest is kept): the refused turn makes no model call, its task record is settled as failed with the refusal, and it does not run again once the stop is lifted. A tool freeze refuses neither. A message sent with `send_message_to_peer`, or a background or parallel delegation, starts its turn only from that `send_message_to_peer` or `delegate` tool call, which the stop refuses like any tool call (under `kill-all`, or a freeze of that tool); such a turn is not queued or replayed, and a turn already started is not interrupted. A turn that answers a person (a channel, gateway or interactive turn) is not deferred: it still makes its model call, and its tool calls are refused; only creating a session that would keep stdio MCP servers is refused, as described below. The stop is asked when an attempt or step begins, not continuously: work already started (a running shell command, a model turn, a send in flight) is not interrupted, and a stop engaged in the instants between that question and the first effect is not seen.
  - **External coding agents.** `kill-all` also refuses to start the model providers that run an external coding agent (the ACP providers `grok_cli` and `antigravity_cli`, and `kilocli`), and answers an allow-once permission request from a running ACP agent with a refusal. A tool freeze does not reach them, because their tools are not ZeroClaw tools. A credential helper that a provider runs to authenticate, such as Bedrock's `credential_process`, is not gated. `kill-all` also refuses to start a stdio MCP server, at first start and at every restart, so a server that is not already running stays down. A restart the stop refuses, for example to recover a request whose outcome was lost, normally leaves the old process in place (a stop engaged while the old process is being stopped leaves the server down instead), and is tried again by the next call to that server, so the server comes back once the stop is lifted; the calls to a server that is already running are tool calls and are refused like any other. A session that lives across turns is different: it connects its granted servers once, when it is built, and keeps them. While `kill-all` is engaged, building one is refused when the agent grants a stdio MCP server: creating a Chat session over RPC (`session/new`), opening a gateway WebSocket, and creating or restoring an ACP session (`session/new`, `session/load`, `session/resume`), and restoring a saved Chat session that is no longer live through `session/new`. The refusal names the agent, not its servers, and carries the stop's reason; it reaches the client as the generic internal-error code of that protocol (`AGENT_INIT_FAILED` and a 1011 close on the WebSocket), so a client cannot tell it from another failure by the code, and the same request succeeds once the stop is lifted. A session that is already live keeps its tools. A server over HTTP or SSE starts no process and is not refused, and neither is a session that connects no MCP. A turn that builds its agent for one request, such as a streamed gateway turn, is not refused, because the next request connects again. Two long-lived assemblies are not covered: the channel listeners connect their servers once, when they start, and a listener started while `kill-all` is engaged runs without those tools until it restarts, and the gateway's `/api/tools` listing is built once at start-up the same way. A stop engaged between the check and the connection is not seen, as with any other first effect.
  - **What it does not do.** It does **not** interrupt a call that is already running, and `network-kill` and `domain-block` are not enforced (the command refuses to engage them). To halt a running call now, stop the ZeroClaw process itself.
  - **Commands that refuse to start.** Commands that run tools in their own process instead of the daemon (`zeroclaw agent`, `zeroclaw acp`, `zeroclaw gateway` / `gateway start` / `gateway restart`, `zeroclaw channel start`, `zeroclaw eval run`, `zeroclaw skills test`) refuse to start while `security.estop.enabled` is set, because they could not honor a stop. `eval run` replays recorded traces, but through an agent that has real tools. `skills test` runs the skill's own `TEST.sh` with `sh -c` in the CLI process. The list is decided in code by a `match` with no wildcard arm, so a new command cannot be added without choosing whether it runs tools in its own process. A build without the `agent-runtime` feature has no emergency-stop authority and no daemon, so there `zeroclaw agent` is refused the same way, with the message in English: without it, a provider that starts its own coding agent (`kilocli`) would run with no gate to ask. Every other command that reaches that build's dispatch fails with "requires the full runtime"; a command handled before that dispatch was not traced.
  - **Exit status and saving.** Exit status 0 from `engage` or `status` means the daemon committed the request and the stop is in force there; it does not mean the stop was saved. When the state file could not be written, the command still exits 0, prints `revision: <n> (durable: false)` and a warning on standard error that a restart may lose the stop. A script that needs the stop to survive a restart must check that line, and the line is translated with the rest of the CLI's output: in English it reads `durable: true`, and other locales word it in their own language. A `resume` that could not be saved fails and leaves the stop in place.
  - **Resuming.** `resume` requires a one-time OTP when `require_otp_to_resume` is set (the default), which needs an enrolled OTP secret. To enroll one, set `security.otp.enabled = true` and start any zeroclaw command once: it prints an enrollment URI on standard output (for a service, that is in its log). A secret file that already exists is used even when `security.otp.enabled` is false. `zeroclaw daemon` refuses to start with estop enabled, `require_otp_to_resume` set and no secret. After `security.otp.challenge_max_attempts` consecutive wrong codes `resume` is locked for 5 minutes. Without `--otp`, `resume` first asks the daemon, and on a terminal prompts for the code only when the daemon says it needs one (the code is not echoed on Unix); a request that carried no code is refused without counting as a wrong code.
  - **What is kept in memory.** The codes already used and the lockout counter live in the daemon's memory, so a restart clears them: a code that was used can be accepted again after a restart while it is still valid. Whether estop exists, and `state_file` and `require_otp_to_resume`, are decided once when the process starts, and so are, when `require_otp_to_resume` is set, `security.otp.token_ttl_secs`, `cache_valid_secs` and `challenge_max_attempts`; a config reload does not change them and a change takes a restart, and rotating the OTP secret takes a restart too. If the state file cannot be written the stop stays active in memory and is reported as not durable; it is written again only by the next engage or resume. The directory that holds the state file must already exist: the daemon does not create it, because only the directory that holds the file is synced, and a directory created by the write could still be lost in a crash after the stop was reported durable. While it is missing, an engage is live in memory and reported as not durable, and a resume is refused with that cause, before a one-time code is used. The default `state_file`, `estop-state.json`, is relative and so is kept beside `config.toml`, whose directory exists; while that file does not exist and one does at the earlier default location (`estop-state.json` under `ZEROCLAW_CONFIG_DIR`, or under `~/.zeroclaw`), the earlier file is used, so a stop recorded there is not lost. A file whose existence cannot be told, because the filesystem refused the lookup, counts as present: the start then reads it, fails, and begins engaged instead of taking the record for absent. The `revision` in a status or acknowledgement follows one contract. Within a process every committed state has its own revision and revisions only grow (a hand-edited `u64::MAX` saturates, and later states then share it). A start recovers above the state file's revision and does not write it: the number is persisted by the next engage or resume, so two starts with no engage or resume between them hand out the same number, for the same contents, and a start with no state file counts from 1. The one start that does write is the one that replaces an unreadable or unparsable file with the fail-closed state: it writes that state with the number it hands out, so the next start hands out one more, for the same contents. With `durable` true the file holds the state. With `durable` false the daemon could not confirm that: usually the write failed and the file holds an older state, so the revision exists only in that process, a restart loses the stop, and the same number can then name other contents (a failed directory sync can leave the file already holding the new state; the report is then conservative). Treat a revision from a not-durable snapshot as unordered against any revision from a later start, and treat a stop as restart-safe only when `durable` is true. An unparsable file keeps its numbering when its text still holds `"revision": <number>` (a wrongly typed field, a truncated file, a stray non-UTF-8 byte); a file that cannot be read at all counts again from 1. A resume whose file could not be written is refused and the stop stays in place; if the file was replaced but its directory could not be synced, the resume applies and is reported as not durable. The state file is read only at startup: a missing file is a first start with nothing engaged, so deleting the file of an engaged stop and restarting the daemon does not restore the stop, while an unreadable or unparsable file starts the daemon in `kill-all`. `zeroclaw status` prints the `security.estop.enabled` value from the config file, which can differ from what the running daemon decided at startup; `zeroclaw estop status` asks the daemon. Keep `state_file` outside the agent's workspace: only the default file name `estop-state.json` in the config directory is protected against agent writes.
  - **Who can resume.** With a local user roster configured, `zeroclaw estop` needs a credential that carries operator grants: a pairing token or an OIDC access token in `ZEROCLAW_AUTH_TOKEN` (and `ZEROCLAW_AUTH_PROVIDER`), because the transport alone admits nobody on a Windows named pipe, and on Unix only the roster's users and, while `security.trust_daemon_uid` is true (the default), the daemon's own uid; the CLI sends it, and the one-time code of a resume, only to a server that runs as the same user. A resume checks the caller's operator grants again right before it lifts the stop, under the lock that every policy publication and token revocation takes, and holds that lock until the stop is lifted: operator access revoked while the resume waited for that lock (held by another resume or by a configuration change) is refused, and a revocation that arrives after the check takes effect after the resume. A call that sends no secret (`engage`, `status`) is not checked this way, so it still reaches a daemon that runs under another account, such as a service; but then it is also answered by whatever process holds the endpoint when the daemon does not, so a confirmation is as trustworthy as the process that owns the endpoint. A `resume` that needs a code is refused for a daemon that runs under another account, because the code is not sent to it. If no such credential exists, the only way to stop work is to stop the ZeroClaw process itself. The local RPC socket treats any process of the same OS user as an operator when no roster is configured, so such a process (including a tool the agent runs as that user) can run `zeroclaw estop resume` when `require_otp_to_resume` is false, and can lock `resume` for 5 minutes by sending wrong codes. With OTP, prefer `--otp -` (stdin) over a code on the command line, which other processes of that user can read. Every engage and resume is logged with the sender's principal id, and so is a resume that reaches the authority and is refused (code missing, wrong or locked, an invalid selector, or the state file not written; never the code itself). A request refused before that point is not logged as an estop attempt: a principal without the method's grant is logged only as a generic RPC authorization denial, and a malformed request, a non-local connection or a principal without admin grants is refused without a log entry from the estop handler.
- **Prompt injection guard**: scans model output for known injection patterns before tool calls are validated.
- **Leak detector**: scans outbound channel responses for credentials and redacts matches before delivery. It covers deterministic credential patterns and can also run a standalone high-entropy-token heuristic.
- **Pairing guard**: device pairing for channel auth; prevents stolen credentials from working on a new device.

## Leak detector configuration

Configure outbound leak detection in its own TOML section:

```toml
[security.leak_detection]
enabled = true
sensitivity = 0.7
high_entropy_tokens = true
```

`enabled = false` disables the entire outbound leak detector.
`high_entropy_tokens = false` disables only the standalone entropy heuristic;
deterministic credential patterns still run. `sensitivity` accepts `0.0`
through `1.0`; higher values are more aggressive.

The complete field table and defaults are in the
[Config reference](../reference/config.md#securityleak_detection).

## When things go wrong

A blocked tool call doesn't silently fail:

1. The security validator returns an error
2. The runtime wraps it as a `ToolResult::Err` and hands it back to the model
3. The model sees "Error: Shell command blocked by policy: forbidden pattern `rm -rf /`" and can retry, apologise, or ask the user

If a tool is excluded from the channel via `[autonomy].non_cli_excluded_tools` (which gates non-CLI channels as a group), it simply isn't advertised to the model on those channels. Model never sees a tool it can't use.

## Default posture

Out of the box:

- Autonomy: `Supervised`
- Workspace-only: `true`
- Sandbox: auto-detect (uses whatever the OS provides)
- Audit logging: `true`, covering certificate issuance and renewal only (command execution is not audited)
- OTP: `false`
- E-stop: `false`

This is a reasonable middle ground, safe enough for a laptop, permissive enough to not frustrate. For production, enable OTP and restricted tools, and leave `[security.audit]` on so certificate issuance and renewal stay recorded. Command execution is not audited: until it has a production writer, use an external supervisor or logging wrapper that observes the ZeroClaw process, or enable OS-level process accounting. For a development box, you can instead opt down to [YOLO](../getting-started/yolo.md).
