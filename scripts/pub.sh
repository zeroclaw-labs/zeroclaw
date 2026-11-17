#!/usr/bin/env bash
# pub.sh — build and publish Neuro release artifacts to api.knopka.click.
#
# A thin, opinionated wrapper around `scripts/publish-knopka.sh` that adds
# platform selection, optional version bumping, post-upload verification, and
# a dirty-tree guard. `publish-knopka.sh` remains the single source of truth
# for *how* artifacts are built and uploaded; this script only decides *what*
# to build and then checks the result actually landed.
#
# Usage:
#   ./scripts/pub.sh                 # linux amd64 + arm64 (default)
#   ./scripts/pub.sh --linux         # same as default, explicit
#   ./scripts/pub.sh --darwin        # native macOS tarball
#   ./scripts/pub.sh --all           # linux + darwin
#   ./scripts/pub.sh --cli-only      # also publish neuro-<triple>-cli-only.tar.gz
#                                    # (no dashboard/web gateway; for servers)
#   ./scripts/pub.sh --bump patch    # bump Cargo.toml version first, then publish
#   ./scripts/pub.sh --bump minor --all
#   ./scripts/pub.sh --no-verify     # skip post-upload verification
#   ./scripts/pub.sh --allow-dirty   # publish with uncommitted changes
#   ./scripts/pub.sh --republish     # re-publish the version the mirror already
#                                    # advertises (only to repair a broken release)
#   ./scripts/pub.sh --dry-run       # show what would happen, build nothing
#
# Environment:
#   KNOPKA_FILES_BASE   public base URL   (default https://api.knopka.click/files)
#   KNOPKA_UPLOAD_BASE  private upload URL (default http://100.96.221.39/upload)
#   KNOPKA_UPLOAD_KEY   optional X-Upload-Key header
#   PUB_VERIFY_TIMEOUT  per-request curl timeout in seconds (default 30)

set -euo pipefail

REPO_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$REPO_ROOT"

FILES_BASE="${KNOPKA_FILES_BASE:-https://api.knopka.click/files}"
VERIFY_TIMEOUT="${PUB_VERIFY_TIMEOUT:-30}"

BUILD_LINUX=0
BUILD_DARWIN=0
BUILD_CLI_ONLY=0
BUMP=""
VERIFY=1
ALLOW_DIRTY=0
ALLOW_REPUBLISH=0
DRY_RUN=0

die() {
  echo "error: $*" >&2
  exit 1
}

info() {
  echo "==> $*"
}

warn() {
  echo "warning: $*" >&2
}

usage() {
  sed -n '2,30p' "$0" | sed 's/^# \{0,1\}//'
  exit "${1:-0}"
}

# ── Argument parsing ───────────────────────────────────────────────

while [[ $# -gt 0 ]]; do
  case "$1" in
  --linux)
    BUILD_LINUX=1
    shift
    ;;
  --darwin)
    BUILD_DARWIN=1
    shift
    ;;
  --all)
    BUILD_LINUX=1
    BUILD_DARWIN=1
    shift
    ;;
  --cli-only)
    BUILD_CLI_ONLY=1
    shift
    ;;
  --bump)
    [[ $# -ge 2 ]] || die "--bump requires an argument: patch | minor | major"
    BUMP="$2"
    shift 2
    ;;
  --bump=*)
    BUMP="${1#--bump=}"
    shift
    ;;
  --no-verify)
    VERIFY=0
    shift
    ;;
  --allow-dirty)
    ALLOW_DIRTY=1
    shift
    ;;
  --republish)
    ALLOW_REPUBLISH=1
    shift
    ;;
  --dry-run)
    DRY_RUN=1
    shift
    ;;
  -h | --help)
    usage 0
    ;;
  *)
    die "unknown argument: $1 (try --help)"
    ;;
  esac
done

case "$BUMP" in
"" | patch | minor | major) ;;
*) die "--bump must be patch, minor, or major (got: $BUMP)" ;;
esac

