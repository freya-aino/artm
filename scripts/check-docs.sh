#!/usr/bin/env bash
#
# The component-documentation gate.
#
# Every crate in this workspace carries two documents, and they are not two
# names for one thing:
#
#   SPEC.md    what must hold. Requirements, and the decision records (ADRs)
#              that govern this component, argued rather than asserted.
#   README.md  what exists. The honest state: what is implemented, what is
#              tested, what has never run.
#
# The split is load-bearing. A SPEC that drifts into describing the code stops
# being a thing the code can be checked against, and a README that drifts into
# describing intentions stops being a thing a reader can trust. Keeping them in
# separate files makes the drift visible as a diff.
#
# This gate is the weakest possible check of that convention -- the files exist
# and are not empty -- and it is worth having anyway, for the reason the root
# SPEC gives: the convention was stated for a long time while three crates did
# not follow it, and nothing noticed. A missing SPEC is not caught by the
# compiler, by clippy, by rustdoc or by any test. It is caught by somebody
# remembering, which is how it went unnoticed.
#
# What this gate deliberately does NOT do:
#
#   - Judge the contents. "Is this SPEC any good?" is a review question, and a
#     script that scored it would be scoring word count.
#   - Require a particular heading layout. artm-tests' SPEC is about what may be
#     put in the crate, because the crate has no behaviour; artm-core's is about
#     vocabulary. A template would have made one of those worse.
#   - Exempt anything. There is no allow-list, on purpose: an exemption is how a
#     gate becomes decorative. If a crate genuinely should not carry a SPEC, the
#     argument for that belongs in the root SPEC and this script should be
#     deleted rather than widened.
#
# It lands green, which is the whole reason to land it now. A gate that is red
# the day it arrives teaches people to ignore a red gate.

set -uo pipefail

cd "$(dirname "$0")/.." || exit 2

fail=0
count=0

for dir in crates/*/; do
    crate=$(basename "$dir")
    # A member of the workspace, not a stray directory. `cargo metadata` would
    # be the rigorous answer and needs a toolchain and ~2s; a manifest is the
    # same answer for this tree.
    [ -f "$dir/Cargo.toml" ] || continue
    count=$((count + 1))
    for doc in SPEC.md README.md; do
        path="$dir$doc"
        if [ ! -f "$path" ]; then
            echo "check-docs: $crate has no $doc"
            fail=1
        elif [ ! -s "$path" ]; then
            echo "check-docs: $path exists and is empty"
            fail=1
        fi
    done
done

if [ "$count" -eq 0 ]; then
    echo "check-docs: no crates found -- run this from the repository, or fix the glob"
    exit 2
fi

if [ "$fail" -ne 0 ]; then
    echo "check-docs: FAILED -- see crates/artm-core for the shape both documents take"
    exit 1
fi

echo "check-docs: all $count crates carry a SPEC.md and a README.md"
