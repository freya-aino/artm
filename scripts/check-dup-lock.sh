#!/usr/bin/env bash
#
# No crate may be COMPILED at two versions for a target artm supports.
#
# A duplicated crate is not merely wasted compile time. Two versions of the same
# crate are two unrelated types: a `base64::Engine` from 0.22 cannot be handed to
# something expecting 0.23, and the error message when that happens names the
# same path twice and reads like a compiler bug. It also doubles the audit
# surface -- a CVE in `syn` has to be checked against two versions.
#
# WHAT THIS SCRIPT USED TO DO, AND WHY IT WAS WRONG. It counted duplicates by
# grepping `Cargo.lock`, and argued the point in its own header: "the lock file
# is the ground truth about what will be built, so the lock file is what gets
# checked." That premise is false, and it is worth stating plainly because the
# conclusion followed from it correctly. `Cargo.lock` is the union over every
# target and every feature -- it records what *could* be resolved for any
# platform, not what any build compiles. On this tree it named four offenders;
# three of them cannot be compiled by anything artm ships:
#
#   windows-sys 0.52.0 + 0.61.2   Windows. artm is Linux-only: rustix on the
#                                 linux_raw backend, pidfd, bubblewrap.
#   getrandom   0.2.17 + 0.4.4    reachable only through non-Linux paths
#   embedded-io 0.4.0  + 0.6.1    postcard's embedded feature paths
#
# A CVE in `windows-sys` 0.52 cannot affect a binary that never compiles it, and
# a type-mismatch between two `embedded-io` versions cannot be hit by code that
# links neither. So the audit-surface argument does not justify counting them --
# it is the same argument, and it points the other way.
#
# What decides what gets compiled is the target-and-feature resolution, which is
# what `cargo tree --target` reports. So that is what this checks, across every
# target artm supports, with build and dev edges included because those are
# compiled too.
#
# MEASURED 2026-12-11, on all three supported targets, every edge kind: exactly
# one duplicate, `base64` 0.22.1 + 0.23.1, and it is inside reqwest's own tree --
# reqwest 0.12.28 requires 0.22 while its own hyper-util 0.1.22 requires 0.23.
# The only lever on this side is reqwest 0.13, which does unify it, and which was
# measured and rejected: its default feature set adds 25 packages (over the
# dependency ceiling), a `cmake` and C toolchain in the release build path, and
# Android, Apple and Windows certificate verifiers to a Linux-only project. See
# the commit that bumped the dependencies.
#
# THE ALLOW-LIST IS SELF-EXPIRING, which is the part worth not breaking. This
# project's CI header says: "do not add an exception that outlives the problem."
# So an entry here fails the gate when its duplicate *disappears* as well as
# when a new one appears. An exception cannot quietly become a lie; the day
# reqwest unifies base64, this script fails and tells you to delete the line.

set -u -o pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$repo_root" || exit 2

# Every target artm supports: the flake's `platforms = linux`, and the musl
# target the release workflow builds the tarball with.
TARGETS=(
    x86_64-unknown-linux-gnu
    aarch64-unknown-linux-gnu
    x86_64-unknown-linux-musl
)

# `crate=reason`. Each entry must still be duplicated or this gate fails: see
# the header. A reason names the dependants and the condition for removal.
ALLOW=(
    "base64=inside reqwest's own tree (reqwest 0.12.28 wants 0.22, its hyper-util 0.1.22 wants 0.23); reqwest 0.13 unifies it and was rejected on the dependency ceiling"
)

# Duplicates that will actually be compiled, unioned over the supported targets.
found=""
for target in "${TARGETS[@]}"; do
    out=$(cargo tree --duplicates --target "$target" --locked 2>/dev/null) || {
        echo "check-dup-lock: cargo tree failed for $target" >&2
        exit 2
    }
    names=$(printf '%s\n' "$out" | grep -E '^[a-z0-9_+-]+ v[0-9]' | sed 's/ .*//')
    found=$(printf '%s\n%s' "$found" "$names")
done
found=$(printf '%s\n' "$found" | grep -v '^$' | sort -u)

status=0
count=0
stale=0
for crate in $found; do
    versions=$(
        for target in "${TARGETS[@]}"; do
            cargo tree --duplicates --target "$target" --locked 2>/dev/null |
                grep -E "^$crate v[0-9]" | sed "s/^$crate v//"
        done | sort -uV | tr '\n' ' '
    )
    reason=""
    for entry in ${ALLOW[@]+"${ALLOW[@]}"}; do
        [ "${entry%%=*}" = "$crate" ] && reason="${entry#*=}"
    done
    if [ -n "$reason" ]; then
        echo "  allowed: $crate -> ${versions}($reason)"
        continue
    fi
    echo "  FAIL duplicate: $crate -> $versions" >&2
    count=$((count + 1))
    status=1
done

# A stale exception is a failure too. This is what keeps the list from
# outliving the problems it describes.
for entry in ${ALLOW[@]+"${ALLOW[@]}"}; do
    crate="${entry%%=*}"
    if ! printf '%s\n' "$found" | grep -qx "$crate"; then
        echo "  FAIL stale exception: $crate is no longer duplicated; delete its" >&2
        echo "       line from ALLOW in $0" >&2
        stale=$((stale + 1))
        status=1
    fi
done

# Not a failure, but not thrown away either: the lock carries duplicates that
# no supported target compiles, and knowing which is useful when reading an
# audit tool's output.
lock_dups=$(grep '^name = ' Cargo.lock | sed 's/^name = "//; s/"$//' | sort | uniq -d)
unbuilt=""
for crate in $lock_dups; do
    printf '%s\n' "$found" | grep -qx "$crate" || unbuilt="$unbuilt $crate"
done
[ -n "$unbuilt" ] && echo "note: duplicated in Cargo.lock but not compiled on any supported target:$unbuilt"

if [ "$status" -eq 0 ]; then
    echo "check-dup-lock: no crate is compiled at two versions on a supported target"
else
    echo "check-dup-lock: $count unexpected duplicate(s), $stale stale exception(s)" >&2
    echo "Run \`cargo tree -d --target x86_64-unknown-linux-gnu\` for the dependant" >&2
    echo "paths, and read the header of this script before adding an exception." >&2
fi
exit "$status"
