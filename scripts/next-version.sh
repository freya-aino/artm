#!/usr/bin/env bash
# Print the version the next release will tag, without the leading `v`.
#
#     scripts/next-version.sh [REV]     # REV defaults to HEAD
#
# Used by both halves of the release train: `release-pr.yml` titles the
# standing pull request with it, and `release.yml` tags with it. One script so
# the title can never promise a version the release job will not cut.
#
# The rule, in order:
#
# 1. No `vX.Y.Z` tag yet: `workspace.package.version` in `Cargo.toml` at REV.
# 2. `Cargo.toml` at REV names a version above the last tag: that version. This
#    is the hand override -- going to 1.0.0, or skipping ahead -- and it beats
#    anything derived.
# 3. Otherwise the last tag, bumped. A patch unless a commit between the last
#    tag and REV carries a `Release-bump: minor` or `Release-bump: major`
#    trailer, or a `BREAKING CHANGE:` footer. Before 1.0 a major bump moves the
#    minor, because that is what the minor means there.
#
# Nothing here writes. It needs the tags fetched (`fetch-depth: 0`).
#
# Diagnostics go to stderr, so `$(scripts/next-version.sh)` is just the version.
set -euo pipefail

rev=${1:-HEAD}

manifest=$(git show "$rev:Cargo.toml" | sed -n 's/^version = "\(.*\)"/\1/p' | head -1)
[ -n "$manifest" ] || { echo "no workspace.package.version in Cargo.toml at $rev" >&2; exit 1; }

# Tags live on `release/next`, not on `main`, so `git describe` from `main`
# cannot see them: take the highest one by version instead.
last=$(git tag --list 'v[0-9]*.[0-9]*.[0-9]*' --sort=-v:refname | head -1)
if [ -z "$last" ]; then
  echo "no release tag yet; using Cargo.toml's $manifest" >&2
  echo "$manifest"
  exit 0
fi
last=${last#v}

highest=$(printf '%s\n%s\n' "$last" "$manifest" | sort -V | tail -1)
if [ "$manifest" != "$last" ] && [ "$highest" = "$manifest" ]; then
  echo "Cargo.toml names $manifest, above the last tag v$last; using it as given" >&2
  echo "$manifest"
  exit 0
fi

if [[ ! $last =~ ^([0-9]+)\.([0-9]+)\.([0-9]+)$ ]]; then
  echo "last tag v$last is not a plain x.y.z; set the version in Cargo.toml by hand" >&2
  exit 1
fi
major=${BASH_REMATCH[1]} minor=${BASH_REMATCH[2]} patch=${BASH_REMATCH[3]}

notes=$(git log --format=%B "v$last..$rev")
level="patch"
if grep -qiE '^[[:space:]]*Release-bump:[[:space:]]*minor[[:space:]]*$' <<<"$notes"; then
  level=minor
fi
if grep -qiE '^[[:space:]]*(Release-bump:[[:space:]]*major[[:space:]]*$|BREAKING CHANGE:)' <<<"$notes"; then
  level=major
fi

case "$level" in
  major) if [ "$major" -eq 0 ]; then next="0.$((minor + 1)).0"; else next="$((major + 1)).0.0"; fi ;;
  minor) next="$major.$((minor + 1)).0" ;;
  patch) next="$major.$minor.$((patch + 1))" ;;
esac
echo "last tag v$last; $level bump -> $next" >&2
echo "$next"
