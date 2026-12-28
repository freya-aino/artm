#!/usr/bin/env bash
#
# The dependency ceiling.
#
# This project used to run a much tighter version of this gate, alongside a ban
# on linking any C at all. Both were retired when artm became the harness rather
# than a driver of other harnesses: talking to a model provider means TLS, and
# TLS means hyper, rustls, ring, h2 and a tree of supporting crates that no
# hand-rolled syscall layer replaces. The root Cargo.toml records that
# retirement.
#
# This gate replaces the old one rather than restoring it. The old numbers (16
# direct, 59 lock packages) are not achievable and pretending otherwise would
# just mean a gate that is permanently red and therefore permanently ignored.
# What survives from the old rule is its actual purpose: make the dependency
# tree a thing somebody has to argue for. A ceiling a little above today's count
# means an incidental dependency slips in unnoticed, but a new TLS stack, a new
# async runtime or a new serialisation framework trips the gate and has to be
# defended in the pull request that adds it.
#
# BASELINE MEASURED 2026-12-11, on the tree at the "Dissolve artm-agent" commit:
#
#   direct third-party crates in [workspace.dependencies]: 17
#   third-party packages in Cargo.lock:                   179
#     (193 [[package]] entries, of which 14 are artm's own members)
#
# 2026-12-26: `ring` became a direct dependency of artm-config for the
# SHA-256 trust digest (code review C5). It was already in Cargo.lock through
# rustls at the same version, so the lock count did not move; the direct count
# went from 19 to 20.
#
# 2026-12-26: the direct ceiling was raised from 20 to 25 at the owner's
# request, so the ring arrival did not leave it full.
#
# Ceilings are set just above those, with room for one or two arrivals:
MAX_DIRECT=25
MAX_LOCK=190
#
# If you are here because the gate failed: the question to answer in your pull
# request is not "can I raise the number" but "what did this buy". Raising it is
# allowed. Raising it silently is the thing this gate exists to prevent, so move
# the baseline comment above and date it when you do.

set -u -o pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$repo_root" || exit 2

# Direct third-party crates: the entries in [workspace.dependencies] that are
# not path dependencies on artm's own crates. Every crate in the workspace
# inherits its versions from there, so this table is the whole of the project's
# first-party dependency choice.
direct=$(
    awk '
        /^\[workspace\.dependencies\]/ { in_section = 1; next }
        /^\[/                         { in_section = 0 }
        in_section && /^[a-zA-Z0-9_-]+[[:space:]]*=/ && !/path[[:space:]]*=/ {
            sub(/[[:space:]]*=.*/, "", $0); print
        }
    ' Cargo.toml | sort -u | wc -l
)

# Third-party lock packages: every [[package]] in Cargo.lock minus artm's own
# members. A member is identified by having a `source`-less entry whose name
# starts with `artm`; that is good enough here and does not need cargo-metadata.
lock_total=$(grep -c '^\[\[package\]\]' Cargo.lock)
lock_own=$(grep -c '^name = "artm' Cargo.lock)
lock_third=$((lock_total - lock_own))

status=0

echo "direct third-party crates: $direct (ceiling $MAX_DIRECT)"
if [ "$direct" -gt "$MAX_DIRECT" ]; then
    echo "  FAIL: over the ceiling. Raise it in scripts/check-deps.sh and say why." >&2
    status=1
fi

echo "third-party lock packages: $lock_third (ceiling $MAX_LOCK)"
echo "  ($lock_total [[package]] entries, $lock_own of them artm's own)"
if [ "$lock_third" -gt "$MAX_LOCK" ]; then
    echo "  FAIL: over the ceiling. Raise it in scripts/check-deps.sh and say why." >&2
    status=1
fi

exit "$status"
