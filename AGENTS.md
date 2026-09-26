# AGENTS.md — Neuro

Cross-tool agent instructions for any AI coding assistant working on this repository.

## ABSOLUTE RULE — SINGLE SOURCE OF TRUTH (NO DRY VIOLATIONS)

**No piece of state lives in two places. Ever. Anywhere in this codebase.**

This is not a guideline. It is not a preference. It is not deferrable to a
follow-up PR. If a fact already lives somewhere in this codebase, you do NOT
copy it into a new field, struct, config block, schema entry, runtime cache,
or anywhere else. You reference it. You resolve it from its source on demand.

**Why this matters more than anything else you're tempted to ship:** every
duplicate state breeds a drift bug whose symptoms surface months later in
production — operator edits the canonical location, the cached copy serves
stale data, the agent silently misbehaves. The previous incarnation of this
codebase had channel `allowed_users` Vec fields cached inside channel handles
while the truth lived in config TOML; reloading config didn't refresh the
channels; an authorized user couldn't talk to the bot until daemon restart.
Every such field is now banned by this rule.

### Forcing mechanism — what happens when you violate

Adding a duplicate state field is an automatic-revert-on-detect change. The
pre-push gate runs `dev/ci.sh dry-check`. If it fires, the maintainer will
`git reset --hard` your branch back to the prior good state, and the time you
spent is wasted. Save yourself the burn: do not write the duplicate in the
first place.

### Pre-edit ritual — before any new struct field, channel/handle field, schema field, config entry

State, in your response text, the source of truth for the new data BEFORE you
write the field. Two valid answers:

  1. **"This is the source of truth — created here."** OK to write the
     field. State what it represents.
  2. **"Source of truth is `<path/to/canonical>` — this would be a
     duplicate."** Do NOT write the field. Resolve from the canonical
     location at use-time (closure, helper, `&Config` parameter, getter
     trait, whatever fits — never a cache).

Any third answer ("we'll only refresh on restart", "snapshot is fine",
"orchestrator passes a Vec in") is a duplicate. Refuse the edit. Find the
canonical source and resolve from there.

### Examples of patterns that ARE duplicate state (forbidden):

- A channel handle struct holding `Vec<String>` of "authorized users" alongside
  `peer_groups` in `Config`.
- A schema enum variant list duplicated across an enum and a `const &[Variant]`
  table that aren't generated from the same macro.
- A `ConfigSnapshot` struct that clones live `Config` fields the runtime can
  already reach through its `Arc<RwLock<Config>>` handle.
- Re-emitting a model-provider's API key into a runtime struct field when the
  runtime already has the typed alias config.

### Patterns that are NOT duplicate state (allowed):

- Resolver closures (`Arc<dyn Fn() -> T + Send + Sync>`) that close over
  `Arc<RwLock<Config>>` and resolve on call.
- `&Config` / `&AgentConfig` parameters threaded through call sites.
- Materialized views built ON-DEMAND from canonical state (cached per-call,
  not stored).
- Derive macros that emit multiple surfaces from one input table (e.g.
  enum + const list from one macro invocation — both come from the same
  source of truth at expansion time).

## ABSOLUTE RULE — SECRETS ARE RESOLVED AT THE POINT OF USE

**A `#[secret]` config field is never handed to a runtime handle raw. It is
resolved through `SecretStore::decrypt_if_encrypted` first. Always.**

`Config::load_or_init` decrypts every `#[secret]` field in place, but a
`Config` reaches a runtime constructor by several routes — a caller-supplied
clone (`send_channel_message`), a reload snapshot, a test fixture, a
`from_config` helper that takes the sub-struct directly. Only some of those
routes decrypt. Passing ciphertext into a channel/provider handle produces a
silent auth failure with no hint about the cause: Telegram answers
`bot/enc2:…/getMe` with HTTP 404, and the operator sees "channel not working"
with nothing in the logs.

### The one entry point

```rust
let store = SecretStore::new(neuro_dir, config.secrets.encrypt);
let plaintext = store.decrypt_if_encrypted(&cfg.bot_token)?;
```

`decrypt_if_encrypted` is the **single source of truth** for "is this value
ciphertext?" — it delegates to `SecretStore::is_encrypted`, which owns the
prefix set (`enc2:`, legacy `enc:`, `op://`). Do not re-implement the prefix
check at a call site; that is a second source of truth for the encrypted-value
format and it will drift.

`neuro_dir` and the encryption toggle come from `Config` — `config_path`'s
parent and `config.secrets.encrypt`. Never hardcode a key path or a
`true`/`false` toggle.

