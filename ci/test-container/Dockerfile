# The image scripts/test-in-container.sh runs this project's tests in.
#
# Deliberately thin: the test binaries are built on the host and mounted in, so
# this image carries no toolchain. What it does carry is the two things the
# suite's own tests reach for —
#
#   procps  artm-pty asks `ps` what session a forked child is in, which is the
#           property interactive agent CLIs depend on and the one assertion
#           that cannot be made from inside the child.
#   git     artm-worktree's tests shell out to real `git`.
#
# On a Nix host the binaries are linked against /nix/store paths, which the
# script mounts read-only; on any other host they are linked against the system
# libc and this image's own is close enough only if it matches. If it does not,
# build the binaries in a container of your own instead.
FROM debian:stable-slim
RUN apt-get update \
    && apt-get install -y --no-install-recommends procps git ca-certificates \
    && rm -rf /var/lib/apt/lists/*
