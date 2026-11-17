#!/bin/sh
set -eu

# ── Neuro installer ───────────────────────────────────────────
# Downloads and installs pre-built Neuro binaries from a release mirror.
# POSIX sh — no bash required. Works on Alpine, Debian, macOS, everywhere.

# Flat release mirror: latest.txt, neuro-<triple>.tar.gz (standard) and
# neuro-<triple>-cli-only.tar.gz (no dashboard/web gateway), SHA256SUMS
NEURO_RELEASE_BASE="${NEURO_RELEASE_BASE:-https://api.knopka.click/files}"

# ── Output helpers (terminal-aware) ──────────────────────────────

if [ -t 1 ]; then
  BOLD='\033[1m' GREEN='\033[32m' YELLOW='\033[33m' RED='\033[31m' RESET='\033[0m'
else
  BOLD='' GREEN='' YELLOW='' RED='' RESET=''
fi

info() { printf "  ${GREEN}✓${RESET} %s\n" "$*"; }
warn() { printf "  ${YELLOW}⚠${RESET} %s\n" "$*" >&2; }
die() {
  printf "  ${RED}✗${RESET} %s\n" "$*" >&2
  exit 1
}
bold() { printf "${BOLD}%s${RESET}" "$*"; }

# Leftover TUI name from older installers; uninstall still removes it if present.
LEGACY_TUI_BIN_NAME="zerocode"

# ── Detect user's shell ──────────────────────────────────────────

detect_shell_profile() {
  local shell_name
  shell_name=$(basename "${SHELL:-/bin/bash}")
  case "$shell_name" in
  zsh) echo "$HOME/.zshrc" ;;
  fish) echo "$HOME/.config/fish/config.fish" ;;
  *) echo "$HOME/.bashrc" ;;
  esac
}

shell_export_syntax() {
  local shell_name
  shell_name=$(basename "${SHELL:-/bin/bash}")
  case "$shell_name" in
  fish) printf 'set -gx PATH "%s/bin" $PATH' "$CARGO_HOME" ;;
  *) printf 'export PATH="%s/bin:$PATH"' "$CARGO_HOME" ;;
  esac
}

# ── Platform / target triple detection ───────────────────────────

detect_libc() {
  if [ -e /lib/ld-musl-*.so.1 ] 2>/dev/null || \
     ldd --version 2>&1 | grep -qi musl || \
     { [ -r /etc/os-release ] && grep -qiE 'alpine|postmarket' /etc/os-release; }; then
    echo "musl"
  else
    echo "gnu"
  fi
}

detect_target_triple() {
  local os arch libc
  os=$(uname -s)
  arch=$(uname -m)

  case "$os" in
  Darwin)
    if [ "$arch" = "arm64" ] || [ "$(sysctl -n hw.optional.arm64 2>/dev/null)" = "1" ]; then
      echo "aarch64-apple-darwin"
    else
      echo "x86_64-apple-darwin"
    fi
    ;;
  Linux)
    libc=$(detect_libc)
    case "$arch" in
    x86_64) echo "x86_64-unknown-linux-${libc}" ;;
    aarch64 | arm64) echo "aarch64-unknown-linux-${libc}" ;;
    armv7l) echo "armv7-unknown-linux-gnueabihf" ;;
    armv6l | arm*) echo "arm-unknown-linux-gnueabihf" ;;
    *) echo "" ;;
    esac
    ;;
  *) echo "" ;;
  esac
}

# ── Pre-built binary install ──────────────────────────────────────

install_prebuilt_fail() {
  die "$1"
}