### Where to resolve

- **Channel construction** (`crates/neuro-channels/src/orchestrator/mod.rs`):
  use `resolve_channel_secret(&config, raw)`. Every `TelegramChannel::new`,
  `DiscordChannel::new`, `SlackChannel::new`, … call site goes through it.
- **`from_config` helpers** that take a sub-struct (`LarkChannel::from_config`,
  `LineChannel::from_config`, `MatrixChannel::new`): clone the struct, resolve
  its `#[secret]` fields, pass the resolved copy. The channel crate has no
  handle on `Config`, so it cannot build a `SecretStore` itself.
- **Provider / tool / webhook secrets**: same rule — resolve before use.

### What is forbidden

- `Channel::new(cfg.bot_token.clone(), …)` — raw ciphertext into a handle.
- A `decrypt_secret_value`-style helper that re-checks `is_encrypted` itself
  instead of calling `decrypt_if_encrypted`.
- Caching a decrypted secret in a struct field "so we don't decrypt twice".
  Decrypt on demand; the plaintext is not state, it is a derived view.

## Commands

```bash
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test
```

Full pre-PR validation (recommended):

```bash
./dev/ci.sh all
```

Docs-only changes: run markdown lint and link-integrity checks. If touching bootstrap scripts: `bash -n install.sh`.

## Subagents

Subagents (via `spawn_subagent` or cron `JobType::Agent`) inherit the parent's identity and permissions but run in isolated sessions. **Before running any shell commands or filesystem operations, subagents must explicitly set their working directory to the repository root** (the directory containing the top-level `Cargo.toml` and `AGENTS.md`). Do not assume the shell starts at repo root; always `cd` to it first (or use the equivalent in the tool's context).

This guarantees consistent command behavior across parent and child runs.


## Project Snapshot

Neuro is a Rust-first autonomous agent runtime optimized for performance, efficiency, stability, extensibility, sustainability, and security.

Core architecture is trait-driven and modular. Extend by implementing traits and registering in factory modules.

Key extension points:

- `crates/neuro-api/src/provider.rs` (`Provider`)
- `crates/neuro-api/src/channel.rs` (`Channel`)
- `crates/neuro-api/src/tool.rs` (`Tool`)
- `crates/neuro-api/src/memory_traits.rs` (`Memory`)
- `crates/neuro-api/src/observability_traits.rs` (`Observer`)
- `crates/neuro-api/src/runtime_traits.rs` (`RuntimeAdapter`)
- `crates/neuro-api/src/peripherals_traits.rs` (`Peripheral`) — hardware boards (STM32, RPi GPIO)

## Stability Tiers

Every workspace crate carries a stability tier per the Microkernel Architecture RFC.

| Crate | Tier | Notes |
|-------|------|-------|
| `neuro-api` | Experimental | Stable at v1.0.0 (formal milestone) |
| `neuro-config` | Beta | Stable at v0.8.0 |
| `neuro-log` | Beta | Unified log emission + JSONL persistence + broadcast hook |
| `neuro-providers` | Beta | — |
| `neuro-memory` | Beta | — |
| `neuro-infra` | Beta | — |
| `neuro-tool-call-parser` | Beta | Stable at v0.8.0 |
| `neuro-channels` | Experimental | Plugin migration at v1.0.0 |
| `neuro-tools` | Experimental | Plugin migration at v1.0.0 |
| `neuro-runtime` | Experimental | Agent runtime (agent loop, security, cron, SOP, skills, observability) |
| `neuro-gateway` | Experimental | Separate binary at v0.9.0 |
| `zerocode` | Experimental | TUI onboarding wizard |
| `neuro-plugins` | Experimental | WASM plugin system — foundation for v1.0.0 plugin ecosystem |
| `neuro-hardware` | Experimental | USB discovery, peripherals, serial |
| `neuro-macros` | Beta | Tightly coupled to config schema |
| `neuro-eval` | Experimental | Agent evaluation harness — Phase 0 deterministic replay of LLM trace fixtures |
| `neuro-spawn` | Beta | Attribution-propagating `tokio::spawn` wrapper layered on `neuro-log` |
| `robot-kit` | Experimental | Robot control toolkit — drive, vision, speech, sensors, safety |
| `aardvark-sys` | Experimental | Low-level FFI bindings for Total Phase Aardvark I2C/SPI/GPIO USB adapter; only crate where `unsafe` is permitted |

**Tiers**: Stable = covered by breaking-change policy. Beta = breaking changes permitted in MINOR with changelog notes. Experimental = no stability guarantee.

