#!/bin/sh
# Run the cgroup tests the only way they may be run: in a container.
#
# Two tests write into the real cgroup v2 tree — artmd's
# `a_leaf_is_created_bounded_read_and_removed_on_a_real_kernel` and artm-pty's
# `a_child_joins_the_cgroup_it_was_given_before_it_execs`. On a developer's
# machine that tree is the one holding their terminal: a shell-launched
# daemon's delegated subtree is `…/user@1000.service/app.slice`, which is where
# the terminal emulator's own scope lives. The daemon confines every write to a
# container cgroup it created and refuses to kill anything outside it, the
# tests build subtrees of their own named after their process, and neither of
# those is the standard this repository holds a test to when the thing it
# touches is the session the suite was started from. So they are #[ignore]d,
# and this is the only supported way to run them.
#
# What the container buys: a cgroup namespace of its own
# (`--cgroupns=private`), so `/proc/self/cgroup` reads `/` and every path these
# tests resolve is inside the container's own subtree. Nothing they create,
# kill or remove can name a cgroup on the host. `--privileged` is what makes
# that subtree writable, and it is the container's own subtree that becomes
# writable, not the host's.
#
# The two binaries are run in two differently shaped containers on purpose,
# because artm has two code paths for finding a subtree and a developer's
# machine only ever exercises one of them:
#
#   artmd    bare container. `/proc/self/cgroup` is `/`, nothing is delegated,
#            and `adopt_namespace_root` has to move the process out of the
#            namespace root before controllers can be enabled above it. This is
#            artm running *inside* a container, which is a real deployment and
#            is unreachable on a systemd host.
#   artm-pty container with that dance already done by the wrapper below, so
#            the process sits in a leaf whose parent delegates everything —
#            the same shape a systemd user service with `Delegate=yes` has, and
#            the shape the host path assumes.
#
# The test binaries are built outside the container and run inside it, so the
# container needs no toolchain — only the store paths they were linked against.
# On a non-Nix host, drop the /nix/store mount.
#
# Usage: crates/artmd/ci/cgroup-tests.sh [timeout-seconds]
# Exit status is the test run's own, so CI can use it directly.

set -eu

secs="${1:-180}"
image="${ARTM_CGROUP_TEST_IMAGE:-debian:stable-slim}"
log="${ARTM_CGROUP_TEST_LOG:-${TMPDIR:-/tmp}/artm-cgroup-tests.$$.log}"
root=$(cd "$(dirname "$0")/../../.." && pwd)

if ! command -v docker >/dev/null 2>&1; then
    echo "cgroup-tests: no docker, and these tests do not run on the host" >&2
    exit 2
fi

# Built here, run there. Each `--no-run` prints the binary it produced.
bin_for() {
    cargo test -p "$1" --lib --no-run --message-format=json 2>/dev/null |
        sed -n 's/.*"executable":"\([^"]*\)".*/\1/p' | sed -n '1p'
}
artmd_bin=$(bin_for artmd)
pty_bin=$(bin_for artm-pty)
if [ -z "$artmd_bin" ] || [ -z "$pty_bin" ]; then
    echo "cgroup-tests: cargo produced no test binary" >&2
    exit 2
fi

run_in_container() {
    bin="$1"
    shift
    timeout "$secs" docker run --rm \
        --cgroupns=private --privileged \
        -v /nix/store:/nix/store:ro \
        -v "$bin:$bin:ro" \
        -w / \
        "$image" \
        "$@" >>"$log" 2>&1 </dev/null
}

status=0

# artmd: bare, so the daemon's own `adopt_namespace_root` does the work.
run_in_container "$artmd_bin" "$artmd_bin" --ignored --color never cgroup:: || status=$?

# artm-pty: the delegation dance first, so the test sees a delegated parent.
# A cgroup may have member processes or controllers enabled for its children,
# never both — so the shell steps into a leaf of its own before enabling them.
setup='mkdir -p /sys/fs/cgroup/artm.supervisor &&
       echo $$ > /sys/fs/cgroup/artm.supervisor/cgroup.procs &&
       echo "+memory +pids" > /sys/fs/cgroup/cgroup.subtree_control &&
       exec "$0" --ignored --color never cgroup'
run_in_container "$pty_bin" /bin/sh -c "$setup" "$pty_bin" || status=$?

cat "$log"

if [ "$status" -eq 124 ]; then
    echo "cgroup-tests timed out after ${secs}s (status 124)" >&2
fi
exit "$status"
