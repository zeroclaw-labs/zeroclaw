# CI & Actions

Every workflow lives in `.github/workflows/`. The sections below group them by trigger: automatic on git events, or maintainer-invoked/advisory workflows via `workflow_dispatch` and schedules.

## Automatic workflows

### Quality Gate (`ci.yml`)

Fires on every PR targeting `master` and on trusted pushes to `master`.
Composite job with multiple matrix legs:

Linux GNU build and test commands that select a linker use Clang with LLVM LLD, installed through the bounded apt helper. This avoids the Ubuntu 24.04 mold 2.30 mergeable-section assertion (`ConcurrentMap is full`) observed while linking workspace tests. The selected package is installed before compilation; a missing or failing linker still fails the job.

- **fmt**: `cargo fmt --all -- --check`
- **history-guard**: fetches the whole commit graph as a treeless clone
  (`filter: tree:0`: every commit, without the trees and blobs behind them)
  and checks out only the guard, its test and the workflow. It checks the commit under test
  against `origin/master`; pull requests use the explicit
  `github.event.pull_request.head.sha`, while trusted pushes and merge-queue
  runs use `github.sha`. The guard and its fixture test reject an empty
  `git merge-base`, preventing a grafted second root from collapsing
  `git blame` after merge
- **lint**: `cargo clippy --workspace --exclude zeroclaw-desktop --all-targets --features ci-all -- -D warnings`, then `cargo doc --no-deps --workspace --exclude zeroclaw-desktop` (rustdoc warnings are fatal via `.cargo/config.toml` `build.rustdocflags`; desktop is excluded to match `xtask build_api` / docs-deploy and avoid GTK/`glib-sys` on the lint runner), and the comment hygiene gate
- **build**: unconditional matrix for `x86_64-unknown-linux-gnu` and `aarch64-apple-darwin`. On macOS, the root check and the separate `zeroclaw-channels` check with only `voice-wake` enabled share Cargo's `ci` profile so they can reuse dependencies. A separate **windows-build** job checks `x86_64-pc-windows-msvc` when package ownership selects either of its commands
- **check**: two warnings-fatal passes over the workspace (excluding `zeroclaw-desktop`): no default features; and default features with `--all-targets`, which is the only leg that compiles test targets on the default feature surface. The all-features surface is compiled and type-checked by **lint**, whose clippy pass runs `--features ci-all --all-targets` on the same workspace; a separate all-features `cargo check` leg would duplicate that compilation without adding coverage
- **check-32bit**: `i686-unknown-linux-gnu` with no default features
- **check-plugin-backends**: selected by `scripts/ci/plugin_backend_change_filter.sh`. Compiles `zeroclaw-plugins` under each execution backend and runs two parallel test jobs under `plugins-wasm-cranelift`. The component job runs the channel egress test and the root CLI tests against the same build. The runtime job checks live configuration, wake dispatch, admission, channel activation and WebSocket lifecycle. A separate `plugin artifact smoke` leg builds the `zeroclaw` binary with the same feature and runs `scripts/ci/plugin_artifact_smoke.sh` against it, with packages from `scripts/ci/build_plugin_smoke_packages.sh`. The smoke takes any `zeroclaw` binary, uses a throwaway configuration directory and the scripted local provider in `scripts/ci/plugin_smoke_provider.py`, and drives the operator's own commands: `plugin install`, `config set`, and an agent turn that executes the tool. It checks that an installed plugin stays unused until the operator enables the plugin system, turns discovery on, and approves the tool; that values configured for a package that does not request them are not delivered; that a payload with the wrong digest, a payload that is not a component, and a component for another WIT world are refused; and that strict signature mode refuses an unsigned, untrusted, or edited package while it runs a trusted one. The leg's last step runs the smoke with the opposite expectation and requires the exit status reserved for a failed check. The agent turn also depends on crates the path filter does not select, such as `zeroclaw-providers`, `zeroclaw-tools`, `zeroclaw-memory`, and `zeroclaw-api`, so a break there first shows on merge-queue and `master` runs, where the job always runs
- **bench**: benchmarks compile check; runs on `master` pushes, merge-queue runs, and manual dispatch only. PRs skip it (the gate treats the skip as non-fatal), so benchmark bitrot is still caught before a release without spending the compile on every PR
- **test**: the standalone firmware protocol host gate from `scripts/ci/firmware_protocol_gate.sh` and `cargo nextest run --locked --workspace --exclude zeroclaw-desktop` on Linux, including the config-write isolation and Fluent coverage (no bare user-facing strings) architecture guards. The job also runs `cargo test --locked -p runtime-composition-consumer` on its own so the public API fixture cannot pick up the root crate’s `test-util` dev feature. A final informational step replays the gateway golden-frame scenarios (`crates/zeroclaw-gateway/tests/golden_frames.rs`: WebSocket chat, webhook JSON and SSE, `/api/events`, and ACP) against their recorded fixtures with `--run-ignored only`. It reuses the job's build, writes any drift to the step summary with a warning, and never fails the job; it stays informational until the gateway reaches the core over RPC. The `/plugin/{path}` scenarios in the same file are required instead: they compile only with the gateway's `plugins-wasm` feature and are not ignored, so the default-feature Test job never builds them. The `plugins gateway ingress` leg of **check-plugin-backends** runs them with the plugin webhook handler's HTTP tests on every `master` push and merge-queue run, and on pull requests whose changed paths `scripts/ci/plugin_backend_change_filter.sh` selects
- **test-tool-features**: the tests of the opt-in SaaS, coding-CLI and external adapters, which Cargo `default` no longer builds: `cargo nextest run` over the root, config, tools, runtime, channels and gateway library tests plus the root report-template integration tests, with `--features tools-compat`. `lint` compiles the same code under `ci-all` but runs no test
- **test-cli-only**: the CLI-only build, which is the standard distribution without the dashboard and web gateway (`cargo generate features --selection cli-only`, resolved from `cli_excluded_features` in the root `Cargo.toml`). Two required matrix jobs use the same feature selection and separate caches. One runs the root crate's library, binary, component, integration, system and architecture tests. The other runs Clippy with `-D warnings` and `scripts/ci/cli_only_ratchet.sh` against a standalone dev build. The ratchet fails when the build links `zeroclaw-gateway` or `include_dir`, when `axum` is reached through anything but the channel listeners kept in the core, or when the binary contains `zeroclaw_gateway` symbols
- **memory-postgres-test**: `cargo nextest run --locked -p zeroclaw-memory --features memory-postgres`, followed by the crate's serial ignored acceptance tests against an ephemeral PostgreSQL 17 service
- **memory-mariadb-test**: `cargo nextest run --locked -p zeroclaw-memory --features memory-mariadb`, followed by the crate's serial ignored acceptance tests against an ephemeral MariaDB 11.8 service
- **memory-mysql-test**: `cargo nextest run --locked -p zeroclaw-memory --features memory-mysql` (plus the combined `memory-mariadb,memory-mysql` feature unit run), followed by the same serial ignored acceptance tests against an ephemeral MySQL 8.4 LTS service
- **parallel-runtime-test**: repeated same-process runtime/channel tests from `scripts/ci/parallel_runtime_test_gate.sh`, run in parallel with the main test job for relevant PR paths and unconditionally on `master` pushes and merge queue runs
- **security**: `cargo deny check bans licenses sources` on every run, then `scripts/ci/advisory_diff_gate.py`, which fails only on advisories and yanked releases the change introduces. When `Cargo.lock`, a `Cargo.toml`, `deny.toml`, `.cargo/audit.toml` or `.cargo/config.toml` differs from the first parent, it runs `cargo deny check advisories` and `cargo audit` on both trees and compares them; otherwise it skips both scans. Findings that already stand on the base are printed as warnings and left to the Daily Advisory Scan
- **nix-eval**: evaluates the NixOS module assertions (`nixos-module-eval` flake check)
- **docs-style**: markdown lint, em-dash prose check, and changed-line link gate via `scripts/ci/docs_quality_gate.sh` and `scripts/ci/docs_links_gate.sh`. The gates use the pinned PR or merge-group base, fetching it with bounded retries only if the depth-two checkout lacks it. This keeps the old file contents available locally during the diff.

**history-guard** and **nix-hash-drift** allow two minutes per checkout attempt and retry once within their five-minute job limit. A second failure blocks the required gate.

