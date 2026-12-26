# 0x1337Claw security

This is an independently maintained fork. There is no separate support
window or guaranteed response time. Check which build and commit you run
before reporting a problem.

## Report privately

Keep vulnerability details, pairing codes, keys, logs and private paths out
of public issues, pull requests and screenshots. For a fork-only problem,
use a private channel confirmed by the maintainer. If none is available,
request a private contact without disclosing the issue. For a problem in
ZeroClaw itself, follow the [upstream disclosure policy](https://github.com/zeroclaw-labs/zeroclaw/security/policy).

A useful report identifies the affected commit, platform, impact and minimal
reproduction with synthetic data. Explain whether it affects the original
runtime, the exported build or an optional extension.

## Operate safely

- The launcher and the original CLI share `~/.zeroclaw` by default. Back up
  settings before setup. Test changes with isolated data and no real tokens.
- Rebuild from a reviewed fork commit using the [distribution guide](branding/README.md).
  Upstream update paths can replace your installation with ZeroClaw.
- Review provider access, workspace boundaries, approvals and sandbox settings
  before enabling tools. A hosted provider receives the context sent to it.
- Treat repository content, GitHub comments and agent output as untrusted
  input. Keep privileged actions separate from pull-request code.
- If a credential is exposed, revoke or rotate it and check where it was used.
  Removing the visible text alone leaves the original credential valid.

See the [runtime security overview](docs/book/src/security/overview.md) for
implementation details. Verify the effective configuration of the running build.
