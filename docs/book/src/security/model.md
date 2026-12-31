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
  `/lib`, `/opt`, `/boot`, `/dev`, `/proc`, `/sys`, `/var`, `/tmp`,
  `/mnt`, `/media`, and `/run/media`.
- Unix user credential paths: `~/.ssh`, `~/.gnupg`, `~/.aws`, `~/.config`,
  `~/.netrc`, `~/.git-credentials`, `~/.npmrc`, `~/.docker`, `~/.kube`,
  `~/.cargo/credentials.toml`, `~/.cargo/credentials`, `~/.pypirc`, `~/.gem`,
  `~/.terraform.d`, `~/.azure`, `~/.zsh_history`, and `~/.bash_history`.
- Unix macOS user-state roots: `~/Library/Keychains`, `~/Library/Cookies`,
  `~/Library/Application Support`, `~/Library/Group Containers`,
  `~/Library/Containers`, `~/Library/Messages`, `~/Library/Safari`,
  `~/Library/Mail`, and `~/Library/LaunchAgents`.
- Windows: the defaults deny every drive-letter root (`A:\` through `Z:\`) and
  UNC shares unless a more specific workspace or `allowed_roots` entry covers
  them. They resolve `SYSTEMROOT` / `ProgramFiles` / `ProgramData`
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

On Windows, cron checks the text of path arguments without resolving their targets. With `workspace_only = false`, the default drive rules may miss rooted paths that omit the drive letter and paths in the Windows device namespace. Use fully qualified drive paths in scheduled commands.

Absolute allow and forbidden entries use component-prefix specificity: the
most specific matching entry wins, with forbidden winning an equal-depth tie.
This lets a nested forbidden subtree block part of the workspace or an allowed
root without making broad defaults such as `/home` or `/mnt` override a narrower
operator-configured allow, such as a WSL repository under `/mnt/c/Users/…/src/…`.
A narrower `allowed_roots` entry remains the
operator opt-in for a permitted subtree, while an equal-or-more-specific
forbidden entry still denies it.

## Shell command policy

For shell invocations:

- `allowed_commands`: if non-empty, shell only runs commands whose basename is in this list. Under the Windows shells a bare name never matches an executable written as a path, and `cmd.exe` refuses a bare name that a file in its working directory would run instead; see [Sandboxing](./sandboxing.md#shell-binary)
- `forbidden_commands`: explicit denylist (`rm -rf /`, `shutdown`, kernel operations)
- `validate_command_execution`: a pattern-matching pass that looks for dangerous flags, pipelines, and argument shapes

The validator runs *before* the command hits the shell. A blocked command surfaces as a tool error the model sees and can react to.

Listing a tool in `allowed_commands` does not admit every way to call it. The validator refuses calls that take a program from the command line, start a program the command line names, or fetch a package that can run code. Approval does not change that:

| Tool | Refused |
|---|---|
| `python`, `python3` | `-c` and `-m`, also inside a flag group such as `-Ic`; a program from a pipe, heredoc or here-string |
| `node` | `-e`, `-p`, `data:` URLs and `--entry-url`; a program from a pipe, heredoc or here-string |
| `npm` | Every subcommand outside a reviewed list. `run`, `test`, `ls`, `view`, `outdated` and `audit` work; `exec`, `install`, `init <name>`, `pkg set` and their aliases do not. `view` and `publish` with a repository or URL, such as `view <user>/<repo>`, because npm can run that repository's scripts. Options that name a program, a settings file, build files, a proxy or a registry, such as `--script-shell`, `--node-options`, `--userconfig`, `--dist-url`, `--https-proxy` and `--registry`. Set a proxy or a registry in `.npmrc`. `-w <name>` in front of the subcommand, because older npm versions run that name; write `npm run build -w api` |
| `pip`, `pip3` | Every subcommand outside a reviewed list. `list`, `show`, `check`, `freeze` and `uninstall` work; `install`, `download` and `wheel` do not. Options outside a reviewed list, such as `--python`, `--log` and `--cache-dir` |
| `cargo` | `install` and `--config`; compiler flags `-C` and `-Z` after `--` for `rustc`, `rustdoc` and `clippy` |
| `find` | `-exec`, `-ok` and their variants; `-delete`, `-fprint`, `-fprintf` and `-fls` |
| `git` | Options and subcommands that start a helper program, such as `--upload-pack`, `difftool` and `submodule foreach` |

Subcommands of these tools that commit, publish, sign in, delete files or change what is installed are rated medium risk and need approval, for example `npm version patch`, `pip uninstall` and `cargo publish`.

A script may still read data from a pipe: `cat data.json | python3 report.py` is allowed.

Under PowerShell, these tools also refuse an argument that Windows PowerShell 5.1 could pass on as several: an empty one, one with a double quote inside it, or a quoted path with spaces that ends in `\`. `git commit` messages may contain quotes.

These rules narrow what one command line can do. They are not a sandbox: a script in the workspace runs with everything the agent's account can reach. `sh`, `perl`, `npx` and versioned names such as `python3.12` get no argument rules if you add them. `allowed_commands = ["*"]` together with `block_high_risk_commands = false` turns all of them off.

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
- **Emergency stop (not enforced)**: `zeroclaw estop` is not a safety control today. No running agent, daemon, or tool reads the state file it used to write, so it cannot halt in-flight tool calls or block new ones. Every form of the command (including `status`, `resume`, and `--otp`) now refuses to run with a not-enforced error and leaves that file untouched, rather than report a stop that did not happen. To halt the agent now, stop the ZeroClaw process itself.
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