Linux jobs in the required gate run on Blacksmith except for the kernel-dependent Landlock check: the compile-heavy fleet on `blacksmith-8vcpu-ubuntu-2404`, and the housekeeping set (`fmt`, the change detectors, repository guards, docs and policy gates, the Nix checks, the container smoke, `security`, `web-permission-tests`, and the `gate` aggregator itself) on `blacksmith-4vcpu-ubuntu-2404`. The one deliberate Linux exception is `test-landlock`, which stays on GitHub-hosted `ubuntu-24.04` because the Landlock LSM check depends on the hosted kernel. Ubuntu 26.04 runner image `20261207.23.1` refreshed apt successfully but could not locate `mold`, so the image is pinned while the package setup is repaired. Revisit the pin before the 24.04 image retires: validate linker installation and actual Landlock test execution on the replacement image, then update the workflow and its exact architecture assertion together. Do not skip the suite or weaken its failure behavior to unpin it. Windows compilation, targeted Clippy and task-owner recovery use `blacksmith-8vcpu-windows-2025`. macOS and Windows Service Smoke stay GitHub-hosted. The [Blacksmith service comparison](https://github.com/zeroclaw-labs/zeroclaw/actions/runs/37418870104/job/112123521812) timed out waiting for the legacy wrapper, daemon and descendant to start. This split exists because GitHub's hosted-runner assignment stalled org-wide on 2026-09-14 while Blacksmith kept serving: with the housekeeping jobs moved, a hosted outage costs only the platform-specific checks instead of the whole required gate. All jobs name their runner labels and cache-provider inputs directly; `tests/architecture/ci_runner_labels.rs` checks the Linux inventories (compile fleet, housekeeping fleet, and the hosted-Linux allowlist) plus the Windows runner inventory and recovery cache-writer contract. Work jobs do not wait on `fmt`; the deliberate trade-off is extra runner work on PRs that fail formatting. `CI Required Gate` still needs `fmt` directly and aggregates required results, so formatting errors still block merge. The separately label-gated advisory Windows workflow remains outside that gate. Its Linux selector also runs on the Blacksmith 4vcpu class. Branch protection pins the composite gate job. The `master` push run keeps the same quality signal while seeding trusted Rust caches for later PR runs.

Pull requests and merge-queue entries that change `[workspace.package] version` to a stable `X.Y.Z` also run `crates-preflight`, which calls `pub-crates.yml` with `stage: preflight`, no secret, and the compile fleet's runner label. `crates-preflight-changes` decides this with `scripts/ci/crates_preflight_trigger.sh`; every other change skips both, and a skipped job does not fail the gate. Because the job is a reusable-workflow call with no `runs-on`, `tests/architecture/ci_runner_labels.rs` inventories it separately and requires it to pass the fleet label.

The runner inventories cover both `ci.yml` and `windows-tests.yml`, with workflow-qualified job identities so same-named jobs cannot hide one another. The Linux/macOS `build` matrix does not wait on any detector. The separate Windows compile, service and recovery jobs wait on the Blacksmith `windows-required-changes` detector. That detector reads package ownership with `cargo metadata --locked --offline --no-deps`, without registry resolution or downloads. The non-Rust `path-changes` detector remains independent of this package graph.

On `master` pushes only, the compile-heavy jobs (and the detectors that gate the Windows clippy and parallel-runtime jobs) first wait five minutes in `master-debounce`. Master pushes arrive in bursts, and the run-level `cancel-in-progress` otherwise cancels a superseded push only after its compile fleet has started; with the wait, a push superseded inside the window is cancelled while that cheap job is still sleeping. The job is skipped on pull requests and merge-queue runs, and a skipped job resolves without a runner, so their latency is unchanged. Because GitHub propagates a skipped ancestor through an implicit `success()`, every job downstream of `master-debounce` carries an explicit `!cancelled()` condition plus a result check for each dependency, and `tests/architecture/ci_runner_labels.rs` fails if one does not. `CI Required Gate` needs `master-debounce`, so a debounce failure cannot leave skipped compile jobs behind a green gate. The trade-off is five extra minutes before a master run starts compiling, which also delays seeding the master Rust caches by the same amount.

Fresh required CI is normally the shared evidence for the Cargo surfaces it actually runs. A local rerun of the same Cargo command on the same head, target, and feature set is duplicate confidence, not a stronger proof. Before asking for extra Cargo or Clippy, compare the changed surface with the current workflow files and the actual checks on the PR. Extra validation belongs where the required gate does not prove the thing under review:

- a platform received compile checks but not tests;
- a platform, crate, or path is outside the required lint job;
- a desktop change did not trigger the desktop workflow;
- a release target is outside the PR matrix and only covered by release/manual workflows;
- stale, cancelled, skipped, or unavailable CI is not fresh evidence.

When a definition or import is feature-gated, compare its `cfg` predicate with every consumer. Validate both the enabled configuration and each relevant disabled configuration: an enabled-feature pass proves the consumer still works, while the workspace-wide no-default-features check catches warning-producing mismatches such as unused private definitions or imports. That pass runs `cargo check` without `--all-targets`, so it never compiles test targets: a helper gated on plain `test` whose only callers sit behind a feature is caught by the default-features/all-targets leg instead. Targeted feature combinations remain necessary when neither required CI configuration exercises the changed predicate.

The PostgreSQL memory job runs all non-ignored `zeroclaw-memory` tests with `memory-postgres` enabled, then runs the crate's ignored tests serially with `ZEROCLAW_TEST_POSTGRES_URL` pointed at its disposable service. To reproduce the database-backed half locally, provide an isolated PostgreSQL database and run `ZEROCLAW_TEST_POSTGRES_URL=postgres://<user>:<password>@127.0.0.1:5432/<database> cargo test --locked -p zeroclaw-memory --features memory-postgres -- --ignored --test-threads=1`. Each acceptance test owns a uniquely named schema and drops only that schema.

The MariaDB memory job mirrors that split with `memory-mariadb` and `ZEROCLAW_TEST_MARIADB_URL` against MariaDB 11.8. Local reproduction: `ZEROCLAW_TEST_MARIADB_URL=mysql://root:<root-password>@127.0.0.1:3306/<database> cargo test --locked -p zeroclaw-memory --features memory-mariadb -- --ignored --test-threads=1`. Each acceptance test creates and drops its own uniquely named database, so the configured user needs `CREATE` and `DROP` database privileges.

The MySQL memory job uses the same split with `memory-mysql` and `ZEROCLAW_TEST_MYSQL_URL` against MySQL 8.4 LTS. Local reproduction: `ZEROCLAW_TEST_MYSQL_URL=mysql://root:<root-password>@127.0.0.1:3306/<database> cargo test --locked -p zeroclaw-memory --features memory-mysql -- --ignored --test-threads=1`. Each acceptance test creates and drops its own uniquely named database, so the test user needs `CREATE`/`DROP` database privileges; runtime users need only the DML and DDL their configured schema requires. The service root account is disposable and used only in CI. Supported versions are MariaDB 11.4.5+ (CI 11.8) and MySQL 8.4 LTS; MySQL 8.0.17+ is best-effort and older MySQL versions fail with an explicit version error. The SQL stores are keyword-only (no vector search). `tls = true` enforces verified TLS with fail-closed transport checks against system roots; custom CA and client-certificate/mTLS support is tracked separately. `db_url` is secret and never logged.

Required Windows compilation stays automatic without a label, but it checks only code that the commands can compile. On PRs, `scripts/ci/windows_test_scope.py --required-jobs` reuses package-root classification and reverse dependency closure. The root command runs when the affected closure contains `zeroclaw`; the voice-wake command runs when it contains `zeroclaw-channels`. Internal path edges include optional, target-specific, build and dev dependencies conservatively. A standalone ZeroCode-only edit does not run these unrelated commands. Workspace manifests, lockfiles, toolchains, Cargo configuration, workflow/action controls, unknown paths, and missing or malformed evidence select all required Windows jobs. Master pushes and merge-queue builds always run all of them. Linux/macOS compilation remains unconditional.

Windows Service Smoke also runs the prebuilt installer tests under Windows PowerShell 5.1 and PowerShell 7. The user `PATH` checks modify and restore the current user's registry, so they run only on a disposable GitHub-hosted VM. Changes to `setup.bat`, the prebuilt installer, its tests or the Windows setup guide select this job.

The service smoke builds `windows_service_smoke_fixture`, which owns its synthetic daemon and argument dispatch. Root CLI changes in `src/main.rs` do not automatically select it. Service source, runtime module wiring, the fixture and smoke script, config/spawn dependencies, and relevant manifest/build controls retain coverage. The task-owner recovery job retains direct control-plane and runtime module-wiring triggers. Package manifests and build scripts select these native jobs when their reverse dependency closure reaches runtime; unrelated gateway or standalone-app manifests do not. The recovery shell entrypoint delegates to the same package selector rather than maintaining a second ownership registry.

The recovery tests run in their own `windows-task-owner-recovery` job on `blacksmith-8vcpu-windows-2025`, in parallel with compilation because their runtime unit-test harness cannot reuse `cargo check` output. An unselected job skips before allocating a Windows runner. `CI Required Gate` directly consumes the detector and each required Windows job, rejects missing selection outputs, and requires every selected job to succeed. A selected-but-skipped, failed or cancelled job cannot count as an intentional skip.

Recovery calls the pinned `Swatinem/rust-cache` action directly with `shared-key: windows-recovery-blacksmith`, rather than assuming the Windows build cache has a compatible Rust environment hash. Only successful `push` runs on `refs/heads/master` save this dedicated dependency cache; PR and merge-queue runs only restore it. A miss builds normally and does not skip either test. Default workspace-artifact cleanup remains enabled, so the runtime harness still compiles. Windows compilation keeps `use-blacksmith: 'false'` to select `Swatinem/rust-cache` rather than the sticky-disk cache.

### Code Analysis (`ci-code-analysis.yml`)

Runs Semgrep on pull requests to `master` and pushes to `master`, then uploads SARIF. The job configures Docker to check Google's public `mirror.gcr.io` cache first, preserving existing daemon settings and other mirrors. The Semgrep image keeps its canonical Docker Hub name and pinned digest; Docker falls back to Docker Hub on a cache miss. No registry credentials or Google account are required, including for fork PRs. A cache miss can still encounter Docker Hub's pull limits.

On same-repository pull requests, `scripts/ci/semgrep_advisory_comment.py` posts one advisory comment from the filtered diff-aware SARIF. The comment updates in place on later runs and is removed when a successful scan shows the branch introduces no findings. A failed or cancelled scan leaves any existing advisory comment unchanged. The scan stays report-only and never gates merge. Fork pull requests skip the comment because the `pull_request` token is read-only; the workflow does not use `pull_request_target` and does not run fork code with a write token.

### Mutation Report (`ci-mutants.yml`)

Add the `ci:mutants` label to a pull request targeting `master` to opt in. Adding the label starts the workflow for the current revision, and pushes run it again while the label remains, the same way `ci:windows` works. The label is a compute-cost switch, not a security approval.

`scripts/ci/mutants_report.py` asks [cargo-mutants](https://mutants.rs/) for the mutants inside the pull request's own diff, applies them one at a time, and reruns the tests of the crate each one is in. The job summary lists every mutant that all tests still pass with: an edit to the changed code that no test pins down.

It is a report. It uses the read-only `pull_request` event, does not feed `CI Required Gate`, and passes whatever the tests catch; it fails only when cargo-mutants itself cannot run. A change with more than 40 mutants is sampled with one shard, and the run stops after 40 minutes; the summary says how many mutants were tried. `mutants.out` is uploaded as an artifact for 14 days.

Configuration lives in `.cargo/mutants.toml`, which local runs share. To reproduce a report, install `cargo-mutants` and `cargo-nextest`, then run `python3 scripts/ci/mutants_report.py --base <base commit>` from the repository root.

Known limit: a mutant in code behind a feature that the crate's default test build leaves out is never compiled, so it is listed as not caught.

### Label-gated Advisory Windows Tests (`windows-tests.yml`)

Use `ci:windows` when executing tests on Windows can close a material gap left by compilation. Typical cases include process or service lifecycle changes, PowerShell execution, filesystem and path handling, encoding, native dependencies, and changes to Windows CI selection or execution. It is not a default label for every Rust PR, a docs-only change, or an unrelated Linux test failure.

Add the label once the candidate is stable enough for useful Windows evidence. Keep it during Windows-focused iteration when each update needs another run; remove it after a one-off validation is complete if later pushes do not need that coverage. Required Windows compilation remains automatic without the label. Nightly platform tests are a post-merge backstop, not a substitute for pre-merge execution when a change needs Windows-specific proof.

Add the `ci:windows` label to a PR targeting master to opt into advisory Windows tests. Adding that label starts the workflow for the current PR revision. Pushes and reopen events run it again while the label remains. Unrelated label additions neither rerun the tests nor cancel an active Windows run. Removing the label stops future automatic runs, but does not cancel a run already in progress. The label is a compute-cost switch, not a security approval; normal GitHub fork-workflow approval requirements still apply.

The workflow uses the ordinary read-only `pull_request` event, not `pull_request_target`, and tests the event's frozen merge SHA. It has no manual dispatch trigger. Keeping it separate from `ci.yml` lets label additions start only the advisory workflow, without restarting required CI. The required gate does not depend on these jobs.

Read the selector summary and the Windows job's own conclusion and logs before citing a pass. The Windows job uses `continue-on-error`, so a green workflow result alone does not prove its tests passed. Record the tested revision, selected scope, and any failed execution phase; distinguish test failures from selection or workflow failures using the logs.

The Linux selector checks formatting, compares the PR base SHA with the checked-out merge revision, and generates Cargo workspace metadata. It writes baseline `mode`, JSON `packages`, concise `reason`, and `needs_plugin_host` to job outputs and the step summary. The label opts into the existing selector, not an unconditional full suite. Nightly platform tests remain the automatic post-merge backstop.

`skip` means no changed path affects Rust compilation or tests covered by the current workspace suite. `scoped` maps Rust source, test, benchmark, example, and package-local manifest paths to package roots from Cargo metadata, closes that set over workspace reverse dependents, maps root `src/` and `tests/` to the root package, deduplicates package names, and excludes `zeroclaw-desktop` like the existing workspace suite. `full` is selected for workspace manifests or dependency resolution, `.cargo`, the Rust toolchain, CI or test infrastructure, the selector or workflow, unknown paths, ambiguous metadata, and other changes that cannot be mapped safely. Every `Cargo.lock` change selects `full` because workspace-wide dependency resolution can affect packages beyond the directly changed manifests. Direct changes to the root, gateway, or provider packages, plus changes to plugin, runtime, plugin config, WIT, root plugin activation, plugin backend filter, dependency, selector, selector-contract, `ci.yml`, or `windows-tests.yml` paths, set `needs_plugin_host=true`. The controlling-file cases make workflow revisions exercise the plugin-host path they own. Malformed or unavailable changed-path input selects baseline `full` and true. Missing or malformed Cargo metadata also selects baseline `full` with `needs_plugin_host=true` because the dependency closure cannot be established safely.

For `scoped`, the Windows job passes explicit `-p` arguments to `cargo nextest`; for `full`, it runs `cargo nextest run --locked --no-fail-fast --workspace --exclude zeroclaw-desktop`. When `needs_plugin_host=true`, it installs `wasm32-wasip2` and appends the feature-enabled `zeroclaw-plugins` component targets (`channel_plugin_e2e`, `tool_plugin_timeout_e2e`, `reference_plugin`, `reference_plugin_e2e`, and `tool_plugin_e2e`), plugin library tests, runtime live-config and admission regressions, gateway library tests, the root CLI plugin tests (the plugin registry client, the `plugins::` modules including the egress ceremony's Windows shell proofs, the CLI egress ceremony tests, and the `plugin update` tests in the root binary), the `plugin_update_cli` and `plugin_info_cli` component tests, which run the real binary, and the root `plugin_channel_runtime_e2e` and `channel_egress_e2e` targets. Every appended invocation runs even when an earlier one fails, and the summary preserves each phase status plus the failure inventory. The job reports separate baseline, plugin-host, and total durations. Ordinary `scoped` and `full` selections do not pay the plugin-host compilation cost. This PR workflow restores compatible `platform-test` cache entries but never saves them. It checks out the frozen PR merge SHA and does not persist checkout credentials. A skipped Windows job is intentional and visible beside the selector result.

### Scheduled Platform Tests (`platform-tests.yml`)

Runs `cargo nextest run --locked --workspace --exclude zeroclaw-desktop --no-fail-fast` on `macos-15` and `windows-latest` after a cheap Linux formatting check. This full-workspace run is the backstop for label-selected Windows coverage. The matrix runs nightly at 03:17 UTC, on manual dispatch, and for pull requests that match the [workflow's path filters](https://github.com/zeroclaw-labs/zeroclaw/blob/master/.github/workflows/platform-tests.yml).

A macOS test failure makes the workflow fail. The Windows leg uses `continue-on-error` because of a [cron workspace path mismatch](https://github.com/zeroclaw-labs/zeroclaw/issues/10561). Inspect its `Run tests` step to confirm the result. This workflow supplies portability evidence outside `CI Required Gate`. For pull requests outside the path filter, maintainers can dispatch the workflow against the branch when full platform proof is useful. Cache writes are reserved for runs on `master`.

### Desktop App Check (`desktop-check.yml`)

Runs `cargo clippy -p zeroclaw-desktop --all-targets -- -D warnings` and then `cargo test --locked -p zeroclaw-desktop` on `macos-15`, `ubuntu-22.04`, and `windows-latest`. The workspace lint and nextest jobs exclude `zeroclaw-desktop` because it needs the platform GUI toolchains, so this workflow is the only place the desktop app's tests run, including the Unix supervisor process-tree and readiness tests in `apps/tauri/src/daemon.rs` and the webview capability test. It runs on pull requests that change `apps/tauri/**` or the workflow itself, weekly, and on manual dispatch. It does not feed `CI Required Gate`.

### Daily Advisory Scan (`daily-audit.yml`)

Runs `cargo deny check advisories` and `cargo audit` daily at 09:00 UTC against `master`, with the same pinned cargo-deny and cargo-audit builds as the `Security` job in `ci.yml`. It is the only check that fails on an advisory already present on `master`, because the `Security` job judges each change against its base. It only reports: on findings the run fails and opens one `security` issue for each distinct set of advisory IDs. A run that finds the same set as an open issue links that issue instead of opening another, and a new advisory gets its own issue even while an older one, such as a tracking issue for an accepted advisory, is still open.

### Daily npm Audit (`daily-npm-audit.yml`)

Runs `npm audit --audit-level=high` daily at 09:23 UTC against `web/package-lock.json`. Opens one deduplicated `security` + `dependencies` issue when high-severity npm advisories affect the committed web lockfile.

### npm Dependency Review (`npm-deps-review.yml`)

Runs on pull requests to `master` that change `web/package-lock.json`. It runs `actions/dependency-review-action` with `fail-on-severity: high`, and the action checks runtime dependencies only by default, so the check fails when a lockfile change introduces a runtime dependency with a high or critical advisory. It has `contents: read` permission only and is a separate workflow, outside `CI Required Gate`.

### Weekly Trivy Image Scan (`trivy-scheduled.yml`)

Scans the published `dist` and `default-features` GHCR images every Saturday and uploads HIGH/CRITICAL findings to the Security tab as SARIF. The scan is report-first (`exit-code: 0` for findings), but a missing expected image fails the job before Trivy setup with the absent tag and the owning publisher workflow named in the error.

### Weekly Scoop Bucket Canary (`scoop-bucket-canary.yml`)

Rehearses the Scoop publish path against the current stable release every Monday. It resolves the latest `vX.Y.Z` tag and calls `pub-scoop.yml` with both `dry_run: true` and `credential_canary: true`, so it exercises the real `SCOOP_BUCKET_TOKEN` against the real bucket without writing anything.

`credential_canary` is the fail-closed part of that contract: a missing `SCOOP_BUCKET_REPO` or `SCOOP_BUCKET_TOKEN` fails the run, and configured credentials must reach the `git push --dry-run` authorization probe. A generic manual `pub-scoop.yml` run with only `dry_run: true` remains permissive for manifest generation and may skip that probe when credentials are unavailable; do not use the generic mode as credential-verification evidence.

This exists because `SCOOP_BUCKET_TOKEN` is account-bound: it expires, and it silently loses write when the owning identity's collaborator grant on the bucket changes. Both have happened. Before the canary, the only thing that exercised the credential was the post-publish `scoop` job, so a dead token was discovered after the release was already cut and announced, and the bucket had to be updated by hand.

The canary detects credential rot. It is deliberately not what keeps the bucket correct, and it is not wired into Release Stable: a dead package-manager credential must never gate or delay a release.

#### How the Scoop bucket stays correct

Today the release publisher is the only automated writer:

1. **`pub-scoop.yml` pushes on release.** Scoop users see the new version immediately when this succeeds. It needs the cross-repo `SCOOP_BUCKET_TOKEN`, which is the fragile part.
2. **Maintainers recover failed pushes.** Rotate or repair the token, dispatch Scoop Bucket Canary to verify it through the fail-closed `credential_canary` path, rerun the publisher with `dry_run: false`, and confirm the bucket manifest landed the release version.

Before a real update, the publisher compares the generated manifest with a fresh
bucket clone. A missing manifest permits the first publication. A newer bucket
version, an invalid manifest or a conflicting URL or checksum for the same
version stops publication. An equivalent retry preserves bucket metadata.
If another writer wins the push, inspect the bucket before rerunning the
publisher for the intended release. Never force the push.

A bucket-side Excavator is proposed in [scoop-zeroclaw#1](https://github.com/zeroclaw-labs/scoop-zeroclaw/pull/1). Once that workflow is merged, the bucket repository grants Actions read/write workflow permission, and a maintainer smoke test proves that it commits an update, it can become a credential-independent recovery layer. Until all three conditions are satisfied, do not assume a failed publisher will self-heal.

The `checkver` and `autoupdate` blocks are already load-bearing for the planned Excavator path. The current push path also uses `scripts/release/scoop_metadata.sh` to derive its release URL template from `autoupdate`, so both paths share one manifest contract. Do not remove those blocks, and do not hand-edit them out of `dist/scoop/zeroclaw.json`.

### PR Path Labeler (`pr-path-labeler.yml`)

Auto-applies path and scope labels based on changed files. It runs on PR open, reopen, and every pushed update to the PR branch, for PRs that target `master`. Because `sync-labels: true` is enabled, labels defined in `.github/labeler.yml` are recalculated from the current PR file set.

This workflow does not apply `risk:*`, `size:*`, `type:*`, contributor-tier, status, resolution, stale, or pickup labels. If a PR is missing a path/scope label, check whether the paths in `.github/labeler.yml` cover the changes.

Dependabot has separate label configuration in `.github/dependabot.yml` for its own PRs. Cargo update PRs start with `dependencies`; GitHub Actions and Docker update PRs start with `ci` and `dependencies`.

### Actions policies for the PR labelers

GitHub blocks `pull_request_target` on public repositories unless an Actions policy allows it. Two repository Actions policies (Settings → Actions → Policies) allow it for the three PR labelers only, by exact workflow path:

- "Allow pull_request_target: PR path and size labelers" targets `.github/workflows/pr-path-labeler.yml` and `.github/workflows/pr-size-labeler.yml` and allows `pull_request_target`.
- "Allow pull_request_target: PR risk report" targets `.github/workflows/pr-risk-labeler.yml` and allows `pull_request_target` and `workflow_dispatch`.

Every other workflow stays under GitHub's default block. A new workflow that needs `pull_request_target` must be added to a policy deliberately, after review. If a labeler run ends in `startup_failure` with "GitHub restricts `pull_request_target`", check that its path is still listed in these policies.

### PR Size Labeler (`pr-size-labeler.yml`)

Applies exactly one canonical `size:*` label from PR file metadata. It runs on PR open, reopen, and every pushed update to the PR branch. The classifier counts additions plus deletions after excluding docs-like files and `Cargo.lock`, then applies the threshold table from [Labels](./labels.md#size-labels).

This workflow runs in `pull_request_target` so it can write labels on fork PRs, but it fetches the classifier script from the trusted workflow/default-branch revision. It does not check out, build, import, source, or execute pull-request code. It does not apply `risk:*`, `type:*`, contributor-tier, status, resolution, stale, pickup, or ProjectV2 fields.

### PR Risk Report (`pr-risk-labeler.yml`)

Runs on PR updates and risk/security label changes through `pull_request_target`, plus manual dispatch for one PR. It resolves the trusted revision to one commit and fetches the classifier and JSON-compatible policy from that commit, reads PR metadata, changed files, labels, and API source text only when the #9530 test-only proof needs it, and writes a human-readable step summary plus JSON evidence. It never checks out, builds, imports, sources, or executes pull-request code.

Phase 2 is report-only: the workflow has `contents: read` and `pull-requests: read` permissions, does not add, remove, or replace labels, does not create commit statuses, does not enforce approval counts, and does not require a repository ruleset. `risk:manual` is reported as a hard freeze for future mutation, while `domain:security` is reported independently from the proposed `risk:*` result.

The classifier defaults uncertain evidence upward. Docs, fixtures, and known mechanical metadata may be `risk:low`; ordinary behavior changes are `risk:medium`; configured trust, credential, compatibility, governance, release-authority, security, or toolchain-floor paths are `risk:high`. The checked-in policy also carries deterministic changed-line escalation rules for workflow permission expansion, secret access, OIDC, artifact publication, release behavior, elevated `pull_request_target`, toolchain install or container baselines, release-floor changes, and likely WIT contracts. If one of those content-sensitive files changes but the patch is unavailable or malformed, the report stays high instead of guessing medium. The #9530 exception can recommend `risk:medium` only when a complete Rust patch and matching base/head source prove that every high-risk Rust change remains inside existing `#[cfg(test)]` code; missing, truncated, malformed, mixed, conditional-compilation, rename, add, and remove evidence stays high.

### Project Dashboard Planner (`project-dashboard-plan.yml`)

Runs manually for a single issue number. It reads issue state and labels, then writes a report-only step summary proposing the existing Project Status value that best matches the issue.

This workflow does not run automatically on issue events, write ProjectV2 fields, edit issues, add labels, post comments, or recalculate PR `risk:*` or `type:*` labels. Live ProjectV2 mutation or automatic issue-event planning needs a separately approved field mapping, trigger policy, and project-scoped credential.

### Validate PR title (`pr-title.yml`)

Runs on every PR open/edit/synchronize. Runs the validator unit tests (`scripts/check-pr-title.test.sh`) and checks the PR title against Conventional Commits (`scripts/check-pr-title.sh`).

### Deploy mdBook docs to Pages (`docs-deploy.yml`)

Triggered on tag push (and `workflow_dispatch`); builds and publishes versioned docs to the `gh-pages` branch. See [Release Runbook → Versioned documentation deployment](./release-runbook.md#step-7-versioned-documentation-deployment) for the version-floor and bootstrap rules.

### Validate Translations Pin (`validate-translations-pin.yml`)

Runs on pull requests that move the `docs/book/po` submodule gitlink, change `.gitmodules`, or change this workflow. It checks out the catalogues at the pinned submodule commit and fails if that commit holds no `.po` files, if any catalogue fails `msgfmt --check-format`, or if any catalogue's set of source strings (`msgid` entries) differs from the others. `scripts/release/bump-version.sh` leaves the pin alone. After the version bump, `scripts/release/refresh-translations.sh` tags the catalogues and pins the gitlink to that tag (see [Release Runbook → Refresh and pin translations](./release-runbook.md#refresh-and-pin-translations)), and this check validates that pin before it merges.

When the PR changes the gitlink relative to the merge commit's first parent, the workflow also runs the strict `mdbook check --release-examples` checks. A workflow-only change keeps validating the existing pin with the original format and parity checks.

### Docker Image PR Check (`docker-image-pr.yml`)

Runs only when Docker image, Compose, release-Docker context files, or the shell-capability sources (`crates/zeroclaw-config/src/platform/**`, `crates/zeroclaw-runtime/src/tools/mod.rs`, `crates/zeroclaw-skills/src/lib.rs`, `crates/zeroclaw-api/src/runtime_traits.rs`) and the shell-free image smoke change. It validates the merged default-plus-Alpine Compose configuration and, for changes beyond Compose-only edits, builds the default and Debian prebuilt smoke images plus the source Dockerfiles without pushing them. When the only Docker-path change is `release-stable-manual.yml`, it builds just the prebuilt smoke images: the release workflow's Docker job packages prebuilt binaries through `scripts/ci/prepare_docker_context.sh`, which those images exercise, and it never consumes the source Dockerfiles. The shell-capability sources and the shell-free smoke do not count against that shortcut, because the diff also lists whatever master changed since the PR branched and those files change often; a PR that changes both the release workflow and a shell-capability source therefore builds only the prebuilt smoke images and does not run the shell-free smoke. A diff that also touches any other source-image input (a Dockerfile, the Containerfile, Compose files, `.dockerignore`, the config template, the Docker context scripts, or this workflow) still builds the full source matrix. When every source-image input in the diff is a shell-capability source or the shell-free smoke (`scripts/ci/smoke_release_image_no_shell.sh`, `scripts/ci/mock_chat_server.py`), the selection ignores files that are not source-image inputs and builds only the default `linux/amd64` source image, which is the root `Dockerfile`'s distroless release stage, and runs the checks that lane carries (the non-root user check, the Compose published-port smoke and the shell-free smoke); that case builds no prebuilt smoke images. That smoke starts the image, which has no shell, against a stand-in chat provider, requires `POST /webhook` to return the provider's reply, and requires that no tool offered to the model is `shell` or `schedule`. It runs only on pull requests that change the paths above, never on master or the merge queue. It asserts the webhook turn in that image and makes no claim about other entry points that build the native runtime through `create_runtime`; the paths above do not include those callers, so a change confined to one of them does not trigger it. The default and Alpine source images build for `linux/amd64` and `linux/arm64`; the Debian source image builds for `linux/amd64`. Separate Alpine and Debian `linux/amd64` lanes enable `plugins-wasm-runtime-only` so their builder contexts continuously prove that the repository WIT contract is available to plugin-enabled source builds.

The all-features `Containerfile` source image builds for `linux/amd64` when that file or the Docker workflow changes. It uses an isolated cache scope and is neither loaded nor pushed. The Alpine amd64 lane runs both binaries, starts the built image through the merged Compose configuration, and checks the gateway health and dashboard surfaces. The Alpine arm64 lane is compile- and image-assembly coverage only. It cross-builds on `blacksmith-8vcpu-ubuntu-2404`, the existing 32 GB heavy Rust runner class, because its release link exhausted memory on `ubuntu-latest`. Other Docker jobs remain on `ubuntu-latest`; release optimization, build flags and matrix size are unchanged. Compose-only changes use a reduced Alpine amd64 matrix so they still exercise the runtime contract without rebuilding unrelated images. All jobs have read-only repository permissions and no registry write permission.

### Docker Publish (`docker-publish.yml`)

Builds, signs, and scans the generated five-variant matrix from `dev/ci/docker-tags.toml`: `minimal`, `default-features`, `dist`, `dist-broad`, and `all-features`. A human-created `v*` tag starts this workflow directly. A stable release started with `workflow_dispatch` creates its tag with `GITHUB_TOKEN`, which does not emit another tag-push event, so `release-stable-manual.yml` calls Docker Publish synchronously at the immutable release tag after the canonical release and Docker jobs succeed.

The `dist-broad` tag builds with thin LTO instead of the repository default fat LTO. Fat LTO exceeds the arm64 runner memory while linking `zeroclaw` (rustc is killed at about 16 GB), so the generated matrix carries a per-tag release-profile override for this tag only and the workflow passes it as build args. Every other tag emits no override and keeps the Dockerfile's fat-LTO default, so its build is byte-for-byte unchanged.

This matrix supplements rather than replaces the stable release's prebuilt `latest`, versioned, and `debian` images. The two paths use different build inputs and publish distinct tags.

For a manual repair, dispatch Docker Publish from `master`. Set `release_ref`
to an existing `vX.Y.Z` tag and use `stems` to select the affected variants.
Leaving `stems` empty also builds the relay. Dry runs accept a branch, tag
or commit. With `push` enabled, all builds use the commit resolved from the
release tag, even if a branch has the same name.

Keep `floating` off for an older release. A manual floating update checks
GitHub Latest before building and again before promoting each signed image
digest. If Latest changes during a build, the versioned image may already
be published. Check its digest and the current floating tag before retrying.

Every run that pushes a stable release ends with the `docker-hub` job, which calls Docker Hub Mirror for it.

### Docker Hub Mirror (`docker-hub-mirror.yml`)

Copies a published release's images from GHCR to Docker Hub: `ghcr.io/zeroclaw-labs/zeroclaw` to `docker.io/zeroclawlabs/zeroclaw`, and `ghcr.io/zeroclaw-labs/zeroclaw-zerorelay` to `docker.io/zeroclawlabs/zeroclaw-zerorelay`. GHCR stays the source: nothing is built here. `scripts/ci/mirror_release_to_dockerhub.sh` copies each image by digest with `cosign copy`, so Docker Hub serves the same manifests with the same cosign signatures. The copy waits for the images to be published and signed, not for the report-only vulnerability scans, which can still be running on GHCR.

The script copies the release's pinned tags (`vX.Y.Z`, `vX.Y.Z-debian`, `<stem>-vX.Y.Z`), and a floating tag (`latest`, `debian`, `<stem>`) only when GHCR's copy of it already points at one of those images. Docker Hub's floating tags therefore follow GHCR's, and copying an older release again cannot move them back. An image with no tag for the release is skipped with a warning, and the run fails only when no image has one. `scripts/ci/mirror_release_to_dockerhub.test.sh` covers both offline.

Copies run one at a time. The script reads GHCR's tags and then writes them to Docker Hub, so a copy of an older release that overlapped a newer one could put `latest` back. Every run that copies therefore waits in one shared concurrency group, for every release and for both ways of starting it, and reads the tags only once it is its turn. Waiting copies are kept, not cancelled, and their order doesn't matter. Dry runs copy nothing and don't wait.

Docker Publish calls it from its `docker-hub` job after the image jobs finish, including when one matrix leg failed, and only for a stable release tag; prerelease images stay on GHCR. A release started by a tag push calls it once more, from Release Stable after its `docker` job: Docker Publish is then a separate run, and its copy can finish before the default and Debian images exist. To copy a release again, for example after a Docker Hub outage, dispatch it with the release tag: it prints the plan unless `push` is set.

The token lives in the `docker-hub` environment as `DOCKERHUB_TOKEN`. GitHub resolves an environment secret in a reusable workflow only when each caller passes it on by name, so `release-stable-manual.yml` passes that one secret to both of its callers of the mirror: Docker Publish, which passes it on, and its own `docker-hub` job. Without the token, a copy is skipped with a warning annotation and the run stays green.

### Discord Release (`discord-release.yml`)

Fires after a successful stable release. Posts the release notes to the community Discord.

### Tweet Release (`tweet-release.yml`)

Fires after a successful stable release. Posts an announcement tweet.

### Reddit Release (`reddit-release.yml`)

Stable can publish a different link for each project community. Both are off by default.

| Community | Link | Enable variable | Optional link flair template |
| --- | --- | --- | --- |
| r/zeroclaw | Release notes and downloads | `REDDIT_ZEROCLAW_ENABLED` | `REDDIT_ZEROCLAW_FLAIR_ID` |
| r/zeroclawlabs | Source comparison from the tagged changelog | `REDDIT_ZEROCLAWLABS_ENABLED` | `REDDIT_ZEROCLAWLABS_FLAIR_ID` |

1. Confirm the community permits release links and obtain [Reddit approval](https://support.reddithelp.com/hc/en-us/articles/42728983564564-Responsible-Builder-Policy) for the integration. Use a dedicated app account and its approved OAuth client with the `submit` scope.
2. Set the repository variable `REDDIT_APP_USERNAME` without `u/`. Set the corresponding flair variable if a community requires a link flair template.
3. Store the three app credentials listed below as Actions secrets. Keep them out of workflow inputs. Preview the link using the [release runbook](release-runbook.md).
4. Set the enable variable to `true` for each approved community. Clear it to disable posting. The next published stable release is eligible. Older releases are never backfilled automatically.

Submissions are serialized per community and tag and request duplicate-link rejection. Check the post receipt in the job summary. If the network drops or the result is uncertain, check the community before a manual retry. The workflow makes no automatic retry. A manual live run requires `master`, the community's enable switch and the current public GitHub Latest tag. The contributor job requires a canonical comparison URL under the final `## Full Changelog` heading in the tagged `CHANGELOG-next.md`. Without that URL, it stops before posting.

### Weekly AUR Freshness Check (`aur-freshness-check.yml`)

Compares the published `zeroclawlabs` AUR version against the current stable GitHub release every Monday, and fails if the AUR is behind.

Publishing to the AUR is fire-and-forget: if `pub-aur.yml` fails, nothing re-checks, so the package silently falls behind. That is exactly what happened after v0.8.4. An `aur.archlinux.org` maintenance window overlapped the release, the single unretried clone failed with `The AUR is down due to maintenance`, and the package sat three weeks behind with no signal. The publisher now allows at most one active non-dry-run publish and retries to survive a short outage; GitHub may supersede an earlier queued real publish in the same concurrency group, while dry runs use a separate group. Every attempt reclones the authoritative package state and refuses to replace a newer `epoch:pkgver-pkgrel` tuple with an older one. A retry budget still cannot cover every failure, so this check is the backstop that turns a silent miss or superseded run into a visible one.

If the AUR RPC is unreachable the check warns and passes rather than failing. An AUR outage is an upstream availability problem, not package staleness, and the next scheduled run re-checks. Staleness is durable, so a delayed detection is acceptable; a weekly page about someone else's maintenance window is not.

Docs are built and published as part of the release pipeline rather than on every `master` push. Translation is a local-only workflow for dedicated translation-cache PRs, new locales, and release translation passes. Routine English docs PRs may defer broad generated `.po` churn. See [Docs & Translations](./docs-and-translations.md) for contributor guidance and the [Release Runbook](./release-runbook.md#refresh-and-pin-translations) for the release procedure.

## Manual and Advisory Workflows

### Core benchmarks (`benchmark.yml`)

Use **Actions → Core benchmarks → Run workflow** on `master`. Select one suite
and two different, full lowercase commit IDs. Use an upstream branch tip or an
ancestor of master. The baseline can also be an ancestor of the candidate.
Review both commits, their build scripts and the pinned
[zeroclaw-ab harness](https://github.com/zeroclaw-labs/zeroclaw-ab) before approval.
Only use trusted revisions. This job runs their code.

For example, to reproduce the [V4 switch review](https://github.com/zeroclaw-labs/zeroclaw/issues/13258)
while the candidate is an upstream tip, run the following command.

```sh
gh workflow run benchmark.yml --repo zeroclaw-labs/zeroclaw --ref master \
  -f suite=models -f runner=macos-15 \
  -f baseline=e4cf0da262d5958b495ad84c0f73bf25a66f04cc \
  -f candidate=07219f4f2c36216027ea3fabe0f13812b9fa971b
```

Use `macos-15` for all six suites. The `resources`, `listeners` and `endurance`
probes require Darwin process counters. The `models`, `size` and `permissions`
suites also accept `ubuntu-24.04`. Both model builds must read the V4 fixture.
Listener and model candidates must support the requested live operation.
For permissions, both commits must expose `NativeToolPolicy`. The harness
builds its policy probe against each config crate without applying prototype
patches. A failed correctness assertion stops publication.

The protected `core-benchmarks` environment is the operator list. Configure
individual human reviewers from the [Core membership decisions](../foundations/fnd-003-governance.md#53-recording-team-membership).
Maintain at least two operators and remove access when someone leaves Core.
Use a single custom deployment branch rule for `master`, prevent self-review
and disallow administrator bypass. Leave the environment free of secrets.
The requester must be a listed reviewer. A different listed reviewer must
approve the run. Write access alone is insufficient. Submit a fresh request
instead of re-running jobs. Missing policy, changed inputs or unverified
approval stop the run before either source tree is built.

The job builds the revisions in separate temporary checkouts with locked
dependencies, using a single hosted machine. Compare paired measurements
within each run. Treat different runner types and different runs separately.
Read the job summary and download `benchmark-RUN_ID-1` before retention expires.
The measurement job has read-only repository access. To preserve a public
result, import it in a trusted zeroclaw-ab checkout with `python3 -B ci/archive.py RUN_ID`,
regenerate the dashboard and review the five evidence files in a results PR.
The dashboard updates when that PR lands on the benchmark repository's main
branch. Never use a local session directory as the upload path.

Run `python3 -IB scripts/github/benchmark_test.py` and
`actionlint .github/workflows/benchmark.yml` after changing this workflow.

### Docker dist rehearsal (`docker-dist-rehearsal.yml`)

Dispatch **Docker dist rehearsal** on protected `master` after the release
changes have landed. The default job times the regular AMD64 builder producing
both Linux platforms. Set `compare_native` to add two independent jobs on native
AMD64 and ARM64 hosts at the same commit. Each job has a 120-minute ceiling.
Keep the comparison off the production release window to avoid competing for
capacity.

Each job reads the generated `dist` recipe from `dev/ci/docker-tags.toml`,
uses the release build arguments and bounded memory settings, and exports a
temporary OCI archive. The experiment adds a source revision label and omits
Buildx provenance metadata to measure only the image payload. Candidate digests
can differ from the signed registry images. The workflow has read-only access,
makes no registry login, and deletes the runner-local archives after checking
the copy. Only measurements and digests appear in the job summary.

Record the build and export time, local copy time, verification time, bytes,
wall time and aggregate runner minutes for at least three paired runs. Compare
the slower native finish against the cross-build finish. The local copy excludes
network transfer and the cost of joining native manifests. Neither native job
alone qualifies a multi-platform image.

Keep production publishing unchanged until a separate private staging trial
measures transfer, assembly, signing, scanning and promotion within 15 minutes
after approval. Require both architectures and the reviewed source. Before a
retry, compare the pinned registry digest with the approved candidate. Reuse
an exact match, stop on a conflict and never move a floating tag over a newer
release. The rehearsal cannot promote images. To stop the experiment, cancel
its run and leave `Docker Publish` as the release path.

### Monthly Outdated Scan (`monthly-outdated.yml`)

Scheduled monthly scan on the 1st of every month at 09:00 UTC. Runs `cargo outdated --workspace` across all workspace members. Opens a `dependencies`-labeled issue when stale deps are found. Permissions: `contents: read` + `issues: write`. Dedup guard prevents piling up if the previous issue is still open.

The issue preview may be truncated, but its linked `monthly-outdated-report` artifact retains the complete scan output for 30 days.

First triage step for a new issue: check if the reported outdated crates have semver-incompatible bumps and whether the consuming crate's API changed. If the bump is trivial (patch/minor), create a short dep-only PR. If the upgrade is blocked by semver breaks, close the issue with a note and the blocking crate name.

### Cross-Platform Build (`cross-platform-build-manual.yml`)

Manual trigger for building release binaries across the full target matrix: Linux x86_64/aarch64 GNU and MUSL plus armv7 and arm hard-float, macOS Intel/ARM, Windows x86_64, and `aarch64-linux-android` (built with the NDK). Use this to verify a branch compiles cleanly on non-Linux targets before tagging.

Every dispatch also runs a small release-tool smoke matrix independently of the builds. Set `release_tools_only` when only this evidence is needed; the web and release-build jobs are then skipped. On trusted GitHub-hosted Linux x86_64, the smoke installs the pinned `cross` archive, confirms both `cross` and `cross-util`, and records `cross --version`. On trusted GitHub-hosted Windows x86_64, it uses the same Rust version and Bash-to-Cargo path shape as the stable release workflow, then records both `cargo-tauri.exe --version` and `cargo tauri --version`. Each leg records the exact tested commit and runner architecture in the public job summary. The smoke uses read-only repository permissions and has no publishing job, environment, secret, or artifact upload.

MUSL build legs also install `cross` through `scripts/ci/install_release_tool.sh`, which downloads the exact pinned upstream release asset and verifies its SHA-256 before installing it. The required Repository Structure job tests the supported runner-to-asset mapping and the smoke workflow contract without making network calls.

The default `qualification_profile: normal` retains the full matrix, the
`dist-broad` raw-binary smoke route, the standard `dist` archive route, the
normal cache policies, and the existing ARM64 memory lifecycle and macOS
180-minute ceiling. The normal jobs keep `CARGO_INCREMENTAL=0`. Once the
dashboard and fixture uploads finish, each of the ten targets calls the
read-only `cross-platform-target.yml` workflow. Each of the seven plugin
hosts runs its own native smoke immediately after its build. Android and the
two ARM32 targets have no native plugin smoke. An unexpected caller,
unsupported distribution or skipped required job fails qualification.
The normal completion check also requires successful release tools,
dashboard, plugin packages and the whole target matrix.

For a runner failure, retry just that target's **Build** job and its
dependents. For a transient smoke failure, retry that **Plugin Smoke** job
while its inputs remain available. The normal `dist` smoke downloads a single
artifact by the successful build's ID and checks its uploaded ZIP digest.
Normal-profile uploads keep their existing names on the first attempt and
append `-attempt-N` on retries. Earlier uploads remain available until expiry.
It verifies the archive against the producing attempt, current source, run
and target. The smoke's `archive-producer-<target>.json` records both attempt
numbers alongside the original archive validation and plugin report. A
missing output, missing artifact or identity mismatch fails the job. Start
a fresh qualification if evidence cannot be restored, including after
the one-day dashboard or seven-day archive retention period. Never edit
an attempt number or substitute an archive by name. The finite GNU profile
below still requires all receipts in one attempt.

Select `qualification_profile: stable-gnu-ubuntu22` with `distribution: dist`
and `release_tools_only: false` for a finite, nonpublishing qualification.
Empty, unknown, malformed, broad-distribution, or tools-only combinations are
refused. Four GNU build rows run on Ubuntu22: x86_64, aarch64, armv7, and arm.
They call the same local `build-release-payloads` action as Stable, with its
existing linker and ARMv6 bindings, Rust 1.100.1, locked release profile, explicit
canonical features, ordinary Cargo jobs, three payloads per row, 90-minute
ceiling, and inclusive 83,886,080-byte main-binary cap. Only the qualifier
enables the action's features output; its manifest consumes that single
resolution. Stable leaves the evidence switch off.

Separate web and fixture producers use the existing entrypoints and Stable
toolchain setup. These three build roles call the pinned Swatinem action
directly with the original `web`, `plugin-smoke-packages`, and `build` shared
keys. The fixture prefix and each Ubuntu22 target prefix match Stable, and
default target restoration remains enabled. Every qualifier cache uses
`save-if: false`, even on master. These roles omit the workflow/job
`CARGO_INCREMENTAL` declaration, matching Stable. The pinned cache action
exports `CARGO_INCREMENTAL=0` before constructing its cache configuration
and leaves that value in subsequent steps. Producer receipts require and
record the effective string `"0"`; completeness checks the same value.
The action-exported value is retained. The normal web cache policy is unchanged.
Action logs must supply the actual primary key, restore keys, hit, and cache
source before cache parity can be accepted. These inputs guarantee neither a
warm cache nor a later Stable build duration.

The two native consumers run x86 GNU on Ubuntu22 and ARM64 GNU on Ubuntu24-arm,
with 30-minute ceilings. Each verifies and extracts its same-run archive,
runs the full verbose scripted-provider suite within five minutes, and
unconditionally invokes the archive-aware plugin smoke. There is no raw
fallback. The selected completeness job runs even after an upstream failure
and rejects every missing, skipped, failed, or cancelled role. It checks four
archives with the unchanged verifier, twelve input hashes and their saved
ELF, compiler/sysroot and resource observations, and two native evidence
carriers. Source commit, tree, run, attempt, profile, web and fixture hashes
bind the receipts to one dispatch.

Before accepting this route, retain the actual cache receipts, interpret all
twelve ABI observations, and inspect each native carrier's named thirteen
provider tests and eighteen archive controls. A successful job or carrier
inventory alone does not replace those results or maintainer review. Missing
or uninterpretable evidence holds acceptance; it does not authorize an
automatic budget, resource, feature, or ABI-policy change. Ubuntu24 ARM64
execution is not Ubuntu22 ARM64 runtime proof. ARM32, companion execution,
Darwin, MUSL, Android, Windows, Stable's full matrix, and release
readiness require their own evidence. A source change alone proves none of
these runtime results.

### macOS sidecar timing trial (`macos-sidecar-trial.yml`)

For [#11839](https://github.com/zeroclaw-labs/zeroclaw/issues/11839), run **macOS sidecar timing trial** manually on a reviewed revision with an agreed runner budget. Each dispatch uses one Linux dashboard build, three concurrent macOS builds, a macOS join job and a Linux report. The trial uses standard hosted runners with no restored Cargo caches. It has no publishing permissions or Apple credentials.

All three builds consume one dashboard and use the same locked `dist` release recipe with `embedded-web`. The control calls the production universal helper. Two separate jobs call it once per target, using the same macOS runner class as the control. The join checks both producer receipts and thin architectures before `lipo`. Both universal binaries must serve the dashboard from an empty directory. Temporary workflow artifacts expire after one day.

The report separates feature resolution (`cargo run`, including the host build
of `xtask`) from each kernel compilation (`cargo build --timings`). The serial
control can reuse the first slice's host build. Compare both rows before
estimating how much time a shared resolver could save. Wall time uses a
monotonic clock. CPU time combines user and system time for the child
processes and can exceed wall time. Max RSS is the child resource usage
reported by macOS, in MiB when available. It does not measure the combined
peak of overlapping processes or the runner's total memory use.

Each `sidecar-timings-<job>-<run>-<attempt>` artifact contains `timings.json`
and one `<job>-<target>.html` Cargo report per compilation. The serial job
saves the ARM report before Cargo builds the Intel slice. The JSON binds
the measurements and report digests to the source, dashboard, run, attempt
and producing job. Download all three artifacts within one day. Stage
times include measurement overhead. Elapsed times also include uploads.
Only the manual trial passes `--trial-timings` to the desktop helper.

Rerun **all jobs** for another sample. GitHub can list retained jobs under the latest attempt even when only the report ran again. The report checks the original dashboard receipt and rejects timings carried over from an earlier attempt.

Use the report from at least three complete runs on the same commit. Compare median elapsed time saved, total macOS job-seconds and queue delays. The elapsed clock begins when the dashboard finishes. Parallel overhead includes queue, setup, artifact transfer, join and smoke time outside the longer slice stage. Investigate delays over ten minutes. Reject the change if median savings are under 30 minutes, the runner budget is exceeded or any payload check fails.

The trial ends before Tauri packaging. A separate reviewed change must demonstrate signing, notarization and installer parity before adoption. To stop the experiment, stop dispatching it. Stable does not consume these artifacts.

### Cross-Platform Clippy (`cross-platform-clippy.yml`)

Manual and weekly scheduled advisory lint coverage on macOS aarch64 and Windows x86_64 targets. It mirrors the required PR lint command with `--target` set for each platform, but intentionally does not run on PRs and is not part of `CI Required Gate`.

Required Linux Clippy, advisory cross-platform Clippy, and targeted Windows Clippy call `scripts/ci/run_clippy.sh`. That runner owns the supported command shapes, Cargo exit-status propagation, and the shared duration, cache, compile-count, and download-count diagnostics. The workflow files continue to own triggers, runners, toolchains, caches, timeouts, and required-gate membership.

### Release Stable (`release-stable-manual.yml`)

Manual trigger for the full release pipeline. Builds all targets, creates the GitHub Release, pushes the prebuilt `latest`, versioned, and `debian` Docker images to GHCR, calls the generated Docker variant matrix at the release tag, triggers the website redeploy, and invokes the distribution sub-workflows (Scoop, AUR, Discord, tweet). Homebrew Core detects new releases through its own autobump service. Three environment gates require maintainer approval mid-run: `github-releases` (the `publish` job), `docker` (the `docker` job), and `crates-io` (the crates.io upload in `pub-crates.yml`).

Downloadable assets use GitHub-hosted Build Level 2 attestations. Offline
bundles and trusted-root material ship inside one verification archive, and
both SBOM formats are checksummed and attested before the release is created.
Cosign remains limited to GHCR image signing.

Every 64-bit archive except the experimental Android one carries the WASM
plugin host, and a dispatched release proves it before the GitHub Release and
its own image pushes: `plugin-smoke-packages` builds the fixture plugin
packages once on Linux, and `plugin-smoke` downloads each archive on a runner
of its own platform and runs `scripts/ci/plugin_artifact_smoke.sh` against the
packaged binary (the same script the `check-plugin-backends` smoke leg runs on
pull requests). `publish` and `docker` wait for every leg. An xtask test keeps
the leg list equal to the registry's per-target plugin policy, so a target
cannot carry the host without a leg or lose its leg while it still carries the
host. The build legs fail any binary over the 80 MiB cap set on the size
check step. The manual Cross-Platform Build workflow rehearses the same legs
against the binaries it builds, so a distribution change is measured and proven
from one dispatch before a release runs. A release started by a tag push also
triggers Docker Publish on its own `v*` tag trigger, and that run does not wait
for the smoke.

See the [Release Runbook](./release-runbook.md) for the full procedure.

Release-only build tools do not compile from source on every run. The workflow
installs pinned upstream `cross` and Tauri CLI release binaries through
`scripts/ci/install_release_tool.sh`; that script verifies a repository-owned
SHA-256 for each runner-specific archive before placing the binary in Cargo's
bin directory. Updating either tool requires updating its version, asset name,
and checksum together, then running `scripts/ci/install_release_tool.test.sh`.

### Package Publishers

Each fires on `workflow_dispatch` with a version input. They are also invoked from the release workflow after a successful publish.

| Workflow | What it does |
|---|---|
| `pub-aur.yml` | Updates the Arch User Repository `PKGBUILD` and pushes to the AUR |
| `pub-crates.yml` | Packages and verifies the coordinated workspace release, then publishes it to crates.io in dependency order behind the `crates-io` environment gate |
| `pub-scoop.yml` | Updates the Scoop manifest for Windows |

Homebrew Core's
[official autobump service](https://docs.brew.sh/Autobump) discovers stable
GitHub releases and opens formula bumps independently. Do not restore a
project-owned Homebrew publisher or fork token; that duplicates Homebrew's
authoritative automation.

## Required secrets

| Secret | Used by |
|---|---|
| `AUR_SSH_KEY` | `pub-aur.yml` |
| `CARGO_REGISTRY_TOKEN` | Repository secret explicitly passed to `pub-crates.yml` and referenced only by its protected publish job; v0.8.5 needs `publish-new` for `zerorelay`, `zeroclaw-relay-proto`, and `zeroclaw-tls`, while later coordinated updates need `publish-update` |
| `DISCORD_WEBHOOK_URL` | `discord-release.yml` |
| `REDDIT_CLIENT_ID`, `REDDIT_CLIENT_SECRET`, `REDDIT_REFRESH_TOKEN` | `reddit-release.yml`, only for opt-in link submissions |
| `TWITTER_ACCESS_TOKEN`, `TWITTER_ACCESS_TOKEN_SECRET`, `TWITTER_CONSUMER_API_KEY`, `TWITTER_CONSUMER_API_SECRET_KEY` | `tweet-release.yml` |
| `SCOOP_BUCKET_TOKEN` | `pub-scoop.yml`, `release-stable-manual.yml`, `scoop-bucket-canary.yml`; fine-grained PAT limited to `zeroclaw-labs/scoop-zeroclaw` with Contents read/write |
| `DOCKERHUB_TOKEN` | Environment secret of `docker-hub`, used by `docker-hub-mirror.yml` and passed on by name from `release-stable-manual.yml` and `docker-publish.yml`; a Docker Hub access token for the `zeroclawlabs` account with Read & Write access |
| `WEBSITE_REPO_PAT` | `release-stable-manual.yml` (triggers the website repo redeploy) |
| `GITHUB_TOKEN` (automatic) | All workflows that push commits, open PRs, or push images to GHCR |

Docker images push to GHCR using the automatic `GITHUB_TOKEN`; only the Docker Hub copy uses a separate registry token. Store `CARGO_REGISTRY_TOKEN` as a repository secret and map only that named secret into the reusable publisher. The called workflow references it only in the irreversible publish step, whose job requires approval through the `crates-io` environment; the tokenless preflight neither references nor exports it. The preflight packages the same immutable release commit before an approver can start the publish job.

Release Stable calls the publisher twice through its `stage` input. The `crates-preflight` job runs `stage: preflight` beside the binary builds, with no secret. A dispatched release has no tag yet, so it verifies the run's commit directly. The GitHub Release `publish` job needs it, so a crates failure stops the release before anything is public. After the GitHub Release, the `crates` job runs `stage: publish` with the token. That stage requires the new tag to resolve to the same commit, skips re-verification, and uploads the dashboard bundle whose digest the preflight stage recorded. A manual dispatch of `pub-crates.yml` still runs both halves in one call.

Both jobs run the release scripts from a second, sparse checkout of `scripts/release/` at `.release-tooling`, excluded from the packaged tree, and pass the tree through `PUBLISH_SOURCE_ROOT`. In a release run that checkout is the release commit. A manual dispatch from `master` for an existing tag uses `master`'s scripts against the tagged tree, so a publisher fix can reach a release without moving its tag. `resolve_crates_release.sh` rejects any other tooling commit.

The root crate ships the generated dashboard under `web/dist`. The preflight builds it once, records a digest of every file path and its content, verifies the packages with that tree, and uploads it as the `crates-io-web-dist` artifact. The publish job does not rebuild the dashboard. It restores that artifact, and `publish-crates.sh` refuses to reach crates.io unless the restored tree matches the recorded digest. The artifact is kept for 30 days so a late approval or a re-run of the failed publish job still finds it.

Most crates in the coordinated release set already exist and are eligible for
crates.io trusted publishing. The v0.8.5 release additionally creates
`zerorelay`, `zeroclaw-relay-proto`, and `zeroclaw-tls`, so its bootstrap token
must include `publish-new`. The environment token remains the bootstrap path
until every crate has a trusted-publisher entry for this workflow. After those
entries are configured, migrate the job so GitHub exchanges OIDC identity for
a short-lived token instead of retaining `CARGO_REGISTRY_TOKEN`.

The organization currently disables deploy keys on the Scoop bucket, and the
automatic `GITHUB_TOKEN` cannot write another repository. Keep
`SCOOP_BUCKET_TOKEN` narrowly scoped to the bucket; do not reuse a maintainer's
broad CLI token. The publisher checks write access with `git push --dry-run`,
then uses the same Git transport for the real update.

### Rotating `SCOOP_BUCKET_TOKEN`

Because deploy keys are unavailable, this credential is a personal access token
and therefore has two independent failure modes, both of which have bitten a
release:

1. **The token expires.** Fine-grained PATs have a maximum lifetime, so this
   recurs on a fixed schedule whether or not anything else changes.
2. **The owning identity loses write on the bucket.** The token can still be
   valid while the account behind it is only a `read` collaborator. This
   produces `remote: Permission to zeroclaw-labs/scoop-zeroclaw.git denied to
   <account>` and HTTP 403, not an auth error, so it reads as a code problem
   when it is a permissions problem.

Own the token with the `ZeroClaw-Bot` account, never a personal account, so the
release path does not depend on one maintainer's credentials. To rotate:

1. As `ZeroClaw-Bot`, create a fine-grained PAT with **Resource owner**
   `zeroclaw-labs`, **Repository access** limited to the single repository
   `zeroclaw-labs/scoop-zeroclaw`, and **Repository permissions → Contents:
   Read and write**. Nothing else.
2. Confirm the org approved the token. Fine-grained PATs against an org
   resource owner stay pending until approved, and a pending token authenticates
   but cannot push.
3. Confirm `ZeroClaw-Bot` still has `write` on the bucket:
   `gh api repos/zeroclaw-labs/scoop-zeroclaw/collaborators/ZeroClaw-Bot/permission --jq '.role_name'`.
   Step 1 does not grant repository access; it only scopes what the token may
   use. A token cannot exceed the permissions its owner already holds.
4. Set the secret:
   `gh secret set SCOOP_BUCKET_TOKEN --repo zeroclaw-labs/zeroclaw`.
5. Verify without touching the bucket by dispatching
   [Scoop Bucket Canary](#weekly-scoop-bucket-canary-scoop-bucket-canaryyml).
   A green run proves the new token can push.

Record the expiry date somewhere durable when you rotate. The canary will catch
an expired token within a week regardless, but only after it has already broken.

### AUR package ownership

The project-owned package is currently
[`zeroclawlabs`](https://aur.archlinux.org/packages/zeroclawlabs), maintained by
`zeroclaw-bot`. The canonical-name
[`zeroclaw`](https://aur.archlinux.org/packages/zeroclaw) package is a
third-party package and cannot be taken over by rotating `AUR_SSH_KEY`. If that
maintainer remains inactive, follow the
[AUR orphan-request process](https://wiki.archlinux.org/title/AUR_submission_guidelines#Requests)
before changing `pkgname` or the workflow clone target. After ownership
transfers, coordinate the package rename or merge in one reviewed change.

## Build cache behavior

Most Rust-heavy jobs in `ci.yml` cache through the local `./.github/actions/rust-cache` composite, which receives `use-blacksmith: 'true'` from its Blacksmith compile callers, matching the runner label those jobs name directly. Both values are checked-in constants in `ci.yml`, not an Actions variable. `vars` is unreadable in fork-origin `pull_request` runs, so the former `CI_USE_BLACKSMITH` toggle silently sent every fork PR (90% of this repo's PRs) to GitHub-hosted runners with a cold cache, because master had stopped seeding the GitHub Actions cache when it moved to Blacksmith. With the constants, those fork PR jobs use `useblacksmith/rust-cache` (Blacksmith NVMe sticky disk) on Blacksmith runners like the corresponding master jobs; changing the label and the provider inputs on the Linux compile jobs, which `tests/architecture/ci_runner_labels.rs` keeps in lockstep, moves that fleet back to `ubuntu-latest` + `Swatinem/rust-cache` in one reviewed commit. Both action references live in the composite regardless of the selection, so both must stay in the allowlist. Windows task-owner recovery is the direct-`Swatinem/rust-cache` exception on Blacksmith, with its own master-seeded dependency cache. The macOS and Windows build legs stay on `Swatinem/rust-cache` against the GitHub Actions cache, and the `fmt`, `nix-eval`, and `docs-style` jobs (none of which compile the workspace) use no Rust cache. `codeql.yml` pins the same Blacksmith label for its Rust scan, so no workflow reads the `CI_USE_BLACKSMITH` variable any more; it can be deleted from the repository settings. These behaviors are worth knowing when triaging cache-related flakes:

- **Matrix legs need distinct cache keys.** A cache key is derived from the job id (or `shared-key`), the runner OS and architecture, the toolchain, `CARGO*`/`RUST*` environment variables, and the lockfile. Matrix legs that differ only in feature flags or cargo arguments therefore resolve to the same key; the leg that saves first owns it and every other leg restores a mismatched dependency set. Before per-leg keys, the cranelift plugin-backend leg recompiled about 620 dependency crates (roughly four minutes) on every run, master included, because it shared a key with the pulley and runtime-only legs. `check` and `check-plugin-backends` therefore give every leg a comma-free `cache-key` matrix field passed as `shared-key`; legs whose dependency sets genuinely match may share one. A new Rust matrix job should do the same.
- **Cache writes are master-only.** `save-if` is conditioned on `github.ref == 'refs/heads/master'`, so PR runs read the master-seeded cache but never update it. PR branches can't pollute the shared cache with branch-specific artifacts. The `push` trigger on `master` is what gives the workflow a trusted cache-writing run after merges.
- **Recovery saves only on success.** Its `cache-on-failure: 'false'` keeps failed recovery runs from seeding its cache. Other composite-cache compile jobs retain `cache-on-failure: true`, so a partial master run can still seed their next attempt warm.
- **Windows build cache is enabled.** The Windows build leg runs the same pinned Rust cache action as Linux and macOS. If Windows cache behavior flakes or regresses, revert the workflow change and document the failing restore/save evidence in the cache issue.
- **Incremental compilation is disabled.** `CARGO_INCREMENTAL: 0` at the workflow level. Incremental builds inflate cache size and produce non-reproducible artifacts under partial-stale conditions.
- **`cargo-deny`, `cargo-audit` and `cargo-nextest` are installed fresh each run.** The `security` job downloads pinned `cargo-deny` and `cargo-audit` release archives; the Linux test jobs and both scheduled `platform-tests.yml` legs pull the current `cargo-nextest` binary from `get.nexte.st`. Each download is written to a file with `curl --retry 5 --retry-delay 3 --retry-all-errors` and extracted afterwards, so a transient 5xx or a dropped connection is retried instead of failing the job at its install step. Extracting from a file, not a pipe, is what makes the retry safe: a retried transfer restarts the file. The advisory PR Windows job instead downloads its pinned nextest release archive and verifies a hardcoded SHA-256 before extraction because it runs on a much larger set of untrusted PRs. None of these tools is cached, so each install adds a fixed cost to its job. Switching either to `taiki-e/install-action` would let them be cached, but that action is not in the allowlist today.

## When the gate goes red

| Symptom | First thing to check |
|---|---|
| `Release Stable` dies at `startup_failure` with zero jobs after a `uses:` ref changed | Check the run summary and repository Actions policy. If GitHub reports a selected-actions rejection, compare the changed ref with the [allowlist](#allowed-actions), add only the rejected pattern, wait for settings propagation, then dispatch a fresh run. Otherwise, investigate the workflow definition or other repository policy; `startup_failure` alone does not identify the cause |
| `CI Required Gate` red | Start with `fmt`, then `lint`, then `test`, then `build` |
| Release `validate` failed | `Cargo.toml` version doesn't match the workflow input, or the tag already exists |
| Release build leg failed | The specific target's job log. Android is `experimental` and runs with `continue-on-error` |
| Environment gate timed out | Re-run only the timed-out job from the workflow run page |
| Distribution publisher failed | Re-run the corresponding sub-workflow manually with `dry_run: true` first |

## Allowed actions

The repository runs Actions in `selected` mode, only the actions in this allowlist may run. The allowlist must stay tight; new third-party actions need explicit maintainer approval before being added.

All third-party refs are pinned to a full commit SHA with a trailing version comment; the version column below records that comment.

| Action | Used in | Purpose |
|---|---|---|
| `actions/checkout` (`v6.0.2`) | Most workflows | Repository checkout |
| `dtolnay/rust-toolchain` (`stable`) | `validate-translations-pin.yml` | Build the release example checker only for a changed translation pin |
| `actions/cache` (`v4.2.3`, `v5.0.5`) | `docker-image-pr.yml`, `tweet-release.yml` | Generic dependency and Trivy database caching |
| `actions/setup-node` (`v7.0.0`) | `ci-sbom.yml`, `ci.yml`, `cross-platform-build-manual.yml`, `daily-npm-audit.yml`, `pub-crates.yml`, `release-stable-manual.yml`, `macos-sidecar-trial.yml` | Node toolchain for npm SBOM generation, web tests/audit, and web/desktop builds |
| `actions/setup-python` (`v7.1.0`) | `benchmark.yml` | Install Python 3.12 for the benchmark CLI |
| `actions/upload-artifact` (`v7.0.1`) | `benchmark.yml`, `release-stable-manual.yml`, `macos-sidecar-trial.yml`, `cross-platform-build-manual.yml`, `docker-publish.yml`, `trivy-scheduled.yml` | Upload benchmark evidence, build artifacts and Trivy SARIF handoff artifacts |
| `actions/download-artifact` (`v8.0.1`) | `release-stable-manual.yml`, `macos-sidecar-trial.yml`, `cross-platform-build-manual.yml`, `docker-publish.yml` | Download build artifacts and Trivy SARIF handoff artifacts |
| `actions/attest` (`v4.2.2`) | `release-stable-manual.yml` | Generate GitHub-hosted Build Level 2 provenance for release assets |
| `actions/labeler` (`v6.1.0`) | `pr-path-labeler.yml` | Apply path/scope labels from `.github/labeler.yml` |
| `dtolnay/rust-toolchain` (`stable`, `v1`) | `benchmark.yml`, `ci.yml`, `platform-tests.yml`, `pub-crates.yml`, `release-stable-manual.yml`, `macos-sidecar-trial.yml`, `cross-platform-build-manual.yml`, `cross-platform-clippy.yml`, `daily-audit.yml`, `desktop-check.yml`, `docs-deploy.yml`, `codeql.yml` | Install Rust toolchain |
| `Swatinem/rust-cache` (`v2.9.2`) | `ci.yml` (GitHub-hosted composite path and direct Blacksmith Windows recovery), `platform-tests.yml`, `pub-crates.yml`, `release-stable-manual.yml`, `cross-platform-build-manual.yml`, `cross-platform-clippy.yml`, `desktop-check.yml`, `docs-deploy.yml` | Cargo build/dependency caching on GitHub-hosted runners and Blacksmith Windows recovery |
| `useblacksmith/rust-cache` (`v3.0.1`) | `ci.yml` (Blacksmith path of `./.github/actions/rust-cache`) | Cargo build/dependency caching on Blacksmith sticky disk; selected by the `use-blacksmith: 'true'` input each Blacksmith compile job passes to the composite (a checked-in constant) |
| `docker/setup-buildx-action` (`v3.11.1`, `v4.0.0`, `v4.3.0`) | `release-stable-manual.yml`, `docker-publish.yml`, `docker-dist-rehearsal.yml` | Docker Buildx setup |
| `docker/login-action` (`v3.4.0`, `v4.1.0`) | `release-stable-manual.yml`, `docker-publish.yml`, `docker-hub-mirror.yml`, `trivy-scheduled.yml` | GHCR and Docker Hub authentication |
| `docker/build-push-action` (`v6.18.0`, `v7.1.0`) | `release-stable-manual.yml`, `docker-publish.yml` | Multi-platform image build and push |
| `sigstore/cosign-installer` (`v3.8.1`) | `release-stable-manual.yml`, `docker-publish.yml`, `docker-hub-mirror.yml` | Install cosign for keyless GHCR container-image signing, and for copying signed images to Docker Hub |
| `anchore/sbom-action` (`v0.24.0`) | `release-stable-manual.yml` | Generate SPDX + CycloneDX SBOMs for each release |
| `aquasecurity/trivy-action` (`v0.36.0`) | `docker-image-pr.yml`, `docker-publish.yml`, `trivy-scheduled.yml` | Report-only container vulnerability scanning |
| `github/codeql-action/upload-sarif` (`v3.36.2`) | `docker-publish.yml`, `trivy-scheduled.yml`, `ci-code-analysis.yml` | Upload Trivy and Semgrep SARIF reports to the Security tab |
| `github/codeql-action/init` (`v4.37.8`) | `codeql.yml` | Initialize CodeQL analysis (Rust and JS/TS) |
| `github/codeql-action/analyze` (`v4.37.8`) | `codeql.yml` | Upload CodeQL SARIF to the Security tab |

The GitHub Release itself is created with `gh release create` inside the `publish` job, not a release action.

Equivalent allowlist patterns (kept narrow on purpose):

```
actions/*
dtolnay/rust-toolchain@*
Swatinem/rust-cache@*
useblacksmith/rust-cache@*
docker/*
sigstore/cosign-installer@*
anchore/sbom-action@*
aquasecurity/trivy-action@*
github/codeql-action/upload-sarif@*
github/codeql-action/init@*
github/codeql-action/analyze@*
```

Export the current effective policy:

<div class="os-tabs-src">

### sh

```sh
gh api repos/zeroclaw-labs/zeroclaw/actions/permissions
gh api repos/zeroclaw-labs/zeroclaw/actions/permissions/selected-actions
```

</div>

Any PR that adds or changes a `uses:` action source must include an allowlist impact note in its body. Avoid broad wildcard exceptions; expand the allowlist only for verified missing actions.

## Maintenance rules

- Keep `CI Required Gate` deterministic and small. Adding jobs to the gate needs a clear quality argument.
- All third-party action refs must be pinned to a full commit SHA (per the allowlist policy above).
- Keep `ci.yml`, `dev/ci.sh`, and `.githooks/pre-push` aligned. Shared gates must live in `scripts/ci/`; each caller invokes the helper instead of copying its commands. For the standalone firmware protocol gate, the documented local entry point is `./dev/ci.sh firmware-protocol`.
- Keep `scripts/ci/prepare_docker_context.sh`, `docker-image-pr.yml`, and the Docker job in `release-stable-manual.yml` aligned so PR validation exercises the same context shape the release workflow publishes.
- Run `python3 scripts/ci/release_attestation_contract_test.py` after changing the release attestation, checksum, SBOM, or verification-archive sequence.
- The `docs-style` gate job runs `bash scripts/ci/docs_quality_gate.sh` (markdown lint + em-dash prose check) and `bash scripts/ci/docs_links_gate.sh` (changed-line link gate). Run both scripts locally before pushing docs changes.

## Emergency rollback

If the allowlist locks out a critical action mid-incident:

1. Temporarily set Actions policy back to `all`.
2. Restore `selected` allowlist after identifying the missing entry.
3. Record the incident and the final allowlist delta.

This is the only justified path to `all` mode, and it should never outlast the incident.
