# 0x1337Claw

**A lightweight, customizable, local-first AI agent forked from ZeroClaw.**

[![CI](https://github.com/pierelucas/0x1337Claw/actions/workflows/ci.yml/badge.svg?branch=master)](https://github.com/pierelucas/0x1337Claw/actions/workflows/ci.yml)
[![License](https://img.shields.io/badge/license-MIT%20OR%20Apache%202.0-blue.svg)](LICENSE-MIT)
[![Rust](https://img.shields.io/badge/rust-edition%202024-orange?logo=rust)](https://www.rust-lang.org)

0x1337Claw is an independent agent runtime based on [ZeroClaw](https://github.com/zeroclaw-labs/zeroclaw). It keeps the Rust foundation and explicit security boundaries while providing a base for tailored defaults, integrations, and workflows.

The project is intended to stay small and understandable: run locally, choose providers and channels deliberately, and make agent actions visible and controllable.

> **Independent fork:** 0x1337Claw is not affiliated with or endorsed by ZeroClaw Labs. ZeroClaw remains the upstream project and the source of the inherited implementation.

## Project status

The repository currently tracks the inherited ZeroClaw implementation. The executable, crate names, configuration directory, and installer still use `zeroclaw` and `~/.zeroclaw`. The commands below therefore use the names that exist in the code today. Fork-specific renames and behavior changes will be documented here as they land.

## Goals

- Keep the runtime lightweight, local, and easy to audit.
- Adapt providers, channels, tools, and defaults to specific workflows.
- Preserve approvals, workspace boundaries, and auditable tool execution.
- Track upstream fixes deliberately and document fork-specific behavior.

## Inherited capabilities

The current baseline includes pluggable LLM providers, multiple communication channels, shell, browser and HTTP tools, an HTTP/WebSocket gateway, and configurable autonomy and sandboxing. These capabilities are inherited from ZeroClaw; they are not a claim that every component has already been trimmed or customized for this fork.

## Build and quick start

The current package requires Rust 1.96 or newer.

```sh
git clone https://github.com/pierelucas/0x1337Claw.git
cd 0x1337Claw
cargo build --release
./target/release/zeroclaw quickstart
```

After Quickstart, start an agent with the alias you configured:

```sh
./target/release/zeroclaw agent -a <alias>
```

See the [Quick start guide](docs/book/src/getting-started/quickstart.md) for the inherited guided setup and provider configuration.

### Inherited Unix installer

The installer has not yet been rebranded. The generated block below still installs the upstream `zeroclaw` package and is retained for the current inherited installation path. Use the source build above to build this fork.

<!-- >>> generated:readme-unix-fast by `cargo generate installers` - do not edit <<< -->
```sh
curl -fsSL https://raw.githubusercontent.com/zeroclaw-labs/zeroclaw/master/install.sh | sh
"${CARGO_HOME:-$HOME/.cargo}/bin/zeroclaw" quickstart
```
<!-- >>> end generated:readme-unix-fast <<< -->

## Configuration

The current inherited configuration file is `~/.zeroclaw/config.toml`.

- [Provider configuration](docs/book/src/providers/configuration.md)
- [Channels overview](docs/book/src/channels/overview.md)
- [Security overview](docs/book/src/security/overview.md)
- [Architecture overview](docs/book/src/architecture/overview.md)

## Documentation

- [Quick start](docs/book/src/getting-started/quickstart.md)
- [Architecture](docs/book/src/architecture/overview.md)
- [Contributing guide](docs/book/src/contributing/how-to.md)
- [Architecture and contribution map](docs/book/src/contributing/architecture-map.md)

## Contributing

Start with the inherited [contribution guide](docs/book/src/contributing/how-to.md) and the [architecture map](docs/book/src/contributing/architecture-map.md). Keep changes focused, document behavior and risk, and identify which parts are fork-specific rather than upstream behavior.

## Security

See the [security overview](docs/book/src/security/overview.md) and the inherited [SECURITY.md](SECURITY.md). The latter still references upstream reporting channels; fork-specific security reporting will be documented separately.

## Upstream, license, and credits

- **Upstream:** [zeroclaw-labs/zeroclaw](https://github.com/zeroclaw-labs/zeroclaw)
- **License:** [MIT](LICENSE-MIT) OR [Apache 2.0](LICENSE-APACHE), as in the upstream project.
- **Credits:** Built on ZeroClaw and the work of its contributors.
- **Trademark:** The ZeroClaw name and logo are trademarks of ZeroClaw Labs. This independent fork does not claim affiliation with or endorsement by ZeroClaw Labs.