install_prebuilt() {
  local triple version asset_name asset_url sha256_url tmp_dir build_label
  triple=$(detect_target_triple)

  if [ -z "$triple" ]; then
    install_prebuilt_fail "No pre-built binary for this platform."
  fi

  if [ "$CLI_ONLY" = true ]; then
    asset_name="neuro-${triple}-cli-only.tar.gz"
    build_label="CLI-only"
  else
    asset_name="neuro-${triple}.tar.gz"
    build_label="standard"
  fi

  if [ -z "$NEURO_RELEASE_BASE" ]; then
    install_prebuilt_fail "NEURO_RELEASE_BASE is not set."
  fi

  version="${NEURO_RELEASE_VERSION:-}"
  if [ -z "$version" ]; then
    version=$(curl -fsSL "${NEURO_RELEASE_BASE%/}/latest.txt" | tr -d '[:space:]')
  fi
  if [ -z "$version" ]; then
    install_prebuilt_fail "Could not resolve release version from NEURO_RELEASE_VERSION or ${NEURO_RELEASE_BASE}/latest.txt"
  fi
  asset_url="${NEURO_RELEASE_BASE%/}/${asset_name}"
  sha256_url="${NEURO_RELEASE_BASE%/}/SHA256SUMS"

  echo
  printf "%s\n" "$(bold "Installing Neuro ${version} (pre-built)")"
  info "Platform: $triple"
  info "Build:    $build_label"
  info "Source:   $asset_url"
  echo

  if [ "$DRY_RUN" = true ]; then
    # Best effort: tell the user early when the CLI-only build is not published.
    if [ "$CLI_ONLY" = true ]; then
      if sums=$(curl -fsSL "$sha256_url" 2>/dev/null); then
        if ! printf '%s\n' "$sums" | awk -v name="$asset_name" '$2 == name || $2 == "*" name {found=1} END {exit !found}'; then
          install_prebuilt_fail "The CLI-only build is not published for $triple in release $version. Re-run without --cli-only to install the standard build."
        fi
      else
        warn "[dry-run] Could not fetch SHA256SUMS to check that the CLI-only build is published."
      fi
    fi
    info "[dry-run] Would download $asset_url"
    info "[dry-run] Would install to $CARGO_HOME/bin/neuro"
    return 0
  fi

  tmp_dir=$(mktemp -d)
  trap 'rm -rf "$tmp_dir"' EXIT

  if ! curl -fsSL "$sha256_url" -o "$tmp_dir/SHA256SUMS" 2>/dev/null; then
    install_prebuilt_fail "Could not fetch SHA256SUMS."
  fi

  expected=$(awk -v name="$asset_name" '$2 == name || $2 == "*" name {print $1; exit}' "$tmp_dir/SHA256SUMS")
  if [ -z "$expected" ]; then
    if [ "$CLI_ONLY" = true ]; then
      install_prebuilt_fail "The CLI-only build is not published for $triple in release $version. Re-run without --cli-only to install the standard build."
    fi
    install_prebuilt_fail "No pre-built binary published for $triple."
  fi

  if ! curl -fSL --progress-bar "$asset_url" -o "$tmp_dir/$asset_name"; then
    if [ "$CLI_ONLY" = true ]; then
      install_prebuilt_fail "The CLI-only build is not published for $triple in release $version (download failed). Re-run without --cli-only to install the standard build."
    fi
    install_prebuilt_fail "Download failed."
  fi

  if command -v sha256sum >/dev/null 2>&1; then
    actual=$(sha256sum "$tmp_dir/$asset_name" | awk '{print $1}')
  elif command -v shasum >/dev/null 2>&1; then
    actual=$(shasum -a 256 "$tmp_dir/$asset_name" | awk '{print $1}')
  else
    install_prebuilt_fail "No checksum tool available (sha256sum/shasum)."
  fi

  if [ "$actual" != "$expected" ]; then
    die "Checksum mismatch — download may be corrupt. Expected: $expected  Got: $actual"
  fi
  info "Checksum verified"

  tar -xzf "$tmp_dir/$asset_name" -C "$tmp_dir"
  mkdir -p "$CARGO_HOME/bin"
  install -m 755 "$tmp_dir/neuro" "$CARGO_HOME/bin/neuro"

  rm -rf "$tmp_dir"
  trap - EXIT
  return 0
}

# ── Usage ─────────────────────────────────────────────────────────