# Default to linux when no platform was requested.
if [[ "$BUILD_LINUX" == "0" && "$BUILD_DARWIN" == "0" ]]; then
  BUILD_LINUX=1
fi

if [[ "$BUILD_DARWIN" == "1" && "$(uname -s)" != "Darwin" ]]; then
  die "--darwin requires macOS (publish-knopka.sh builds the host triple natively)"
fi

if [[ "$BUILD_LINUX" == "1" ]]; then
  # publish-knopka.sh cross-compiles natively when the GNU toolchain for the
  # target triple is on PATH, and falls back to Docker otherwise. Only fail
  # here when neither route is available.
  have_native=0
  for linker in x86_64-linux-gnu-gcc aarch64-linux-gnu-gcc; do
    command -v "$linker" >/dev/null 2>&1 && have_native=1
  done
  if [[ "$have_native" == "0" ]] && ! command -v docker >/dev/null 2>&1; then
    die "--linux requires either a Linux cross toolchain on PATH or Docker
     (publish-knopka.sh builds natively, or cross-compiles in rust:1.96-bookworm)
     install toolchains: brew install messense/macos-cross-toolchains/x86_64-unknown-linux-gnu \\
                                       messense/macos-cross-toolchains/aarch64-unknown-linux-gnu"
  fi
fi

# ── Version helpers ────────────────────────────────────────────────

read_version() {
  sed -n 's/^version = "\([^"]*\)"/\1/p' Cargo.toml | head -1
}

bump_version() {
  local kind="$1" current major minor patch
  current="$(read_version)"
  [[ -n "$current" ]] || die "could not read version from Cargo.toml"

  IFS='.' read -r major minor patch <<<"$current"
  [[ "$major" =~ ^[0-9]+$ && "$minor" =~ ^[0-9]+$ && "$patch" =~ ^[0-9]+$ ]] ||
    die "Cargo.toml version '$current' is not plain semver (major.minor.patch)"

  case "$kind" in
  major) major=$((major + 1)); minor=0; patch=0 ;;
  minor) minor=$((minor + 1)); patch=0 ;;
  patch) patch=$((patch + 1)) ;;
  esac

  local next="${major}.${minor}.${patch}"
  info "Bumping version: $current -> $next"

  # Exposed to the caller so dry-run can report the version that *would* ship.
  BUMPED_VERSION="$next"

  if [[ "$DRY_RUN" == "1" ]]; then
    echo "    (dry-run: Cargo.toml not modified)"
    return 0
  fi

  # Only the workspace root package version is bumped. Member crates inherit
  # it via `version.workspace = true`, so there is exactly one place to edit.
  perl -0pi -e "s/^version = \"\Q${current}\E\"\$/version = \"${next}\"/m" Cargo.toml

  local after
  after="$(read_version)"
  [[ "$after" == "$next" ]] || die "version bump failed: Cargo.toml still reads '$after'"

  # Keep the lockfile in sync so `--locked` builds in publish-knopka.sh succeed.
  if command -v cargo >/dev/null 2>&1; then
    info "Refreshing Cargo.lock"
    cargo update --workspace --offline >/dev/null 2>&1 ||
      cargo update --workspace >/dev/null 2>&1 ||
      echo "    warning: could not refresh Cargo.lock; --locked build may fail"
  fi
}

# ── Preflight ──────────────────────────────────────────────────────

if [[ "$ALLOW_DIRTY" == "0" ]]; then
  if [[ -n "$(git status --porcelain 2>/dev/null)" ]]; then
    echo "error: working tree has uncommitted changes." >&2
    echo >&2
    git status --short >&2
    echo >&2
    echo "Publishing builds from the working tree, so these changes would ship." >&2
    echo "Commit them, or re-run with --allow-dirty to publish anyway." >&2
    exit 1
  fi
fi

BUMPED_VERSION=""

