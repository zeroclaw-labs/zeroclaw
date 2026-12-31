#!/usr/bin/env bash

# Comment hygiene gate for Rust, TOML, shell, Python, Nix, and TypeScript sources.
# Rejects issue/PR refs, review-process leakage, dated notes, planning labels,
# mechanical sweep artifacts, and repo paths that `git ls-files` no longer
# lists in comments. It does not judge architectural vocabulary.
# Optional args: paths to scan (defaults to the supported files in the repo).

set -euo pipefail

repo_root="$(git rev-parse --show-toplevel)"
cd "$repo_root"

if ! command -v rg >/dev/null 2>&1; then
    echo "FATAL: ripgrep (rg) is not installed; the comment hygiene gate requires it." >&2
    exit 2
fi

scan_roots=("${@:-.}")
script_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

# Paths exempt from the gate. Keep this list short; additions are reviewed via
# the diff on this script.
skip_paths=(
    "scripts/check-pr-title.test.sh"
    "scripts/ci/comment_hygiene_gate.py"
    "scripts/ci/comment_hygiene_gate.sh"
    "scripts/ci/comment_hygiene_gate.test.sh"
    ".cargo/audit.toml"
    "deny.toml"
    # Preserve comments copied unchanged from the released dependency. The
    # locally patched Unix event source remains subject to this gate.
    "vendor/crossterm-0.29.0/src/event/sys/unix/parse.rs"
    "vendor/crossterm-0.29.0/src/terminal.rs"
    "vendor/crossterm-0.29.0/src/clipboard.rs"
    "vendor/crossterm-0.29.0/src/style/types/attribute.rs"
    "vendor/crossterm-0.29.0/src/command.rs"
)

globs=(--hidden -g '*.rs' -g '*.toml' -g '*.sh' -g '*.py' -g '*.nix' -g 'web/**/*.{ts,tsx}'
    -g '!**/web/**/*.{rs,toml,sh,py,nix}' -g '!.git/' -g '!target/' -g '!docs/book/' -g '!.agents/' -g '!.claude/'
    -g '!web/**/node_modules/' -g '!web/dist/' -g '!web/src/lib/api-{generated,descriptions,enums}.ts')
for path in "${skip_paths[@]}"; do
    globs+=(-g "!${path}")
done

file_list="$(mktemp)"
trap 'rm -f "$file_list"' EXIT

if ! rg --files -0 "${globs[@]}" -- "${scan_roots[@]}" >"$file_list"; then
    echo "FATAL: ripgrep failed while enumerating comment-hygiene inputs." >&2
    exit 2
fi

set +e
python3 "${script_dir}/comment_hygiene_gate.py" "$file_list"
status=$?
set -e

case "$status" in
    0|1) exit "$status" ;;
    *)
        echo "FATAL: comment filter failed (exit ${status})." >&2
        exit 2
        ;;
esac