usage() {
  cat <<EOF
$(bold "Neuro installer")

Usage: $0 [options]

Options:
  --prefix PATH        Install under PATH (default: \$HOME; sets CARGO_HOME)
  --dry-run            Show what would happen without installing
  --no-modify-path     Don't add Neuro to PATH in your shell profile; just
                       print the line to add manually
  --skip-quickstart    Skip the post-install quickstart prompt
  --cli-only           Install the CLI-only build (no dashboard or web gateway;
                       meant for servers). Fails if the release does not
                       publish it for this platform
  --prebuilt           Accepted for compatibility (pre-built is the only mode)
  --uninstall          Remove Neuro binary and optionally config/data
  -h, --help           Show this help
  -V, --version        Show the published release version

Examples:
  $0
  $0 --skip-quickstart
  $0 --prefix /tmp/neuro-test --skip-quickstart
  $0 --cli-only --skip-quickstart
  $0 --dry-run
  $0 --uninstall

Environment:
  NEURO_RELEASE_BASE    Flat release mirror base URL (default: knopka.click/files)
  NEURO_RELEASE_VERSION Pinned version tag (optional; default: latest.txt)
EOF
}

# ── Uninstall ─────────────────────────────────────────────────────

do_uninstall() {
  echo
  printf "%s\n" "$(bold "Uninstalling Neuro")"
  echo

  local bin="$CARGO_HOME/bin/neuro"

  if [ -f "$bin" ]; then
    "$bin" service stop 2>/dev/null || true
    "$bin" service uninstall 2>/dev/null || true
    rm -f "$bin"
    info "Removed $bin"
  else
    warn "Binary not found at $bin"
  fi

  local tui_bin="$CARGO_HOME/bin/$LEGACY_TUI_BIN_NAME"
  if [ -f "$tui_bin" ]; then
    rm -f "$tui_bin"
    info "Removed leftover $tui_bin"
  fi

  local config_dir="$PREFIX/.neuro"
  if [ -d "$config_dir" ]; then
    if [ -t 0 ]; then
      printf "  Remove config and data (%s)? [y/N] " "$config_dir"
      read -r confirm
      case "$confirm" in
      [Yy]*)
        rm -rf "$config_dir"
        info "Removed $config_dir"
        ;;
      *) info "Config preserved at $config_dir" ;;
      esac
    else
      info "Config preserved at $config_dir (non-interactive — use rm -rf to remove)"
    fi
  fi

  local profile
  profile=$(detect_shell_profile)
  if [ -f "$profile" ] && grep -q "# >>> neuro >>>" "$profile" 2>/dev/null; then
    local tmp_profile
    tmp_profile=$(mktemp)
    if sed '/# >>> neuro >>>/,/# <<< neuro <<</d' "$profile" >"$tmp_profile" 2>/dev/null &&
      cat "$tmp_profile" >"$profile" 2>/dev/null; then
      info "Removed PATH entry from $profile"
    else
      warn "Could not edit $profile — remove the neuro PATH block manually"
    fi
    rm -f "$tmp_profile"
  fi

  local other_bin
  other_bin=$(PATH="$ORIGINAL_PATH" command -v neuro 2>/dev/null || true)
  if [ -n "$other_bin" ]; then
    local other_version
    other_version=$("$other_bin" --version 2>/dev/null | awk '{print $NF}' || echo "unknown")
    echo
    warn "Another neuro found at $other_bin (v$other_version)"
    warn "Remove it manually if you want a full uninstall"
  fi

  echo
  info "Neuro uninstalled"
  exit 0
}

quickstart_needed() {
  cfg="$PREFIX/.neuro/config.toml"
  [ -f "$cfg" ] || return 0
  if grep -qE '^\[providers\.models\.|^fallback *=|^default_provider *=' "$cfg" 2>/dev/null; then
    return 1
  fi
  return 0
}

# ── Parse arguments ───────────────────────────────────────────────

SKIP_QUICKSTART=false
UNINSTALL=false
DRY_RUN=false
CLI_ONLY=false
UNSUPPORTED_FLAG=""
MODIFY_PATH=true
PREFIX="$HOME"

