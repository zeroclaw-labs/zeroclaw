# macOS

Install, update, run as a LaunchAgent, and uninstall on macOS (Intel or Apple Silicon).

## Install

```sh
./install.sh
```

That is the whole install. Run it from a clone, or pipe it from `curl`:

<div class="os-tabs-src">

#### sh

```sh
curl -fsSL https://raw.githubusercontent.com/dimaneuron/neuro/master/install.sh | bash
```

</div>

The installer picks a prebuilt binary or builds from source (interactive by default), installs to `~/.cargo/bin/neuro`, and offers to run [`neuro quickstart`](../getting-started/quickstart.md) for first-time setup. Pass `--help` for the full flag reference, or `--skip-quickstart` to install only.

### Homebrew

<div class="os-tabs-src">

#### sh

```sh
brew install neuro
```

</div>

Gets you `brew services` integration. Binary lives at `$HOMEBREW_PREFIX/bin/neuro`.

**Workspace location gotcha:** with Homebrew, the service user and the CLI user may be different, so the workspace lives at `$HOMEBREW_PREFIX/var/neuro/` rather than `~/.neuro/`. Point CLI invocations at the same workspace:

<div class="os-tabs-src">

#### sh

```sh
export NEURO_WORKSPACE="$HOMEBREW_PREFIX/var/neuro"
```

</div>

Add that to your shell profile if you want it permanent.

## System dependencies

Most features work with a stock macOS install. Optional extras:

| Feature | Install |
|---|---|
| Docs translation | `brew install gettext` |
| Browser tool | Playwright pulls Chromium automatically on first use |
| Hardware | No native GPIO on macOS; use a USB peripheral like Aardvark. See [Hardware → Aardvark](../hardware/aardvark.md) |
| iMessage channel | Requires macOS 11+. See [Channels → Other chat platforms](../channels/chat-others.md) |

## Running as a service

<div class="os-tabs-src">

#### sh

```sh
neuro service install   # writes ~/Library/LaunchAgents/com.neuro.daemon.plist
neuro service start
neuro service status
```

</div>

Logs go to `~/.neuro/logs/` (Homebrew installs: `$HOMEBREW_PREFIX/var/neuro/logs/`):

<div class="os-tabs-src">

#### sh

```sh
tail -f ~/.neuro/logs/daemon.stdout.log
```

</div>

For Homebrew installs, prefer:

<div class="os-tabs-src">

#### sh

```sh
brew services start neuro
brew services info neuro
```

</div>

Both methods produce the same end state, a loaded LaunchAgent that starts on login. Pick one and stick with it.

Full details: [Service management](./service.md).

## Update

Re-run the installer, it detects the existing install and upgrades in place:

<div class="os-tabs-src">

#### sh

```sh
curl -fsSL https://raw.githubusercontent.com/dimaneuron/neuro/master/install.sh | bash -s -- --skip-quickstart
neuro service restart
```

</div>

Or from a clone:

<div class="os-tabs-src">

#### sh

```sh
cd /path/to/neuro
git pull
./install.sh --skip-quickstart
neuro service restart
```

</div>

If installed via Homebrew instead:

<div class="os-tabs-src">

#### sh

```sh
brew update && brew upgrade neuro
brew services restart neuro
```

</div>

## Uninstall

<div class="os-tabs-src">

#### sh

```sh
# stop and unregister the service
neuro service stop
neuro service uninstall

# Homebrew
brew uninstall neuro

# bootstrap / cargo
rm ~/.cargo/bin/neuro
```

</div>

Remove config and workspace (optional: this deletes conversation history):

<div class="os-tabs-src">

#### sh

```sh
# Homebrew workspace
rm -rf "$HOMEBREW_PREFIX/var/neuro"

# Default workspace (includes logs at ~/.neuro/logs)
rm -rf ~/.neuro ~/.config/neuro
```

</div>

## Gotchas

- **Homebrew config path mismatch.** The `brew services` daemon reads config from `$HOMEBREW_PREFIX/var/neuro/`, not `~/.neuro/`. If your service is reading stale config, check which one the daemon sees and set `NEURO_WORKSPACE` accordingly.
- **First launch of the browser tool** downloads Chromium (~150 MB) via Playwright.
- **Apple Silicon** and **Intel** builds are both released. The bootstrap script auto-detects. Homebrew auto-selects.

## Next

- [Service management](./service.md)
- [Quickstart](../getting-started/quickstart.md)
- [Operations → Overview](../ops/overview.md)
