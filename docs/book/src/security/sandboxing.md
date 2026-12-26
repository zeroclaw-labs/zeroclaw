# Sandboxing

The runtime can wrap tool invocations in an OS-level sandbox that restricts filesystem access to the workspace and removes access to the parent process's secrets. This is distinct from the autonomy system and command allow-list: those are *policy* layers that decide whether a tool may run; the sandbox is a *mechanism* layer that confines what a running tool can reach if it does run.

Sandbox settings live on a risk profile. Each agent points at a risk profile via `agents.<alias>.risk_profile`; the agent's sandbox enable/backend are read from that profile.

**CLI model providers (for example `grok_cli`):** the external CLI is outside
ZeroClaw's native tool-approval path. Risk-profile sandboxing above does not
confine it. The `grok_cli` ACP provider therefore injects `--sandbox strict`,
`--permission-mode dontAsk`, and an empty built-in tool set by default, and it
rejects ACP permission requests (selecting `reject_once` when the CLI offers
it, otherwise cancelling the request). Explicit bypass flags in alias
`extra_args` instead select the request's `allow_once` option; this does not
disable Grok's active OS sandbox or override its deny rules. Other permission
modes remain fail closed. See
[Catalog → Grok Build CLI](../providers/catalog.md#grok-build-cli-slot-grok_cli).

`sandbox_enabled = false` (or `sandbox_backend = "none"`) disables the
profile's additional OS-level sandbox wrapper. Under the native runtime, that
leaves tools without an OS sandbox. Under `[runtime] kind = "docker"`, the
Docker runtime remains the container boundary and is reported as
`docker-runtime`; these settings prevent a second sandbox container from
wrapping the runtime's own `docker run`. See the canonical
[Minimal working example](../providers/configuration.md#minimal-working-example)
for how a risk profile slots into the rest of the config.

## Auto-detection

`sandbox_backend = "auto"` resolves a backend when the sandbox is created. The order depends on the platform, on the sandbox features the binary was compiled with, and on the runtime kind:

| Platform | Order tried |
|---|---|
| Linux | Landlock (only when compiled with `sandbox-landlock`) → Firejail |
| macOS | Bubblewrap (only when compiled with `sandbox-bubblewrap`) → Seatbelt (`sandbox-exec`) |
| Windows | No OS-level backend |

Bubblewrap is not in the Linux auto-detection chain; it is only reachable by naming it explicitly. Landlock and Bubblewrap are compile-time features, and a build that does not enable one skips that backend entirely. Neither feature is in the `default` feature set or in the `dist` set the release build uses, so a stock build starts the Linux list at Firejail and the macOS list at Seatbelt.

`auto` never selects the Docker sandbox backend. With `[runtime] kind = "native"` (the default), Docker is not part of the automatic fallback even when the daemon is reachable; set `sandbox_backend = "docker"` to use it. With `kind = "docker"`, the runtime container is already the boundary.

When nothing on the list is available, selection ends at `none` on the native runtime: no OS-level sandbox wraps tool calls, and only the application-layer security described above applies. On the Docker runtime it ends at `docker-runtime` instead, keeping the container boundary with no second sandbox wrapper.

Naming a backend explicitly does not walk this list. If the requested backend is not compiled in, does not work on the platform, is not compatible with the runtime kind, or fails its availability probe, selection goes straight to `none` (native) or `docker-runtime` (Docker runtime), not to the next backend.

ZeroClaw looks for Firejail, Bubblewrap and Docker by running their launcher with `--version`, and it asks Firejail and Bubblewrap which options they have with `--help` before each command. A launcher that does not answer within 10 seconds is stopped. It still counts as available, and so does one that is killed before it has answered, or that ZeroClaw finds but cannot start or read, for example because its interpreter is missing or too many files are open. A launcher that exits with 126 or 127 counts as one that cannot start, because `env`, shells and version-manager shims use these codes when they have no program to run. Selection does not move on to another backend or to `none` then. Commands are refused instead, with an error that names the launcher, until it answers. Any of the three counts as unavailable when no executable launcher for it is on `PATH`, or when its launcher answers `--version` with any other error code.

To force a specific backend, set `sandbox_backend` to a backend name: `landlock`, `firejail`, `bubblewrap`, `docker`, `sandbox-exec`, or `none`.

## What the sandbox confines

### File access

- **Read access**: restricted to the workspace, `/usr`, `/lib`, `/etc` (read-only), and explicitly-listed extra paths.
- **Write access**: restricted to the workspace and `/tmp`.
- **Forbidden paths**: anything listed in `[risk_profiles.<alias>].forbidden_paths`, or the newer `sandbox_policy` table below, enforced today at the application layer (see the [enforcement matrix](#enforcement-matrix-what-actually-enforces-each-field-today) below). No OS sandbox backend enforces these fields yet; the one exception is that Seatbelt denies them inside its own toolchain-dotfile read grant (see [Seatbelt](#seatbelt-macos)). Competing allow and deny prefixes use most-specific-match precedence, with deny winning ties; see [Autonomy path rules](./autonomy.md#path-rules).

## Sandbox policy (`sandbox_policy`)

`[risk_profiles.<alias>.sandbox_policy]` is the canonical model for filesystem restrictions, layered on top of the legacy `workspace_only`/`forbidden_paths`/`allowed_roots` fields on the same risk profile:

```toml
[risk_profiles.<alias>.sandbox_policy]
# Read: deny-then-allow (default allow everywhere)
deny_read  = ["~/.ssh", "~/.gnupg", "~/.aws"]
allow_read = []               # re-allows within denied regions; a more specific allow wins, deny wins ties

# Write: allow-only (default deny everywhere)
allow_write = [".", "/tmp"]
deny_write  = [".env"]        # exceptions within allowed; takes precedence over allow_write

# Per-entry exceptions to the mandatory deny-write guardrail list below.
# Re-permits ONLY the named file or subtree; siblings stay denied; operator
# deny_write entries are never relaxable. A non-empty list emits a WARN.
guardrail_exceptions = []
```

**No network fields.** Per [RFC #6996](https://github.com/zeroclaw-labs/zeroclaw/issues/6996), `sandbox_policy` is the *filesystem* policy slice. Network-shaped keys (`allowed_domains`, `denied_domains`, `allow_unix_sockets`, raw `bubblewrap_args` escape hatches) are **rejected at parse time** with an unknown-field error rather than accepted and silently ignored; a schema field with no enforcement behind it is worse than no field at all. They return only alongside the separately reviewed network-policy RFC and its enforcing consumer. Unknown keys anywhere in this table fail parsing, so typos cannot silently drop a restriction either.

**Precedence**: `allow_read` overrides `deny_read` for a **more specific allowed path** (deny wins whenever the matching deny entry is at least as specific as the allow); `deny_write` overrides `allow_write` flatly, with no more-specific-allow exception.

**Built-in default roots lose a tie, operator entries do not.** The default safety list and the default write roots both name `/tmp`, so an `allow_write` entry spelled identically to a *default* forbidden root wins at equal specificity; otherwise an explicit `allow_write = ["/tmp"]` would be silently nullified by a default it was written to override. A default root that is *strictly* more specific than the grant still denies (`/etc` stays protected under a broad grant), and an **operator-authored** denial always wins a tie. On the read side, provenance decides whether a `/tmp`-shaped deny entry is a default at all: the default safety list ships through the **legacy `forbidden_paths` fallback** (the `RiskProfileConfig` defaults and presets populate it), so a workspace rooted at exactly `/tmp` stays readable under it; an explicit `sandbox_policy.deny_read` is operator-authored in **any spelling, including one identical to a default entry**, and blanks the workspace grant.

**Field presence matters.** Each of `deny_read`/`allow_read`/`allow_write`/`deny_write` is presence-preserving: omitting a field falls back to the corresponding legacy field (`forbidden_paths` maps to `deny_read`, `allowed_roots` maps to `allow_read`/`allow_write`); an explicit value, even an empty list, or one shaped like the schema default (`allow_write = [".", "/tmp"]`), always wins outright and is never merged with the legacy fallback. `workspace_only = true` scopes only the *implicit* workspace grant; an explicit `allow_write` (including an explicit `[]`) is authoritative regardless of `workspace_only`; name `"."` in the list to keep the workspace writable. At `Full` autonomy `workspace_only` is always treated as `false`, and the per-agent `workspace.unrestricted_filesystem` flag composes the same way: both lift only the implicit workspace scoping and never bypass a canonical `deny_read`/`deny_write`/`allow_read`/`allow_write`.

**Mandatory deny-write guardrail.** Regardless of `allow_write`, a default list of paths is always blocked for writes; there is deliberately **no switch that disables the whole list** (rejected by [RFC #6996](https://github.com/zeroclaw-labs/zeroclaw/issues/6996): it would force an operator to drop every unrelated default protection to permit one legitimate write). The list covers: shell configs (`.bashrc`, `.zshrc`, `.profile`, etc.), git control surfaces (`.git/hooks/`, `.git/config`, `.gitconfig`, `.gitmodules`), secrets/agent-control surfaces (`.env`, `.mcp.json`, `.claude/agents/`), editor project-control dirs (`.vscode/`, `.idea/`), and ZeroClaw's own control surfaces (`config.toml`, `.secret_key`, `auth-profiles.json`, `IDENTITY.md`, `SOUL.md`, `shared/skills/`).

Guardrail scope and matching are pinned so two implementations cannot diverge: entries apply under the workspace **and every other writable root** the resolved policy grants; and **everywhere** when write access is unrestricted. Matching is a path-suffix match on resolved components: a bare entry (`.bashrc`) matches that file name at any depth under a covered root; a directory entry (trailing `/`, e.g. `.git/hooks/`, `.vscode/`) covers the directory and all its descendants (a nested repo's own `.git/hooks/` is covered identically); a `~/`-prefixed entry expands through home-relative resolution; a `path/segment` entry matches only that relative suffix. No glob syntax in this slice.

Relaxation is **per-entry** via `guardrail_exceptions`: an exception uses the same matching rules and re-permits only the named file or subtree (`[".vscode/settings.json"]` leaves the rest of `.vscode/` denied). Operator-supplied `deny_write` entries are absolute and exception-proof. Exceptions never weaken `deny_read`, and any non-empty exception list emits a visible WARN. Because these defaults can block writes that previously succeeded, this is a documented compatibility change; the rollback for a blocked legitimate write is to add that specific path to `guardrail_exceptions`, never to drop the list.

Two stores a tool manages end to end are checked against the operator's `deny_write` only, not the built-in guardrails: Git's own metadata during an authorized `git_operations` write, and archive copies that `backup` writes or rotates under its `backups/` directory (an archived `config.toml` is a copy, not the install config). Operator `deny_write` entries still apply to both. Restoring a backup into the workspace, and every file tool, keep the full guardrails.

**No config keys are removed.** `forbidden_paths`/`allowed_roots` remain valid indefinitely as compatibility aliases; no action is required for existing configs that never touch `sandbox_policy`.

**Legacy `allowed_roots` under unrestricted write is a compatibility change.** Historically, `allowed_roots` on a `workspace_only = false` (or `Full` autonomy) profile was additive-only: it broadened the write surface but never restricted writes elsewhere. The canonical resolver now enforces it as a real write allowlist; the effective writable set is the workspace, `/tmp`, and the listed roots; everything else is denied at the application layer. Only a **non-empty** legacy list derives an allowlist: an omitted or empty `allowed_roots` reads as absent and leaves writes unrestricted (mod `deny_write` and the guardrails). The first start after upgrade warns once, naming the affected profile; to restore the old write surface, remove `allowed_roots` or set an explicit `sandbox_policy.allow_write`. Under `workspace_only = true` with `allow_write` omitted, legacy `allowed_roots` keep their historical meaning: each listed root stays readable and writable alongside the workspace.

**Delegation narrowing.** Subagent and bounded-delegation child policies are checked over each side's **effective** read/write capability sets (the fully resolved sets, including implicit workspace access, default fallback roots, and cross-agent grants), never compared as raw operator lists. A child cannot drop a parent denial, broaden a parent grant, or carry a `guardrail_exceptions` entry the parent does not share. A child whose writes are unconfined (`workspace_only = false` with `allow_write` omitted) is broader than any parent whose writes are confined, a child workspace must be readable and writable by the parent wherever the child can read or write it, and a child must not read a parent write-only root the parent cannot read. Independent delegation is unaffected: the target runs under its own configured policy with no caller-imposed filesystem ceiling.

**Session working directories.** When a session supplies its own working directory, the policy is rebased onto it, and the agent's configured workspace stays reachable only with the access the policy gave it: read-write, read-only, or none. Relative `deny_read` and `deny_write` entries apply under both directories, and so do the deeper grants that override them.

### Enforcement matrix: what actually enforces each field, today

This is the part operators most often get wrong: setting a `sandbox_policy` field does not by itself mean an OS-level sandbox is confining that access.

| Field | Enforced by | NOT enforced against |
|---|---|---|
| `deny_read` / `allow_read` / `allow_write` / `deny_write` / `guardrail_exceptions` | Application-layer path guard (`SecurityPolicy`), regardless of which OS sandbox backend (if any) is active. The exact covered tools and operations: **reads**: `file_read`, `deliver_file`, `image_info` (registered behind `PathGuardedTool`), `glob_search` and `content_search` (per-target canonical checks at the search root and on every result file); **writes**: `file_write`, `file_edit` (exact-target check before any partial mutation), `file_upload`, `file_upload_bundle`, `file_download` (canonical checks at their own operation boundary); **repository operations**: `git_operations`, registered directly and applying the policy at its own operation boundary. It binds repository discovery to the approved roots and checks the repository's own Git metadata (the `.git` directory, linked-worktree and module Git directories) against the operator's `deny_write` before any write-classified command; Git maintaining its own index, refs, and objects is not blocked by the built-in guardrails, which still stop a tool from writing `.git/config` or `.git/hooks/` directly. It then lists the working-tree files each operation would read (`diff`, `add`) or create, replace, or delete (`checkout`, `stash` push/pop, `worktree` add/remove) and refuses the whole operation if any is denied or if the affected set cannot be listed exactly. For `checkout` and `worktree` add, the tool first resolves the reference to the exact tree Git will select (an existing branch; else any other ref the name resolves to, such as a tag or custom ref, which detaches; else a unique remote-tracking match, via `worktree.guessRemote` or the dwims `checkout` and `worktree add` apply to a not-found branch name; else a commit id) and hands the same resolution to both the listing and the mutating command, so a name Git would resolve differently per command (a tag/branch collision, or a guessed remote) cannot check one tree and write another; references that cannot be resolved exactly, or that are ambiguous across remotes, are refused. Execution never names a live reference: the mutating command materializes the commit id the resolution pinned, so only the checked tree can be written. An existing branch is then attached by a symbolic update that rewrites no files, and only if the branch still points at the pinned commit and no other worktree holds it; a guessed remote-tracking branch is created directly at the pinned commit. A reference that moves or vanishes after resolution fails the operation with the authorized tree in place. Tag and commit selections stay detached. For `stash`, that set covers both halves of an entry: `push` counts the tracked modifications it reverts, with `keep_index` also the files it rewrites to their staged content, and with `-u` the untracked files it removes; `pop` counts the tracked files it restores plus any untracked files the entry was created with. If the index has removed or changed the type of a tracked path since the stash base, `pop` refuses the restore because Git may redirect writes during the merge. Otherwise, `pop` restores the checked entry by its commit id and leaves it in the stash list: Git drops stash entries only by position, which another Git process can shift, so removal is left to the caller. Each listed path is checked as the directory entry Git replaces or deletes as well as any symlink target, so an allowed target cannot authorize replacing a denied `.env` link. Write-classified commands run with `submodule.recurse=false`: the listings cover superproject entries only, so checkout updates a submodule's recorded commit without rewriting files inside it. `worktree add` also checks the `.git` link file it creates in the new worktree. `worktree prune` only deletes stale administrative directories under the common Git directory, which the metadata check already covers. `commit` records already-staged content, and `log`/`branch`/`status` report metadata, so neither reaches file contents. Future file-admission surfaces (the #9488 unified file/attachment architecture's Select named roots, #10526 file resolution) must consume this same resolver's `allow_read`/`deny_read`; no second admission path | Arbitrary shell/script child-process I/O. A permitted `shell`/`python`/`node` invocation is not confined by these lists on any backend today. The same holds for helper programs Git runs itself: read-classified `git_operations` commands disable configured filter drivers, `core.fsmonitor`, external diff and textconv, signature display, and mailmap, while write-classified commands keep Git's normal behavior (repository hooks, filter drivers, and other configured helpers can run) and go through the runtime sandbox adapter, which rejects them under the Docker runtime. Whatever confinement that adapter applies comes from the selected backend's own baseline, not from these lists, and a no-op backend confines nothing. No OS sandbox backend (Landlock, Bubblewrap, Seatbelt, Docker, Firejail) receives the resolved policy yet; that is follow-up work per [RFC #6996](https://github.com/zeroclaw-labs/zeroclaw/issues/6996) Phase 2, one PR per backend. One nuance on the allow side: the tiers the canonical resolver derives into `security.allowed_roots`, `allowed_roots_read_only`, and `allowed_roots_write_only` are forwarded to Landlock and Seatbelt as extra roots (`SandboxExtraRoots` via `create_sandbox`), so an explicit `allow_read`/`allow_write` entry can become a backend rule, while the matching `deny_read`/`deny_write` is not enforced by a backend: the deny side is application-layer only, except that Seatbelt denies `deny_read` entries inside its own toolchain-dotfile read grant (see [Seatbelt](#seatbelt-macos)) |
| `allowed_domains` / `denied_domains` / `allow_unix_sockets` / `bubblewrap_args` | **Removed from the schema** (RFC #6996): parse fails with an unknown-field error instead of accepting an inert key. Network confinement is a separate, future RFC. | n/a |

The runtime logs a WARN, `sandbox_policy denials are enforced for file tools only; shell child processes are not confined`, whenever a sandbox is created, independent of which backend is selected, precisely because no backend forwards the policy yet; and because the default write guardrails are always on, every profile carries denials. Effective two-layer posture reporting (canonical-policy application-layer enforcement vs backend baseline OS confinement, reported separately per backend and never collapsed) is owned by [#6971](https://github.com/zeroclaw-labs/zeroclaw/issues/6971); until that surface lands, this WARN is the truthful signal, and selecting a backend name does not suppress it.

### Network

Network access is per backend, and most of them leave it alone:

- **Landlock** controls filesystem access only, so network egress is unchanged.
- **Firejail** runs with `--noprofile` and no network flags, so it leaves network access unchanged too.
- **Bubblewrap** runs with `--unshare-all` and never `--share-net`, so the sandbox gets no network.
- **Seatbelt** denies outbound network by default and allows only DNS resolution through `/var/run/mDNSResponder` and connections to `localhost`.
- **Docker** passes `--network none` for the `docker` sandbox backend; the Docker runtime passes `[runtime.docker].network`, which defaults to `none`.

Tool-specific network gates (browser, HTTP, web_fetch) live on those tools' own config blocks (`[browser].allowed_domains`, `[http_request].allowed_domains`, `[web_fetch].allowed_domains`).

For `http_request`, private/local targets remain blocked by default. Use `[http_request].allowed_private_hosts` to allow only named private/local hosts such as `localhost` or `10.0.0.1` while keeping `[http_request].allowed_domains` non-empty; `allowed_domains = []` still disables requests. The existing `[http_request].allow_private_hosts = true` setting remains a broader compatibility opt-in.

`[web_fetch].allowed_domains = ["*"]` lets the model build any public address, and a model-built path or query can carry conversation data out without a click. `[web_fetch].provenance` adds a rule keyed on who pointed at the address. In `enforce` mode a URL is fetched only when one of these holds:

1. It is an exact link that reached the conversation from outside the model: in an operator or channel message (a message sent while a turn is running included), a `web_search_tool` result, or a page `web_fetch` returned. The comparison drops the scheme, a leading `www.`, the default port, a trailing slash and the fragment, but keeps the path and query.
2. Its host was named by the trusted principal in this conversation. Hosts in untrusted input don't count: a channel message, a message through the gateway's `/webhook`, channel webhook or A2A routes (authenticating the caller doesn't show who wrote the text), or a message that steers a running turn. The message that opens a CLI, WebSocket, ACP or RPC turn counts as the trusted principal's, including the text of resources attached to it.
3. Its host, or a parent domain of it, is listed in `[web_fetch].known_hosts_file` (one host per line, `#` comments). The file is read on each checked fetch.

Otherwise the fetch is refused before any DNS lookup or request, with an error that tells the model to search and open a result link. A redirect to a different host has to pass the same rule before it is followed (`example.com` to `www.example.com` doesn't count as different), and links on a redirected page belong to the host that served it. Redirects that the optional Firecrawl fallback follows on its own servers are not checked. Hosts never join rule 2 or 3 automatically. Links on hosts that the model's own search query or fetch URL names are not recorded, so a page that repeats its query does not make an address count as seen. The comparison ignores spelling and punctuation, so a very short host can be skipped by chance; another wording of the search gets round that. Links to an IP address in a search result or on another site's page are never recorded. Not covered: a site that stores the text it is sent and shows it on a later page, and a site that reads a non-ASCII query in a legacy character set or converts an internationalised host by older rules (`ß` to `ss`). `record` mode logs each would-be refusal (host only) and fetches anyway; `off`, the default, skips the rule. The record of links is kept in memory per conversation: a chat session, a channel or webhook room, a `/webhook` session id, or one run of the interactive CLI, up to its next `/clear`. A `/webhook` caller that sends the `X-Session-Id` of a gateway chat shares that chat's record, the hosts its operator named included. An A2A task has a record of its own. After a restart earlier links must be seen again. Leave hosts that pass data on off the list: archivers, translation proxies, URL shorteners, form and paste services, and request catchers.

### Environment

A command from the shell tool, from a skill's `shell` or `script` tool, or from a scheduled shell job starts with an empty environment. ZeroClaw adds back a fixed list of safe variables from its own environment (on Unix: `PATH`, `HOME`, `TERM`, `LANG`, `LC_ALL`, `LC_CTYPE`, `USER`, `SHELL`, `TMPDIR` and `ZEROCLAW_CONFIG_DIR`; Windows has its own list) and the variables named in `[risk_profiles.<alias>].shell_env_passthrough`, plus `ZEROCLAW_SESSION_ID` when the command runs inside a session's turn. This happens whether or not a sandbox backend is active. Inherited secrets, such as provider keys, do not reach these commands unless passed explicitly. On Linux and macOS the native runtime also keeps out `BASH_ENV` and `ENV`, which name a file a shell runs before its command, even when the passthrough names them. The task SSH variables (`ZEROCLAW_SSH_TASK`, `ZEROCLAW_SSH_STATE_DIR` and `ZEROCLAW_SSH_TASK_HELPER`) are never taken from the passthrough or a client. The shell tool also overlays the environment a local zerocode client forwards; see [Environment variable pass-through](../zerocode/environment.md).

With the Docker runtime (`[runtime] kind = "docker"`) or the Docker sandbox backend (`sandbox_backend = "docker"`), the process ZeroClaw starts is the host's `docker` client, and the environment above is that client's. ZeroClaw passes no `--env` to `docker run` for these commands, so the command inside the container does not see the safe list, the `shell_env_passthrough` variables, `ZEROCLAW_SESSION_ID` or the zerocode overlay; it sees the environment the image and Docker give it.

### Process limits

The shell tool uses `[runtime_profiles.<alias>].shell_timeout_secs` when it is
nonzero (the profile default is 60 seconds). Set it to `0` to inherit
`[shell_tool].timeout_secs`, or set the profile value to the desired timeout.
Other per-tool wall-time timeouts live on the tool's own config block.

For the Docker runtime, shell timeout and cancellation remove that invocation's
container before terminating its local Docker launcher. Cleanup can take up to
10 additional seconds; a cleanup failure is reported rather than claiming the
container stopped. Cancellation cleanup continues while the async runtime is
running; abrupt ZeroClaw process termination cannot guarantee cleanup.
A zero exit status from forced removal alone does not confirm removal: an
absent container is accepted only after its launcher has finished creation.
Runtime-owned cleanup currently requires a sandbox that explicitly authorizes
cleanup in the same unconfined host boundary as the launcher. The production
factory does not always select `NoopSandbox`: `sandbox_backend = "auto"` can
select a confining host sandbox on Linux or macOS. Combining that sandbox with
runtime-owned cleanup is refused before spawning the launcher; cleanup does
not bypass the selected sandbox.

With `[runtime] kind = "docker"` and `sandbox_backend = "docker"`, the factory
uses the runtime's container boundary (`docker-runtime`) and adds no second
sandbox container. Disabling the additional wrapper with
`sandbox_enabled = false` or `sandbox_backend = "none"`, or falling back to
`docker-runtime` when no host backend is available, also retains that container
boundary. These cases use `NoopSandbox` for the host wrapper and permit cleanup.
Docker-specific limits (memory, CPU) live on `[runtime.docker]` when the agent's
runtime kind is set to `docker`.

### Shell binary

When `[runtime].shell` is unset, the native runtime detects a platform default. Windows tries `pwsh`, then `powershell`, then `cmd.exe`. macOS first uses the current user's passwd login shell, then tries `zsh`, `bash`, and `/bin/sh`. Linux first uses the passwd login shell, then tries `bash`, `zsh`, and `/bin/sh`. Android remains pinned to `/system/bin/sh`. Set `[runtime].shell` to choose an interpreter explicitly:

```toml
[runtime]
shell = "bash"      # resolves through PATH, or use an absolute path
```

On Unix, POSIX-compatible shells are called as `<shell> -c "<command>"`. `powershell`/`pwsh` select PowerShell syntax and policy on every supported desktop host and run as `<interpreter> -NoProfile -NonInteractive -Command <command>`, so profile scripts cannot redefine commands behind policy's back and prompts cannot block execution. The value must be either a bare command name found on `PATH` (e.g. `"bash"` or `"pwsh"`) or an absolute path to an executable (e.g. `"/bin/bash"`); configuration validation rejects empty values and relative paths with separators (e.g. `"./sh"`, `"bin/sh"`). Before spawn, ZeroClaw canonicalizes an absolute shell path again for each command and resolves a bare name against the effective `PATH` when one is supplied; a runtime factory may resolve and retain a bare name's canonical launcher earlier, while other paths use the retained or ambient resolution during command preparation. The target must be a regular executable file, and failure returns from runtime construction or command preparation before execution. Explicit configuration takes precedence over default detection. Unix login-shell lookup uses `getpwuid_r`; if it fails or names an unavailable executable, the platform fallback order is used. If an injected `PATH` omits a selected bare default, preparation fails rather than switching interpreters.

Firejail, Bubblewrap, and macOS Seatbelt replace the host command with a sandbox launcher. When the requested shell identity differs from the canonical executable path, the wrapper must preserve that identity (for example, `sh` selecting a BusyBox applet or Bash compatibility mode) while executing the validated canonical target. On Linux, Firejail and Bubblewrap require a GNU-compatible `env` or `genv` with `--argv0` support on the host process's absolute `PATH` entries. ZeroClaw probes each candidate for up to two seconds; the helper and its libraries must be accessible inside the sandbox. On macOS, Seatbelt uses the system `/bin/bash` with a fixed `exec -a` trampoline, so a separate GNU coreutils installation is not required. The trampoline passes the requested identity and command arguments as process arguments, not interpolated shell source. ZeroClaw does not widen filesystem access or fall back to an unsandboxed command when a required helper cannot execute. The Linux host-helper lookup does not use the TUI-only environment overlay.

For these identity-preserving wrapped launches, canonical shell paths containing `=` remain rejected; on Linux, `env` would interpret such operands as environment assignments. Linux helper paths containing `=` are rejected for the same reason, and missing or unsupported helpers produce a preparation error. Direct native execution, Landlock, and Docker's separate in-container shell selection do not require a host identity helper.

On **Windows**, the value selects the interpreter family by its file name:

```toml
[runtime]
shell = "pwsh"        # PowerShell 7+   -> pwsh -NoProfile -NonInteractive -Command <cmd>
# shell = "powershell"  # Windows PowerShell 5.x
# shell = "cmd"         # explicit cmd.exe /C "<cmd>"
```

`powershell` and `pwsh` (as a bare name resolved via `PATH`, or an absolute path such as `"C:\\Program Files\\PowerShell\\7\\pwsh.exe"`) run through PowerShell; any other explicit value runs through `cmd.exe /C`, matching the historical behaviour. Only an empty/whitespace value is rejected on Windows; the interpreter is located at spawn time.

The shell tool, shell-backed skill tools, and cron/schedule shell jobs all use this runtime selection. The runtime also reports the shell dialect to security policy, so policy validates the same language that will execute the command.

POSIX shells disagree on a few forms that decide where a heredoc body ends or whether text runs as a command: bash expands a `<<$'EOF'` delimiter, joins a backslash-continued body line into its terminator, and reads `((x << 1))` as arithmetic, while dash ends that heredoc at a literal `$EOF` line, does not join the terminator, and runs `((...))` as nested subshells. Security policy reads commands in bash's grammar only when it can tell that bash runs them: the runtime is native, the configured `[runtime].shell` (or the detected default) is an absolute path that canonicalizes to an executable named `bash` (such as `/bin/bash`, or `/bin/sh` linked to bash), and the risk profile's sandbox cannot be a container. A bare name such as `bash` does not count, because it resolves on whichever `PATH` the command runs with, and a connected TUI forwards its own. `auto` counts as possibly a container, because it may select Docker, which runs its image's program at the configured name or path. In every other case, including the Docker runtime, policy refuses the forms the shells read differently. A `$'...'` delimiter whose escapes changed meaning between bash versions (`\c`, `\u`, `\U`) is refused for bash too.

The same runtime selection is reported to the model. The system prompt's `## Runtime` line carries a `Shell:` field naming the configured interpreter (`bash`, `zsh`, `pwsh`, `powershell`, `cmd`), and when a registered tool takes a model-authored command (`shell`, `cron_add`, `cron_update`, `schedule`) a `## Shell` section lists the command forms that dialect accepts, so the model writes `Get-ChildItem` under PowerShell and `dir /a` under `cmd.exe` instead of guessing from the OS name. Both come from the same adapter that builds the command, so the reported shell cannot drift from the executed one. Runtimes without shell access (such as WASM) omit both. Deletion advice in the safety section follows the dialect too: `trash` is only suggested where it exists.

PowerShell policy accepts a bounded grammar: simple command invocations, plain or quoted arguments, and pipelines. Simple variable reads such as `$PSHOME` and `$PSVersionTable.PSVersion` are limited to a standalone `Write-Output`/`echo` command so they cannot hide filesystem paths from later commands. Expressions and alternate invocation forms, including subexpressions, parentheses, script blocks, type literals/static method calls, call operators, redirection, statement separators, backtick escapes, scoped variables such as `$env:NAME`, PowerShell provider paths, direct script execution, and nested command interpreters, are classified as high risk. PowerShell-only command names are not added to the cross-dialect default allowlist. Add the cmdlets you need to `allowed_commands`; the allowlist decides whether a command may run at all, but `block_high_risk_commands` blocks a high-risk command regardless of the allowlist, so an unknown cmdlet also needs `block_high_risk_commands = false` before the remaining approval gates apply. Opting into `"*"` with the corresponding approval and high-risk settings is the alternative. Known mutation cmdlets follow the medium/high-risk approval gates; unknown bare commands and `Verb-Noun` cmdlets are high risk by default.

`cmd.exe` looks a bare command name up in its working directory before `PATH`, trying every `PATHEXT` extension, so a `git.bat` written into the workspace would run in place of the allowlisted `git`. Three rules close that on Windows. Every Windows shell process ZeroClaw starts carries `NoDefaultCurrentDirectoryInExePath=1`, which makes `cmd.exe` skip the working directory for bare names; PowerShell children carry it too so a nested `cmd /c` inherits it, and the shell tool, shell-backed skill tools and scheduled shell jobs keep it when they rebuild the child environment. Under both Windows dialects a path-shaped executable (`.\tools\git.exe`, `tools\git.exe`, `C:\tools\git.exe`) is admitted only by an `allowed_commands` entry that spells that same path, or by `"*"`: a bare entry such as `git` stands for the program `PATH` resolves and never matches a path. Under `cmd.exe` a bare command is also refused while a same-named file with a `PATHEXT` extension sits in the directory the shell starts in, which is the workspace for the shell tool, skill tools and scheduled shell jobs alike; the refusal names the file. Commands `cmd.exe` implements itself, such as `echo` and `dir`, are exempt, because it runs them before it looks for any file. To run a workspace script on purpose under `cmd.exe`, invoke it as `.\name.cmd` and add that path to `allowed_commands`; PowerShell policy's existing refusal of `.bat` and `.cmd` files still applies.

Cron shell jobs inherit the global runtime boundary at both validation and execution time. Native jobs use the configured native shell, while Docker jobs run through the configured image, mount, network, CPU, memory, and read-only-root settings. A cron row stores the command, not a copied runtime or dialect. After a daemon reload recreates the scheduler and tool registry, existing jobs therefore use the newly loaded `[runtime]` configuration on their next run. Scheduled cron runs are revalidated and are never pre-approved.

A scheduled shell job, declarative `[cron]` jobs included, is spawned the way the shell tool spawns a command. ZeroClaw asks the runtime to start it in the owning agent's workspace, not the data directory, and checks the arguments that look like paths, such as `./out`, `sub/file` or `/etc/hosts`, against that workspace, following symlinks inside it. A bare name such as `report` is not checked, so only a sandbox stops a command from following a link of that name out of the workspace. The job runs under the sandbox the agent's risk profile selects, and it gets the environment described under [Environment](#environment). A skill's `shell` or `script` tool is spawned the same way, under the same sandbox. `sandbox_enabled = false` on the agent's risk profile removes that sandbox for the agent's shell tool, skill tools and scheduled shell jobs together; there is no separate setting for jobs or skills. A daemon set up for host task SSH (`ZEROCLAW_SSH_TASK_HELPER`) runs no command under an OS sandbox, so there the same three are refused while the profile selects one.

On the native runtime with no sandbox, or with Landlock, Firejail or Seatbelt, the command starts in the workspace itself. Elsewhere, what the command finds depends on the runtime and backend, the same way for all three callers:

- **Docker runtime**: with `[runtime.docker].mount_workspace = true` (the default), the workspace is mounted read-write at `/workspace` and the command starts there. With `mount_workspace = false`, nothing is mounted and the image chooses the working directory. When a command runs out of time, the shell tool removes its container. For a skill tool or a scheduled job, only the host's `docker` client is stopped, and the container can keep running.
- **Docker sandbox backend** (native runtime, `sandbox_backend = "docker"`): the workspace is mounted read-only at its host path and the command starts there, so the command cannot write to the workspace. The profile's other allowed roots are not mounted.
- **Bubblewrap**: the namespace binds system directories and `/tmp`, but not the workspace, and the command is not started in the workspace. A job or skill tool cannot rely on reading or writing workspace files, or on relative paths resolving against the workspace. The shell tool already had this limit; scheduled jobs and skill tools share it now that they use its spawn path.
- In both Docker cases, the environment from [Environment](#environment) stays with the host's `docker` client and does not reach the container.

A manual run started by the model's `cron_run` tool uses the runtime adapter the agent's tools were built with. If a published configuration has changed `[runtime].kind` and the daemon has not been reloaded since, that adapter belongs to the old runtime kind while the job's sandbox would be chosen for the new one, so the run is refused with a `shell setup error` that names both kinds. Reload the daemon, then run the job again. Scheduled runs, and runs started from the web dashboard or zerocode, build the adapter from the current configuration and are not affected. Tools that were already built keep running as before, with the adapter and sandbox of the configuration they were built from. Tools built in that window from the new configuration with a kept adapter, as a delegation target's are, have every command that goes through the agent's sandbox refused until the daemon is reloaded: the shell tool, skill shell tools and coding CLI tools each fail with an error that names both kinds, and Git write commands are refused as well. The target's other tools work as they do in any configuration. That includes the ones that never run under the runtime or the sandbox, such as Git read commands and the Claude Code runner.

Only applies to the native runtime kind. Docker uses its container's shell, and Android (always `/system/bin/sh`) ignores the setting and does not validate it.

## Per-backend notes

### Landlock

The Linux-native path. Zero setup, kernel-enforced, very low overhead. Requires kernel 5.13+.

Limitations:

- No network confinement: Landlock only controls filesystem access.
- `forbidden_paths`/`sandbox_policy` denials are not forwarded to Landlock yet (see the enforcement matrix above). Landlock's own kernel-enforced filesystem confinement is a fixed allowlist independent of those fields: workspace read/write, `/tmp` read/write, `/usr` and `/bin` read-only. Everything else is denied by the kernel regardless of `forbidden_paths`/`sandbox_policy` config.

### Bubblewrap (`bwrap`)

User-namespace-based sandbox from Flatpak. Confines filesystem and runs without network access. Requires `bubblewrap` installed.

Limitation: the namespace does not bind the agent's workspace or start the command in it, so commands from the shell tool, skill tools and scheduled shell jobs cannot rely on workspace files (see [Shell binary](#shell-binary)).

<div class="os-tabs-src">

#### Debian/Ubuntu

```sh
sudo apt install bubblewrap
```

#### Arch

```sh
sudo pacman -S bubblewrap
```

#### Fedora

```sh
sudo dnf install bubblewrap
```

</div>

### Firejail

SUID-based sandbox. Older but widely available.

<div class="os-tabs-src">

#### sh

```sh
sudo apt install firejail
```

</div>

Firejail's default profile is fairly permissive, and ZeroClaw skips it with `--noprofile`, passing an explicit flag set instead.

### Docker

Works anywhere Docker does. The Docker runtime kind (`[runtime] kind = "docker"`) runs each shell invocation in an ephemeral container; see the `[runtime.docker]` block above for image and resource controls. `git_operations` does not execute inside that container: write-classified Git commands are rejected for the Docker runtime, while read-classified commands retain their existing host-side read isolation. Use the shell tool for Git commands that must run inside the container.

<div class="os-tabs-src">

#### sh

```sh
docker build -t zeroclaw-sandbox:local dev/sandbox/   # build the bundled toolkit image
```

</div>

Pros: strong isolation, works on any OS. Cons: per-invocation container startup cost (100–500 ms). Best for production deployments where the overhead is acceptable.

### Seatbelt (macOS)

Native macOS sandbox (`sandbox-exec`). Profiles are SBPL: ZeroClaw bundles one for tool runs. Works on macOS 10.11+.

An "Operation not permitted" error means the active profile denied an operation; it does not establish that the CLI tool is incompatible with Seatbelt. Check the denied path and the effective risk profile before changing filesystem access.

The profile permits reads of a short allowlist of toolchain dotfiles under the resolved current account's home (`~/.cargo`, `~/.rustup`, `~/.nvm` and `~/.gitconfig`), with `~/.cargo/credentials*` and configured forbidden paths denied afterwards. It resolves HOME and the excluded paths before building these rules. Other dotfiles under the home (the ZeroClaw install directory, `~/.docker`, `~/.kube`, `~/.npmrc`, shell histories and similar credential stores) stay closed. The four allowlisted trees are readable in full, so a secret stored there is inside the grant: an nvm-managed global `npmrc` under `~/.nvm/versions/node/<v>/etc/`, or an `http.extraHeader` / `url.insteadOf` token in `~/.gitconfig`. Cargo's `~/.cargo/credentials` and `~/.cargo/credentials.toml` are denied explicitly. Workspace and explicitly configured read-write, read-only, and write-only roots retain their existing grants. A program's internal file opens are checked by Seatbelt even when its command line does not name those files.

### `none`

No sandboxing. Tools run with the full privileges of the ZeroClaw service user. This is what YOLO mode enables. Loud, obvious, intentional.

## Troubleshooting

- **No sandbox is active**: check `zeroclaw service status` and the journal. Selection logs the backend it settled on ("Landlock sandbox enabled (Linux kernel 5.13+)", "No sandbox backend available, using application-layer security"), and a backend requested explicitly that isn't available warns with its name ("Firejail requested but not available, falling back to application-layer"). The log names the outcome, not every backend it tried.
- **Tools working on dev, failing in service**: the service user often differs from the CLI user. Verify both have whatever sandbox-adjacent permissions are needed (Landlock: nothing; Bubblewrap: userns enabled; Docker: service user in `docker` group).
- **Slow tool invocations** on the Docker runtime: first invocation pulls the image, subsequent are fast. Pre-pull with `docker pull <image>`.

## Code reference

- Detection: `crates/zeroclaw-security/src/security/detect.rs`
- Backends: `crates/zeroclaw-security/src/security/` (`landlock.rs`, `firejail.rs`, `bubblewrap.rs`, `docker.rs`, `seatbelt.rs`)
- Schema: `RiskProfileConfig` and `DockerRuntimeConfig` in `crates/zeroclaw-config/src/schema.rs`
