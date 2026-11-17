#!/usr/bin/env bash
# publish-knopka.sh — upload release artifacts via Tailscale, serve publicly on knopka.click.
#
# Upload (Tailscale only, no API key):
#   ./scripts/publish-knopka.sh
#   BUILD_LINUX=1 ./scripts/publish-knopka.sh
#   BUILD_DARWIN=1 ./scripts/publish-knopka.sh   # native macOS host triple
#   BUILD_CLI_ONLY=1 BUILD_LINUX=1 ./scripts/publish-knopka.sh
#       # additionally builds and uploads neuro-<triple>-cli-only.tar.gz (the
#       # standard features without the dashboard and web gateway, for
#       # servers) for every triple built; opt-in, off by default
#
# Public download (everyone):
#   curl -fsSL https://api.knopka.click/files/install.sh | bash
#
# Override upload endpoint:
#   KNOPKA_UPLOAD_BASE=http://100.96.221.39/upload ./scripts/publish-knopka.sh
#
# The uploaded install.sh bakes NEURO_RELEASE_BASE=https://api.knopka.click/files

set -euo pipefail

REPO_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$REPO_ROOT"

# Public URLs (what users and `neuro update` fetch).
FILES_BASE="${KNOPKA_FILES_BASE:-https://api.knopka.click/files}"
# Private upload endpoint (Tailscale).
UPLOAD_BASE="${KNOPKA_UPLOAD_BASE:-http://100.96.221.39/upload}"
KEY="${KNOPKA_UPLOAD_KEY:-}"

read_workspace_version() {
  sed -n 's/^version = "\([^"]*\)"/\1/p' Cargo.toml | head -1
}

upload_file() {
  local local_path="$1"
  local remote_name="$2"
  echo "==> Uploading $remote_name"
  if [[ -n "$KEY" ]]; then
    curl -fsS -T "$local_path" \
      -H "X-Upload-Key: $KEY" \
      "${UPLOAD_BASE}/${remote_name}"
  else
    curl -fsS -T "$local_path" "${UPLOAD_BASE}/${remote_name}"
  fi
  echo
  echo "    ${FILES_BASE}/${remote_name}"
}

init_sha256sums() {
  if [[ -s "$STAGING/SHA256SUMS" ]]; then
    return
  fi
  if curl -fsSL "${FILES_BASE}/SHA256SUMS" -o "$STAGING/SHA256SUMS" 2>/dev/null; then
    echo "==> Merged existing SHA256SUMS from ${FILES_BASE}/SHA256SUMS"
  else
    : >"$STAGING/SHA256SUMS"
  fi
}

add_checksum() {
  local asset="$1"
  init_sha256sums
  grep -v " ${asset}$" "$STAGING/SHA256SUMS" >"$STAGING/SHA256SUMS.tmp" 2>/dev/null || true
  (
    cd "$STAGING"
    sha256sum "$asset" | awk '{print $1"  "$2}' >>SHA256SUMS.tmp
  )
  mv "$STAGING/SHA256SUMS.tmp" "$STAGING/SHA256SUMS"
}

# package_release_binary TRIPLE [cli-only]
# The CLI-only variant is built into its own target dir (target/cli-only) so it
# never overwrites the standard binary, and ships as neuro-<triple>-cli-only.
package_release_binary() {
  local triple="$1"
  local variant="${2:-}"
  local asset="neuro-${triple}.tar.gz"
  local bin_dir="$REPO_ROOT/target/$triple/release"
  if [[ "$variant" == "cli-only" ]]; then
    asset="neuro-${triple}-cli-only.tar.gz"
    bin_dir="$CLI_ONLY_TARGET_DIR/$triple/release"
  fi
  local binary="$bin_dir/neuro"

  [[ -f "$binary" ]] || die "missing binary for $triple: $binary"

  # The binary must carry the version we are about to advertise. A stale
  # target/ dir (an earlier build, a reused artifact) otherwise ships silently:
  # latest.txt says v1.1.29 while the tarball inside is v1.1.28, and clients
  # install the old build forever because the tag never advances again.
  #
  # The version is embedded as the release asset path `neuro/<version>`, which
  # is what the updater builds its download URL from — so this checks the same
  # string the client will use, not a cosmetic banner.
  #
  # `grep -q` exits at the first match, which sends SIGPIPE to `strings`; under
  # `set -o pipefail` that makes the pipeline fail even though the match was
  # found, and the `!` below would then reject a perfectly good binary. Match
  # against a file instead of a pipe so the exit status means what it says.
  strings "$binary" >"$STAGING/version-probe.txt"
  if ! grep -qF "neuro/$VERSION" "$STAGING/version-probe.txt"; then
    die "binary for $triple does not report version $VERSION — rebuild before publishing"
  fi

  tar -czf "$STAGING/$asset" -C "$bin_dir" neuro
  add_checksum "$asset"
  upload_file "$STAGING/$asset" "$asset"
}

