#!/usr/bin/env python3
"""Check that every relative Markdown link and anchor in this repository resolves.

Why this is a script in the repository rather than a third-party GitHub Action:
this project's dependency discipline extends to its supply chain. An action is a
dependency you did not read, pinned to a tag someone else can move, and it only
runs inside CI -- so a contributor cannot reproduce its verdict before pushing.
Ninety lines of standard-library Python can be read in one sitting, runs
identically on a laptop and on a runner, and needs nothing installed.

What it enforces, and why that is worth enforcing at all: the specs in this tree
are not decoration. They carry the architecture decisions, and the code cites
them by anchor. A link into `crates/artm-agent/SPEC.md#adr-0006-...` that no
longer resolves is not a cosmetic defect -- it means a decision record has been
silently orphaned, which is exactly the failure mode a decision record exists to
prevent. So a dangling anchor fails the build.

Scope: relative links only. External `http(s)` and `mailto:` targets are left
alone deliberately -- checking them would make the gate depend on the network
and on other people's uptime, and a gate that fails for reasons outside this
repository teaches people to ignore it.
"""

from __future__ import annotations

import re
import sys
import subprocess
from pathlib import Path

# [text](target) -- the target stops at the first whitespace or closing paren, so
# a `[x](y "title")` form keeps only `y`. Reference-style links are not used in
# this tree; if they ever are, this regex will simply not see them, and that is
# a known limitation rather than a silent pass: add them here when they appear.
LINK = re.compile(r"\[(?:[^\]\\]|\\.)*\]\(\s*([^)\s]+)")

# Fenced code blocks hold example links that are not meant to resolve.
FENCE = re.compile(r"^\s{0,3}(```+|~~~+)")

ATX_HEADING = re.compile(r"^\s{0,3}(#{1,6})\s+(.*?)\s*#*\s*$")

# Inline markup GitHub strips before slugging: emphasis, code spans, and the
# text/target split of a link inside a heading.
INLINE_LINK = re.compile(r"\[((?:[^\]\\]|\\.)*)\]\([^)]*\)")


def slug(heading: str) -> str:
    """Reproduce GitHub's heading-anchor algorithm closely enough to be useful.

    GitHub lowercases, drops everything that is not alphanumeric, space, hyphen
    or underscore, then turns spaces into hyphens. Note that it does NOT collapse
    runs of hyphens, which is why `ADR-0004 - postcard` anchors as
    `adr-0004--postcard` with two hyphens. Getting that wrong would make the gate
    reject links that actually work, so it is reproduced exactly.
    """
    text = INLINE_LINK.sub(r"\1", heading)
    text = text.replace("`", "").replace("*", "").replace("_", "_")
    text = text.lower()
    text = "".join(c for c in text if c.isalnum() or c in " -_")
    return text.replace(" ", "-")


def anchors_of(path: Path) -> set[str]:
    """Every anchor a reader can target in `path`.

    Headings, plus explicit `<a name=...>` / `id=...` HTML anchors, since a
    hand-written anchor is a legitimate target and refusing it would push people
    towards renaming headings to satisfy the checker.
    """
    found: set[str] = set()
    in_fence = False
    fence_marker = ""
    for line in path.read_text(encoding="utf-8").splitlines():
        fence = FENCE.match(line)
        if fence:
            marker = fence.group(1)
            if not in_fence:
                in_fence, fence_marker = True, marker[:3]
            elif marker.startswith(fence_marker):
                in_fence = False
            continue
        if in_fence:
            continue
        m = ATX_HEADING.match(line)
        if m:
            found.add(slug(m.group(2)))
        for attr in re.findall(r'(?:name|id)\s*=\s*"([^"]+)"', line):
            found.add(attr)
    return found


def links_of(path: Path) -> list[tuple[int, str]]:
    out: list[tuple[int, str]] = []
    in_fence = False
    fence_marker = ""
    for lineno, line in enumerate(path.read_text(encoding="utf-8").splitlines(), 1):
        fence = FENCE.match(line)
        if fence:
            marker = fence.group(1)
            if not in_fence:
                in_fence, fence_marker = True, marker[:3]
            elif marker.startswith(fence_marker):
                in_fence = False
            continue
        if in_fence:
            continue
        for target in LINK.findall(line):
            out.append((lineno, target))
    return out


def main() -> int:
    root = Path(__file__).resolve().parent.parent
    # Ask git which Markdown files are actually part of the project rather than
    # walking the tree. The walk looked right and was not: Claude Code places
    # per-agent git worktrees at .claude/worktrees/, INSIDE the repository, so a
    # six-agent fan-out gave the checker six more copies of every document and it
    # dutifully reported each copy's broken links. 18 real failures read as 75,
    # and the duplicates were indistinguishable from the originals in the output.
    # `git ls-files` knows the difference because .gitignore does; it also picks
    # up the `target/` exclusion for free, so the hand-maintained skip list goes.
    # Falling back to the walk keeps this usable outside a checkout (an unpacked
    # tarball, a vendored copy) where there is no git to ask.
    try:
        listed = subprocess.run(
            ["git", "-C", str(root), "ls-files", "-z", "--", "*.md"],
            capture_output=True,
            check=True,
        )
        files = sorted(
            root / name
            for name in listed.stdout.decode().split("\0")
            if name
        )
    except (OSError, subprocess.CalledProcessError):
        print("check-md-links: no usable git checkout; falling back to a tree walk")
        files = sorted(
            p
            for p in root.rglob("*.md")
            if ".git" not in p.parts
            and "target" not in p.parts
            and ".claude" not in p.parts
        )
    if not files:
        print("check-md-links: found no Markdown files at all -- wrong root?")
        return 2

    anchor_cache: dict[Path, set[str]] = {}
    failures: list[str] = []
    checked = 0
    anchored = 0

    for path in files:
        rel = path.relative_to(root)
        for lineno, target in links_of(path):
            if target.startswith(("http://", "https://", "mailto:", "#!")):
                continue
            checked += 1
            page, _, anchor = target.partition("#")
            if page:
                dest = (path.parent / page).resolve()
            else:
                dest = path  # a bare `#anchor` points into this same file
            if not dest.exists():
                failures.append(
                    f"{rel}:{lineno}: link target does not exist: {target}"
                )
                continue
            if not anchor:
                continue
            anchored += 1
            if dest.suffix.lower() != ".md":
                continue  # an anchor into a non-Markdown file is not ours to judge
            if dest not in anchor_cache:
                anchor_cache[dest] = anchors_of(dest)
            if anchor not in anchor_cache[dest]:
                where = dest.relative_to(root) if dest.is_relative_to(root) else dest
                failures.append(
                    f"{rel}:{lineno}: no heading in {where} anchors as #{anchor}"
                )

    print(
        f"check-md-links: {len(files)} files, {checked} relative links, "
        f"{anchored} of them anchored"
    )
    for f in failures:
        print(f"  FAIL {f}")
    if failures:
        print(f"check-md-links: {len(failures)} broken link(s)")
        return 1
    print("check-md-links: all relative links and anchors resolve")
    return 0


if __name__ == "__main__":
    sys.exit(main())
