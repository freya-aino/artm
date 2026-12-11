#!/usr/bin/env bash
#
# The unsafe audit.
#
# The zero-C invariant is dead -- `libc 0.2.191` is a normal dependency now, via
# tokio -> signal-hook-registry -> errno and via the whole reqwest/hyper/rustls
# tree -- and there is deliberately no gate for it here. The unsafe discipline is
# a different rule and it survived the pivot intact: `unsafe_code = "forbid"` at
# workspace level, relaxed to "allow" in exactly two crates, and even there
# confined to one file each.
#
# That is worth a gate rather than a convention because the failure is invisible.
# Adding `unsafe_code = "allow"` to a crate's [lints.rust] is one line in a
# manifest nobody reads during review, and from then on the crate can do anything
# at all without the compiler objecting. The gate makes that line cost a
# conversation.
#
# Two facts, both measured 2026-12-11 and both enforced below:
#
#   1. Exactly ONE crate relaxes unsafe_code: artm-pty.
#   2. Exactly ONE file contains an unsafe construct:
#        crates/artm-pty/src/spawn.rs:145   -- the pre_exec closure, now the
#                                              only unsafe in the whole project
#
# Those numbers are tighter than the ones root SPEC.md still states ("exactly
# two crates ... and only artm-pty/src/spawn.rs and artm-term/src/tty.rs"), and
# the SPEC is simply out of date rather than describing an intent this gate
# contradicts. artm-term used to relax the lint for its panic-hook tty restore,
# which stashed a raw `i32` descriptor in a process-global static and called
# `BorrowedFd::borrow_raw` on it from the hook -- a static that could outlive its
# descriptor, so a later panic wrote escape sequences and called `tcsetattr` on
# whatever the recycled number then named, plausibly the real terminal. The
# registration now holds a `Weak<OwnedFd>`, the hook is inert exactly when its
# guard is gone, no descriptor number is named in the crate, and the crate has
# gone back to `forbid`. One unsafe block left in artm, down from two.
#
# Ratcheting the gate down to match is the point of having it: an invariant that
# only ever loosens is not an invariant. If artm-term's relaxation is ever
# genuinely needed again, the argument goes in its SPEC.md and the number here
# goes back up in the same commit.
#
# A NOTE ON FALSE POSITIVES, because the obvious implementation of this gate is
# wrong. Grepping for the bare word `unsafe` finds four innocent matches in this
# tree: a log string in artm-config ("requests an unsafe share strategy"), module
# doc comments in artm-pty and artm-term ("There is no `unsafe` left in this
# crate"), and an error-display arm in artm-worktree ("unsafe path: {reason}").
# artm-config and artm-worktree also carry identifiers like `is_unsafe` and
# `allow_unsafe_share`. So the pattern matches the Rust *constructs* --
# `unsafe {`, `unsafe fn`, `unsafe impl`, `unsafe trait`, `unsafe extern` -- and
# not the word. It will still match the word inside a string or comment if that
# word is followed by one of those tokens, which is a contrived enough case to
# accept; the alternative is parsing Rust.
#
# The crate check has a matching trap: a crate that re-states `unsafe_code =
# "forbid"` locally, as artm-term now does with a long comment about why, must
# NOT count as relaxing it. Only "allow" and "warn" are relaxations, which is why
# the grep below matches those two values rather than the lint's name.

set -u -o pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$repo_root" || exit 2

EXPECTED_CRATES="artm-pty"
EXPECTED_FILES="crates/artm-pty/src/spawn.rs"

status=0

# --- 1. which crates relax the lint -----------------------------------------
actual_crates=$(
    grep -l 'unsafe_code' crates/*/Cargo.toml 2>/dev/null |
        while read -r manifest; do
            # Only an outright relaxation counts. A crate that re-states
            # "forbid" or "deny" locally is not relaxing anything.
            if grep -qE 'unsafe_code[[:space:]]*=[[:space:]]*"(allow|warn)"' "$manifest"; then
                basename "$(dirname "$manifest")"
            fi
        done | sort | tr '\n' ' '
)
actual_crates="${actual_crates% }"
expected_crates=$(printf '%s\n' $EXPECTED_CRATES | sort | tr '\n' ' ')
expected_crates="${expected_crates% }"

echo "crates relaxing unsafe_code: ${actual_crates:-(none)}"
if [ "$actual_crates" != "$expected_crates" ]; then
    echo "  FAIL: expected exactly: $expected_crates" >&2
    echo "  A crate that needs unsafe needs an argument in its SPEC.md first." >&2
    status=1
fi

# --- 2. which files contain unsafe constructs --------------------------------
actual_files=$(
    grep -rln --include='*.rs' -E \
        '(^|[^A-Za-z0-9_"])unsafe[[:space:]]+(\{|fn|impl|trait|extern|\*)' crates/ |
        sort | tr '\n' ' '
)
actual_files="${actual_files% }"
expected_files=$(printf '%s\n' $EXPECTED_FILES | sort | tr '\n' ' ')
expected_files="${expected_files% }"

echo "files containing unsafe:     ${actual_files:-(none)}"
if [ "$actual_files" != "$expected_files" ]; then
    echo "  FAIL: expected exactly: $expected_files" >&2
    echo "  New unsafe outside those two files is a design change, not a patch." >&2
    status=1
fi

if [ "$status" -eq 0 ]; then
    echo "check-unsafe: the unsafe surface is where it is supposed to be"
fi
exit "$status"
