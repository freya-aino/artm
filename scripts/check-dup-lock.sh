#!/usr/bin/env bash
#
# No crate may appear twice in Cargo.lock.
#
# A duplicated crate is not merely wasted compile time. Two versions of the same
# crate are two unrelated types: a `base64::Engine` from 0.22 cannot be handed to
# something expecting 0.23, and the error message when that happens names the
# same path twice and reads like a compiler bug. It also doubles the audit
# surface -- a CVE in `syn` now has to be checked against two versions.
#
# THIS GATE FAILS TODAY, deliberately. It lands red, with five offenders, because
# a gate that is introduced green and stays green is worth less than one that
# names a real defect on the day it lands. The five, measured 2026-12-11:
#
#   base64      0.22.1 + 0.23.1   reqwest wants 0.22, hyper-util wants 0.23
#   embedded-io 0.4.0  + 0.6.1    postcard 1.2.0 depends on BOTH, by itself
#   getrandom   0.2.17 + 0.4.4    ring wants 0.2; rand/quinn-proto want 0.4
#   syn         2.0.119 + 3.0.10  tracing-attributes still on 2; everything
#                                 else (clap_derive, serde_derive,
#                                 thiserror-impl, tokio-macros, displaydoc,
#                                 synstructure) on 3
#   windows-sys 0.52.0 + 0.61.2   ring wants 0.52; errno and mio want 0.61
#
# Two things are worth noticing about that list. First, four of the five are
# downstream of the TLS and async trees the pivot brought in, which is part of
# the cost that was accepted. Second, `embedded-io` is not a conflict between two
# dependants at all -- postcard 1.2.0 depends on both versions itself, so no
# amount of bumping on this side resolves it and the only levers are a postcard
# release or dropping postcard. Recording which offenders are actionable matters
# more than the count.
#
# None of these can be fixed by editing Cargo.lock. Resolving a duplicate means
# bumping or dropping a direct dependency, or waiting for an upstream release.
#
# This gate checks Cargo.lock directly rather than running `cargo tree -d`,
# because `cargo tree -d` only reports duplicates reachable for the host target:
# on this tree it finds base64 and syn, and `--target all` adds windows-sys, but
# embedded-io and getrandom never show up at all because their duplication is
# platform- and feature-conditional. The lock file is the ground truth about what
# will be built, so the lock file is what gets checked.

set -u -o pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$repo_root" || exit 2

# An allow-list, empty on purpose. The temptation when this gate goes red is to
# add the five current offenders here and call it green. Resist it: they are
# listed in the comment above and in SPEC.md, which is where a known defect
# belongs, and an allow-list would turn five named problems into one unnamed
# habit. This exists only so that a genuinely unfixable upstream duplicate can be
# recorded with a reason and a date rather than disabling the whole gate.
ALLOW=()

dups=$(grep '^name = ' Cargo.lock | sed 's/^name = "//; s/"$//' | sort | uniq -d)

status=0
count=0
for crate in $dups; do
    versions=$(
        grep -A1 "^name = \"$crate\"\$" Cargo.lock |
            grep '^version = ' | sed 's/^version = "//; s/"$//' | sort -V | tr '\n' ' '
    )
    allowed=0
    for a in ${ALLOW[@]+"${ALLOW[@]}"}; do
        [ "$a" = "$crate" ] && allowed=1
    done
    if [ "$allowed" -eq 1 ]; then
        echo "allowed: $crate -> $versions"
        continue
    fi
    echo "  FAIL duplicate: $crate -> $versions" >&2
    count=$((count + 1))
    status=1
done

if [ "$status" -eq 0 ]; then
    echo "check-dup-lock: no crate appears twice in Cargo.lock"
else
    echo "check-dup-lock: $count crate(s) appear at more than one version" >&2
    echo "Run \`cargo tree -d --target all\` for the dependant paths, and read the" >&2
    echo "header of this script for what is and is not actionable." >&2
fi
exit "$status"