Tiers are promoted, never demoted, through deliberate team decision.

## Repository Map

- `src/main.rs` — CLI entrypoint and command routing
- `src/lib.rs` — module re-exports and CLI command enum definitions
- `crates/neuro-api/` — public trait definitions (Provider, Channel, Tool, Memory, Observer, Peripheral)
- `crates/neuro-config/` — schema, config loading/merging
- `crates/neuro-log/` — unified log surface (record! macro, LogEvent schema, JSONL persistence, broadcast hook, Observer bridge)
- `crates/neuro-macros/` — Configurable derive macro
- `crates/neuro-providers/` — model providers and resilient wrapper
- `crates/neuro-channels/` — messaging platform integrations (30+ channels)
- `crates/neuro-channels/src/orchestrator/` — channel lifecycle, routing, media pipeline
- `crates/neuro-tools/` — tool execution surface (shell, file, memory, browser)
- `crates/neuro-runtime/` — agent loop, security, cron, SOP, skills, onboarding wizard, observability
- `crates/neuro-eval/` — agent evaluation harness (Phase 0 deterministic replay)
- `crates/neuro-memory/` — memory backends (markdown, sqlite, embeddings, vector merge)
- `crates/neuro-infra/` — shared infrastructure (debounce, session, stall watchdog)
- `crates/neuro-spawn/` — attribution-propagating `tokio::spawn` wrapper layered on `neuro-log`
- `crates/neuro-gateway/` — webhook/gateway server (separate binary)
- `crates/neuro-hardware/` — USB discovery, peripherals, serial, GPIO
- `crates/robot-kit/` — robot control toolkit (drive, vision, speech, sensors, safety)
- `crates/aardvark-sys/` — Total Phase Aardvark I2C/SPI/GPIO FFI bindings
- `apps/zerocode/` — TUI onboarding wizard
- `crates/neuro-plugins/` — WASM plugin system
- `crates/neuro-tool-call-parser/` — tool call parsing
- `docs/` — topic-based documentation (setup-guides, reference, ops, security, hardware, contributing, maintainers)
- `.github/` — CI, templates, automation workflows

## Risk Tiers

- **Low risk**: docs/chore/tests-only changes
- **Medium risk**: most `crates/*/src/**` behavior changes without boundary/security impact
- **High risk**: `crates/neuro-runtime/src/**` (especially `src/security/`), `crates/neuro-gateway/src/**`, `crates/neuro-tools/src/**`, `.github/workflows/**`, access-control boundaries

When uncertain, classify as higher risk.

## Workflow

1. **Read before write** — inspect existing module, factory wiring, and adjacent tests before editing.
2. **Map non-trivial changes** — before architecture, config, security, workflow, governance, CI, or agent-assisted contribution changes, read `docs/book/src/contributing/architecture-map.md` to choose the relevant architecture and foundation docs.
3. **One concern per PR** — avoid mixed feature+refactor+infra patches.
4. **Implement minimal patch** — no speculative abstractions, no config keys without a concrete use case.
5. **Validate by risk tier** — docs-only: lightweight checks. Code changes: full relevant checks.
6. **Document impact** — update PR notes for behavior, risk, side effects, and rollback.
7. **Queue hygiene** — stacked PR: declare `Depends on #...`. Replacing old PR: declare `Supersedes #...`.

Branch/commit/PR rules:
- Work from a non-`master` branch. Open a PR to `master`; do not push directly.
- Use conventional commit titles. Prefer small PRs (`size:XS`, `size:S`, or `size:M`).
- Follow `.github/pull_request_template.md` fully.
- Never commit secrets, personal data, or real identity information (see `@docs/book/src/contributing/privacy.md`).

Publishing rules (before any `./scripts/pub.sh` run):
- **Commit first.** `pub.sh` refuses a dirty tree; do not reach for
  `--allow-dirty` to get around it. A binary built from uncommitted code has no
  reproducible source.
- **Bump the version numerically** — `major.minor.patch`, digits only, in
  `workspace.package.version` (root `Cargo.toml`). `neuro update` and Telegram
  `/update` install only when the mirror's `latest.txt` tag is strictly greater
  than the compiled-in `CARGO_PKG_VERSION`; publishing without a bump makes the
  release unreachable ("Already up to date"). Suffixes like `-beta` break the
  comparison silently.
- **Sync derived references** with `./scripts/release/bump-version.sh` and commit
  the result.
- Full procedure: `@docs/book/src/maintainers/release-runbook.md`.

## Anti-Patterns

