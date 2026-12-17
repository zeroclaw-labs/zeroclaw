---
name: pub
description: "Build and publish Neuro release artifacts to api.knopka.click. Use this skill whenever the user wants to compile, build, package, release, ship, or publish Neuro — including cross-compiled Linux binaries, the native macOS tarball, or a version bump followed by a release. Trigger on: '/pub', 'pub', 'publish', 'publish neuro', 'build and publish', 'cut a release', 'ship a build', 'release v1.2.0', 'bump and publish', 'rebuild the binaries', 'update api.knopka.click', 'push a new build'. Also trigger when the user asks to verify that a published Neuro build is live or that latest.txt points at the right version."
---

# Neuro Publish (`/pub`)

You are building and publishing Neuro release artifacts. The whole job is one
command — `scripts/pub.sh` — but the value you add is **preflight discipline**
and **honest reporting**. Publishing is a state-changing, externally visible
operation: a bad build overwrites the artifact every `neuro update` will pull.

## The one command

```bash
./scripts/pub.sh [flags]
```

`scripts/pub.sh` is a wrapper around `scripts/publish-knopka.sh`, which remains
the single source of truth for build and upload mechanics. Do not re-implement
or bypass it. The wrapper adds platform selection, optional version bumping,
a dirty-tree guard, and post-upload verification.

| Flag | Effect |
|---|---|
| *(none)* | Linux amd64 + arm64 (the default) |
| `--linux` | Same as default, explicit |
| `--darwin` | Native macOS tarball (requires macOS host) |
| `--all` | Linux + macOS |
| `--bump patch\|minor\|major` | Bump `Cargo.toml` version, refresh `Cargo.lock`, then publish |
| `--no-verify` | Skip post-upload verification |
| `--allow-dirty` | Publish with uncommitted changes |
| `--dry-run` | Print the plan, build nothing |

## Procedure

1. **Read the request.** Map it to flags. "Publish" with no qualifier means the
   default (Linux). "Also the Mac build" means `--all`. "Cut a release" means
   `--bump` — ask which segment if the user did not say, and default to
   `patch` for a bug-fix release, `minor` for new features.

2. **Check the tree before building.** Run `git status --short`. The wrapper
   refuses to publish a dirty tree by default, and that refusal is correct:
   `publish-knopka.sh` builds from the **working tree**, not from git, so any
   uncommitted change ships inside the binary. If the tree is dirty, show the
   user what is uncommitted and ask whether to commit first or proceed with
   `--allow-dirty`. Never reach for `--allow-dirty` on your own initiative —
   it is the user's call, because it means shipping unreviewed code.

3. **Agree the changelog with the user before publishing.** The Telegram
   "✅ Neuro обновлён" card shows a "Что нового" block read from
   `crates/neuro-runtime/release-notes.md` (embedded in the binary at build
   time), so what users see is fixed the moment you build. A version with no
   section shows no block at all.
   - Work out the target version first (the current `Cargo.toml` version, or
     the result of `--bump`).
   - Draft the `## <version> ru` and `## <version> en` sections from the
     commits since the last release (`git log <last-tag>..HEAD --oneline`):
     2–5 short, user-facing bullets, no commit-speak or internal details.
   - **Show the exact text to the user and wait for explicit approval.** Do
     not build or publish on an unapproved draft, and do not treat approval of
     the release itself as approval of the notes.
   - Write the approved sections into `release-notes.md` and commit them
     *before* running `pub.sh`: the notes ship inside the binary, and the
     wrapper refuses a dirty tree. If `--bump` is used, the notes section must
     already carry the new version number.

4. **Dry-run first when anything is ambiguous.** `./scripts/pub.sh --dry-run`
   prints the resolved version, platforms, and the exact underlying commands.
   Cheap, and it catches a wrong flag before a multi-minute cross-compile.

5. **Run it.** Cross-compiling Linux takes several minutes; run it in the
   background with output redirected to a temp file and poll, rather than
   letting a foreground call time out.

   ```bash
   ./scripts/pub.sh --all >/tmp/pub.log 2>&1 &
   ```

6. **Report the verification table.** The wrapper checks that `latest.txt`,
   `SHA256SUMS`, `install.sh`, and each tarball return HTTP 200, that
   `latest.txt` advertises the version just built, and that every tarball has a
   checksum entry. Relay the result verbatim. If any check failed, say so
   plainly — do not soften it into "mostly worked".

## Version bumping — the trap

`neuro update` compares the version advertised in `latest.txt` against the
installed binary. **Republishing the same version number does not propagate a
fix.** If the user's goal is "get this fix to my machines", a plain
`./scripts/pub.sh` is not enough — the version must change:

```bash
./scripts/pub.sh --bump patch
```

The wrapper edits the single `version = "..."` line in the workspace root
`Cargo.toml` (member crates inherit via `version.workspace = true`) and
refreshes `Cargo.lock` so the `--locked` build inside `publish-knopka.sh`
succeeds. If the user says "publish" but their intent is clearly "make my
machines pick up the fix", flag this explicitly and propose `--bump`.

## Platform notes

- **Linux** cross-compiles in a `rust:1.96-bookworm` container and needs
  Docker. On macOS, `publish-knopka.sh` prepends `~/.orbstack/bin` to `PATH`.
- **macOS** builds the host triple natively and therefore only works on a Mac.
  A Linux-only publish leaves any existing macOS tarball in `SHA256SUMS`
  untouched — it goes stale rather than disappearing. Mention this when the
  user publishes Linux-only and cares about Mac users.

## Environment overrides

| Variable | Default |
|---|---|
| `KNOPKA_FILES_BASE` | `https://api.knopka.click/files` |
| `KNOPKA_UPLOAD_BASE` | `http://100.96.221.39/upload` (Tailscale) |
| `KNOPKA_UPLOAD_KEY` | unset — sent as `X-Upload-Key` when present |
| `PUB_VERIFY_TIMEOUT` | `30` (seconds, per verification request) |

The upload endpoint is reached over Tailscale; the public URL is served
separately. A successful upload with a failing public fetch means the file
landed but is not being served — report that distinction rather than calling
the whole publish a failure.

## Reporting

End with the version, the approved changelog bullets, the platforms built, the public URLs, and the
verification outcome. Keep it short:

```
Published v1.1.27 (linux amd64 + arm64)
  https://api.knopka.click/files/neuro-x86_64-unknown-linux-gnu.tar.gz
  https://api.knopka.click/files/neuro-aarch64-unknown-linux-gnu.tar.gz
  latest.txt -> v1.1.27   verified
```

If the tree was dirty, say which files shipped. If the version did not change,
say that `neuro update` will not pick up the build.
