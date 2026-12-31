#!/usr/bin/env bash
# Check literal rules in .dockerignore without evaluating Docker's pattern matching.
# Run: ./tests/manual/test_dockerignore.sh

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PROJECT_ROOT="$(dirname "$(dirname "$SCRIPT_DIR")")"
DOCKERIGNORE="$PROJECT_ROOT/.dockerignore"

RED='\033[0;31m'
GREEN='\033[0;32m'
NC='\033[0m' # No Color

PASS=0
FAIL=0

log_pass() {
    echo -e "${GREEN}✓${NC} $1"
    PASS=$((PASS + 1))
}

log_fail() {
    echo -e "${RED}✗${NC} $1"
    FAIL=$((FAIL + 1))
}

# Test 1: .dockerignore exists
echo "=== Testing .dockerignore ==="
if [[ -f "$DOCKERIGNORE" ]]; then
    log_pass ".dockerignore file exists"
else
    log_fail ".dockerignore file does not exist"
    exit 1
fi

# Test 2: Required exclusions are present
MUST_EXCLUDE=(
    ".git"
    ".githooks"
    "target"
    "docs"
    "examples"
    "*.md"
    "*.png"
    "*.db"
    "*.db-journal"
    ".DS_Store"
    ".github"
    "deny.toml"
    "LICENSE"
    ".env"
    ".tmp_*"
)

for pattern in "${MUST_EXCLUDE[@]}"; do
    if grep -Fxq -- "$pattern" "$DOCKERIGNORE"; then
        log_pass "Required exclusion present: $pattern"
    else
        log_fail "Missing exclusion: $pattern"
    fi
done

# Test 3: Build essentials have no literal exclusion
MUST_NOT_EXCLUDE=(
    "Cargo.toml"
    "Cargo.lock"
    "src"
)

for path in "${MUST_NOT_EXCLUDE[@]}"; do
    if grep -Fxq -- "$path" "$DOCKERIGNORE"; then
        log_fail "Build essential '$path' is incorrectly excluded"
    else
        log_pass "No literal exclusion for build essential: $path"
    fi
done

failures_before_whitespace=$FAIL
while IFS= read -r line || [[ -n "$line" ]]; do
    [[ -z "$line" || "$line" =~ ^# ]] && continue

    if [[ "$line" =~ [[:space:]]$ ]]; then
        log_fail "Trailing whitespace in pattern: '$line'"
    fi
done < "$DOCKERIGNORE"
if (( FAIL == failures_before_whitespace )); then
    log_pass "No trailing whitespace in patterns"
fi

# Summary
echo ""
echo "=== Summary ==="
echo -e "Passed: ${GREEN}$PASS${NC}"
echo -e "Failed: ${RED}$FAIL${NC}"

if [[ $FAIL -gt 0 ]]; then
    echo -e "${RED}FAILED${NC}: $FAIL tests failed"
    exit 1
else
    echo -e "${GREEN}PASSED${NC}: All tests passed"
    exit 0
fi
