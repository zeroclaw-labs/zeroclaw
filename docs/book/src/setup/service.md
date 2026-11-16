# Service Management

Neuro ships with first-class service integration for systemd (Linux), launchctl (macOS), and Task Scheduler (Windows). All three are driven by one CLI surface:

<div class="os-tabs-src">

#### sh

```sh
neuro service install     # register the service
neuro service start       # start it
neuro service stop        # stop it
neuro service restart     # stop + start
neuro service status      # running / stopped, last exit code
neuro service uninstall   # remove it
```

</div>

The platform-specific backends are implemented in `crates/neuro-runtime/src/service/`. You don't have to think about them, but knowing what they produce helps when debugging.

## Linux: systemd

`neuro service install` writes a user-scoped unit at `~/.config/systemd/user/neuro.service`.

The unit:

- `Type=simple` with the agent process staying in the foreground
- `ExecStart={cargo-bin}/neuro daemon`
- `Restart=always` with `RestartSec=3`
- `Environment=HOME=%h` and `PassEnvironment=DISPLAY XDG_RUNTIME_DIR` so headless browser tools can create profile/cache dirs and reach the user session
- `WantedBy=default.target`

### Manual control (systemd)

<div class="os-tabs-src">

#### sh

```sh
systemctl --user start neuro
systemctl --user stop neuro
systemctl --user status neuro
systemctl --user enable neuro     # start on login
```

</div>

### Logs

<div class="os-tabs-src">

#### sh

```sh
journalctl --user -u neuro -f        # follow
journalctl --user -u neuro --since "1h ago"
```

</div>

### Environment overrides (systemd)

Use a user-service override when the daemon needs environment variables that are not present in your interactive shell:

<div class="os-tabs-src">

#### sh

```sh
systemctl --user edit neuro.service
```

</div>

For example, a Bedrock profile that uses `credential_process` needs `AWS_PROFILE` in the service environment:

```ini
[Service]
Environment=AWS_PROFILE=neuro-bedrock
```

After saving the override, reload and restart the user service:

<div class="os-tabs-src">

#### sh

```sh
systemctl --user daemon-reload
systemctl --user restart neuro
journalctl --user -u neuro -f
```

</div>

The generated user service sets `HOME=%h`, so provider code that reads files under the service user's home directory can resolve paths such as `~/.aws/config`. If an override references an executable, use an absolute path; systemd services often run with a smaller `PATH` than an interactive shell.

### Starting before user login

The CLI only ever writes a user-scoped unit (`systemctl --user`), which by default starts at login and stops at logout. To keep Neuro running on a headless box without an active session, enable lingering for the service user:

<div class="os-tabs-src">

#### sh

```sh
sudo loginctl enable-linger $USER
systemctl --user enable --now neuro
```

</div>

If you need a true system-scope unit (root-owned, `/etc/systemd/system/`, dedicated service account, or hardware groups via `SupplementaryGroups`), the CLI does not generate one; adapt the system-level template at [`scripts/neuro.service`](https://github.com/dimaneuron/neuro/blob/master/scripts/neuro.service) and install it yourself. On OpenRC hosts, `sudo neuro service install` does provision a dedicated `neuro` user and system paths (see below).

## Linux: OpenRC

Detected automatically when `/run/openrc` exists (Alpine, some Gentoo configs).

<div class="os-tabs-src">

#### sh

```sh
neuro service install   # writes /etc/init.d/neuro
rc-service neuro start
rc-update add neuro default    # start on boot
```

</div>

## macOS: LaunchAgent

`neuro service install` writes `~/Library/LaunchAgents/com.neuro.daemon.plist` and loads it.

<div class="os-tabs-src">

#### sh

```sh
launchctl list | grep neuro
launchctl unload ~/Library/LaunchAgents/com.neuro.daemon.plist
launchctl load ~/Library/LaunchAgents/com.neuro.daemon.plist
```

</div>

Logs go to `<config-dir>/logs/` as `daemon.stdout.log` and `daemon.stderr.log` (for a default install, `~/.neuro/logs/`). Homebrew installs write to `$HOMEBREW_PREFIX/var/neuro/logs/` instead.

### Homebrew-managed

If installed via Homebrew, `brew services` is the preferred interface:

<div class="os-tabs-src">

#### sh

```sh
brew services start neuro
brew services restart neuro
brew services info neuro
```

</div>

Don't mix `neuro service` CLI commands with `brew services`, pick one. Both end up writing a plist; having both around confuses `launchctl`.

## Windows: Task Scheduler

`neuro service install` creates a per-user scheduled task named **Neuro Daemon**:

- Trigger: at logon (`/SC ONLOGON`)
- Run level: `LIMITED` (runs as the current user, not elevated)
- Action: runs the install wrapper `neuro-daemon.cmd`, which launches `neuro daemon`

Verify in Task Scheduler GUI (`taskschd.msc`) under Task Scheduler Library → Neuro Daemon.

Logs go to `<config-dir>\logs\` as `daemon.stdout.log` and `daemon.stderr.log` (for a default install, `%USERPROFILE%\.neuro\logs\`):

<div class="os-tabs-src">

#### cmd

```cmd
type %USERPROFILE%\.neuro\logs\daemon.stdout.log
```

</div>

### Manual control (Task Scheduler)

The task is driven through `neuro service start|stop|status`, which wrap `schtasks /Run`, `/End`, and `/Query` against the **Neuro Daemon** task. You can also manage it directly:

<div class="os-tabs-src">

#### cmd

```cmd
schtasks /Run /TN "Neuro Daemon"
schtasks /End /TN "Neuro Daemon"
schtasks /Query /TN "Neuro Daemon" /FO LIST
```

</div>

The CLI installs only a per-user ONLOGON task; it does not register a `LocalSystem` Windows Service. For a true system service, wrap the binary with a third-party supervisor (e.g. NSSM) yourself.

## Config path resolution

The service reads config from whichever directory resolved at install time. Precedence (first match wins):

1. `$NEURO_CONFIG_DIR` (config lives directly under `$NEURO_CONFIG_DIR`)
2. `$NEURO_DATA_DIR`
3. `$NEURO_WORKSPACE` (**deprecated**, prefer `NEURO_DATA_DIR`; resolves either `$NEURO_WORKSPACE` or the legacy sibling `.neuro/`)
4. On macOS only, the Homebrew config dir (`$HOMEBREW_PREFIX/var/neuro/`) when installed via Homebrew
5. Default `~/.neuro/` (Linux/macOS) or `%USERPROFILE%\.neuro\` (Windows)

`NEURO_CONFIG_DIR` overrides everything; setting it alongside `NEURO_DATA_DIR` or `NEURO_WORKSPACE` logs a warning and ignores the others.

If your service seems to ignore config changes, check which path the daemon resolved against, `neuro status` reports the active config file, and the runtime logs a resolution-source line at startup:

<div class="os-tabs-src">

#### sh

```sh
neuro status
```

</div>

The output includes the config file path it resolved against.

## Auto-update

The service does **not** auto-update. That's deliberate; you pick when to take new code. Subscribe to the GitHub release feed or the Discord `#releases` channel (see [Contributing → Communication](../contributing/communication.md)).

## See also

- [Linux setup](./linux.md), [macOS setup](./macos.md), [Windows setup](./windows.md)
- [Operations → Logs & observability](../ops/observability.md)
- [Operations → Troubleshooting](../ops/troubleshooting.md)
