# 0x1337Claw rebranding plan

**Status** Future implementation brief for a coding agent. No migration or
release is authorized by this document. Start with the inventory. Implement
one approved milestone at a time. Stage 2 can remain the final product.

| Decision | Stage 2 · Build-time branding | Stage 3 · Full rebranding |
| --- | --- | --- |
| Where changes live | Distribution exporter and its tests | Tracked source, build tools and packaging |
| Normal Cargo checkout | Continues to build ZeroClaw | Builds the fork directly |
| Existing users | Keep technical compatibility | Offer an explicit migration |
| Upstream | Merge normally and rerun export checks | Budget for conflicts and maintain a rename map |
| Exit condition | Branded product without tracked core changes | Independent builds with no active upstream dependency for product identity or updates |

## Start a session

Read [AGENTS.md](AGENTS.md), [CONTRIBUTING.md](CONTRIBUTING.md), the
[architecture map](docs/book/src/contributing/architecture-map.md) and
[distribution guide](branding/README.md). Work on Linux with Git and gh.
Use the fork as the PR target. Keep the upstream remote read-only.

```bash
git status --short --branch
git worktree list
git fetch --prune origin
gh pr list -R pierelucas/0x1337Claw --state open
git worktree add --no-track -b feat/branding-inventory ../claw-inventory origin/master
cd ../claw-inventory
git rev-parse HEAD
```

Choose unused names or resume an existing task branch. Preserve other sessions'
files and staging. Record the base commit and tool versions in the PR.
Check the current repository before relying on paths and commands below.
Use the [RFC process](docs/book/src/contributing/rfcs.md) for breaking changes.

## 0. Establish the baseline

