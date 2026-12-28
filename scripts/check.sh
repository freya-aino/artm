#!/usr/bin/env bash
#
# The pre-commit bar: the fast gates, in the order they are cheapest to fail.
#
#   1. cargo fmt --all --check
#   2. cargo clippy --workspace --all-targets -- -D warnings
#   3. python3 scripts/check-md-links.py
#   4. RUSTDOCFLAGS=-D warnings cargo doc --workspace --no-deps
#
# These four are the ones the tree went red on between 2026-12-18 and
# 2026-12-20 (code-review-2026-12-20T1447Z.md, findings 7-9): each takes
# seconds, none runs a test, and CI runs every one of them on push -- but a
# push to main is not blocked by a red CI run, so CI found the failures after
# they had landed rather than before. Running this before `git commit` is what
# moves the failure to the moment it is cheapest.
#
# It runs no tests on purpose. `scripts/test.sh` is the test gate and is minutes,
# not seconds; a pre-commit bar that is slow is a bar that gets skipped.
#
# Every gate runs even after one fails, so one run names every red gate rather
# than the first; the exit status is non-zero if any failed.

set -u
cd "$(dirname "$0")/.."

failed=()

gate() {
    local name=$1
    shift
    printf '%-10s ' "$name"
    local log
    log=$(mktemp)
    if "$@" >"$log" 2>&1 </dev/null; then
        echo "pass"
    else
        echo "FAIL"
        tail -n 40 "$log" | sed 's/^/    /'
        failed+=("$name")
    fi
    rm -f "$log"
}

gate fmt cargo fmt --all --check
gate clippy cargo clippy --workspace --all-targets --locked --color never -- -D warnings
gate md-links python3 scripts/check-md-links.py
gate docs env RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps --locked --color never

if ((${#failed[@]})); then
    echo
    echo "check: ${#failed[@]} gate(s) failed: ${failed[*]}"
    exit 1
fi
echo
echo "check: all four pass"
