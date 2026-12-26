#!/usr/bin/env bash
# Build the committed fork in a fresh directory, without changing an upstream installation.
set -euo pipefail
prefix=${1:-"$HOME/.local/opt/0x1337claw"}
prefix=$(realpath -m -s -- "$prefix")
cd "$(dirname "$0")/.."
if [[ -e "$prefix" || -L "$prefix" ]]; then
    echo "Choose a new installation directory. Already exists: $prefix" >&2
    exit 1
fi
build=$(mktemp -d)
trap 'rm -rf -- "$build"' EXIT
python3 branding/prepare.py "$build/source"
cd "$build/source"
export CARGO_TARGET_DIR="$build/target"
cargo web build
cargo build --locked --release --features embedded-web -p zeroclaw --bin zeroclaw
cargo build --locked --release -p zerocode --bin zerocode
mkdir -p -- "$(dirname "$prefix")"
mkdir -- "$prefix"
install -m 755 "$CARGO_TARGET_DIR"/release/{zeroclaw,zerocode} "$prefix/"
install -m 644 branding/{banner.txt,IDENTITY.md} "$prefix/"
install -m 755 branding/launcher.sh "$prefix/$(cat branding/command.txt)"
