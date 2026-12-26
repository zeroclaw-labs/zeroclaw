<p align="center">
  <img src="docs/assets/0x1337claw.svg" width="168" alt="0x1337Claw logo">
</p>

<h1 align="center">0x1337Claw</h1>

<p align="center">
  <strong>My personal ZeroClaw fork for terminal-first AI workflows.</strong>
</p>

<p align="center">
  <a href="#build-the-fork">Build</a> ·
  <a href="#make-it-yours">Configure</a> ·
  <a href="CONTRIBUTING.md">Develop</a> ·
  <a href="AGENTS.md">Agents</a> ·
  <a href="#security">Security</a>
</p>

I want an agent I can run from a shell, point at a model I choose, and give just enough access for the task at hand. **0x1337Claw** is where I adapt [ZeroClaw](https://github.com/zeroclaw-labs/zeroclaw) to that setup.

The [distribution build](branding/README.md) applies my branding to an isolated copy of the committed source. The Rust core, command syntax, workspace format and configuration keys stay compatible with ZeroClaw.

## Project map

| Area | Purpose |
| --- | --- |
| [ZeroClaw core](docs/book/src/contributing/architecture-map.md) | Runtime, protocols, configuration and upstream updates |
| [Branding](branding/README.md) | Product identity, Linux launcher, icons and distribution build |
| [Customizations](customizations/README.md) | Optional personal integrations and workflows |

For development on Linux, open the repository root in your editor and start
with the [short Git workflow](CONTRIBUTING.md). Coding agents should read
[AGENTS.md](AGENTS.md) before editing. The technical book describes upstream
ZeroClaw. Fork-specific setup and maintenance live here.

## Build the fork

On Linux, install the [upstream build prerequisites](docs/book/src/setup/linux.md), Node.js 24, Python 3.12+ with venv, Cairo and GNU coreutils. Use a fresh installation directory.

```sh
git clone https://github.com/pierelucas/0x1337Claw.git
cd 0x1337Claw
python3 -m venv .venv
. .venv/bin/activate
python3 -m pip install -r branding/requirements.txt
./branding/install.sh
export PATH="$HOME/.local/opt/0x1337claw:$PATH"
```

> [!IMPORTANT]
> Both commands use `~/.zeroclaw/config.toml` by default. Back up existing configuration before setup. Use the [fork rebuild instructions](branding/README.md) for updates. The original CLI updater and the dashboard update flow target upstream.

Run the [setup wizard](docs/book/src/getting-started/quickstart.md) to choose a model, provider and risk profile.

```sh
0x1337claw quickstart --agent assistant
0x1337claw agent -a assistant -m "Explain the difference between a shell alias and a function."
```

For an interactive session, omit `-m` and the message. A plain `cargo build` still builds the original ZeroClaw interface.

## Make it yours

| What you want to change | Where to start |
| --- | --- |
| Run a local model or connect a hosted API | [Providers and models](docs/book/src/providers/configuration.md) |
| Decide which actions require approval | [Security and sandboxing](docs/book/src/security/overview.md) |
| Give the agent access to files, a shell or the web | [Tools](docs/book/src/tools/overview.md) |
| Talk to the agent outside the terminal | [Messaging channels](docs/book/src/channels/overview.md) |

See the [dashboard and mobile previews](branding/README.md#interface-previews) or [start a personal extension](customizations/README.md).

## Security

A hosted provider receives the prompts and context sent to it. Review tool permissions and workspace access before letting an agent work with sensitive files.

Follow the [private reporting guidance](SECURITY.md) for fork and upstream issues.

## Upstream and license

Thanks to the ZeroClaw contributors for the runtime and documentation. This independent fork is unaffiliated with ZeroClaw Labs. The ZeroClaw name and logo belong to ZeroClaw Labs.

Licensed under [MIT](LICENSE-MIT) or [Apache 2.0](LICENSE-APACHE), at your option.

<details>
<summary>Upstream ZeroClaw installer (Unix only)</summary>

This generated command installs upstream ZeroClaw. To run 0x1337Claw, follow [Build the fork](#build-the-fork).

<!-- >>> generated:readme-unix-fast by `cargo generate installers` - do not edit <<< -->
```sh
curl -fsSL https://raw.githubusercontent.com/zeroclaw-labs/zeroclaw/master/install.sh | sh
"${CARGO_HOME:-$HOME/.cargo}/bin/zeroclaw" quickstart
```
<!-- >>> end generated:readme-unix-fast <<< -->

</details>
