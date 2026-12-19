#!/usr/bin/env bash
#
# Run this project's tests in a container, because one of them took a terminal.
#
# `scripts/test.sh` runs the suite on the host under setsid and a memory cap,
# and that is enough for every hazard this repository knew about until
# 2026-12-13, when artmd grew the ability to create cgroups and the author ran
# a daemon against the real cgroup tree from the session they were working in.
# The session died. The cause was never pinned down — the daemon's log shows it
# receiving SIGTERM as its scope was torn down, which is a symptom either way —
# and the response is this script rather than another layer of care: the tests
# that touch the host's own cgroup tree, pty allocation and real `git` now have
# a way to run where nothing they do can name a resource of the session that
# started them.
#
# The shape is the same one `run_capped` uses in test.sh, for the same reason:
#
#   build on the host   rustc and the linker legitimately need more memory than
#                       any test should, and a container with no toolchain is a
#                       container with nothing to go wrong in it;
#   run in a container   one per test binary, memory-capped, with its own cgroup
#                       namespace, so `/proc/self/cgroup` reads `/` and every
#                       cgroup path a test resolves is inside the container.
#
# What this does NOT give you: the `#[ignore]`d tests. Those have runners of
# their own, for reasons each of them states —
# `crates/artmd/ci/cgroup-tests.sh` (writes into a real cgroup tree),
# `crates/artm-shell/ci/real-bash.sh` (forks an interactive bash),
# and `crates/artm-sandbox/tests/real_bwrap.rs` (launches real sandboxes).
#
# Two differences from the host run, both worth knowing before reading a
# failure:
#
#   * The container is root. A test that expects an unprivileged refusal will
#     not get one — `a_leaf_whose_bounds_cannot_all_be_written_is_taken_back`
#     was written against a read-only directory and had to be rewritten, because
#     root writes into those.
#   * `--privileged` is not passed. Nothing in the default suite needs it; the
#     cgroup tests that do have their own runner.
#   * Doc tests are not run: they need a toolchain, and the container has none.
#     Measured 2026-12-13, the workspace has exactly one — artm-shell's
#     `driver` example — and it is itself `#[ignore]`d, so the figure this
#     script prints matches `scripts/test.sh`'s and its ignored count is one
#     lower.
#
# Usage: scripts/test-in-container.sh [crate...]
#   MEM_CAP_MB    per-container memory cap (default 2048)
#   ARTM_TEST_IMAGE  image to run in (default artm-test:local, built from
#                 ci/test-container/Dockerfile on first use)
#   LOG_DIR       where the per-crate logs go

set -uo pipefail

MEM_CAP_MB="${MEM_CAP_MB:-2048}"
IMAGE="${ARTM_TEST_IMAGE:-artm-test:local}"
TIMEOUT="${TIMEOUT:-600}"

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$repo_root" || exit 2

LOG_DIR="${LOG_DIR:-$(mktemp -d -t artm-container-XXXXXX)}"
mkdir -p "$LOG_DIR"
echo "logs in $LOG_DIR"

if ! command -v docker >/dev/null 2>&1; then
    echo "test-in-container: no docker. scripts/test.sh runs on the host instead," >&2
    echo "  and the cgroup tests stay #[ignore]d there." >&2
    exit 2
fi

if ! docker image inspect "$IMAGE" >/dev/null 2>&1; then
    echo "building $IMAGE"
    docker build -q -t "$IMAGE" ci/test-container >"$LOG_DIR/image.log" 2>&1 || {
        tail -n 20 "$LOG_DIR/image.log" >&2
        exit 2
    }
fi

# Mirrors scripts/test.sh: a feature nobody names is a test nobody compiles.
declare -A CRATE_FLAGS=(
    [artm-shell]="--features tokio"
)

discover_crates() {
    local d
    for d in crates/*/; do
        [ -f "${d}Cargo.toml" ] || continue
        basename "$d"
    done
}

if [ "$#" -gt 0 ]; then
    requested=("$@")
else
    mapfile -t requested < <(discover_crates)
fi

# On a Nix host the test binaries are linked against the store. Mounted
# read-only, and skipped where there is no store to mount.
store_mount=()
[ -d /nix/store ] && store_mount=(-v /nix/store:/nix/store:ro)

failed=() passed=() empty=()

for crate in "${requested[@]}"; do
    log="$LOG_DIR/$crate.log"
    : >"$log"
    # shellcheck disable=SC2206
    flags=(${CRATE_FLAGS[$crate]:-})
    printf 'test: %-16s -> %s\n' "$crate" "$log"

    build_json="$LOG_DIR/$crate.build.json"
    if ! timeout "$TIMEOUT" cargo test -p "$crate" ${flags[@]+"${flags[@]}"} \
        --no-run --color never --message-format=json \
        >"$build_json" 2>>"$log" </dev/null
    then
        echo "  build failed before any test ran" >>"$log"
        tail -n 20 "$log" >&2
        failed+=("$crate")
        continue
    fi

    mapfile -t bins < <(python3 -c '
import json, sys
for line in open(sys.argv[1], encoding="utf-8"):
    try:
        m = json.loads(line)
    except ValueError:
        continue
    if m.get("reason") == "compiler-artifact" and m.get("executable") \
            and m.get("profile", {}).get("test"):
        print(m["executable"])
' "$build_json")

    if [ "${#bins[@]}" -eq 0 ]; then
        empty+=("$crate")
        continue
    fi

    rc=0
    for bin in "${bins[@]}"; do
        echo "running in $IMAGE (capped at ${MEM_CAP_MB}M): $bin" >>"$log"
        # --cgroupns=private: a cgroup path a test resolves cannot name the
        #   host's tree. --memory with the same --memory-swap: the cap artm-term's
        #   bug class needs, and no swap to hide in. The repository is read-only:
        #   a test that writes belongs in a temp directory, which /tmp is for.
        timeout "$TIMEOUT" docker run --rm \
            --memory="${MEM_CAP_MB}m" --memory-swap="${MEM_CAP_MB}m" \
            --cgroupns=private \
            "${store_mount[@]}" \
            -v "$repo_root:$repo_root:ro" \
            -v "$bin:$bin:ro" \
            -v /tmp:/tmp \
            -e HOME=/tmp \
            -w "$repo_root" \
            "$IMAGE" "$bin" --color never \
            >>"$log" 2>&1 </dev/null
        status=$?
        if [ "$status" -ne 0 ]; then
            [ "$status" -eq 137 ] &&
                echo "  KILLED (exit 137) -- hit the ${MEM_CAP_MB}M cap" >>"$log"
            rc=1
        fi
    done

    if [ "$rc" -eq 0 ]; then
        if grep -qE '^test result: ok\. [1-9]' "$log"; then
            passed+=("$crate")
        else
            empty+=("$crate")
        fi
    else
        failed+=("$crate")
        tail -n 20 "$log" >&2
    fi
done

total=$(grep -hoE '^test result: ok\. [0-9]+ passed' "$LOG_DIR"/*.log 2>/dev/null |
    awk '{ n += $4 } END { print n + 0 }')

echo
[ "${#passed[@]}" -gt 0 ] && echo "passed:   ${passed[*]}"
[ "${#empty[@]}" -gt 0 ] && echo "no tests: ${empty[*]}"
[ "${#failed[@]}" -gt 0 ] && echo "FAILED:   ${failed[*]}" >&2
echo "$total tests passed in containers"
[ "${#failed[@]}" -gt 0 ] && exit 1
exit 0