CLI_ONLY_TARGET_DIR="$REPO_ROOT/target/cli-only"

# The exact cargo feature list of the CLI-only build for TRIPLE, resolved from
# the Cargo.toml registry by `xtask generate features` (Selection::CliOnly).
# Stdout is the comma-joined list; nothing else may be printed there.
cli_only_features() {
  local triple="$1" list
  list="$(cargo run --quiet --locked -p xtask --bin generate -- features --selection cli-only --target "$triple")" ||
    die "could not resolve the cli-only feature list for $triple"
  [[ -n "$list" ]] || die "empty cli-only feature list for $triple"
  case ",$list," in
  *,gateway,*) die "cli-only feature list for $triple still contains gateway" ;;
  esac
  printf '%s\n' "$list"
}

# Cross-compile a Linux triple natively when the matching GNU toolchain is on
# PATH; fall back to the rust:1.96-bookworm container otherwise.
#
# The native path exists because a Docker daemon is not always available (or
# healthy) on the publishing host, and a release must not be blocked on it.
# Both paths produce the same triple and the same glibc baseline, so the
# artifact is interchangeable.
build_linux_triple() {
  local docker_platform="$1"
  local triple="$2"
  local linker="${triple}-gcc"

  if command -v "$linker" >/dev/null 2>&1; then
    echo "==> Cross-compiling neuro $TAG ($triple, native toolchain)..."
    cargo build --release --locked -p neurolabs --target "$triple"
  else
    echo "==> Cross-compiling neuro $TAG ($docker_platform → $triple, Docker)..."
    docker run --platform "$docker_platform" --rm -v "$REPO_ROOT":/src -w /src rust:1.96-bookworm \
      bash -c 'set -euo pipefail; cargo build --release --locked -p neurolabs'
    # The container writes to the host target dir under the host triple name.
    mkdir -p "$REPO_ROOT/target/$triple/release"
    cp "$REPO_ROOT/target/release/neuro" "$REPO_ROOT/target/$triple/release/neuro"
  fi

  package_release_binary "$triple"

  if [[ "${BUILD_CLI_ONLY:-0}" == "1" ]]; then
    local features
    features="$(cli_only_features "$triple")"
    if command -v "$linker" >/dev/null 2>&1; then
      echo "==> Cross-compiling neuro $TAG ($triple, CLI-only, native toolchain)..."
      cargo build --release --locked -p neurolabs --target "$triple" \
        --target-dir "$CLI_ONLY_TARGET_DIR" --no-default-features --features "$features"
    else
      echo "==> Cross-compiling neuro $TAG ($docker_platform → $triple, CLI-only, Docker)..."
      docker run --platform "$docker_platform" --rm -v "$REPO_ROOT":/src -w /src rust:1.96-bookworm \
        bash -c 'set -euo pipefail; cargo build --release --locked -p neurolabs --target-dir /src/target/cli-only --no-default-features --features "$1"' _ "$features"
      mkdir -p "$CLI_ONLY_TARGET_DIR/$triple/release"
      cp "$CLI_ONLY_TARGET_DIR/release/neuro" "$CLI_ONLY_TARGET_DIR/$triple/release/neuro"
    fi
    package_release_binary "$triple" cli-only
  fi
}

