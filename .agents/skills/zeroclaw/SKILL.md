---
name: zeroclaw
description: "Operate the 0x1337Claw Linux distribution or diagnose the underlying ZeroClaw runtime."
---

# Operate 0x1337Claw

Distinguish development in this repository from operating a running agent.
A request to change code does not authorize changes to a live workspace.

## Identify the installation

Use `command -v 0x1337claw` and `command -v zeroclaw`. Verify which installation
the user intends. Use the fork launcher for the distribution. A normal Cargo
build produces the original CLI. Both may share `~/.zeroclaw`.

For a fresh build, follow the [Linux setup](../../../README.md#build-the-fork).
For updates use the [distribution guide](../../../branding/README.md).
Avoid upstream installers, automatic updates and the original update command.

## Inspect before changing state

- Use the selected binary's `--help` and subcommand help as the command reference.
  Start with `0x1337claw status` for a status request. Use `doctor` for diagnostics.
- Read only the required fields. Redact aliases, paths and secrets as needed.
  Do not print full configurations or credentials.
- Consult the [gateway contract](../../../docs/book/src/gateway/api.md)
  before making an authenticated request. Preserve pairing, allowlists
  and approval checks. Never put tokens in URLs or transcripts.
- For an authorized one-shot message use the configured agent alias with
  `0x1337claw agent -a ALIAS -m MESSAGE`. Confirm the destination before
  external delivery. A hosted provider may receive the supplied context.
- Confirm scope before changing services, schedules, permissions, memory or
  existing identities. Check the observed result and describe rollback.
