#!/usr/bin/env bash
set -euo pipefail

# bump-version.sh: update every hardcoded version reference in the repo.
#
# Usage:
#   scripts/release/bump-version.sh           # reads version from Cargo.toml
#   scripts/release/bump-version.sh 0.7.0     # explicit version
#   scripts/release/bump-version.sh --release 0.7.0 # require every generator
#
# Run locally when preparing a version-bump PR. Release mode checks prerequisites
# before editing and stops on generation failures; it does not roll back edits.

REPO_ROOT="$(cd "$(dirname "$0")/../.." && pwd)"

RELEASE_MODE=0
VERSION=""
for arg in "$@"; do
  case "$arg" in
    --release) RELEASE_MODE=1 ;;
    -h|--help) sed -n '3,12p' "$0"; exit 0 ;;
    -*) echo "error: unknown option: $arg" >&2; exit 2 ;;
    *)
      if [[ -n "$VERSION" ]]; then
        echo "error: supply at most one version" >&2
        exit 2
      fi
      VERSION="$arg"
      ;;
  esac
done
if [[ -z "$VERSION" ]]; then
  VERSION="$(sed -n 's/^version = "\([^"]*\)"/\1/p' "$REPO_ROOT/Cargo.toml" | head -1)"
fi

if [[ ! "$VERSION" =~ ^[0-9]+\.[0-9]+\.[0-9]+([.-][0-9A-Za-z.-]+)?$ ]]; then
  echo "error: invalid semver: $VERSION" >&2
  exit 1
fi

MSRV="$(awk '
  /^\[workspace\.package\]$/ { in_workspace_package = 1; next }
  /^\[/ { in_workspace_package = 0 }
  in_workspace_package && /^rust-version[[:space:]]*=/ {
    split($0, fields, "\"")
    print fields[2]
    exit
  }
' "$REPO_ROOT/Cargo.toml")"
if [[ ! "$MSRV" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
  echo "error: invalid or missing [workspace.package] rust-version: $MSRV" >&2
  exit 1
fi

generation_failure() {
  if [[ "$RELEASE_MODE" -eq 1 ]]; then
    echo "error: $*; release preparation is incomplete. Review local edits before retrying." >&2
    exit 1
  fi
  echo "  warn: $*"
}

if [[ "$RELEASE_MODE" -eq 1 ]]; then
  for tool in cargo jq nix-prefetch-git perl sha256sum python3 bash; do
    if ! command -v "$tool" >/dev/null 2>&1; then
      echo "error: release preparation requires $tool; no files changed" >&2
      exit 1
    fi
  done
  if ! python3 -c 'import sys, tomllib; sys.exit(sys.version_info < (3, 11))' >/dev/null 2>&1; then
    echo "error: release preparation requires Python 3.11+ with tomllib; no files changed" >&2
    exit 1
  fi
  # The Nix refresher is invoked through PATH and uses associative arrays.
  if ! bash -c '((BASH_VERSINFO[0] >= 4))'; then
    echo "error: release preparation requires Bash 4+ on PATH for Nix hashes; no files changed" >&2
    exit 1
  fi
  if [[ ! -f "$REPO_ROOT/Cargo.lock" ]] || [[ ! -x "$REPO_ROOT/scripts/dev/refresh-nix-hashes.sh" ]]; then
    echo "error: release preparation requires Cargo.lock and executable scripts/dev/refresh-nix-hashes.sh; no files changed" >&2
    exit 1
  fi
fi

cd "$REPO_ROOT"
echo "Syncing all version references to $VERSION ..."

changed=0
bump() {
  local file="$1" pattern="$2" replacement="$3"
  local target="$REPO_ROOT/$file"
  if [[ ! -f "$target" ]]; then
    echo "  skip (missing): $file"
    return
  fi
  if grep -qE -- "$pattern" "$target"; then
    sed -i '' -E "s|$pattern|$replacement|g" "$target" 2>/dev/null \
      || sed -i -E "s|$pattern|$replacement|g" "$target"
    echo "  updated: $file"
    changed=$((changed + 1))
  fi
}

# ── README version badges ──────────────────────────────────────────
echo "README badges..."
for readme in README.md docs/i18n/*/README.md; do
  bump "$readme" \
    'version-v[0-9]+\.[0-9]+\.[0-9]+-blue" alt="Version v[0-9]+\.[0-9]+\.[0-9]+"' \
    "version-v${VERSION}-blue\" alt=\"Version v${VERSION}\""
done

# ── Tauri desktop app config ───────────────────────────────────────
echo "Tauri config..."
TAURI_CONF="$REPO_ROOT/apps/tauri/tauri.conf.json"
if [[ -f "$TAURI_CONF" ]]; then
  tauri_updated=true
  if command -v jq >/dev/null 2>&1; then
    if ! jq --arg v "$VERSION" '.version = $v' "$TAURI_CONF" > "$TAURI_CONF.tmp"; then
      rm -f -- "$TAURI_CONF.tmp" || echo "  warn: could not remove the temporary Tauri config" >&2
      tauri_updated=false
      generation_failure "Tauri version update failed"
    else
      mv "$TAURI_CONF.tmp" "$TAURI_CONF"
    fi
  else
    sed -i '' -E "s|\"version\": \"[^\"]+\"|\"version\": \"$VERSION\"|" "$TAURI_CONF" 2>/dev/null \
      || sed -i -E "s|\"version\": \"[^\"]+\"|\"version\": \"$VERSION\"|" "$TAURI_CONF"
  fi
  if [[ "$tauri_updated" == true ]]; then
    echo "  updated: apps/tauri/tauri.conf.json"
    changed=$((changed + 1))
  fi
fi

# ── Windows installer (setup.bat) ──────────────────────────────────
echo "Windows setup.bat..."
bump "setup.bat" \
  'set "VERSION=[0-9]+\.[0-9]+\.[0-9]+([.-][0-9A-Za-z.-]*)?"' \
  "set \"VERSION=${VERSION}\""
bump "setup.bat" \
  'set "RUST_MIN_VERSION=[0-9]+\.[0-9]+(\.[0-9]+)?"' \
  "set \"RUST_MIN_VERSION=${MSRV}\""
bump "setup.bat" \
  'Rust [0-9]+\.[0-9]+(\.[0-9]+)?[+] \(auto-installed if missing\)' \
  "Rust ${MSRV}+ (auto-installed if missing)"

# ── Workspace Cargo.toml ───────────────────────────────────────────
# Bumps [workspace.package] version (the root version inherited by every child
# crate via `version.workspace = true`) and the version pins on every path dep
# in [workspace.dependencies].
echo "Workspace Cargo.toml..."
ROOT_CARGO="$REPO_ROOT/Cargo.toml"
if [[ -f "$ROOT_CARGO" ]]; then
  before="$(sha256sum "$ROOT_CARGO" | awk '{print $1}')"
  # [workspace.package] version, first bare `version = "..."` line in the file.
  # Use Perl here because GNU sed's `0,/pattern/` address silently matches
  # nothing under BSD sed while still returning success.
  perl -pi -e '
    if (!$done && s/^version = "[^"]+"/version = "'"$VERSION"'"/) { $done = 1 }
  ' "$ROOT_CARGO"
  # [workspace.dependencies] path-dep version pins. Covers both crates/ and
  # apps/ path deps (e.g. apps/zerocode) so every in-tree member tracks the
  # workspace version; a missed apps/ pin leaves the lockfile unresolvable and
  # breaks `cargo metadata` mid-bump.
  perl -pi -e '
    s{(path = "(?:crates|apps)/[^"]+", version = ")[^"]+(")}{${1}'"$VERSION"'${2}}g
  ' "$ROOT_CARGO"
  after="$(sha256sum "$ROOT_CARGO" | awk '{print $1}')"
  if [[ "$before" != "$after" ]]; then
    echo "  updated: Cargo.toml ([workspace.package] + [workspace.dependencies])"
    changed=$((changed + 1))
  fi
fi

# ── Cargo.lock (workspace crates only) ─────────────────────────────
# Re-resolves only the workspace member entries so their lockfile versions
# track the new [workspace.package] / [workspace.dependencies] values. External
# deps that happen to share a version string are left alone.
echo "Cargo.lock..."
ROOT_LOCK="$REPO_ROOT/Cargo.lock"
if [[ -f "$ROOT_LOCK" ]] && command -v cargo >/dev/null 2>&1; then
  before="$(sha256sum "$ROOT_LOCK" | awk '{print $1}')"
  ( cd "$REPO_ROOT" && cargo update --workspace --offline >/dev/null 2>&1 ) \
    || ( cd "$REPO_ROOT" && cargo update --workspace >/dev/null 2>&1 ) \
    || generation_failure "cargo update --workspace failed; review Cargo.lock manually"
  after="$(sha256sum "$ROOT_LOCK" | awk '{print $1}')"
  if [[ "$before" != "$after" ]]; then
    echo "  updated: Cargo.lock"
    changed=$((changed + 1))
  fi
elif [[ -f "$ROOT_LOCK" ]]; then
  echo "  skip: cargo not on PATH; Cargo.lock not refreshed"
fi

# ── Marketplace: Dokploy ───────────────────────────────────────────
echo "Marketplace templates..."
bump "marketplace/dokploy/meta-entry.json" \
  '"version": "[0-9]+\.[0-9]+\.[0-9]+([.-][0-9A-Za-z.-]*)?"' \
  "\"version\": \"${VERSION}\""

bump "marketplace/dokploy/blueprints/zeroclaw/docker-compose.yml" \
  'ghcr\.io/zeroclaw-labs/zeroclaw:[0-9]+\.[0-9]+\.[0-9]+([.-][0-9A-Za-z.-]*)?' \
  "ghcr.io/zeroclaw-labs/zeroclaw:${VERSION}"

# ── Marketplace: EasyPanel ─────────────────────────────────────────
bump "marketplace/easypanel/meta.yaml" \
  'ghcr\.io/zeroclaw-labs/zeroclaw:[0-9]+\.[0-9]+\.[0-9]+([.-][0-9A-Za-z.-]*)?' \
  "ghcr.io/zeroclaw-labs/zeroclaw:${VERSION}"

# ── Workflow description examples ──────────────────────────────────
echo "Workflow descriptions..."
bump ".github/workflows/discord-release.yml" \
  '\(e\.g\. v[0-9]+\.[0-9]+\.[0-9]+([.-][0-9A-Za-z.-]*)?\)' \
  "(e.g. v${VERSION})"
bump "scripts/release/publish-crates.sh" \
  '--execute [0-9]+\.[0-9]+\.[0-9]+([.-][0-9A-Za-z.-]*)? # real publish, assert version' \
  "--execute ${VERSION} # real publish, assert version"

# ── Docs book examples + matching i18n catalogs ────────────────────
# Two surgical patterns, both anchored enough to skip release-runbook
# release-runbook history lines that intentionally pin an original verification
# month or scheduled-removal release instead of tracking the current version:
#   - container image tags    `zeroclawlabs/zeroclaw:vX.Y.Z`
#   - /health response example `"version":"X.Y.Z"` (compact or spaced JSON)
#   - RPC initialize example   `"serverVersion":"X.Y.Z"` (compact or spaced JSON)
# The `"version"`/`"serverVersion"` swaps tolerate an optional space after the
# colon and preserve whichever style each occurrence uses, so both minified
# examples (e.g. the RPC handshake) and pretty-printed ones stay in step. The
# key anchor is unchanged, so historical-version prose is still skipped.
# Sweeping `docs/book/src/**/*.md` keeps user-facing examples in step
# with the release. The translation catalogues (`docs/book/po`) live in the
# zeroclaw-docs-translations submodule and own their own version-literal swaps,
# so they are not touched here; refresh-translations.sh tags and pins them.
echo "Docs book examples..."
docs_files=()
while IFS= read -r -d '' f; do
  docs_files+=("$f")
done < <(find "$REPO_ROOT/docs/book/src" -type f -name '*.md' -print0)
for f in "${docs_files[@]}"; do
  rel="${f#"$REPO_ROOT"/}"
  bump "$rel" \
    'zeroclawlabs/zeroclaw:v[0-9]+\.[0-9]+\.[0-9]+([.-][0-9A-Za-z.-]*)?' \
    "zeroclawlabs/zeroclaw:v${VERSION}"
  bump "$rel" \
    '"version":( ?)"[0-9]+\.[0-9]+\.[0-9]+([.-][0-9A-Za-z.-]*)?"' \
    "\"version\":\\1\"${VERSION}\""
  bump "$rel" \
    '"serverVersion":( ?)"[0-9]+\.[0-9]+\.[0-9]+([.-][0-9A-Za-z.-]*)?"' \
    "\"serverVersion\":\\1\"${VERSION}\""
done

# ── Docs stable-version pointer ────────────────────────────────────
# Single source of truth for "which deployed docs version is Stable". The
# docs-deploy workflow reads this to resolve the "Stable (latest release)"
# selector entry and the root redirect, with no numeric guessing and no duplicate
# stable/ tree. Running bump-version IS the declaration that this version is
# the new stable; landing this change on master refreshes the stable metadata
# (root redirect and selector entry resolve to this release's existing version
# dir). It does not rebuild or republish the release tag's docs.
echo "Docs stable-version pointer..."
STABLE_PTR="$REPO_ROOT/docs/book/stable-version.txt"
if [[ -f "$STABLE_PTR" ]]; then
  before="$(cat "$STABLE_PTR")"
  printf 'v%s\n' "$VERSION" > "$STABLE_PTR"
  if [[ "$before" != "$(cat "$STABLE_PTR")" ]]; then
    echo "  updated: docs/book/stable-version.txt"
    changed=$((changed + 1))
  fi
else
  printf 'v%s\n' "$VERSION" > "$STABLE_PTR"
  echo "  created: docs/book/stable-version.txt"
  changed=$((changed + 1))
fi

# ── Nix git-dep hashes ──────────────────────────────────────────
# Refresh NAR hashes for git-sourced dependencies so the flake can
# resolve them. Release mode requires this generator and its prerequisites;
# ordinary local use retains best-effort behavior.
echo "Nix git-dep hashes..."
REFRESH_SCRIPT="$REPO_ROOT/scripts/dev/refresh-nix-hashes.sh"
if [[ -x "$REFRESH_SCRIPT" ]]; then
  if command -v nix-prefetch-git >/dev/null 2>&1 && command -v jq >/dev/null 2>&1; then
    if ( cd "$REPO_ROOT" && bash "$REFRESH_SCRIPT" ); then
      echo "  refreshed nix/hashes.json"
    else
      generation_failure "refresh-nix-hashes.sh failed; nix/hashes.json may be stale"
    fi
  else
    echo "  skip: nix-prefetch-git or jq not on PATH"
  fi
else
  echo "  skip: scripts/dev/refresh-nix-hashes.sh not found"
fi

# ── Generated install surfaces (single source of truth) ───────────
# After the workspace version is bumped, regenerate every spec-driven install
# surface so version and feature sets stay canonical. This OWNS the version and
# feature content of setup.bat, dist/aur/PKGBUILD, dist/scoop/zeroclaw.json,
# flake.nix, the Dockerfiles/Containerfile feature sets, and
# dev/ci/docker-tags.toml. No per-file sed hacks for those. CI's Installer
# Drift gate fails if this is skipped.
echo "Generated install surfaces (cargo generate installers)..."
if command -v cargo >/dev/null 2>&1; then
  if ( cd "$REPO_ROOT" && cargo generate installers ); then
    echo "  regenerated install surfaces"
    changed=$((changed + 1))
  else
    generation_failure "cargo generate installers failed; run it manually and commit the result"
  fi
else
  echo "  skip: cargo not on PATH; run 'cargo generate installers' before committing"
fi

# Refresh the tracked reference during explicit release preparation. Reached
# targets and unassigned tiers are review items, never automatic promotions.
if [[ $RELEASE_MODE -eq 1 ]]; then
  ( cd "$REPO_ROOT" && cargo generate stability-tiers ) ||
    generation_failure "cargo generate stability-tiers failed"
  ( cd "$REPO_ROOT" && cargo generate stability-tiers --report ) ||
    generation_failure "stability review report failed"
fi

echo ""
if [[ $changed -gt 0 ]]; then
  echo "Done. $changed file(s) updated to v$VERSION."
else
  echo "Done. all files already at v$VERSION."
fi
