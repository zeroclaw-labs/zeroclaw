# Troubleshooting

Common failure modes, in the order you're likely to encounter them.

First stop for any issue:

<div class="os-tabs-src">

#### sh

```sh
zeroclaw doctor
```

</div>

Runs a series of checks and prints a summary. Most of what follows is the detailed version of what `doctor` flags.

---

## Install-time

### `cargo` not found

<div class="os-tabs-src">

#### sh

```sh
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
```

</div>

Or pass `--prebuilt` to `install.sh` / `setup.bat` to skip Rust entirely.

### Missing build dependencies (Linux)

Install the baseline toolchain for your distro, then re-run `./install.sh`:

<div class="os-tabs-src">

#### Debian/Ubuntu

```sh
sudo apt install build-essential pkg-config
```

#### Fedora/RHEL

```sh
sudo dnf group install development-tools && sudo dnf install pkg-config
```

#### Arch

```sh
sudo pacman -S base-devel
```

</div>

Full per-distro list: [Setup → Linux](../setup/linux.md).

### Build OOMs on low-RAM hosts

Building ZeroClaw from source is memory-hungry, mostly during the final link. `install.sh` already adapts to this automatically when it builds from source:

{{#include ../_snippets/hardware-lowmem-lto.md}}

If you still run out of memory, or you are not building through `install.sh`:

1. **Use a prebuilt**: `./install.sh --prebuilt` skips the toolchain and downloads from GitHub Releases.
2. **Cross-compile on a bigger machine and copy the binary.**
3. **Pick a lighter build profile**: `cargo build --profile release-fast` (more codegen parallelism, lighter link) or `--profile ci` (thin LTO, fastest/lowest-memory).
4. **Serialise the build**: `CARGO_BUILD_JOBS=1 cargo build --release --locked`.
5. **Add swap** (works for RAM, costs disk, check you have both).

For the Raspberry Pi specifics, see [Raspberry Pi setup → build](../hardware/raspberry-pi-setup.md#step-3-build).

### Build is very slow

Build time scales with the features you enable. The Matrix E2EE stack (`matrix-sdk`, `ruma`, `vodozemac`) and the `aws-lc-sys` native crypto build are not in the default feature set: `channel-matrix` pulls in both, and `channels-full` pulls in `aws-lc-sys`. If you enabled features you don't need, drop them first.

To build less than the default set, build the agent runtime alone:

<div class="os-tabs-src">

#### sh

```sh
cargo build --release --locked --no-default-features --features agent-runtime
```

</div>

This leaves out the other default features: `default-channels`, `gateway`, `acp-bridge`, `observability-prometheus`, and `schema-export`. Add back what you use by extending the list, for example `--features "agent-runtime,gateway,channel-telegram"`. [Channels overview](../channels/overview.md) lists the per-channel flags.

Or check what's happening:

<div class="os-tabs-src">

#### sh

```sh
cargo check --timings
# report at target/cargo-timings/cargo-timing.html
```

</div>

### `zeroclaw: command not found` after install

`cargo install` puts binaries in `~/.cargo/bin/`. Add to PATH:

<div class="os-tabs-src">

#### sh

```sh
export PATH="$HOME/.cargo/bin:$PATH"
```

</div>

Persist in your shell profile.

---

## Quickstart

### Quickstart won't overwrite an existing config

`zeroclaw quickstart` does not have a `--force` flag, it intentionally leaves an existing install alone. To run a fresh quickstart on a stale install, delete the directory and start over:

<div class="os-tabs-src">

#### sh

```sh
rm -rf ~/.zeroclaw
zeroclaw quickstart
```

</div>

Or, to edit a single stale field instead of wiping everything, use `zeroclaw config set <key> <value>` directly.

### Homebrew install: config path mismatch

Homebrew installs prefer `$HOMEBREW_PREFIX/var/zeroclaw/` (so `brew services` works) while the default config dir is `~/.zeroclaw/`. Set `ZEROCLAW_WORKSPACE` to the Homebrew path before running quickstart so the two paths line up:

<div class="os-tabs-src">

#### sh

```sh
export ZEROCLAW_WORKSPACE="$HOMEBREW_PREFIX/var/zeroclaw"
zeroclaw quickstart
```

</div>

Or manually symlink once:

<div class="os-tabs-src">

#### sh

```sh
ln -s "$HOMEBREW_PREFIX/var/zeroclaw" ~/.zeroclaw
```

</div>

---

## Runtime

### OpenAI Codex subscription auth warns about config or streaming

Symptoms:

- The agent's `model_provider = "openai.<alias>"` points at a Codex entry, but runs still feel misconfigured
- Config loading warns about unknown top-level fields like `api_key` / `api_url` (those belong on the provider entry, not at the file root)
- Agent logs `provider streaming failed, falling back to non-streaming chat`

Checks (substitute `<alias>` with the configured agent alias from `[agents.<alias>]`):

For an OpenAI Codex subscription, set `requires_openai_auth = true` on the provider alias and leave `api_key` unset; the runtime uses the stored Codex login. Get the subscription credential from the vendor's own login flow. See [Provider Configuration → OAuth and subscription auth](../providers/configuration.md#oauth-and-subscription-auth) for the full credential model. Then test:

<div class="os-tabs-src">

#### sh

```sh
zeroclaw agent -a <alias> -m "hello"
```

</div>

Notes:

- `requires_openai_auth = true` on the alias (with `api_key` unset) selects the subscription path; surround it with the canonical agent + risk profile from the [Minimal working example](../providers/configuration.md#minimal-working-example).
- `api_key` / `uri` on the alias entry are only needed for custom OpenAI-compatible gateways or other explicit endpoint overrides.
- The streaming-disabled warning by itself is not an auth failure; ZeroClaw retries the request in non-streaming mode.

### Daemon starts, then immediately exits

Check journald / the platform log (see [Logs & observability](./observability.md)) for the actual error. Common causes:

- **Invalid config**: `zeroclaw config list` to print resolved values, `zeroclaw config schema` to see the expected shape
- **Port conflict**: another process on `42617`; change `[gateway] port` or free the port
- **Missing secrets**: encrypted secrets store can't decrypt because the key file is gone; restore from backup or re-run onboarding

### Daemon keeps restarting

`systemctl --user status zeroclaw` shows the last exit. If it's a config error, it stopped restarting (exit 2) and you need to fix the config. If it's a panic, the unit retries every 10 s.

Enable debug logging and catch the next failure:

<div class="os-tabs-src">

#### sh

```sh
zeroclaw service stop
RUST_LOG=debug zeroclaw daemon
```

</div>

### Agent ignores rules written near the end of AGENTS.md

On agent-loop and channel turns (CLI `zeroclaw agent`, daemon channels, delegate steps) with `compact_context` on (the default for a runtime profile that leaves it unset), each workspace bootstrap file (`AGENTS.md`, `SOUL.md`, `TOOLS.md`, `IDENTITY.md`, `USER.md`, plus `BOOTSTRAP.md` when present and `MEMORY.md` on turns with memory) is cut at 6000 characters before it reaches the model. The file looks complete on disk and the model sees a truncation marker, so rules past the cut are followed only when the agent happens to read the file mid-session. ACP (ZeroCode) sessions use a separate loader with a 20000-character cap per file and are not affected by this setting.

The 6000-character cut is per file. The whole-prompt budget `max_system_prompt_chars` (default 50000 characters; set it to `0` in the agent's runtime profile to opt out and leave the prompt uncapped) is applied afterwards and can cut further, including the marker; the documented `local_small` profile combines the 6000 per-file cap with an 8000-character whole-prompt budget.

To see it, run `zeroclaw doctor`: it prints a `[workspace]` warning per over-cap file with retained, total and discarded counts, and is the repeatable check. The daemon log carries the same counts once per process under `agent.bootstrap_file_truncated` when a file is first cut and again whenever its size changes; logs are best-effort, so the absence of the line in a recent trace does not mean the file fits.

Fix it by shortening the file, or set `compact_context = false` in the agent's runtime profile (the cap becomes 20000 characters). An agent with no `runtime_profile` needs one created and assigned first. `prompt_injection_mode` controls skills, not this cap.

### Gateway unreachable

<div class="os-tabs-src">

#### sh

```sh
curl -sv http://localhost:42617/health
```

</div>

If connection refused: daemon isn't running, or it's bound to a different interface. Check `[gateway] host` / `port` in config.

If 403 / 401: pairing not completed or token expired. Run the pairing flow again.

---

## Channels

### Telegram: `terminated by other getUpdates request`

Two processes are polling the same bot token. Telegram only allows one poller at a time.

Fix: stop all but one `zeroclaw daemon` / `zeroclaw channel start` using that token.

### Discord / Slack auth failures

Discord tokens expire if you regenerate them in the Developer Portal. Slack bot tokens don't expire but can be revoked. Check the bot is still installed in the target workspace/guild.

For either:

<div class="os-tabs-src">

#### sh

```sh
zeroclaw channel doctor
```

</div>

### SOP fan-in is not covered by `channel doctor`

`zeroclaw channel doctor` constructs transport adapters without the daemon's live SOP engine and
audit handles. It can check ordinary channel transports, but it does not prove that MQTT,
filesystem, or AMQP SOP dispatch can start a run. For those sources, start `zeroclaw daemon` with
the SOP runtime enabled (`sop.sops_dir` set to a non-empty value; unset by default, which disables it; the documented value is `shared/sops`), then inspect the source connection and `SOP ingress` log events. An AMQP
channel using `dispatch = "sop"` or `"sop_and_agent_loop"` fails closed at daemon startup when the
SOP handles are unavailable; it is intentionally omitted from the doctor work list in that state.

### Matrix: "unknown device"

If you re-onboarded without keeping device keys, the homeserver sees a new device that hasn't been verified. Re-verify from another logged-in client, or reset the key store:

<div class="os-tabs-src">

#### sh

```sh
rm -rf ~/.zeroclaw/workspace/matrix-crypto
# re-run pairing flow on next channel start
```

</div>

### IMAP polling stopped

Most often an auth failure, provider rotated the password or the app-password expired. Check:

<div class="os-tabs-src">

#### sh

```sh
journalctl --user -u zeroclaw -n 200 | grep -i imap
```

</div>

---

## Providers

### "Connection timed out" to Ollama

- Ollama daemon not running: `systemctl status ollama` (Linux), `brew services list` (macOS)
- Wrong URL in config, from inside a container, `localhost:11434` doesn't reach the host; use `host.docker.internal` or the host's LAN IP
- Firewall blocking port 11434, rare locally, common on shared LANs

### Anthropic / OpenAI 401

API key invalid or expired. Regenerate at the provider's dashboard, update in `[providers.models.<name>] api_key`, restart the service.

If using OAuth (`sk-ant-oat*`), the OAuth token may have expired. OAuth-issued tokens are longer-lived but not infinite. Re-authenticate.

### Semantic memory recall misses relevant entries

Check the embedding model's expected query format. If the model expects a
prefix for search queries, configure it under `[memory]` in `config.toml`.
For a model that expects `query:` followed by a space, use this setting.

```toml
[memory]
embedding_query_prefix = "query: "
```

Include any spaces or line breaks the model expects between the prefix and the
query. SQLite and Qdrant apply the prefix to vector recall. SQLite's keyword
search uses the original query.

Restart ZeroClaw after changing the prefix. Stored memories are embedded from
their original text, so you can reuse existing vectors when only the prefix
changes. To restore the default query format, remove the key and restart.

---

## Tools

### Shell commands "blocked by policy"

Expected behaviour at `Supervised` autonomy for unknown commands. Either:

- Approve inline when prompted
- Add the command to `[autonomy] allowed_commands`
- Raise autonomy to `Full` if you trust the context

See [Security → Autonomy levels](../security/autonomy.md).

### Tool invocations fail inside Docker sandbox

- Container image isn't pulled, run `docker pull <image>` for the image the sandbox uses. That is `sandbox_image` on the active risk profile (`[risk_profiles.<name>].sandbox_image`), or `alpine:latest` when it is unset
- Docker daemon not reachable from the ZeroClaw user, check `docker info`
- Tool needs a device that's not passed through, extend `allow_devices`

### Browser tool hangs on first use

Playwright downloads Chromium (~150 MB) on first launch. Let it finish. If it keeps hanging, check disk space and proxy config.

---

## Service mode

### Service installed but shows inactive

<div class="os-tabs-src">

#### sh

```sh
zeroclaw service start
zeroclaw service status
```

</div>

Use `zeroclaw service logs` to tail the installed service logs. Add `--follow` to stream new entries or `--lines <count>` to change how much history is shown. If the wrapper is unavailable or you need to inspect the platform directly, use:

- Linux: `journalctl --user -u zeroclaw.service -f`
- macOS: `log stream --predicate 'process == "zeroclaw"'`
- If you are running `zeroclaw daemon` directly in a terminal, use that foreground output instead of service log commands.

If that succeeds interactively but the service dies in the background, it's almost always config or permissions, read the journal:

<div class="os-tabs-src">

#### sh

```sh
journalctl --user -u zeroclaw --since "5 minutes ago"
```

</div>

### Service can't find config

The service and CLI may resolve config differently if they run as different users or with different env vars. Force-print the path the daemon sees:

<div class="os-tabs-src">

#### sh

```sh
zeroclaw config list
```

</div>

If the paths differ between `zeroclaw config list` (as you) and the service (as its user), either:

- Set `ZEROCLAW_CONFIG_DIR` in the service unit's `Environment=`
- Run the service as you (lingering-enabled user service)
- Copy/symlink the config to the path the service expects

---

## Still stuck?

Gather diagnostics and file an issue:

<div class="os-tabs-src">

#### sh

```sh
zeroclaw --version
zeroclaw doctor
zeroclaw channel doctor
journalctl --user -u zeroclaw --since "1 hour ago" > zeroclaw-log.txt
```

</div>

Sanitise `zeroclaw-log.txt` (redact channel tokens if any slipped through, they shouldn't) and attach it to the issue. See [Contributing → Communication](../contributing/communication.md) for where.

## See also

- [Logs & observability](./observability.md)
- [Service & daemon](./service.md)
- [Setup → Service management](../setup/service.md)
- [Reference → Config](../reference/config.md)
