# 0x1337Claw distribution

The distribution reads [brand.toml](brand.toml) and the existing [logo](../docs/assets/0x1337claw.svg).
The export starts from committed Git HEAD. It changes presentation files in a
new directory, including localized catalogues. It never writes to the original
source tree, a running agent or a user's workspace.

## Build and update

Follow the [Linux setup](../README.md#build-the-fork). Allow space for a full
Rust release build in the temporary directory. To update, fetch the reviewed
fork branch, run `git pull --ff-only`, then build into a fresh path.

```sh
./branding/install.sh "$HOME/.local/opt/claw-$(git rev-parse --short HEAD)"
export PATH="$HOME/.local/opt/claw-$(git rev-parse --short HEAD):$PATH"
0x1337claw --help
```

The launcher forwards arguments and exit status to the adjacent `zeroclaw`.
Its banner is limited to interactive stderr. It rejects a leading `update`
command. The original executable, global options before `update` and the
dashboard can still reach the upstream updater. Avoid these update paths.
No fork update server or signed binary release is configured. Roll back by
restoring the previous PATH and restarting the process. Both versions share
the upstream configuration and workspace by default.

To personalize a new workspace, copy the installed `IDENTITY.md` there only
if the file is absent. Existing identities and fallback prompts remain intact.
Keep optional features under [customizations](../customizations/README.md).

## Inspect the exported applications

Use the activated Python environment from setup. Pick a new directory each time.

```sh
python3 branding/prepare.py target/fork
cd target/fork
cargo web build
docker compose -f branding/compose.yaml build
```

The Compose build tags a local image only. It retains the upstream entrypoint,
non-root user and server configuration. The browser assets, Tauri icons,
splash, tray, Code and Relay presentation, documentation theme and artwork
are in the export. Use the existing app build tools there. Native identifiers,
protocols, executable names, logs and core messages remain compatible.
Keep upstream and fork desktop installs separate because their identifiers
match. Technical docs and the original install scripts still describe upstream.
Use the fork installer from the Git checkout.

## Branches and upstream sync

Use `origin` for this fork and `upstream` to fetch ZeroClaw. Start every
independent feature from an updated master after its prerequisites land.

```sh
git switch master
git pull --ff-only origin master
git switch -c feat/my-change
git add -- path/to/changed-file
git diff --cached
git commit -m "feat: describe the change"
git push -u origin HEAD
```

Open a pull request against this fork's master. For upstream updates, start
a separate `sync/zeroclaw-YYYY-MM-DD` branch from master, fetch upstream,
merge `upstream/master` into that branch, review and run the checks below.
Prefer a merge commit for upstream sync so Git retains the upstream ancestry.
Review changes to the launcher, distribution inputs and release workflows
before publishing. Never force-push master.

## Verification

```sh
python3 branding/check.py
bash -n branding/install.sh
bash -n branding/launcher.sh
```

The check exports a fresh snapshot and verifies branding, original technical
identifiers, CLI forwarding and update handling. It fails on missing expected
presentation markers. Review new surfaces manually after upstream updates.

## Solo fork checks

Git populates a fresh directory from HEAD using a temporary index. The exporter
rejects absolute links and links pointing outside the export before branding.
The snapshot test also checks that staged and unstaged edits remain separate.

In this fork, the upstream Quality Gate, Docker Image PR Check and Advisory
Windows Tests are disabled in GitHub Actions because they use Blacksmith
runners. PR Path Labeler, PR Risk Report and PR Size Labeler are also disabled.
The fork keeps GitHub's restrictions on privileged pull request triggers.
Branding, PR title validation and Semgrep remain enabled. Run the relevant
Rust and container tests locally before shipping changes.

These switches are repository settings. They do not follow a clone or a new
fork. To restore a workflow, first review runner availability and permissions,
then enable it in Actions. Check these settings after upstream workflow renames.

## Release boundaries

The GitHub Actions workflow **0x1337Claw distribution** checks pull requests.
A manual run on master also builds a Linux x86-64 archive and SHA-256 checksum
for review. It does not publish a release or upload a container. The inherited
stable release, crate publication, Pages deployment and announcement jobs
are restricted to upstream for live publishing. No fork domain is assumed.

## Interface previews

The exported [dashboard](previews/dashboard.png) and [mobile login](previews/mobile.png)
show the pairing screen with a simulated signed-out gateway. The
[desktop splash](previews/splash.png) shows its initial state before daemon startup.