if [[ -n "$BUMP" ]]; then
  bump_version "$BUMP"
fi

# In dry-run the file is untouched, so prefer the computed version.
VERSION="${BUMPED_VERSION:-$(read_version)}"
TAG="v${VERSION}"

# Refuse to re-publish a version the mirror already advertises.
#
# `neuro update` installs only when the advertised tag is strictly greater than
# the compiled-in version, so re-uploading the current tag produces a release
# that no client will ever pick up: `/update` answers "Already up to date" while
# the new binary sits on the mirror. Catching it here turns a silent no-op into
# an error. Skipped in dry-run (nothing is uploaded) and when the mirror is
# unreachable (offline publish is legitimate).
if [[ "$DRY_RUN" == "0" ]]; then
  published="$(curl -fsSL --max-time "$VERIFY_TIMEOUT" "${FILES_BASE}/latest.txt" 2>/dev/null | tr -d '[:space:]' || true)"
  if [[ -n "$published" && "$published" == "$TAG" ]]; then
    if [[ "$ALLOW_REPUBLISH" == "1" ]]; then
      warn "${FILES_BASE}/latest.txt already advertises $TAG — republishing anyway (--republish)."
      warn "  This is only correct when the advertised release is broken: the tag"
      warn "  advanced but its artifacts never landed, so clients are downloading"
      warn "  a 404. Verify the mirror before and after."
    else
      echo "error: ${FILES_BASE}/latest.txt already advertises $TAG." >&2
      echo >&2
      echo "Publishing it again would ship a release no client can install:" >&2
      echo "  neuro update installs only when latest > current, and current is" >&2
      echo "  this same version. /update would answer \"Already up to date\"." >&2
      echo >&2
      echo "Bump the version first:" >&2
      echo "  ./scripts/pub.sh --bump patch" >&2
      echo >&2
      echo "If the advertised release is broken (tag advanced, artifacts missing)," >&2
      echo "re-publish the same version with:" >&2
      echo "  ./scripts/pub.sh --republish --linux" >&2
      exit 1
    fi
  fi
fi

info "Publishing $TAG"
info "  platforms: $([[ "$BUILD_LINUX" == "1" ]] && printf 'linux ')$([[ "$BUILD_DARWIN" == "1" ]] && printf 'darwin')"
info "  public:    $FILES_BASE"

if [[ "$DRY_RUN" == "1" ]]; then
  echo
  echo "dry-run: would run"
  cli_only_env=""
  [[ "$BUILD_CLI_ONLY" == "1" ]] && cli_only_env="BUILD_CLI_ONLY=1 "
  [[ "$BUILD_LINUX" == "1" ]] && echo "  ${cli_only_env}BUILD_LINUX=1 ./scripts/publish-knopka.sh"
  [[ "$BUILD_DARWIN" == "1" ]] && echo "  ${cli_only_env}BUILD_DARWIN=1 ./scripts/publish-knopka.sh"
  echo "  then verify $FILES_BASE/{latest.txt,SHA256SUMS,neuro-*.tar.gz}"
  exit 0
fi

# ── Publish ────────────────────────────────────────────────────────
# publish-knopka.sh owns the build + upload mechanics. It reads BUILD_LINUX /
# BUILD_DARWIN from the environment, so we export rather than re-implement.

export BUILD_LINUX BUILD_DARWIN BUILD_CLI_ONLY
./scripts/publish-knopka.sh

# ── Verify ─────────────────────────────────────────────────────────
# A 200 on the tarball is not enough: the point of this step is to catch a
# silent upload failure or a stale `latest.txt` before anyone installs.

if [[ "$VERIFY" == "0" ]]; then
  info "Skipping verification (--no-verify)"
  exit 0
fi

info "Verifying published artifacts"

failures=0

