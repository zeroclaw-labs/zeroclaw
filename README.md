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
  <a href="docs/book/src/architecture/overview.md">Architecture</a> ·
  <a href="#security">Security</a>
</p>

I want an agent I can run from a shell, point at a model I choose, and give just enough access for the task at hand. **0x1337Claw** is where I adapt [ZeroClaw](https://github.com/zeroclaw-labs/zeroclaw) to that setup.

For now, the fork has its own branding and keeps the upstream Rust runtime. My first priorities are provider defaults, the tools available to each agent, and which actions need my approval.

## Build the fork

Use Rust 1.96 or newer. Build from this checkout to run the fork.

```sh
git clone https://github.com/pierelucas/0x1337Claw.git
cd 0x1337Claw
cargo build --release
```

> [!IMPORTANT]
> The executable is still called `zeroclaw`. If you already use ZeroClaw, back up `~/.zeroclaw/config.toml` before setup. Both builds use the same default configuration.

Run the [setup wizard](docs/book/src/getting-started/quickstart.md) and choose a provider, model and risk profile. This example names the agent `assistant`.

```sh
./target/release/zeroclaw quickstart --agent assistant
```

Send a first message from the same directory.

```sh
./target/release/zeroclaw agent -a assistant -m "Explain the difference between a shell alias and a function."
```

For an interactive session, omit `-m` and the message.

## Make it yours

| What you want to change | Where to start |
| --- | --- |
| Run a local model or connect a hosted API | [Providers and models](docs/book/src/providers/configuration.md) |
| Decide which actions require approval | [Security and sandboxing](docs/book/src/security/overview.md) |
| Give the agent access to files, a shell or the web | [Tools](docs/book/src/tools/overview.md) |
| Talk to the agent outside the terminal | [Messaging channels](docs/book/src/channels/overview.md) |

For code changes, use the [architecture map](docs/book/src/contributing/architecture-map.md) to find the relevant crate and the [contribution guide](docs/book/src/contributing/how-to.md) for validation steps.

## Security

A hosted provider receives the prompts and context sent to it. Review tool permissions and workspace access before letting an agent work with sensitive files.

[SECURITY.md](SECURITY.md) lists upstream reporting channels. Keep vulnerability details out of public issues.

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