host_darwin_triple() {
  local arch
  arch="$(uname -m)"
  case "$arch" in
  arm64 | aarch64) echo "aarch64-apple-darwin" ;;
  x86_64) echo "x86_64-apple-darwin" ;;
  *) return 1 ;;
  esac
}

build_darwin_host() {
  local triple
  triple="$(host_darwin_triple)" || die "Unsupported macOS architecture: $(uname -m)"

  echo "==> Building neuro $TAG ($triple, native)..."
  # Pass --target explicitly: without it cargo writes to target/release/neuro,
  # while package_release_binary reads target/$triple/release/neuro and dies
  # with "missing binary" even though the build succeeded.
  cargo build --release --locked -p neurolabs --target "$triple"
  package_release_binary "$triple"

  if [[ "${BUILD_CLI_ONLY:-0}" == "1" ]]; then
    local features
    features="$(cli_only_features "$triple")"
    echo "==> Building neuro $TAG ($triple, CLI-only, native)..."
    cargo build --release --locked -p neurolabs --target "$triple" \
      --target-dir "$CLI_ONLY_TARGET_DIR" --no-default-features --features "$features"
    package_release_binary "$triple" cli-only
  fi
}

die() {
  echo "error: $*" >&2
  exit 1
}

VERSION="$(read_workspace_version)"
TAG="v${VERSION}"
STAGING="$(mktemp -d)"
trap 'rm -rf "$STAGING"' EXIT

# install.sh with knopka release base baked in (overridable at runtime).
{
  awk -v base="$FILES_BASE" '
    /^NEURO_RELEASE_BASE=/ {
      printf "NEURO_RELEASE_BASE=\"${NEURO_RELEASE_BASE:-%s}\"\n", base
      next
    }
    { print }
  ' "$REPO_ROOT/install.sh"
} >"$STAGING/install.sh"
chmod 755 "$STAGING/install.sh"

printf '%s\n' "$TAG" >"$STAGING/latest.txt"

# Build and upload every artifact BEFORE advertising the new tag.
#
# latest.txt is what clients read to decide whether to install, so it is the
# commit point of the release: it must be the last thing to land. Uploading it
# first means any build failure leaves the mirror advertising a version whose
# tarballs do not exist — `neuro update` then downloads a 404 and the release
# is broken for every client until someone re-publishes.
upload_file "$STAGING/install.sh" "install.sh"

if [[ "${BUILD_LINUX:-0}" == "1" ]]; then
  export PATH="${HOME}/.orbstack/bin:${PATH}"
  : >"$STAGING/SHA256SUMS"
  build_linux_triple linux/amd64 x86_64-unknown-linux-gnu
  build_linux_triple linux/arm64 aarch64-unknown-linux-gnu
  upload_file "$STAGING/SHA256SUMS" "SHA256SUMS"
fi

if [[ "${BUILD_DARWIN:-0}" == "1" ]]; then
  [[ "$(uname -s)" == "Darwin" ]] || die "BUILD_DARWIN=1 requires macOS"
  build_darwin_host
  upload_file "$STAGING/SHA256SUMS" "SHA256SUMS"
fi

upload_file "$STAGING/latest.txt" "latest.txt"

cat <<EOF

Done.
  Upload via:  ${UPLOAD_BASE}/<filename>
  Public URLs: ${FILES_BASE}/<filename>
  install:     ${FILES_BASE}/install.sh
  version:     ${FILES_BASE}/latest.txt  (${TAG})

Install (public):
  curl -fsSL ${FILES_BASE}/install.sh | bash

Or non-interactive:
  curl -fsSL ${FILES_BASE}/install.sh | bash -s -- --skip-quickstart
EOF

if [[ "${BUILD_LINUX:-0}" != "1" && "${BUILD_DARWIN:-0}" != "1" ]]; then
  echo
  echo "Tip: BUILD_LINUX=1 ./scripts/publish-knopka.sh uploads linux amd64 + arm64 tarballs."
  echo "     BUILD_DARWIN=1 ./scripts/publish-knopka.sh uploads the native macOS tarball."
  echo "     Add BUILD_CLI_ONLY=1 to also publish the neuro-<triple>-cli-only.tar.gz variants."
fi