- Do not add heavy dependencies for minor convenience.
- Do not silently weaken security policy or access constraints.
- Do not add speculative config/feature flags "just in case".
- Do not mix massive formatting-only changes with functional changes.
- Do not modify unrelated modules "while here".
- Do not bypass failing checks without explicit explanation.
- Do not hide behavior-changing side effects in refactor commits.
- Do not suppress unused production code with underscore prefixes or `#[allow(dead_code)]`; delete it, wire it into behavior, or track a follow-up issue. Reserve underscore names for required but intentionally unused API, trait, or callback parameters.
- Do not leave `unwrap()` / `expect()` in production paths; propagate errors or document the invariant that makes panic impossible.
- Do not include personal identity or sensitive information in test data, examples, docs, or commits.

## Skills

AI coding assistant skills live in `.claude/skills/`. Use the right one for the job:

- `.claude/skills/github-pr-review-session/SKILL.md` — PR review co-pilot; assists **you** as the human reviewer. Resolves the active reviewer from session state or `gh`, uses the RFC feedback taxonomy (🔴/🟡/✅/🔵/🟢), and formats formal review findings as H3 headings that start with the taxonomy emoji. Trigger: `review 1234`, `re-review 1234`, `go through the queue`.
- `.claude/skills/changelog-generation/SKILL.md` — generates `CHANGELOG-next.md` between stable tags, resolves contributors via GraphQL, feeds the release workflow. Trigger: `generate changelog`, `release notes for v0.7.x`.
- `.claude/skills/github-issue-triage/SKILL.md` — Issue triage and lifecycle management; manages the backlog, labels, and stale policies. Trigger: `triage issues`, `sweep issues`, `handle issue #N`.
- `.claude/skills/github-issue/SKILL.md` — Interactively files structured GitHub issues (bug reports or feature requests) using repo templates. Trigger: `file issue`, `report bug`, `feature request`.
- `.claude/skills/github-pr/SKILL.md` — Opens or updates GitHub PRs, handles validation evidence, and manages PR descriptions. Trigger: `open PR`, `update PR`, `submit for review`.
- `.claude/skills/skill-creator/SKILL.md` — Framework for creating, testing, evaluating, and optimizing new AI skills. Trigger: `create skill`, `improve skill`, `run skill evals`.
- `.claude/skills/squash-merge/SKILL.md` — Performs conventional squash-merges into master with preserved commit history. Trigger: `squash-merge #123`, `land #789`.
- `.claude/skills/pub/SKILL.md` — Builds and publishes release artifacts to `api.knopka.click` via `scripts/pub.sh` (platform selection, version bump, dirty-tree guard, post-upload verification). Trigger: `/pub`, `publish`, `cut a release`, `bump and publish`.
- `.claude/skills/neuro/SKILL.md` — Operational guide for interacting with a Neuro agent instance via CLI or API. Trigger: `check agent status`, `manage memory`, `neuro config`.

## Localization

- All user-facing output (CLI messages, tool descriptions, onboarding prompts) must use `fl!()` / Fluent strings — never bare string literals.
- Log messages, `tracing::` spans/events, and panic messages stay in English with stable `error_key` fields (RFC #5653 §4.6).
- Panics and `tracing::` lines are never translated.
- The Wiki and internal developer docs are English only.

Dev-operational contracts — files consumed by AI coding skills and development tooling. Do not move or delete without updating all consuming skills and AGENTS.md:

| Protected file | Consuming skill / tool |
|---|---|
| `docs/book/src/contributing/pr-review-protocol.md` | `github-pr-review-session` — review protocol |
| `docs/book/src/maintainers/changelog-generation.md` | `changelog-generation` — release procedure |
| `docs/book/src/maintainers/reviewer-playbook.md` | `github-issue-triage` — triage governance |
| `docs/book/src/maintainers/pr-workflow.md` | `github-issue-triage` — triage discipline |
| `docs/book/src/contributing/privacy.md` | `github-issue-triage`, PR template — privacy rules |
| `docs/book/src/foundations/fnd-00*.md` | `github-pr-review-session` — RFC reference data; public transparency documents |

## Linked References

- `@docs/book/src/contributing/architecture-map.md` — start-here map for humans and coding agents before non-trivial architecture, workflow, config, security, CI, governance, or agent-assisted contribution changes
- `@docs/book/src/developing/extension-examples.md` — adding providers, channels, tools, peripherals; tool shared-state contract; architecture boundary rules
- `@docs/book/src/contributing/privacy.md` — privacy rules and neutral-placeholder palette
- `@docs/book/src/maintainers/superseding.md` — superseded-PR attribution, PR/commit templates, handoff template