- [ ] Follow the [Linux setup](README.md#build-the-fork). Use a disposable
  account or VM with synthetic data, isolated HOME and XDG directories, no
  production credentials and no running production daemon.
- [ ] Inspect [prepare.py](branding/prepare.py), [check.py](branding/check.py),
  [install.sh](branding/install.sh) and [launcher.sh](branding/launcher.sh).
  The exporter currently reads committed HEAD through a temporary index.
  The launcher delegates to an adjacent upstream binary.
- [ ] Inventory tracked names and generated outputs. Classify each match as
  presentation, internal identifier, persisted state, external contract,
  distribution endpoint or attribution. Record owner, intended stage,
  test and reason for each retained name. Review logos and embedded assets too.

```bash
mkdir -p target/branding-review
git grep -nIiE 'zero[-_ ]?(claw|code|relay)|zeroclaw-labs' HEAD -- . > target/branding-review/names.txt
cargo metadata --locked --no-deps --format-version 1 > target/branding-review/workspace.json
python3 branding/check.py
```

Capture the current CLI help, version, onboarding, dashboard login and service
behavior. Save redacted evidence outside tracked source. Separate pre-existing
failures from regressions.

## Naming decisions

Use [brand.toml](branding/brand.toml) for product facts. Derive casing and
filenames once. Add a technical stem only when a consumer needs it.
The following technical names are proposals for maintainer approval.

| Surface | Stage 2 | Stage 3 proposed target |
| --- | --- | --- |
| Display name | 0x1337Claw | 0x1337Claw |
| User command | `0x1337claw` launcher | Native `0x1337claw` executable |
| Cargo package / Rust import | `zeroclaw-runtime` / `zeroclaw_runtime` | `claw1337-runtime` / `claw1337_runtime` |
| Configuration | `~/.zeroclaw` | `~/.0x1337claw` |
| Environment | `ZEROCLAW_*` | `CLAW1337_*` |
| Service | Existing unit | `0x1337claw.service` |
| Companion apps | Branded labels, stable executable names | `claw1337-code`, `claw1337-relay` |

Rust identifiers need a valid leading character. Verify package availability,
app identifiers, domains, signing identities and registry ownership before
selecting public names. Never assume a resource is available.

## Stage 2 · Brand the exported build

### PR 2A · Define and enforce the boundary

- [ ] Extend the existing exporter. Apply reviewed transformations only to
  explicit files, keys or syntax nodes in the fresh snapshot. Reject missing
  or ambiguous matches with a file-specific error. Keep external symlink
  rejection, staged-file isolation and fresh-directory requirements.
- [ ] Maintain a narrow exception list for technical contracts and credits.
  Test a missing marker, duplicate marker and unexpected upstream name.
  Never run a repository-wide substitution or suppress a failing test.
- [ ] Compare two fresh exports of the same commit using normalized file
  manifests. Verify the source checkout and staging area are unchanged.

### PR 2B · Finish visible branding

- [ ] Cover CLI help, version, onboarding, generated completion text, errors,
  service descriptions, dashboard, desktop, Code, Relay, documentation,
  installer and container metadata. Use each application's localization
  system. Check English and another supported locale.
- [ ] Apply identity defaults only to new, opted-in workspaces. Preserve
  existing identity files, prompts, approvals, permissions and sandbox rules.
- [ ] Retain working command examples, crate names, config keys, RPC and WIT
  contracts, headers, storage keys, cookies and plugin IDs. Verify old clients
  against the exported build. Keep original tests intact in the checkout.

### PR 2C · Make installation and updates safe

- [ ] Trace every update entry point, including [the CLI updater](src/commands/update.rs),
  global flags before `update`, direct binary calls, dashboard, background
  checks, desktop and installer fallbacks. The current launcher guard alone
  does not cover these paths.
- [ ] Default to manual fork rebuilds. In the export, disable upstream update
  checks and installs until a verified fork release channel exists. Test with
  local fixtures that no path downloads or installs upstream binaries.
  Reject wrong targets, invalid signatures and checksum mismatches.
- [ ] Build into a fresh prefix. Verify embedded resources and package contents,
  including licenses. Test the final executable from outside the checkout.
  Do not publish, overwrite an installation or alter a live service.

### Stage 2 acceptance and rollback

Run these checks after committing the candidate in the isolated worktree.
Use a fresh destination every time. Keep the Python environment active.

```bash
python3 branding/check.py
bash -n branding/install.sh
bash -n branding/launcher.sh
trial=$(mktemp -d)
./branding/install.sh "$trial/install"
(cd "$trial" && ./install/0x1337claw --help && ./install/0x1337claw --version)
git status --short
```

Inspect the installed UI and package, including embedded strings. Classify
remaining matches. Compare the branch with its base for tracked core changes.
Rehearse a real upstream delta in a disposable worktree and rerun the export.
If no delta exists, record that limitation. Roll back by restoring the prior
PATH and installation, restarting only the test process and reverting the
exporter PR if required.

## Stage 3 · Full source rebranding

**Stop for a separate maintainer decision.** Confirm the technical names,
compatibility window, owned release channels and additional merge burden.
Record the last working Stage 2 commit and retain its verified artifacts.
Start a new branch from reviewed master. Do not mix this with an upstream sync.

1. **PR 3A · Native build.** Map Cargo packages, binary targets, dependencies,
   imports, features, macros, build scripts, xtask and generated references.
   Rename in compiling batches with Git-aware moves. Regenerate lockfiles and
   derived outputs using their owners. Review dependency drift. Remove each
   exporter rewrite when the source becomes authoritative. A normal build
   must now produce the branded CLI and apps without a temporary source copy.
2. **PR 3B · State migration.** Implement an explicit preview and opt-in
   migration. Detect both layouts and refuse conflicting destinations.
   Stop writers, create a verified private backup and copy into a temporary
   sibling. Preserve file modes, databases, memory, credentials and identities.
   Validate before atomic activation. Never log secrets or delete originals.
   Test clean, legacy-only, mixed, repeated and interrupted migrations.
   Verify rollback with the old executable and its intact original data.
3. **PR 3C · Compatibility.** Resolve new environment names first and warn on
   legacy use without printing values. Reject conflicting security settings.
   Version wire changes separately. Test old and new clients, plugin loading,
   pairing, authentication and service restart. Never reuse another app's
   trust material silently. Retire aliases only after the approved window.
4. **PR 3D · Independent packaging.** Update desktop IDs, service units,
   package names, image references, docs, release metadata and diagnostics.
   Test upgrades and uninstall in isolation. Keep publication disabled until
   the maintainer approves ownership, signatures and recovery procedures.
5. **PR 3E · Final audit.** Repeat the inventory on tracked source, installed
   files, generated docs and artifacts. Resolve every unexplained match.
   Preserve required notices, licenses, copyright, provenance and Git history.
   Keep the upstream remote for explicit maintenance. Document remaining
   compatibility exceptions and when each can be removed.

### Release gate and recovery

Run the full applicable checks locally. The fork's lightweight CI does not
cover the entire workspace. Update commands for renamed targets.

```bash
cargo metadata --locked --no-deps --format-version 1 > /dev/null
cargo fmt --all -- --check
cargo web build
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
cargo build --release --locked
git diff --check origin/master...HEAD
```

Also run distribution tests, native desktop and container smoke tests on
supported platforms, documentation gates and a backup restoration drill.
Verify the actual release package offline. Block release on unexplained
regressions, unsafe migration, missing attribution or unverifiable updates.

If recovery is needed, stop the new service, preserve any newly written data,
restore the matching previous binary, service configuration and backup,
then verify access and data integrity. Never open a newer database with an
older binary without verified compatibility. Revert changes through a PR.

## Handoff for the next agent

Report the milestone, branch, base and head commits, changed surfaces, checks
with observed results, unresolved matches, rollback evidence and next decision.
Use the [fork PR template](.github/pull_request_template.md). Obtain approval
before opening a PR. Leave merging, tagging and publishing to the maintainer
unless separately authorized.