while [ $# -gt 0 ]; do
  case "$1" in
  --prefix)
    if [ $# -lt 2 ]; then
      die "Missing value for --prefix. Expected: --prefix /path"
    fi
    shift
    PREFIX=$(echo "$1" | sed 's|/*$||')
    ;;
  --dry-run) DRY_RUN=true ;;
  --no-modify-path) MODIFY_PATH=false ;;
  --skip-quickstart) SKIP_QUICKSTART=true ;;
  --prebuilt) ;; # accepted for compatibility; pre-built is the only mode
  --cli-only) CLI_ONLY=true ;;
  --source | --minimal | --preset | --features | --apps | --with-gateway | --without-gateway | --without-tui | --list-features)
    UNSUPPORTED_FLAG="${UNSUPPORTED_FLAG:-$1}"
    ;;
  --uninstall) UNINSTALL=true ;;
  -h | --help)
    usage
    exit 0
    ;;
  -V | --version)
    if [ -n "$NEURO_RELEASE_BASE" ]; then
      version=$(curl -fsSL "${NEURO_RELEASE_BASE%/}/latest.txt" 2>/dev/null | tr -d '[:space:]' || true)
      if [ -n "$version" ]; then
        echo "Neuro installer — published release ${version}"
        exit 0
      fi
    fi
    echo "Neuro installer (release version unknown)"
    exit 0
    ;;
  *) die "Unknown option: $1. Run: $0 --help" ;;
  esac
  shift
done

if [ -n "$UNSUPPORTED_FLAG" ]; then
  if [ "$CLI_ONLY" = true ]; then
    die "--cli-only is a complete feature set; it cannot be combined with $UNSUPPORTED_FLAG."
  fi
  die "This installer only ships pre-built binaries. Remove $UNSUPPORTED_FLAG."
fi

# ── Derive paths from prefix ─────────────────────────────────────

CARGO_HOME="${CARGO_HOME:-$PREFIX/.cargo}"
ORIGINAL_PATH="$PATH"
PATH="$CARGO_HOME/bin:$PATH"
export CARGO_HOME PATH

[ "$UNINSTALL" = true ] && do_uninstall

install_prebuilt

BIN="$CARGO_HOME/bin/neuro"

if [ "$DRY_RUN" != true ] && [ -f "$BIN" ]; then
  NEW_VERSION=$("$BIN" --version 2>/dev/null | awk '{print $NF}' || echo "?")
  SIZE=$(du -h "$BIN" | awk '{print $1}')
  echo
  info "Installed: $BIN (v$NEW_VERSION, $SIZE)"
fi

# ── PATH setup ────────────────────────────────────────────────────

PROFILE=$(detect_shell_profile)
EXPORT_LINE=$(shell_export_syntax)

PATH_ALREADY_SET=false
if [ -f "$PROFILE" ] && grep -q "$CARGO_HOME/bin" "$PROFILE" 2>/dev/null; then
  PATH_ALREADY_SET=true
fi

print_path_help() {
  echo
  printf "  %s (%s):\n" "$(bold "Add to your shell profile")" "$PROFILE"
  echo
  printf "    %s\n" "$EXPORT_LINE"
  echo
  printf "  Then reload:\n"
  echo
  printf "    source %s\n" "$PROFILE"
  echo
}

if [ "$PATH_ALREADY_SET" = true ]; then
  :
elif [ "$MODIFY_PATH" = true ] && [ "$PREFIX" = "$HOME" ]; then
  if [ "$DRY_RUN" = true ]; then
    info "[dry-run] Would add $CARGO_HOME/bin to PATH in $PROFILE"
  elif {
    printf '\n# >>> neuro >>>\n'
    printf '%s\n' "$EXPORT_LINE"
    printf '# <<< neuro <<<\n'
  } >>"$PROFILE" 2>/dev/null; then
    info "Added $CARGO_HOME/bin to PATH in $PROFILE"
    printf "    Reload your shell or run: source %s\n" "$PROFILE"
  else
    warn "Could not write to $PROFILE — add this line manually:"
    print_path_help
  fi
else
  print_path_help
fi

# ── Quickstart prompt ─────────────────────────────────────────────

