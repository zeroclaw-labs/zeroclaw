# Windows

Install, update, run as a Windows scheduled task, and uninstall on Windows 10 / 11.

If you're running WSL2, you can follow the [Linux setup](./linux.md) instead; `install.sh` runs unchanged under WSL.

> **Note on `setup.bat`.** The `#6118` hard-stop failures (the 32-bit `set /a` disk-space overflow and the unescaped-parens `if/else` parse error) were fixed in [#6137](https://github.com/zeroclaw-labs/zeroclaw/pull/6137) and ship in **v0.7.4 and later**. Current releases complete normally. One caveat remains: `setup.bat --prebuilt` still checks for `cargo` before reaching the prebuilt branch, so the **manual prebuilt** path (Option 1 below) is the true no-Rust install. Building from source (Option 3) also works.

## Install

### Option 1: Prebuilt binary (recommended)

Download the latest Windows release zip, verify its `SHA256SUMS` entry, extract `zeroclaw.exe`, and put it on your `PATH`. Both downloads use the same resolved release tag. A missing or mismatched checksum stops installation before extraction.

From a PowerShell prompt:

<!-- >>> generated:windows-prebuilt-powershell by `cargo generate installers` - do not edit <<< -->
```powershell
# Installation and PATH setup are idempotent. If zeroclaw is already at the
# latest release and on the user PATH, those steps are skipped; Quickstart
# still runs at the end.
$ErrorActionPreference = 'Stop'
$tag = (Invoke-RestMethod 'https://api.github.com/repos/zeroclaw-labs/zeroclaw/releases/latest').tag_name
$ver = $tag.TrimStart('v')
$dst = "$env:USERPROFILE\.zeroclaw\bin"
$exe = "$dst\zeroclaw.exe"

$current = if (Test-Path $exe) {
    ((& $exe --version 2>$null) | Select-String -Pattern '\d+\.\d+\.\d+').Matches.Value
} else { '' }

if ($current -ne $ver) {
    & {
        param(
            [string]$ReleaseTag,
            [string]$DestinationPath = (Join-Path $env:USERPROFILE '.zeroclaw/bin')
        )

        $ErrorActionPreference = 'Stop'
        if (-not $ReleaseTag) {
            $ReleaseTag = (Invoke-RestMethod -Uri 'https://api.github.com/repos/zeroclaw-labs/zeroclaw/releases/latest').tag_name
        }
        if ($ReleaseTag -notmatch '^v[0-9]+\.[0-9]+\.[0-9]+(?:[-+][0-9A-Za-z.-]+)?$') {
            throw 'The release response did not contain a valid version tag.'
        }

        $asset = 'zeroclaw-x86_64-pc-windows-msvc.zip'
        $releaseUrl = "https://github.com/zeroclaw-labs/zeroclaw/releases/download/$ReleaseTag"
        $workDir = Join-Path ([IO.Path]::GetTempPath()) ('zeroclaw-install-' + [guid]::NewGuid().ToString('N'))
        New-Item -ItemType Directory -Path $workDir | Out-Null
        try {
            $archive = Join-Path $workDir $asset
            $manifest = Join-Path $workDir 'SHA256SUMS'
            Invoke-WebRequest -Uri "$releaseUrl/SHA256SUMS" -OutFile $manifest -UseBasicParsing
            Invoke-WebRequest -Uri "$releaseUrl/$asset" -OutFile $archive -UseBasicParsing

            $entrySuffix = '[ *]' + [regex]::Escape($asset) + '$'
            $entries = @(Get-Content -LiteralPath $manifest | Where-Object { $_ -cmatch $entrySuffix })
            if ($entries.Count -ne 1) {
                throw "SHA256SUMS must contain exactly one checksum for $asset."
            }
            if ($entries[0] -cnotmatch ('^[0-9a-fA-F]{64} ' + $entrySuffix)) {
                throw "Invalid SHA256SUMS entry for $asset."
            }
            $expected = $entries[0].Substring(0, 64)
            $actual = (Get-FileHash -LiteralPath $archive -Algorithm SHA256).Hash
            if ($actual -ne $expected) {
                throw "SHA256 mismatch for $asset. The archive was not extracted."
            }

            Write-Host "SHA256 verified: $asset ($ReleaseTag)"
            Expand-Archive -LiteralPath $archive -DestinationPath $DestinationPath -Force
        } finally {
            Remove-Item -LiteralPath $workDir -Recurse -Force
        }
    } -ReleaseTag $tag -DestinationPath $dst
}

$environment = [Environment]
$userPath = $environment::GetEnvironmentVariable('Path', 'User')
if (($userPath -split ';') -notcontains $dst) {
    $environment::SetEnvironmentVariable('Path', "$dst;$userPath", 'User')
}
if (($env:Path -split ';') -notcontains $dst) {
    $env:Path = "$dst;$env:Path"
}

& $exe quickstart
```
<!-- >>> end generated:windows-prebuilt-powershell <<< -->

For the stable behavior shared by the Windows prebuilt and source routes, see the [canonical installation paths](../getting-started/quickstart.md#install). Release availability and the PowerShell download block remain documented here because they depend on live GitHub assets.

The prebuilt zip is self-contained; Visual Studio Build Tools are required only when building from source.

After install, verify:

```powershell
zeroclaw --version    # matches the latest release
```

### Option 2: `setup.bat` (from a release)

Run from a repository checkout or unpacked source archive, which includes `scripts/install_windows_prebuilt.ps1`. Verification or download failure stops this mode; choose `--dist` explicitly if you want to build from source instead.

```cmd
setup.bat --prebuilt
```

Flags:

| Flag | Behaviour |
|---|---|
| `--prebuilt` | Download prebuilt binary from GitHub Releases (fastest once reached; current script still checks for `cargo` first) |
| `--minimal`  | Build core only (no channels, no hardware) |
| `--dist`     | Build the standard distribution for minimal/full runtime tools |
| `--default`  | Build with Cargo's default feature set |
| `--all`      | Build with every registered feature |

> ⚠️ **Known issue (current).** `setup.bat --prebuilt` still checks for `cargo` before it reaches the prebuilt branch, so Option 2 does not honor a no-Rust promise. If you don't have a Rust toolchain, use **Option 1** above.
>
> _Historical (pre-`v0.7.4`)._ Earlier releases had two hard-stop failures and an onboarding-command mismatch reported in [#6118](https://github.com/zeroclaw-labs/zeroclaw/issues/6118): a 32-bit `set /a` disk-space overflow (`Invalid number. Numbers are limited to 32-bits of precision.`), an unescaped-parens `if/else` parse error (`.[0m was unexpected at this time.`), and a final `zeroclaw init` prompt. All were fixed in [#6137](https://github.com/zeroclaw-labs/zeroclaw/pull/6137) (v0.7.4 / 0.7.5 / 0.8.0); current releases print `zeroclaw quickstart` and complete normally.

### Option 3: From source

Requires Rust (`rustup`) and Visual Studio Build Tools:

```cmd
git clone https://github.com/zeroclaw-labs/zeroclaw
cd zeroclaw
cargo install --locked --path .
zeroclaw quickstart
```

### Native runtime shell

When `[runtime].shell` is omitted, Windows selects the first available
interpreter in this order: `pwsh`, `powershell`, then `cmd.exe`. To preserve
the legacy `cmd.exe` behavior explicitly, set:

```toml
[runtime]
shell = "cmd"
```

An explicit `pwsh` or `powershell` value is never replaced by an automatic
fallback if that interpreter is unavailable.

Under either Windows shell, an `allowed_commands` entry such as `git` means
the program found through `PATH`, and an executable written as a path
(`.\tools\git.exe`) needs an entry that spells that same path. Under `cmd.exe`,
invoke a workspace script by path (`.\build.cmd`) and allowlist that path; a
bare command is refused while a same-named script sits in the shell's working
directory. That remedy is for `cmd.exe` only: PowerShell policy's existing
refusal of `.bat` and `.cmd` files still applies.
See [Sandboxing](../security/sandboxing.md#shell-binary) for the full rules.

### Option 4: Scoop

```cmd
scoop bucket add zeroclaw https://github.com/zeroclaw-labs/scoop-zeroclaw
scoop install zeroclaw
zeroclaw quickstart
```

### Option 5: Docker

ZeroClaw publishes a Linux container image at **`ghcr.io/zeroclaw-labs/zeroclaw:latest`** (and `:vX.Y.Z` for tagged releases). On Windows, run it via Docker Desktop or via `sudo apt install docker.io` inside a WSL distro; both work, and the container behaviour is identical.

Quick start:

```powershell
# Persistent volume for config + workspace; ZeroClaw's data dir inside the container is /zeroclaw-data
docker run -d --name zeroclaw `
  --restart=unless-stopped `
  -p 42617:42617 `
  -v zeroclaw-data:/zeroclaw-data `
  ghcr.io/zeroclaw-labs/zeroclaw:latest

# Watch the first-run logs
docker logs -f zeroclaw

# Health check (no auth required)
curl http://localhost:42617/health

# (Optional) pair a client. NOTE: the published image defaults to
# `require_pairing = false`, so by default no pairing code is emitted
# and `/api/*` accepts requests without auth. To enable pairing,
# override the config (set `require_pairing = true` in
# /zeroclaw-data/.zeroclaw/config.toml inside the container) and restart;
# a one-time code is then printed to stdout on first start, after which
# clients POST it to `/pair`:
curl -X POST http://localhost:42617/pair -H 'X-Pairing-Code: <code-from-logs>'
```

**Image facts (verified against `ghcr.io/zeroclaw-labs/zeroclaw:latest`):**

- **Base:** `gcr.io/distroless/cc-debian13:nonroot` (release stage; the `dev` stage is `debian:trixie-slim`)
- **`ENTRYPOINT ["zeroclaw"]`**, `CMD ["daemon"]`: running with no args starts the daemon and gateway
- **`EXPOSE 42617`**: both the daemon and gateway listen on this port
- **Data dir:** `/zeroclaw-data` (config: `/zeroclaw-data/.zeroclaw/config.toml`, workspace: `/zeroclaw-data/workspace`). Mount a named volume or bind here for persistence; note this is **not** `/root/.zeroclaw`.
- **Pairing:** the published image defaults to `require_pairing = false`, so `/api/*` accepts requests without authentication out-of-the-box. When pairing is enabled (set `require_pairing = true` in `/zeroclaw-data/.zeroclaw/config.toml` and restart), the daemon prints a one-time code to stdout on first start, and clients then POST it to `/pair` with the `X-Pairing-Code` header before any authenticated endpoint will respond.
- **Web dashboard:** bundled and served by default in the published image. The image sets `gateway.web_dist_dir = "/usr/share/zeroclawlabs/web/dist"` and includes the built frontend there, so the gateway serves the SPA fallback out-of-the-box. The assets live **outside** the `/zeroclaw-data` mount point so a `-v …:/zeroclaw-data` volume mount cannot shadow them (ref #6400).

Build from source against the bundled Dockerfile:

```powershell
git clone https://github.com/zeroclaw-labs/zeroclaw
cd zeroclaw
docker build -t zeroclaw:local -f Dockerfile.debian .
```

**Verified on Windows + Docker:**

- **Container behaviour matches Linux.** Pulled and ran `ghcr.io/zeroclaw-labs/zeroclaw:latest` in WSL Debian on Windows 11 build 26200.8313. Image starts cleanly, gateway listens on `:42617`, `/health` returns valid JSON. With `require_pairing = true` set in config and the container restarted, the pairing-code flow on `/pair` also works as documented.
- **Docker without Docker Desktop.** `wsl --install` to enable WSL2, then `sudo apt install docker.io` inside the WSL distro, gives you the daemon directly; verified to pull and runs the published image without modification.

**Host-side best practices**: general Docker + WSL2 guidance, not zeroclaw-specific runtime claims. Sourced from Microsoft Learn and Docker's own docs where applicable:

- **Volume mounts.** Bind-mounting Windows-side paths (`-v C:/Users/...:/zeroclaw-data`) into a Linux container crosses the WSL2 ⇄ Windows filesystem boundary; Microsoft documents the layout and the cross-OS path implications in the [WSL file systems](https://learn.microsoft.com/en-us/windows/wsl/filesystems) reference. Prefer Docker named volumes (`-v zeroclaw-data:/zeroclaw-data`) or store the workspace inside the WSL filesystem (`\\wsl$\Debian\home\...`) for near-native performance.
- **Networking.** Default WSL2 networking is NAT'd, so services in the container are reachable from Windows via `localhost:<port>` after `-p` forwarding (verified on Windows 11 + WSL2). If you need to reach the container from another box on the LAN, or run multi-container setups where intra-container DNS matters, switch to mirrored mode per Microsoft's [Mirrored mode networking](https://learn.microsoft.com/en-us/windows/wsl/networking#mirrored-mode-networking) reference, by adding to `%USERPROFILE%\.wslconfig`:
  ```
  [wsl2]
  networkingMode=mirrored
  ```
- **Daemon under Docker, not Task Scheduler.** Inside the container there is no Windows Task Scheduler. Use Docker's [restart policy](https://docs.docker.com/engine/containers/start-containers-automatically/), `--restart=unless-stopped` as in the example above, for daemon-mode startup. The published image runs as PID 1 / nonroot user; the container _is_ the service; don't run `zeroclaw service install` inside it.
- **Skill sandbox via host Docker socket.** ZeroClaw's skill-execution sandbox can shell out to Docker. If you're running ZeroClaw itself in a container and want skill sandboxing to also use Docker, mount the host Docker socket so child containers run on the host daemon rather than nesting Docker-in-Docker:
  ```
  # PowerShell / cmd.exe: use a single leading slash.
  # Git Bash / MINGW: use //var/run/docker.sock to bypass MSYS path rewriting.
  -v /var/run/docker.sock:/var/run/docker.sock
  ```
  Be aware that mounting the Docker socket grants root-equivalent host access to anything inside the container; Docker's [Protect the Docker daemon socket](https://docs.docker.com/engine/security/protect-access/) page covers the trade-off. On Docker Desktop for Windows, the host socket is `\\.\pipe\docker_engine`; the bind-mount syntax above translates correctly. The pattern is general; it has not been benchmarked specifically against zeroclaw's skill sandbox in this doc.
- **Resource limits.** Docker Desktop on Windows allocates RAM/CPU via `%USERPROFILE%\.wslconfig`, which defaults to half host RAM. The full configuration surface is documented in Microsoft's [Advanced settings configuration in WSL](https://learn.microsoft.com/en-us/windows/wsl/wsl-config) reference. A reasonable starting envelope for a single-user ZeroClaw deployment is:
  ```
  [wsl2]
  memory=8GB
  processors=4
  ```
  Bump up if you're running heavy skill workloads or local LLM inference inside the same WSL distro; this is sizing guidance, not a hard requirement of the image.

## System dependencies

Windows builds use the MSVC toolchain. To build from source you need:

- Visual Studio Build Tools (or full Visual Studio) with the "Desktop development with C++" workload
- Rust stable (via `rustup`)

If you're using **Option 1**, you don't need the Rust toolchain; the binary is self-contained. Option 2 (`setup.bat --prebuilt`) is intended to use the same binary path, but the current script still checks for `cargo` before it reaches the prebuilt branch; see the known issue above.

## Running as a service

On Windows, ZeroClaw installs as a **user-scoped scheduled task** named `ZeroClaw Daemon`. There is no Windows Service / LocalSystem option in the current release; the underlying code path always installs a scheduled task, regardless of whether `zeroclaw service install` is run from an elevated or non-elevated shell.

```cmd
zeroclaw service install
zeroclaw service start
```

This creates a task in Task Scheduler (`taskschd.msc`) under your user account that starts on login. Manage it via:

```cmd
zeroclaw service status
zeroclaw service restart
zeroclaw service stop
zeroclaw service logs
```

> **About `--service-init`.** The CLI exposes a `--service-init [auto|systemd|openrc]` flag for cross-platform consistency, but on Windows it is a no-op; the scheduled-task path is always used.

Logs go to `%USERPROFILE%\.zeroclaw\logs\` (specifically, `<config_dir>/logs/` where `<config_dir>` defaults to `%USERPROFILE%\.zeroclaw\`). The task runs the ZeroClaw binary directly through an internal runner, which keeps each `daemon.stdout.log` and `daemon.stderr.log` file within 8 MiB while retaining recent output. To replace an existing task, including an older `.cmd` wrapper or this direct runner, first run `schtasks /Change /TN "ZeroClaw Daemon" /Disable`, reboot Windows, then run `zeroclaw service install`. Installation refuses to replace a task in any state except Disabled because Task Scheduler's Ready state does not prove that its processes exited; `zeroclaw service stop` alone is insufficient. The installer checks that the task is Disabled but cannot verify that Windows rebooted, so complete that step before reinstalling. The old wrapper file may remain but is no longer used. The runner restricts the config root and log files to the task account and rejects reparse-point paths, so existing paths owned by another account must be corrected before the task can start. Literal `%` signs in executable or config paths are unsupported because Task Scheduler expands them in action paths.

Windows currently attaches an empty console window to this interactive scheduled task. Leave it open while the service runs; closing it may stop the runner and daemon. Background launch without that window is tracked in [#10991](https://github.com/zeroclaw-labs/zeroclaw/issues/10991).

> **Server / multi-user installs.** Native Windows Service / LocalSystem support is on the roadmap but not yet implemented. For now, on a server box, install ZeroClaw under the account that the agent should run as; the scheduled-task path will start it on that user's login. If you need it to start before any user logs in, use **Task Scheduler → ZeroClaw Daemon → Properties → General → "Run whether user is logged on or not."**

## Update

### Manual (Option 1 path)

Re-run the PowerShell install block from **Option 1** with the new `$ver`. The new zip overwrites the existing `zeroclaw.exe` in place. Then:

```powershell
zeroclaw service restart
```

### `setup.bat`

Re-download the latest release and re-run `setup.bat --prebuilt` (or whichever flag you used originally). Then:

```cmd
zeroclaw service restart
```

### Scoop

```cmd
scoop update zeroclaw
zeroclaw service restart
```

### From source

```cmd
cd C:\path\to\zeroclaw
git pull
cargo install --locked --path . --force
zeroclaw service restart
```

## Uninstall

Stop and remove the scheduled task:

```cmd
zeroclaw service stop
zeroclaw service uninstall
```

Remove the binary:

```cmd
:: Option 1 (manual prebuilt) or setup.bat
rmdir /s /q "%USERPROFILE%\.zeroclaw\bin"

:: Option 3 (cargo install)
del "%USERPROFILE%\.cargo\bin\zeroclaw.exe"

:: Option 4 (Scoop)
scoop uninstall zeroclaw
```

Remove config, workspace, and logs (optional; this deletes conversation history):

```cmd
rmdir /s /q "%USERPROFILE%\.zeroclaw"
```

> The previous version of this doc referenced `%LOCALAPPDATA%\ZeroClaw\`; that path is **not** used by the current release; only `%USERPROFILE%\.zeroclaw\` is.

## Gotchas

- **Long paths.** Some Windows file systems still cap path lengths at 260 characters. Enable long path support if you hit `path too long` errors during a source build:
  ```
  reg add HKLM\SYSTEM\CurrentControlSet\Control\FileSystem /v LongPathsEnabled /t REG_DWORD /d 1 /f
  ```

- **SmartScreen.** The unsigned binary may trip SmartScreen on first launch from Explorer (double-click). Right-click → Properties → "Unblock" is the standard workaround until we add a signed MSI. Launching from PowerShell or `cmd.exe` typically does not trigger SmartScreen.

- **Task Scheduler stop-at-idle / battery.** By default Windows may terminate scheduled tasks on idle or battery. The installed `ZeroClaw Daemon` task disables these conditions, but if you've installed via an older release you can verify under **Task Scheduler → ZeroClaw Daemon → Properties → Conditions**:
  - "Start the task only if the computer is on AC power": unchecked
  - "Stop if the computer switches to battery power": unchecked
  - "Start the task only if the computer is idle for…": unchecked

- **Killing the daemon frees its port at once.** A `zeroclaw daemon` or `zeroclaw gateway start` process places itself in a Windows job object that terminates every process it spawned (browser sessions, MCP servers, shell commands) when the daemon itself ends, however it ends. Those processes used to survive a Task Manager or `taskkill /F` kill and keep the gateway port bound until they exited by themselves. The post-upgrade self-respawn opts out of the job, so it still outlives the daemon. On a host that refuses the job, the daemon logs a warning and runs unconfined, as before.

- **OpenSSH password auth.** If you're driving Windows over SSH and pubkey isn't accepted, drop your key into `C:\Users\<user>\.ssh\authorized_keys` (regular user) or `C:\ProgramData\ssh\administrators_authorized_keys` (when logged in as a member of `Administrators`).

## Next

- [Service management](./service.md)
- [Quick start](../getting-started/quickstart.md)
- [Operations → Overview](../ops/overview.md)