check_url() {
  local url="$1" label="$2" code
  code="$(curl -s -o /dev/null -w '%{http_code}' --max-time "$VERIFY_TIMEOUT" "$url" || echo 000)"
  if [[ "$code" == "200" ]]; then
    printf '    ok   %-44s HTTP %s\n' "$label" "$code"
  else
    printf '    FAIL %-44s HTTP %s\n' "$label" "$code"
    failures=$((failures + 1))
  fi
}

check_url "${FILES_BASE}/latest.txt" "latest.txt"
check_url "${FILES_BASE}/SHA256SUMS" "SHA256SUMS"
check_url "${FILES_BASE}/install.sh" "install.sh"

if [[ "$BUILD_LINUX" == "1" ]]; then
  check_url "${FILES_BASE}/neuro-x86_64-unknown-linux-gnu.tar.gz" "neuro-x86_64-unknown-linux-gnu.tar.gz"
  check_url "${FILES_BASE}/neuro-aarch64-unknown-linux-gnu.tar.gz" "neuro-aarch64-unknown-linux-gnu.tar.gz"
  if [[ "$BUILD_CLI_ONLY" == "1" ]]; then
    for triple in x86_64-unknown-linux-gnu aarch64-unknown-linux-gnu; do
      check_url "${FILES_BASE}/neuro-${triple}-cli-only.tar.gz" "neuro-${triple}-cli-only.tar.gz"
    done
  fi
fi

if [[ "$BUILD_DARWIN" == "1" ]]; then
  darwin_triple="$(uname -m)"
  case "$darwin_triple" in
  arm64 | aarch64) darwin_triple="aarch64-apple-darwin" ;;
  x86_64) darwin_triple="x86_64-apple-darwin" ;;
  esac
  check_url "${FILES_BASE}/neuro-${darwin_triple}.tar.gz" "neuro-${darwin_triple}.tar.gz"
  if [[ "$BUILD_CLI_ONLY" == "1" ]]; then
    check_url "${FILES_BASE}/neuro-${darwin_triple}-cli-only.tar.gz" "neuro-${darwin_triple}-cli-only.tar.gz"
  fi
fi

# `latest.txt` must advertise the version we just built, otherwise `neuro
# update` will keep serving the previous release.
published="$(curl -fsSL --max-time "$VERIFY_TIMEOUT" "${FILES_BASE}/latest.txt" 2>/dev/null | tr -d '[:space:]' || true)"
if [[ "$published" == "$TAG" ]]; then
  printf '    ok   %-44s %s\n' "latest.txt advertises" "$published"
else
  printf '    FAIL %-44s expected %s, got %s\n' "latest.txt advertises" "$TAG" "${published:-<empty>}"
  failures=$((failures + 1))
fi

# Every tarball we just built must have a checksum entry.
sums="$(curl -fsSL --max-time "$VERIFY_TIMEOUT" "${FILES_BASE}/SHA256SUMS" 2>/dev/null || true)"
if [[ "$BUILD_LINUX" == "1" ]]; then
  linux_assets="neuro-x86_64-unknown-linux-gnu.tar.gz neuro-aarch64-unknown-linux-gnu.tar.gz"
  if [[ "$BUILD_CLI_ONLY" == "1" ]]; then
    linux_assets="$linux_assets neuro-x86_64-unknown-linux-gnu-cli-only.tar.gz neuro-aarch64-unknown-linux-gnu-cli-only.tar.gz"
  fi
  for asset in $linux_assets; do
    if grep -q " ${asset}\$" <<<"$sums"; then
      printf '    ok   %-44s checksum present\n' "$asset"
    else
      printf '    FAIL %-44s checksum missing from SHA256SUMS\n' "$asset"
      failures=$((failures + 1))
    fi
  done
fi

echo
if [[ "$failures" -gt 0 ]]; then
  die "$failures verification check(s) failed — artifacts may be stale or partially uploaded"
fi

cat <<EOF
Done. Published $TAG
  install:  curl -fsSL ${FILES_BASE}/install.sh | bash
  version:  ${FILES_BASE}/latest.txt
EOF