if [ "$SKIP_QUICKSTART" = false ] && [ "$DRY_RUN" != true ] && [ -f "$BIN" ]; then
  if ! quickstart_needed; then
    info "Existing Neuro config detected at $PREFIX/.neuro/config.toml — skipping setup prompt."
    info "Run 'neuro quickstart' to reconfigure."
  elif [ -t 0 ]; then
    echo
    printf "%s\n" "$(bold "Neuro installed. How would you like to complete setup?")"
    printf "  [1] CLI quickstart  (neuro quickstart)\n"
    printf "  [2] Open gateway in browser (neuro daemon + dashboard)\n"
    printf "  [3] Skip for now\n"
    printf "  Choice [1-3, default 1]: "
    read -r quickstart_choice
    case "${quickstart_choice:-1}" in
    1 | "")
      echo
      "$BIN" quickstart || warn "Quickstart exited with an error — run 'neuro quickstart' manually"
      ;;
    2)
      echo
      info "Starting gateway daemon for browser-based setup..."
      info "Open the dashboard in your browser; pair with the code shown in logs."
      info "Stop the daemon with Ctrl+C when done; then run 'neuro service install' for always-on."
      "$BIN" daemon || warn "Daemon exited with an error — run 'neuro daemon' manually"
      ;;
    3)
      info "Skipped setup. Run 'neuro quickstart' (CLI) or 'neuro daemon' (browser) when ready."
      ;;
    *)
      warn "Unknown choice '$quickstart_choice' — skipping. Run 'neuro quickstart' to configure."
      ;;
    esac
  else
    info "Non-interactive — skipping setup prompt. Run 'neuro quickstart' to configure."
  fi
fi

# ── Linux: register the service ───────────────────────────────────
#
# Two install shapes, chosen by whether the script runs as root:
#
#   * root  → system scope (`--system`): root-owned unit in
#     /etc/systemd/system/ running as the dedicated `neuro` account. No
#     `loginctl enable-linger` and no session bus are needed, so `/restart`
#     works without privilege escalation. This is the server shape.
#   * user  → user scope: unit in ~/.config/systemd/user/, kept alive with
#     `loginctl enable-linger`.
#
# Doing it here means a fresh install is immediately restartable without
# manual `loginctl enable-linger` or sudo.

register_linux_service() {
  [ "$(uname -s)" = "Linux" ] || return 0
  [ "$DRY_RUN" = true ] && {
    info "[dry-run] Would register the systemd service"
    return 0
  }
  [ -f "$BIN" ] || return 0

  # Only systemd hosts have a manager to register with.
  if [ ! -d /run/systemd/system ]; then
    info "Non-systemd init detected — skipping service registration."
    info "Start the daemon with: neuro daemon"
    return 0
  fi

  if [ "$(id -u)" -eq 0 ]; then
    register_linux_system_service
  else
    register_linux_user_service
  fi
}

# Root-owned system unit: survives logout and reboot with no linger, and
# `/restart` needs no session bus.
register_linux_system_service() {
  if "$BIN" service install --system >/dev/null 2>&1; then
    info "Registered system service (neuro.service, runs as the 'neuro' account)"
    info "Start it with: sudo neuro service start"
  else
    warn "Could not register the system service — run 'sudo neuro service install --system' manually"
  fi
}

# Per-user unit: needs lingering so the user manager outlives the login session.
register_linux_user_service() {
  if "$BIN" service install >/dev/null 2>&1; then
    info "Registered systemd user service (neuro.service)"
  else
    warn "Could not register the systemd user service — run 'neuro service install' manually"
    return 0
  fi

  # `service install` already attempts this; repeat defensively so a failure
  # there is surfaced with an actionable hint rather than silently swallowed.
  if command -v loginctl >/dev/null 2>&1; then
    linger=$(loginctl show-user "$(id -u)" --property=Linger 2>/dev/null | cut -d= -f2)
    if [ "$linger" = "yes" ]; then
      info "systemd user lingering already enabled"
    elif sudo -n loginctl enable-linger "$(id -u)" >/dev/null 2>&1 ||
      loginctl enable-linger "$(id -u)" >/dev/null 2>&1; then
      info "Enabled systemd user lingering (service survives logout)"
    else
      warn "Could not enable lingering — the service may stop after logout."
      warn "Run manually: sudo loginctl enable-linger $(id -u)"
      warn "Or reinstall as root for a system service: sudo neuro service install --system"
    fi
  fi
}

register_linux_service

echo
if [ -f "$CARGO_HOME/bin/neuro" ] && "$CARGO_HOME/bin/neuro" --help 2>/dev/null | grep -q '\bdaemon\b'; then
  info "Done. Run $(bold "neuro daemon") for the always-on daemon + web dashboard,"
  info "or $(bold "neuro agent") for a one-off CLI chat."
else
  info "Done. Run $(bold "neuro agent") to start chatting."
fi
echo
