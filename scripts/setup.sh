#!/usr/bin/env bash
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$repo_root"

command -v git >/dev/null 2>&1 || {
  echo "setup: git is required" >&2
  exit 1
}
command -v cargo >/dev/null 2>&1 || {
  echo "setup: cargo is required (see https://rustup.rs)" >&2
  exit 1
}

if [ -d .githooks ]; then
  git config core.hooksPath .githooks
fi

echo "setup: fetching locked Rust dependencies" >&2
cargo fetch --locked

if [ -f web/package.json ] && [ -f web/package-lock.json ]; then
  command -v npm >/dev/null 2>&1 || {
    echo "setup: npm is required to install web dependencies (Node 24 per .nvmrc)" >&2
    exit 1
  }
  if [ ! -d web/node_modules ] || [ ! -f web/node_modules/.package-lock.json ] \
    || [ web/package-lock.json -nt web/node_modules/.package-lock.json ]; then
    echo "setup: installing locked web dependencies" >&2
    (cd web && npm ci --ignore-scripts --no-audit --no-fund)
  fi
fi

echo "setup: dependencies are ready" >&2
