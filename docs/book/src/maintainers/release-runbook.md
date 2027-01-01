# Release Runbook

> **Interim manual process.** This runbook covers how to ship a stable release
> today using `release-stable-manual.yml`. It remains the live process until
> release-plz lands and replaces it; that migration has not happened yet (see
> [Where this is going](#where-this-is-going)).
>
> If anything in here feels heavyweight, that is intentional friction, we do
> not yet have the automation discipline to remove it safely.

Last verified against the `v0.8.2` release cycle.

---

## The process in seven steps

1. [Generate `CHANGELOG-next.md` using the changelog skill, with the binary size table](#step-1-generate-changelog-nextmd)
2. [Open and merge a version bump PR](#step-2-bump-and-merge-the-version-pr)
3. [Dry-run the release workflows locally with `act`](#step-3-dry-run-the-release-workflows-locally-with-act)
4. [Trigger the `Release Stable` workflow via manual dispatch](#step-4-trigger-the-release)
5. [Approve the three environment gates when prompted](#step-5-approve-the-environment-gates)
6. [Verify the release exists and assets are downloadable](#step-6-verify-the-release)
7. [Versioned documentation deployment](#step-7-versioned-documentation-deployment)

That is the entire process. Everything else (crates.io, Docker, website
redeploy, Scoop, AUR, Discord, tweet) runs automatically as downstream jobs. Homebrew Core
detects the stable GitHub release through its own autobump service. You do not
need to do anything for those unless a job explicitly fails or Homebrew's
external bump remains stale.

---

## Step 1: Generate CHANGELOG-next.md

Run the `changelog-generation` skill to produce `CHANGELOG-next.md`. Its full
procedure lives at `.agents/skills/changelog-generation/SKILL.md`.

The skill generates the changelog from the git log between the last stable tag
and HEAD, resolves contributors via GitHub GraphQL, and writes the file. Commit
the result directly to a short-lived branch and include it in the version bump
PR (step 2), or open it as a separate preceding PR if the diff is large.

If `CHANGELOG-next.md` already exists from a previous aborted release cycle,
review it for accuracy before reusing it.

The file must carry an `## In brief` section directly after the preamble: two
short paragraphs that say what the release is. The X and Discord announcement
workflows publish that section, followed by the commit and contributor counts
from the preamble and a link to the website's release post (or the GitHub
release when no post exists yet). The assembled X payload, including those
counts, separators, and the link, must fit 280 weighted characters: emoji and
CJK count as 2, and every URL counts as 23. Discord keeps its separate
3500-character embed budget. Without the In brief section they fall back to
the first Highlights bullets, and without those to the raw commit list. The
skill's `SKILL.md` has the style rules and a reference example.

Preview the announcement text for any published tag without posting:

```bash
gh workflow run tweet-release.yml -f release_tag=vX.Y.Z -f dry_run=true
gh workflow run discord-release.yml -f release_tag=vX.Y.Z -f dry_run=true
gh workflow run reddit-release.yml --ref master -f community=zeroclaw -f release_tag=vX.Y.Z -f dry_run=true
gh workflow run reddit-release.yml --ref master -f community=zeroclawlabs -f release_tag=vX.Y.Z -f dry_run=true
```

The composed text appears in the run's job summary.

The [optional Reddit workflow](ci-and-actions.md#reddit-release-reddit-releaseyml) previews a link post without contacting Reddit. After publication, confirm the post receipt when the workflow is enabled. For an uncertain outcome, check the community before manually submitting the current Latest release with `dry_run=false`.

### Record the binary size change

Before the version bump, measure the release binary of the previous release
and of current `master`, then paste the `compare` table into
`CHANGELOG-next.md` as a `## Binary size` section before Contributors, inside
a `text` code block. `CHANGELOG-next.md` becomes the release body, so the table
ships with the release. The table reports local builds of the two source
revisions on one machine. It does not measure the published archives, which
the release workflow builds per target with its pinned toolchain and target
flags, so state the measuring target triple next to the table.

`scripts/ci/binary_size_report.sh` runs on Linux or macOS and needs Python 3.11
or newer. Its `measure` command builds the `zeroclaw` binary of each `zeroclaw`
policy profile in `dev/ci/dependency-footprint.toml` with the `release` Cargo
profile. For each policy profile the report records the binary's bytes,
SHA-256, and path, the target triple, and the resolved features. The report
also records the `release` Cargo profile settings from `Cargo.toml`, the Cargo
and rustc versions, the build variables that change code generation
(`RUSTFLAGS`, `CARGO_ENCODED_RUSTFLAGS`, `CARGO_BUILD_RUSTFLAGS`, the
target's `RUSTFLAGS` and linker variables, and `ZEROCLAW_BUILD_ID`), the
source revision with a worktree digest, and the `Cargo.lock` digest.

Measure each side from its own clean checkout on the same machine and user
account, and keep the reports outside both checkouts, because an untracked
file inside a checkout marks its next measurement as dirty:

```sh
git worktree add ../zeroclaw-vPREV vPREV
./scripts/ci/binary_size_report.sh measure --repo-root ../zeroclaw-vPREV \
  --profile foundation --profile agent-runtime \
  --profile root-default --profile standard-distribution \
  --target-dir ../zeroclaw-vPREV/target-size --output ../size-vPREV.json
./scripts/ci/binary_size_report.sh measure \
  --profile foundation --profile agent-runtime \
  --profile root-default --profile standard-distribution \
  --target-dir target-size --output ../size-next.json
./scripts/ci/binary_size_report.sh compare ../size-vPREV.json ../size-next.json \
  --output ../size-compare.json
```

These commands measure the four policy profiles that describe what users run:
`foundation` (`--no-default-features`), `agent-runtime`, `root-default` (the
Cargo defaults a source build gets), and `standard-distribution` (the feature
set of the release archives). Without `--profile`, `measure` builds every
`zeroclaw` policy profile, including `ci-all` and `hardware-probe`, which are
CI and hardware aggregates rather than shipped builds. Pass `--target <triple>`
to build for another target. Without it, `measure` resolves the
`standard-distribution` features for the host triple, so the per-target
exclusions in `Cargo.toml` apply as they do for that target's release
archive.

`compare` prints the table, headed by each side's revision and whether it was
dirty, and writes the JSON result to the file named by `--output`, or to
stdout without it.

The binary embeds registry source paths under `CARGO_HOME` and a build stamp
from `git describe` or `ZEROCLAW_BUILD_ID`. The same source measured on
another machine or user account can therefore produce different bytes, and
`compare` cannot detect such a pair. Other inputs change the binary without
being recorded either: C compiler variables such as `CC` and `CFLAGS`, the
macOS SDK and deployment target, and Cargo settings in a user-level
`~/.cargo/config.toml`. Measure both sides on the same machine and user
account, from the same shell environment.

`measure` refuses to start a build when `RUSTC` or `CARGO_BUILD_RUSTC` is set,
when a `CARGO_PROFILE_RELEASE_*` variable overrides the `release` Cargo
profile, when a selected policy profile does not build the `zeroclaw`
package, or when a policy profile's target directory is inside the checkout
but not ignored by Git. After each build it refuses a binary that Cargo reports
at a different path than expected, for example when `CARGO_BUILD_TARGET` or a
`build.target` setting applies without `--target`. `compare` refuses reports
that differ in Cargo or rustc version, host, target, `release` Cargo profile
settings, recorded build variables, policy, or set of policy profiles. A policy
profile whose resolved features or binary path changed between the reports is
listed as not comparable, with its added and removed features, instead of
getting a delta.

Each policy profile builds in its own target directory,
`<target-dir>/<profile-id>`, which repeats the dependency build per policy
profile. On macOS arm64 these directories took 0.8 GB for `foundation`,
1.2 GB for `agent-runtime`, 1.4 GB for `root-default`, and 2.5 GB for
`standard-distribution`. The first build of a policy profile is a full
fat-LTO release build that takes several minutes; a repeat run on unchanged
sources finishes without rebuilding. Clean up when the table is in the
changelog:

```sh
rm -rf target-size
git worktree remove ../zeroclaw-vPREV
```

For the full target matrix, the job summary of the Cross-Platform Build
workflow lists each binary's bytes and SHA-256.

---

## Step 2: Bump and merge the version PR

Bump `workspace.package.version` in the workspace `Cargo.toml`, then run the two release scripts in order. First sync every version reference across the repo:

<div class="os-tabs-src">

#### sh

```sh
./scripts/release/bump-version.sh --release    # version from Cargo.toml
```

</div>

This updates README badges, the Tauri config, and workflow description
examples, then regenerates every spec-driven install surface via
`cargo generate installers`: install.sh, setup.bat, `dist/aur/PKGBUILD`,
`dist/aur/.SRCINFO`, `dist/scoop/zeroclaw.json`, `flake.nix`, the Dockerfile/Containerfile feature
sets, `dev/ci/docker-tags.toml`, `docs/book/src/_snippets/install.md`, the Unix
fast-path blocks in README/platform docs, and the Windows prebuilt block in
`docs/book/src/setup/windows.md`.
Version, feature, and application-packaging values come from `Cargo.toml` and
`[package.metadata.zeroclaw]`; the four stable installation routes come from
typed contracts in `xtask/src/generate/spec.rs`. The bump keeps these surfaces
in step automatically, so never hand-edit a generated region. Live release
availability remains hand-authored and is not inferred by the generator. This
script also refreshes the Nix git dependency hashes (`nix/hashes.json`) via
`scripts/dev/refresh-nix-hashes.sh`.

Release preparation also regenerates the [stability tables](./stability-tiers.md)
and reports unassigned packages and targets at or before the workspace version.
The Installer Drift job checks the tables and reports feature mappings affected
by added or removed files when it has the event base. For the full release range,
run `cargo generate stability-tiers --report --since vPREV` with the previous
release tag available locally. The comparison ends at HEAD and treats file
moves as a removal and an addition. Review in-place refactors separately.
A target alone never promotes a component.

Release mode requires `cargo`, `jq`, `nix-prefetch-git`, `perl`, `sha256sum`,
Python 3.11+ with `tomllib`, Bash 4+ on `PATH`, the lockfile, and the Nix
refresh script before it edits files. On macOS, install a modern Bash and put
it ahead of `/bin/bash` on `PATH` for the Nix refresher. It stops if
lockfile resolution, Nix hashes, or installer generation fails. A failure can
leave earlier edits in the worktree: inspect them and rerun after fixing the
reported prerequisite. Do not commit an incomplete bump. Without `--release`,
the script retains its best-effort behavior for local preparation.

The tag-cut helper, `scripts/release/cut_release_tag.sh`, also uses release
mode. A preparation failure stops it before committing, fetching, tagging,
or pushing; the ordinary local mode is not a tag-cut fallback.

### Refresh and pin translations

After `bump-version.sh` sets the release version, refresh the docs translation
catalogues and pin them to the matching tag. If the catalogues were prepared
separately, inspect coverage and validate them before cutting the tag:

```sh
cargo mdbook stats
cargo mdbook check --release-examples
```

The release check requires a catalogue for each translated locale and protects
copyable examples in addition to the ordinary `cargo mdbook check` audits.
For example, a translated shell comment must keep its `#` marker, an explicit
`""` argument before a comment must survive, and a YAML duration such as
`10s` must keep its unit. FreeBSD service directives, quoted relative
timestamps, split YAML values and indented keys, and Markdown dashboard link
targets also have checks. Localize explanatory text around these tokens.

The check reports the catalogue, translation line and source reference.
Inspect flagged entries, correct them in the translation worktree, and repeat
the check. Review changed passages and the rendered pages as well. Empty
translations still fall back to English. The checks cover common extracted
fragments and cannot validate every shell command or the meaning of prose.

Then run the release wrapper:

<div class="os-tabs-src">

#### sh

```sh
./scripts/release/refresh-translations.sh --model-provider anthropic.release
```

</div>

`refresh-translations.sh` reads the version from `Cargo.toml` (nothing typed by
hand), runs the translation pass, commits and pushes the catalogues to the
[`zeroclaw-labs/zeroclaw-docs-translations`](https://github.com/zeroclaw-labs/zeroclaw-docs-translations)
submodule, cuts the `v{version}` tag there, and stages the main-repo gitlink
pinned to that tag. It initialises the submodule if it is not already checked
out. Run it after `bump-version.sh` so the `Cargo.toml` version it reads is the
release version. The configured provider alias is required explicitly so the
release does not depend on a hardcoded backend; pass `--config-dir` when needed.
The alias selected by `--model-provider` resolves from
`providers.models.<kind>.<alias>`. Use `--no-translate` when the catalogues are
already current. Both paths check examples before any commit, tag or push.
On failure, retain the prepared edits for correction and retry with
`--no-translate`. Leave existing release tags intact. Pass an explicit
version before `--model-provider` to
override the `Cargo.toml` default, for example:

```sh
./scripts/release/refresh-translations.sh 0.8.2 --model-provider anthropic.release
```

Commit everything together:

```text
chore: bump version to vX.Y.Z
```

If the PR also changes `[workspace.package] rust-version` or pinned Rust toolchains, treat it as a compatibility change, not just release plumbing. The PR should name the new MSRV, explain the source-build upgrade path, and show that CI, Docker, installer, and generated surfaces agree on the new floor before merge.

Open a PR. Label it `type:ci`, `size:XS`, and any path labels the PR labeler adds. If the PR raises a toolchain floor, also apply `risk:high` and route it through lane D.

Two independent Core Team approvals are the default. Toolchain-floor and release changes may be considered under the [expedited second-review lane](./pr-workflow.md#expedited-second-review-lane) only with its complete evidence and an explicit justification for this normally two-review category. A timeout never clears an unresolved compatibility or release-safety concern. Merge only when required CI is green.

The **Installer Drift** gate in CI fails the PR if a generated surface is out of sync with the spec, so a missed regeneration cannot land. The **Validate Translations Pin** gate resolves the submodule at the pinned commit and validates catalogue format and msgid parity, so a bad pin cannot land either. See [Docs & Translations](../maintainers/docs-and-translations.md#filling-doc-translations-gettext) for translation pipeline details.

The **crates.io Package Preflight** gate runs whenever a PR changes `[workspace.package] version` to a stable `X.Y.Z`. It packages every crate in the release set and compiles each one from its own tarball, with no registry token, so a bump whose crates cannot publish cannot merge. Expect it to add about half an hour to the bump PR. It also runs again in the merge queue. If it fails, read the Preflight step first. A packaging or compile error is real and must be fixed in the bump PR. A crates.io API error, an npm install failure, or a runner timeout is infrastructure. Re-run only the failed jobs rather than pushing again. If the outage persists, keep the bump unmerged until required CI is green. The release run independently repeats the same preflight before the GitHub Release.

**Confirm the merge landed correctly:**

<div class="os-tabs-src">

#### sh

```sh
git fetch origin
git show origin/master:Cargo.toml | grep '^version'
# Must show: version = "X.Y.Z"
```

</div>

---

## Step 3: Dry-run the release workflows locally with `act`

The `Release Stable` workflow is a GitHub Actions job graph that consumes
your environment-gate approval window the moment you click **Run workflow**.
If a workflow step is broken: a missing build artifact, a stale path, a
codegen step that someone removed without updating CI, the failure surfaces
*after* you have committed to a release window, with the version PR already
merged and master at the new version. Recovery means landing an emergency
fix branch, re-running CI, and shipping under time pressure on a tree that
already advertises itself as a fully-released version.

The cheap insurance against this is to run the same job graph locally first,
on the exact merged master commit, before opening the GitHub Actions form.
[`act`](https://nektosact.com/) executes GitHub Actions workflows inside
Docker containers using the same `actions/*` ecosystem GitHub does. It does
not perfectly mirror the cloud runner; it cannot reach the artifact upload
runtime, GitHub-issued OIDC tokens, environment secrets, or jobs that depend
on a real release tag, but it does run the build and test steps that
account for nearly every release-time CI failure we have ever hit.

This step is a 15–20 minute investment per release. It has caught real
defects that the regular per-PR CI did not surface (because the failing
workflow only runs on `workflow_dispatch`, not on `push`).

### One-time setup

`act` runs the workflows. The cleanest install path is the GitHub CLI
extension, because it inherits your `gh` authentication and exposes a
real `GITHUB_TOKEN` to every workflow run:

1. Install the GitHub CLI from <https://cli.github.com> (Linux, macOS,
   Windows). Authenticate once: `gh auth login`.
2. Install the `act` extension:

   <div class="os-tabs-src">

   #### sh

   ```sh
   gh extension install nektos/gh-act
   ```

   </div>

   Artifact-producing jobs need an `act` artifact-service protocol that
   `actions/upload-artifact` v7 and `actions/download-artifact` v8 require,
   and **no currently released version of `act` implements it** (checked
   through the latest release as of this writing). The helper preflights the
   installed `act` version before starting a job that uses the pinned
   artifact actions and fails closed: it will not attempt the job on an
   unverified version. Until a compatible `act` release ships and is
   verified against a real artifact round-trip, use the GitHub-hosted
   fallback below for any artifact-producing or artifact-consuming job; that
   is the recommended path today, not a rare exception.

3. Install Docker Engine or Docker Desktop from
   <https://docs.docker.com/engine/install/>. On Linux, add yourself to
   the `docker` group so you don't need `sudo`. `act` also works with
   Podman and Colima; see the
   [act runners documentation](https://nektosact.com/usage/runners.html).

That's the whole setup. The repository's `.actrc` and
`scripts/dev/act-local.sh` handle everything else (runner image, secrets
file, artifact server, action SHA pre-fetching).

### Per-release dry-run

Make sure your working tree matches the merged master tip from step 2:

<div class="os-tabs-src">

#### sh

```sh
git fetch upstream
git checkout upstream/master
```

</div>

List what's runnable across every workflow file:

<div class="os-tabs-src">

#### sh

```sh
./scripts/dev/act-local.sh --list
```

</div>

Run a specific job, pick interactively, or run every dry-run-safe
job:

<div class="os-tabs-src">

#### sh

```sh
./scripts/dev/act-local.sh release-stable-manual:web   # one job
./scripts/dev/act-local.sh                              # interactive picker
./scripts/dev/act-local.sh --all                        # every dry-run-safe job
```

</div>

The first run pulls the runner image (~1.5 GB) and primes the Rust build
cache via `Swatinem/rust-cache`; subsequent runs are much faster. The
script auto-creates the gitignored `.secrets` file, pre-fetches every
pinned action SHA into `~/.cache/act/` (act's shallow clone can't
resolve arbitrary commits otherwise), threads `GITHUB_TOKEN` from your
`gh` auth into the run via the parent process environment (the token
value never lands in argv), and sets `--artifact-server-path` so
`actions/upload-artifact` and `actions/download-artifact` work between
jobs. All of that is plain `act` underneath; the script just removes
the flag soup.

Before any artifact-producing or artifact-consuming job starts, the helper
checks the resolved standalone `act` or `gh act` version against an internal
compatibility threshold (`act` >= an unreachable sentinel, currently
`999.0.0`). That threshold is **not** a version to go install; no released
`act` version satisfies it, and it only moves to a real, specific version
once a real artifact round-trip has been verified against that release. Every
currently released `act` version fails the preflight before the build starts
and points to GitHub-hosted Actions; do not downgrade the pinned artifact
actions to make a local runner pass.

For `--all`, compatibility is checked across the complete selected job set
before the first job starts. If any selected job needs the artifact service,
the sweep fails closed (no currently released `act` clears the threshold) and
exits without running a partial subset. `--all --no-allowlist` follows the
same compatibility policy.

Local artifact preflight failures are expected on every currently released
`act`, not an occasional hiccup. Push the exact commit to GitHub and use the
hosted workflow as the validation fallback for artifact-bearing jobs. The
read-only cross-platform build can be dispatched safely and watched from the
CLI:

```sh
gh workflow run cross-platform-build-manual.yml --ref <validation-branch>
gh run list --workflow cross-platform-build-manual.yml --branch <validation-branch> --limit 1
gh run watch <run-id> --exit-status
```

Do not trigger `release-stable-manual.yml` early as a dry-run substitute: that
workflow publishes after its environment approvals. Record the local artifact
jobs as skipped because of the version policy, use the hosted cross-platform
build for the artifact round trip, and leave the protected stable-release run
for Step 4.

### `--all` only runs jobs on a dry-run-safe allowlist

`act` does **not** honor GitHub's environment-protection gates. With
the maintainer's real `GITHUB_TOKEN` threaded into the run, a
successful local invocation of a job that writes to GitHub (a `publish`
that calls `gh release create`, a `docker` job that pushes to GHCR, a
`docs-deploy` that force-pushes `gh-pages`, a `daily-audit` that opens
an issue, a `tweet-release` or `discord-release` that posts to a
webhook) could perform the real-world side effect on first try.

`--all` therefore enforces a hardcoded allowlist of jobs proven safe
to run locally; currently the artifact-only build steps in
`release-stable-manual.yml` and `cross-platform-build-manual.yml`
(`validate`, `web`, `release-notes`, `build`, `build-desktop`).
Everything else is skipped with a logged reason:

```
==> skip release-stable-manual:publish (not on dry-run-safe allowlist)
==> skip release-stable-manual:docker (not on dry-run-safe allowlist)
==> skip release-stable-manual:crates (not on dry-run-safe allowlist)
==> skip release-stable-manual:redeploy-website (not on dry-run-safe allowlist)
==> skip docs-deploy:deploy (not on dry-run-safe allowlist)
==> skip daily-audit:advisories (not on dry-run-safe allowlist)
==> skip tweet-release:tweet (not on dry-run-safe allowlist)
```

The allowlist is **fail-closed**: a new workflow added to the repo is
treated as potentially mutating until a maintainer reviews it and adds
the safe job IDs to `DRY_RUN_SAFE_JOBS` in
`scripts/dev/act-local.sh`. This matters because `discover_jobs` walks
every `.github/workflows/*.yml`, not just the release workflows, a
denylist would silently let a future write-surface workflow through.

Two escape hatches exist for the rare case where you have a reason to
attempt a non-allowlisted job locally:

- `./scripts/dev/act-local.sh release-stable-manual:publish`: the
  explicit `<wf>:<job>` form runs what you ask for and prints a loud
  warning before invoking `act` if the target isn't on the allowlist.
- `./scripts/dev/act-local.sh --all --no-allowlist`: disables the
  allowlist filter for an entire `--all` run (used only when you've
  already verified the workflow steps will not reach a mutation
  surface, e.g. on a fork with no real registry credentials and an
  empty `.secrets` file).

### What's expected to fail under `act` (and is fine)

`act` cannot simulate a few GitHub-only surfaces. These failures are
not real defects:

- Jobs that depend on a real release tag (`publish` creating a GitHub
  Release).
- Environment-gated jobs (`publish`, `docker`, and the crates publisher): the
  approval UI doesn't exist locally.
- OIDC-based federated identity tokens.

Everything else, a `tsc` error, a missing file, a Rust compile
failure, a `cargo` lockfile mismatch, is a real defect. Do not click
**Run workflow** on the GitHub Actions form until those are fixed via a
standard PR off master.

---

## Step 4: Trigger the release

Go to:

```
https://github.com/zeroclaw-labs/zeroclaw/actions/workflows/release-stable-manual.yml
```

Click **Run workflow**. Fill in:

- **Branch:** `master`
- **Stable version to release:** `X.Y.Z`, no `v` prefix

Click **Run workflow**.

Stable reads the tracked `CHANGELOG-next.md` from the release commit. It requires the version title, a nonempty `## In brief` section and measured standard distribution sizes. Only a digest crosses the job boundary. A missing output or digest mismatch blocks the release. Resolve any warnings during review before proceeding.

The `validate` job checks that the version matches `Cargo.toml` and
that no tag `vX.Y.Z` already exists. If it fails, fix the mismatch and
re-trigger. Do not try to work around it.

---

## Step 5: Approve the environment gates

Three jobs are gated by GitHub environment protection rules. When each becomes
pending you will see a **"Waiting for review"** banner in the workflow run.

Before dispatch, agree on the approver for each environment, a coverage window
and two private ways to reach the approver. Reserve coverage for the later
crates gate. Check the environment reviewer lists against that agreement.
An escalation contact has no approval authority by default.

Review the evidence before approving each gate. The `github-releases` gate appears only
after the tokenless crates.io preflight, `Preflight crates.io Workspace`, has
packaged and compiled every crate, and after every `Plugin Smoke <target>` leg
has installed and executed a plugin from the archive built for that target.
The preflight runs beside the binary builds and the smoke legs right after
them, so a release whose crates cannot publish, or whose archives cannot run a
plugin, stops before the GitHub Release becomes public. The
later `crates-io` job uploads what that preflight verified without repeating it:

| Environment | Job | What it does |
|---|---|---|
| `github-releases` | `publish` | Creates the GitHub Release and uploads assets |
| `docker` | `docker` | Pushes images to GHCR |
| `crates-io` | `crates / Publish to crates.io` | Publishes the verified workspace crates in dependency order |

### Watch the approval handoff

Use this watcher for a manual Stable dispatch on `master`. It refuses tag
pushes. Use Python 3.11+ and a GitHub CLI session with permission to read the run,
deployments, approvals and artifacts. From the reviewed checkout, keep the
receipts in a private directory outside the repository. Substitute the run
ID, full release commit and authorized login.

```bash
python3 scripts/github/release_handoff.py --run "$RUN_ID" --sha "$RELEASE_SHA" \
  --reviewer "$APPROVER" --state-dir "$PRIVATE_RECEIPTS" --watch
```

Repeat `--reviewer LOGIN` for alternate approvers. To replace that list for
one environment, add `--gate-reviewer docker=LOGIN`, repeating the option
for each authorized login on that gate. These are local expectations only.
If `team_membership_unverified` is set, confirm membership independently.

Omit `--watch` for one snapshot. The watcher checks every five minutes.
It discards a sample if the run status, attempt or pending gates change
during collection. Three consecutive failed or inconsistent reads trigger
a hold, as does a gate still waiting thirty minutes after first observation.
An outage does not extend an observed deadline. A hold exits with code 2.
It records each snapshot under the run and attempt so a subsequent retry
cannot erase the earlier approval record. Check `reviewer_mismatch`,
`unexpected_actor`, any expired inputs and the actual gate evidence. An empty
approval response never proves approval. Inspect the run to confirm publication.
Exit code 0 means observation finished, even if the run itself failed.

The default is local output only. If an approved private notification
adapter is available, use its absolute path. Verify receipt of all three
test messages with the intended contacts before enabling it on a watch.

```bash
python3 scripts/github/release_handoff.py --notifier "$ADAPTER" --probe
```

The adapter takes one JSON object on standard input and prints exactly
`delivered` on success. It owns routing and any credentials. The object
contains `kind` (`probe` or `gate`) and `route` (`primary`, `fallback` or
`escalate`). Live notices include the gate, effect, SHA, attempt, run URL,
reviewer comparison and earliest artifact expiry. Add `--notifier "$ADAPTER"`
to the watch command only after verifying those private routes.

The primary alert fires on first observation. Without acknowledgement,
the fallback is due at five minutes and escalation at fifteen. After a human
acknowledges receipt, create the empty file named by the local `ack_file`
field to mute reminders. A `.delivered` marker records only the adapter's
confirmation. Neither marker approves a deployment.

An ambiguous send leaves `<run>/<gate>.unconfirmed` with the attempt and
route. This blocks all further routes for that gate across retries. The
watcher processes the other pending gates in the same snapshot before
stopping. Confirm the outcome with the recipient and preserve the marker
under a new name before restarting. If they acknowledged receipt, create
the corresponding `ack_file` first. The tool makes no GitHub writes.

At thirty minutes, hold and arrange a new review time. Check for a changed
source, concurrent retry, expiring artifacts or partial publication before
resuming. If a job times out, confirm what already shipped before requesting
a targeted retry. Preserve the original receipts.

For a new review window on the same pending gate, stop the watcher and
archive that gate's `.waiting`, `.ack` and `.delivered` files together under
a fresh directory outside the attempt folder before restarting. Keep the
JSON snapshots. Never clear an unresolved `.unconfirmed` delivery to restart
the timer.

---

## Step 6: Verify the release

Once `publish` completes, confirm:

```text
[ ] GitHub Release exists at /releases/tag/vX.Y.Z and is marked Latest
[ ] Release notes are non-empty
[ ] SHA256SUMS asset is present and non-empty
[ ] Both SPDX and CycloneDX SBOM assets are present
[ ] Exactly one zeroclaw-vX.Y.Z-verification.tar.gz asset is present
[ ] No loose *.bundle, *.attestation.jsonl, or *.intoto.jsonl assets are present
[ ] At least one binary archive is downloadable (spot-check linux x86_64)
[ ] Every Plugin Smoke leg is green; each step summary carries its check table
[ ] Prebuilt Docker and generated Docker matrix jobs are green
[ ] Release notes contain the binary size table from step 1
```

The automatic X and Discord announcements wait for the published body to match the reviewed notes and generated provenance appendix. If **Verify published release notes** fails, inspect the public release and compare it to the tagged source and the expected verification instructions. Obtain approval before correcting the body, then rerun only the verification job and its dependents. Check existing announcement receipts before retrying. Never recreate a published tag to fix the body.

`CHANGELOG-next.md` is intentionally left on `master` after the release: the
publish job only reads it as the release body, it does not delete it. The next
release cycle overwrites it, so no manual cleanup is required.

For the normal `workflow_dispatch` path, Docker Publish runs synchronously
inside the stable release workflow. You do not need a separate Docker check if
all release jobs are green. If a maintainer instead starts the release by
pushing a `vX.Y.Z` tag, Docker Publish starts as a separate tag-triggered run;
confirm that sibling run is green before treating container publication as
complete. crates.io, Scoop, and AUR need separate attention only when their jobs show red.
Homebrew Core is external to this workflow; its
[autobump service](https://docs.brew.sh/Autobump) checks eligible formulae on
its own schedule.

Consumers who want to verify signatures, SBOMs, or SLSA provenance on the
published artifacts can follow
[Release artifact verification](./release-verification.md).

After any release-attestation workflow change, a human maintainer must also run
the online and disconnected verification rehearsal in
`docs/maintainers/release-attestation-runbook.md` before closing the tracking
issue. A local workflow lint or `act` run does not replace that release-level
check because neither can mint GitHub's production OIDC attestation.

---

## Step 7: Versioned documentation deployment

ZeroClaw docs use a versioned structure on the `gh-pages` branch. The `Release
Stable` workflow's `deploy-docs` job dispatches the `Deploy mdBook docs to
Pages` workflow for the release tag once `publish` succeeds; that dispatched
run builds and publishes the version's documentation into `/vX.Y.Z/`
asynchronously (the dispatch job does not wait for it). The bootstrap and
version-floor details below are reference material for when you need to
recreate `gh-pages` or change the supported-version window.

> **Why an explicit dispatch and not the tag-push trigger.** `docs-deploy.yml`
> lists `tags: [v*]`, but the release tag is created by the `publish` job via
> `gh release create` using `GITHUB_TOKEN`. GitHub does not start a new workflow
> run from a tag push created with `GITHUB_TOKEN`
> ([docs](https://docs.github.com/actions/security-for-github-actions/security-guides/automatic-token-authentication#using-the-github_token-in-a-workflow)),
> so the `tags: [v*]` trigger never fires for a release cut this way. The
> `deploy-docs` job therefore invokes `docs-deploy.yml` via `workflow_dispatch`
> (the documented exception that runs even under `GITHUB_TOKEN`) with the tag as
> input. If you ever cut a tag by hand with a personal token instead, the
> `tags: [v*]` push trigger fires and the release-workflow dispatch is a no-op
> re-run of the same deploy, and both paths converge on `/vX.Y.Z/`.

### What happens automatically

- The `deploy-docs` job dispatches a build that lands in `/vX.Y.Z/`.
- "Stable" is a pointer to the release's existing docs directory. `bump-version.sh` writes `docs/book/stable-version.txt`; only a master run publishes that pointer to `gh-pages` and refreshes the root redirect and version selector. A normal master deploy builds development docs and shared assets as well. Every build deploy also writes `/stable/`, a copy of the pointer's release directory: canonical, language-alternate and sitemap URLs name `/stable/`, so they stay the same when a new release becomes Stable.
- **Ordering matters:** the version-bump master deploy usually precedes the release tag deploy. It retains the previous live pointer until `/vX.Y.Z/` exists. The release's `deploy-docs` job only dispatches the tag build: a green dispatch job does not prove the docs build finished. Once that run succeeds, use the promotion mode below to publish the stable pointer, then run the master build that promotion requires.
- `gh-pages` is ephemeral: publication replaces it with a single orphan commit. Normal builds enforce retention via `DOCS_KEEP_VERSIONS` (master, the stable pointer target, and the newest N final releases). Promotion preserves all existing version directories.
- The `_shared/` directory (containing UI CSS, JS, and favicons) is updated from the build so the theme cascades to all deployed versions.
- Translated locales (`es`, `fr`, `ja`, `zh-CN`) render from the `docs/book/po` submodule, which the deploy resolves via `submodules: recursive` at whatever commit the deployed ref pins. That pin is set during the version bump; see [Step 2](#step-2-bump-and-merge-the-version-pr) for the refresh, tag, and pin procedure. English needs no submodule.

### Promote an already deployed release

Dispatch **Deploy mdBook docs to Pages** from branch **master**, set **mode** to
`promote-stable`, and set **tag** to the exact final tag, for example `v0.8.5`.
The default `build` mode retains the normal build behavior.

Promotion updates `stable-version.txt`, `index.html`, `versions.json`,
`sitemap.xml`, and the root `llms.txt` / `llms-full.txt` pair at the site
root, and replaces `stable/` with a copy of the promoted release's
directory. The llms pair mirrors the promoted release's English copy, and is
withdrawn when the release doesn't carry both files, so the fixed LLM URLs
always describe the release `/` redirects to.
In the root `404.html`, promotion rewrites the two lines that set the
redirect's `target` and `locales`, so links to pruned releases reach the
promoted release's languages.
It installs no Rust or mdBook tools and preserves every locale, the API
reference, shared chrome, and retention state. The workflow's existing
`gh-pages` concurrency group serializes both modes; promotion also uses an exact
push lease so it cannot replace a site changed by another writer.

The helper requires the dispatch commit to remain protected master's current
head, its committed pointer to match the requested tag, and GitHub Latest to name
that same public final release. It resolves the tag to a commit and compares it
with the deployed version's `.docs-source-commit` receipt. Every locale listed in
that release's `locales.toml` must have a nonempty landing page. Missing or
inconsistent metadata, API errors, prereleases, versions below the docs floor,
and numeric version downgrades fail before publication. The live checks repeat
immediately before the push. If master advances while the run waits, dispatch a
fresh run. Repeating a successful promotion is safe.

Deployments made before source receipts were introduced need one normal `build`
dispatch for that release tag before promotion can verify their source. Do not
create a receipt by hand.

**After a promotion, run a normal master build:** dispatch **Deploy mdBook docs
to Pages** from branch **master** with **mode** `build` and **tag** `master`.
This is a required step. Promotion copies the release's pages to `stable/` with
the SEO tags they were deployed with, while the release was not yet Stable, and
it does not rerun `gen-seo`. Until the master build runs, pages new in the
promoted release, and every page of a locale it adds, are served under
`/stable/` with `noindex` and a canonical to `/vX.Y.Z/`, and no stable page
carries language-alternate (`hreflang`) links. Promotion does rewrite
`sitemap.xml` for the promoted release.

A downgrade requires a separately reviewed manual rollback; this mode has
no rollback override. Reverting the workflow change removes the manual mode but
does not change the already published pointer.

### Bootstrapping `gh-pages`

If `gh-pages` is ever deleted or needs to be fully recreated, seed the versions in this specific order:

1. **Oldest supported release:** `workflow_dispatch` with tag `v0.7.5`
2. **Next releases:** `workflow_dispatch` with tag `v0.8.0-beta-1` etc.
3. **Current master:** `workflow_dispatch` with tag `master`

> [!IMPORTANT]
> `master` must be deployed **last** during bootstrapping. It writes the definitive `_shared/` chrome layer that all other versions use.

> [!NOTE]
> Stable resolves from `docs/book/stable-version.txt` (committed in source, published to the gh-pages root as `stable-version.txt`). After bootstrapping, confirm that file names the intended GA release; the root redirect and the "Stable (latest release)" selector entry follow it. No `/stable/` directory is created.

### Manual redeploys and the Version Floor

To manually re-deploy a specific version:
1. Go to **Actions** → **Deploy mdBook docs to Pages**
2. Click **Run workflow**
3. Enter the tag (e.g., `v0.7.5` or `master`)

**The `DOCS_MIN_VERSION` floor:**
To prevent accidentally deploying very old or unsupported versions, the workflow enforces a minimum version floor (currently `v0.7.5`).

- Tags older than `DOCS_MIN_VERSION` (like `v0.7.4`) are rejected by the workflow.
- `cargo mdbook gen-versions` (the xtask helper) ignores any directories on `gh-pages` below this floor, keeping them out of the version dropdown.

If you need to raise the floor to drop support for an older version:
1. Update the `DOCS_MIN_VERSION` environment variable in `.github/workflows/docs-deploy.yml`.
2. Old version directories are pruned automatically on the next deploy by the `DOCS_KEEP_VERSIONS` retention pass; no manual `gh-pages` edit is required to reclaim space.

---

## If something goes wrong

**The run dies instantly with `startup_failure` (zero jobs created):** Treat
this as a symptom, not an allowlist diagnosis. Check the run summary and
repository Actions policy. If GitHub reports a selected-actions rejection and
the release workflow recently added or changed `uses:` refs, compare those refs
with [Allowed actions](./ci-and-actions.md#allowed-actions). Add only the
rejected pattern in Settings → Actions → General, wait a few minutes for the
setting to propagate, then dispatch a fresh run. If GitHub does not report a
policy rejection, investigate the workflow definition or other repository
policy instead.

**validate failed: version mismatch:** The version bump PR was not merged, or
you typed the wrong version. Fix the mismatch and re-trigger.

**The crates.io preflight failed:** Nothing was published. The GitHub Release
waits for this job, and the job holds no registry token. On a dispatched
release the tag does not exist yet either. Fix the packaging problem on
`master`, then dispatch Release Stable again for the same version. Run
`scripts/release/publish-crates.sh` locally first to confirm the fix; without
`--execute` it only packages and verifies.

**A Plugin Smoke leg failed:** On a dispatched release nothing was published:
the GitHub Release and the release workflow's own image pushes wait for every
leg. A release started by a tag push also triggers Docker Publish on its own,
and that run does not wait for the smoke, so check it as well. Open the leg's
step summary: the
report names the check that failed and quotes the command output, and the
`plugin-smoke-<target>` artifact holds the same report. A failure at `plugin
install` or at the tool result means the archive built for that target cannot
run a plugin; fix it on `master` and dispatch Release Stable again. Rehearse
the fix first with the Cross-Platform Build workflow, which runs the same legs
against the binaries it builds. A failure that names the provider or the
scratch directory is a runner problem: re-run only the failed leg. Re-run a
timeout once as well; a repeat timeout is a defect, since a binary that hangs
on plugin load times out the same way.

**A build leg failed the binary size check:** The cap is 80 MiB, set as
`BINARY_SIZE_HARD_LIMIT` on the `Check binary size` step of the build job.
Measure the binary sizes with the Cross-Platform Build workflow before
raising it, and record the per-target sizes in the pull request that does.

**An environment gate timed out:** Re-run only the timed-out job. No need to
restart the workflow.

**A Scoop or AUR distribution job failed:** Each has a corresponding
manually-triggerable sub-workflow. Re-run the specific one with `dry_run: true`
first to confirm the fix, then `dry_run: false`. These are nice-to-have: a
failed distribution job does not invalidate the release itself. For Scoop
credential failures, use Scoop Bucket Canary instead of treating a generic dry
run as credential proof; the canary enables the fail-closed
`credential_canary` path.

**The crates.io publisher stopped after uploading some crates:** Do not bump the
version or start a second release. crates.io versions cannot be replaced or
deleted. Fix the failing crate at the same release commit, then re-run
`Pub crates.io` for the same tag with `dry_run: false`; the publisher queries
every `<crate>@<version>` first and skips versions that already landed. Read the
Publish step for the last successful crate. If preflight failed, no upload was
attempted and the problem is still reversible. If the publish job reports that
`web/dist` does not match the bundle preflight verified, or that the tag does
not resolve to the release commit, nothing was uploaded; dispatch
`Pub crates.io` again so a fresh preflight rebuilds and re-verifies it.

**The failure is in the publisher scripts, not the crates:** Both v0.8.5
failures were of this kind. Do not move the tag and do not publish by hand. Fix
the script on `master`, then dispatch `Pub crates.io` from `master` for the same
tag. The crates are still packaged from the tag, but the scripts under
`scripts/release/` come from `master`. The run summary shows both commits as
`commit` and `release tooling`. The resolver accepts newer tooling only from a
`master` commit that already contains the release commit, and only on a manual
dispatch. A release run always uses the scripts it was tagged with.

**The `scoop` job failed with `remote: Permission ... denied to <account>` (403):**
A permissions problem, not a manifest problem: the bucket token is dead or
under-scoped. Rotate the token per
[Rotating `SCOOP_BUCKET_TOKEN`](./ci-and-actions.md#rotating-scoop_bucket_token),
then dispatch Scoop Bucket Canary to confirm the fix without writing to the
bucket. Rerun the Scoop publisher with `dry_run: false` and confirm the bucket
landed the new version. Bucket-side Excavator recovery remains pending on
`zeroclaw-labs/scoop-zeroclaw#1`, repository workflow write permission, and a
maintainer smoke test; do not wait for it to repair a release until those steps
are complete.

**Weekly `Scoop Bucket Canary` went red:** The token has expired or lost write.
Same rotation path. Fix it before the next release.

**Homebrew Core is stale:** Homebrew is not a release-workflow job. Check the
[Homebrew autobump status and documented manual bump
path](https://docs.brew.sh/Autobump) instead of adding a repository fork token.

**The AUR job failed with `The AUR is down due to maintenance`:** An upstream
outage, not a credential problem. `AUR_SSH_KEY` is fine if the log shows a key
fingerprint under `SSH key diagnostics` and the failure came from the server
rather than from SSH. The publisher retries five times over roughly seven
minutes, with a hard job timeout. Each attempt reclones the current package and
stops instead of downgrading it if another run has already published a newer
version. Reaching the maintenance error means the window outlasted the retry
budget. Wait for `aur.archlinux.org` to come back, then re-dispatch Pub AUR Package at the
release tag with `dry_run: true`, then `dry_run: false`. Confirm the result with
`curl -fsS 'https://aur.archlinux.org/rpc/v5/info?arg%5B%5D=zeroclawlabs'`, or
just dispatch AUR Freshness Check. Skipping this leaves the AUR silently behind
until the weekly check catches it.

**The AUR is newer than a deliberately rolled-back stable release:** Verify the
rollback tag and package contents. If the published package has a nonzero
`epoch` that the rollback tag does not contain, do not re-dispatch the old tag:
release metadata comes from the immutable tag, so default-branch edits cannot
change that run. Instead, prepare a forward-numbered stable release containing
the reverted code, add the matching `epoch=` assignment to
`dist/aur/PKGBUILD`, run `cargo generate installers` to regenerate
`dist/aur/.SRCINFO`, review both files, merge, and cut a new release tag. The
freshness check remains red until that tag is published. Never use
`allow_downgrade` to cross an epoch boundary. For a rollback within the same
epoch, run the manual Pub AUR
Package workflow once with `dry_run: true` to validate metadata generation and
the target side of the version guard, then run it with `dry_run: false` and
`allow_downgrade: true`. The non-dry-run guard additionally compares the fresh
AUR clone. That override exists only on manual dispatch; the reusable interface
does not declare the input and therefore cannot request it. Never use it to
bypass malformed AUR metadata or an unexplained version mismatch.

**Publishing stopped because package files differ at the same version:** The
publisher intentionally refuses to replace different files at an existing
`epoch:pkgver-pkgrel` tuple. Inspect the diff. An authorized AUR maintainer must
either restore the canonical PKGBUILD and `.SRCINFO` generated from that release
tag, or merge a corrected source change and ship it under a new stable release
tag. Editing the default branch and re-dispatching the old tag cannot work,
because the publisher reads metadata from the immutable tag.

**Publishing reports a non-numeric or otherwise malformed current AUR
version:** The automated publisher intentionally fails closed, and
`allow_downgrade` cannot bypass malformed metadata. An authorized AUR maintainer
must repair the package with a manual AUR push to a well-formed
`epoch:pkgver-pkgrel`, verify it through the AUR RPC, and then re-dispatch the
normal publisher. Do not weaken the guard to make malformed published state
comparable.

---

## Removed legacy workflows

Several auto-publishing workflows that previously lived in `.github/workflows/`
have been deleted because they bypassed review or published irreversibly. They
are no longer present; if any reappears in a PR, treat it as a regression and
block it:

| Workflow | Why it was removed |
|---|---|
| `release-beta-on-push.yml` | Published automatically on every push to master |
| `publish-crates-auto.yml` | Auto-published to crates.io on any version change, irreversible |
| `version-sync.yml` | Committed directly to master as a bot, bypassing review |
| `checks-on-pr.yml` | Duplicate CI: produced confusing conflicting status |
| `pre-release-validate.yml` | Unused generated checklist; this runbook replaces it |

The full inventory of the workflows that remain (automatic and manual) lives
in [CI & Actions](./ci-and-actions.md).

---

## Where this is going

This runbook and `release-stable-manual.yml` are a bridge, not a destination.

The target end state:

- release-plz manages version bumps and changelogs automatically
- A single `release.yml` replaces the current patchwork of sub-workflows
- SLSA provenance is built into the pipeline
- The team cuts releases by merging a release PR, not by following a runbook

Until that lands, use this process. Every release you cut manually using this
runbook is practice that informs what the automation needs to do.
