# Linux

Install, update, run as a service, and uninstall, all Linux distributions.

## Install

```sh
./install.sh
```

That is the whole install. Run it from a clone, or pipe it from `curl`:

<div class="os-tabs-src">

#### sh

<!-- >>> generated:unix-fast-command by `cargo generate installers` - do not edit <<< -->
```sh
curl -fsSL https://raw.githubusercontent.com/dimaneuron/neuro/master/install.sh | sh
```
<!-- >>> end generated:unix-fast-command <<< -->

</div>

The [canonical installation paths](../getting-started/quickstart.md#install) explain the fast and guided routes, source fallback, app selection, PATH handoff, and the next Quickstart step.

### Homebrew (Linuxbrew)

<div class="os-tabs-src">

#### sh

```sh
brew install neuro
```

</div>

Homebrew-on-Linux installs follow Homebrew's service path convention, your workspace lives under `$HOMEBREW_PREFIX/var/neuro/` instead of `~/.neuro/`. See [Service management](./service.md) for why this matters.

### NixOS

The upstream flake provides the Neuro CLI. With Nix and flakes enabled:

```sh
nix run github:dimaneuron/neuro -- --version
```

See [NixOS](./nixos.md) for source builds, the Nixpkgs package, and the
multi-instance NixOS service module. For prebuilt binaries, use the installer
described above.

### CLI-only build (servers)

For a server that only runs agents and channels, install the CLI-only build:
the standard features without the dashboard and the web gateway.

<div class="os-tabs-src">

#### sh

```sh
curl -fsSL https://raw.githubusercontent.com/dimaneuron/neuro/master/install.sh | sh -s -- --cli-only
```

</div>

The installer downloads the pre-built CLI-only archive
(`neuro-<triple>-cli-only.tar.gz`); if the release does not publish it for your
platform, it says so and you can re-run without `--cli-only`. In a CLI-only
build:

- `neuro gateway` and `neuro desktop` say that the dashboard needs the
  standard build, and `neuro status` shows the web UI as not included.
- Channels that receive webhooks, such as `webhook` and Lark, keep their own
  listeners.
- `neuro update` stays CLI-only: it installs the matching CLI-only archive,
  and explains the choice if the release does not publish one (re-run the
  installer with `--cli-only` once it does). `neuro update --standard`
  switches to the standard build, which adds the dashboard and web gateway; the daemon then starts the
  gateway, by default on `127.0.0.1:42617` with pairing required.
- There is no gateway pairing for remote clients. Run zerocode on the server
  over SSH, or connect with an OIDC token; see
  [Remote setup](../zerocode/remote.md#bearer-token-required-for-every-connection).

## System dependencies

The core binary is statically linked where possible. Some features require system libraries:

| Feature | Package (Debian/Ubuntu) | Package (Arch) | Package (Fedora) |
|---|---|---|---|
| Docs translation (`cargo mdbook sync`) | `gettext` | `gettext` | `gettext` |
| Browser tool (playwright) | `libnss3`, `libatk1.0-0`, `libcups2` (see `playwright --help`) | `nss`, `atk`, `cups` | `nss`, `atk`, `cups` |
| Audio (TTS, voice channels) | `libasound2-dev` | `alsa-lib` | `alsa-lib-devel` |

The hardware feature (GPIO / I2C / SPI on a Pi) uses the pure-Rust `rppal` driver and needs no extra system library; it talks to `/dev/gpiomem`, `/dev/spidev*`, and `/dev/i2c-*` directly. What it does need is device access: enable the SPI/I2C interfaces and put the service user in the `gpio`, `spi`, and `i2c` groups (see [SBC / Raspberry Pi](#sbc--raspberry-pi) below).

Most deployments don't need any of these.

## Running as a service

Systemd is the default. OpenRC is detected and supported as a fallback.

<div class="os-tabs-src">

#### sh

```sh
neuro service install
neuro service start
neuro service status
```

</div>

Logs go to the systemd journal by default:

<div class="os-tabs-src">

#### sh

```sh
journalctl --user -u neuro -f
```

</div>

Full details: [Service management](./service.md).

### SBC / Raspberry Pi

On a Raspberry Pi or similar SBC, build with the hardware feature:

<div class="os-tabs-src">

#### sh

```sh
./install.sh --source --features hardware
```

</div>

For hardware access without running as root, the service user needs the `gpio`, `spi`, and `i2c` groups. The user-level unit that `neuro service install` writes does not set these; use `sudo neuro service install --system`, which runs as the dedicated `neuro` account and adds whichever of those groups actually exist on the host to `SupplementaryGroups`. Groups that are absent are omitted rather than named blindly, so the unit does not fail to start on a machine without them. The older system-level Pi template at [`scripts/neuro.service`](https://github.com/dimaneuron/neuro/blob/master/scripts/neuro.service) sets the same groups and remains available for hand-adapted units. Either way, verify your user is in those groups:

<div class="os-tabs-src">

#### sh

```sh
getent group gpio spi i2c
sudo usermod -aG gpio,spi,i2c $USER
# re-login for group changes to take effect
```

</div>

## Update

Standard release updates carry the native adapters for both minimal and full
tool settings. Full stays the default for new and existing installations,
including configurations without `[tools]`. Minimal, eleven tools in Chat and
eight in Code/ACP, is opt-in through `optional = []`. Explicit selections are
preserved; named entries select individual extras. Full preserves existing
integration prerequisites and
permission gates. Plain Cargo-default source builds, including a Homebrew formula
that uses only those defaults, can still omit adapters. See
[minimal/full tools and build recovery](../tools/overview.md#builds-and-upgrade-path).

Re-run the installer, it detects the existing install and upgrades in place
(add `--cli-only` for a [CLI-only build](#cli-only-build-servers)):

<div class="os-tabs-src">

#### sh

```sh
curl -fsSL https://raw.githubusercontent.com/dimaneuron/neuro/master/install.sh | sh -s -- --skip-quickstart
```

</div>

Or from a clone:

<div class="os-tabs-src">

#### sh

```sh
cd /path/to/neuro
git pull
./install.sh --skip-quickstart
```

</div>

If installed via Homebrew instead:

<div class="os-tabs-src">

#### sh

```sh
brew update && brew upgrade neuro
```

</div>

After updating, restart the service:

<div class="os-tabs-src">

#### sh

```sh
neuro service restart
```

</div>

## Uninstall

If you installed with the bootstrap script, use the same script to uninstall:

<div class="os-tabs-src">

#### sh

```sh
./install.sh --uninstall
```

</div>

Stop and remove the service:

<div class="os-tabs-src">

#### sh

```sh
neuro service stop
neuro service uninstall
```

</div>

Remove the binary:

<div class="os-tabs-src">

#### sh

```sh
# cargo install / bootstrap
rm ~/.cargo/bin/neuro

# Homebrew
brew uninstall neuro
```

</div>

Remove config and workspace (optional: this deletes conversation history):

<div class="os-tabs-src">

#### sh

```sh
rm -rf ~/.neuro ~/.config/neuro
```

</div>

## Next

- [Service management](./service.md): systemd unit details, logs, auto-start
- [Quickstart](../getting-started/quickstart.md): once installed, getting talking
- [Operations → Overview](../ops/overview.md): running in production
