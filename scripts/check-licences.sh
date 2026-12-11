#!/usr/bin/env bash
#
# The licence gate.
#
# Every manifest in this workspace inherits `license = "MIT OR Apache-2.0"` from
# [workspace.package], and until this gate landed neither licence text existed in
# the repository. That is not a cosmetic gap. A manifest that declares a licence
# whose text is absent is a promise the distribution cannot keep: `cargo publish`
# rejects it outright, and anyone who clones the repository has a licence
# identifier and no terms. SPEC.md calls it a packaging defect and it is.
#
# So the gate checks three things, in increasing order of subtlety:
#
#   1. Both files exist. The obvious check, and the one that was failing.
#
#   2. The files are actually the licences they claim to be. A placeholder, a
#      stub, or a file someone truncated while editing passes an existence check
#      and fails a human reading it, so a few load-bearing phrases are matched.
#      This is not a cryptographic comparison against the canonical text -- that
#      would need the canonical text in the repository twice -- but it catches
#      every realistic accident.
#
#   3. Every manifest's `license` field agrees with the files present. A crate
#      that quietly sets `license = "GPL-3.0"` while the repository root ships
#      MIT and Apache-2.0 is a licensing incident, and the only moment it is
#      cheap to catch is the commit that introduces it. Crates inheriting
#      `license.workspace = true` are checked against the workspace value.
#
# The expected identifier, stated once here so a deliberate change to the
# project's licensing has exactly one place to be made and argued:
EXPECTED_LICENCE="MIT OR Apache-2.0"

set -u -o pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$repo_root" || exit 2

status=0

# --- 1 and 2: the files themselves -------------------------------------------
require_phrase() {
    local file="$1" phrase="$2"
    if ! grep -qiF "$phrase" "$file"; then
        echo "  FAIL $file does not contain the expected phrase: $phrase" >&2
        echo "       (a truncated or placeholder licence is worse than none:" >&2
        echo "        it looks satisfied and grants nothing)" >&2
        status=1
    fi
}

if [ ! -f LICENSE-MIT ]; then
    echo "  FAIL LICENSE-MIT is missing, but every manifest declares MIT" >&2
    status=1
else
    require_phrase LICENSE-MIT "MIT License"
    require_phrase LICENSE-MIT "Permission is hereby granted, free of charge"
    require_phrase LICENSE-MIT "WITHOUT WARRANTY OF ANY KIND"
    # The MIT licence is only meaningful with a copyright line; a text with the
    # holder left as a bracketed placeholder grants nothing to anybody.
    if ! grep -qE '^Copyright \(c\) [0-9]{4} .+' LICENSE-MIT; then
        echo "  FAIL LICENSE-MIT has no 'Copyright (c) <year> <holder>' line" >&2
        status=1
    fi
    if grep -qE '\[(year|fullname|name of copyright owner)\]' LICENSE-MIT; then
        echo "  FAIL LICENSE-MIT still has template placeholders in it" >&2
        status=1
    fi
fi

if [ ! -f LICENSE-APACHE ]; then
    echo "  FAIL LICENSE-APACHE is missing, but every manifest declares Apache-2.0" >&2
    status=1
else
    require_phrase LICENSE-APACHE "Apache License"
    require_phrase LICENSE-APACHE "Version 2.0, January 2004"
    require_phrase LICENSE-APACHE "END OF TERMS AND CONDITIONS"
    require_phrase LICENSE-APACHE "APPENDIX: How to apply the Apache License"
    # The appendix boilerplate must be filled in, not left bracketed. An Apache
    # file shipped with "[yyyy] [name of copyright owner]" intact is the single
    # most common packaging mistake in this licence.
    if grep -qE '\[(yyyy|name of copyright owner)\]' LICENSE-APACHE; then
        echo "  FAIL LICENSE-APACHE still has the appendix placeholders in it" >&2
        status=1
    fi
    if ! grep -qE '^   Copyright [0-9]{4} .+' LICENSE-APACHE; then
        echo "  FAIL LICENSE-APACHE appendix has no filled-in copyright line" >&2
        status=1
    fi
fi

# --- 3: the manifests agree ---------------------------------------------------
workspace_licence=$(
    sed -n '/^\[workspace\.package\]/,/^\[/p' Cargo.toml |
        sed -n 's/^license[[:space:]]*=[[:space:]]*"\(.*\)"$/\1/p' | head -n1
)
if [ -z "$workspace_licence" ]; then
    echo "  FAIL [workspace.package] in Cargo.toml declares no license" >&2
    status=1
elif [ "$workspace_licence" != "$EXPECTED_LICENCE" ]; then
    echo "  FAIL workspace license is '$workspace_licence', licence files are" \
         "'$EXPECTED_LICENCE'" >&2
    status=1
else
    echo "workspace license: $workspace_licence"
fi

for manifest in crates/*/Cargo.toml; do
    crate=$(basename "$(dirname "$manifest")")
    if grep -qE '^license\.workspace[[:space:]]*=[[:space:]]*true' "$manifest"; then
        continue  # inherits, and the workspace value was checked above
    fi
    own=$(sed -n 's/^license[[:space:]]*=[[:space:]]*"\(.*\)"$/\1/p' "$manifest" | head -n1)
    if [ -z "$own" ]; then
        echo "  FAIL $crate declares no license and does not inherit one" >&2
        status=1
    elif [ "$own" != "$EXPECTED_LICENCE" ]; then
        echo "  FAIL $crate declares '$own', which disagrees with the licence" \
             "files at the repository root ('$EXPECTED_LICENCE')" >&2
        status=1
    fi
done

if [ "$status" -eq 0 ]; then
    echo "check-licences: both texts present, and every manifest agrees with them"
fi
exit "$status"
