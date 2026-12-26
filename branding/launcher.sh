#!/usr/bin/env bash
set -euo pipefail
here=$(dirname "$(realpath "$0")")
if [[ ${1:-} == update ]]; then
    echo "The core updater installs upstream ZeroClaw. Rebuild the fork with branding/install.sh." >&2
    exit 2
fi
if [[ -t 2 && ( $# == 0 || ${1:-} == quickstart || ${1:-} == --help ) ]]; then
    cat "$here/banner.txt" >&2
fi
exec "$here/zeroclaw" "$@"
