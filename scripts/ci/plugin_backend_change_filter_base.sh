#!/usr/bin/env bash
# Ensure the pinned PR base is available for the plugin backend two-dot diff.
set -euo pipefail

base="${1:-}"
if [[ ! "$base" =~ ^[0-9a-fA-F]{40}$ ]]; then
    echo "plugin backend base: expected a full commit SHA" >&2
    exit 1
fi

has_base() {
    # Object inspection must not silently trigger an unbounded partial-clone fetch.
    GIT_NO_LAZY_FETCH=1 git cat-file -e "${base}^{commit}" 2>/dev/null &&
        GIT_NO_LAZY_FETCH=1 git cat-file -e "${base}^{tree}" 2>/dev/null
}

# checkout's depth-2 PR merge normally already includes the base and its tree.
if has_base; then
    exit 0
fi

for attempt in 1 2 3; do
    echo "plugin backend base: fetch attempt $attempt/3" >&2
    if timeout --kill-after=5s 60s git fetch --no-tags --depth=1 origin "$base"; then
        if has_base; then
            exit 0
        fi
        echo "plugin backend base: fetch succeeded without the required objects" >&2
        exit 1
    fi
    if (( attempt < 3 )); then
        sleep "$((attempt * 5))"
    fi
done

echo "plugin backend base: fetch failed after 3 bounded attempts" >&2
exit 1
