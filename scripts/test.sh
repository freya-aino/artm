#!/usr/bin/env bash
#
# Run artm's tests the only way they are safe to run.
#
# This script exists because AGENT.md's rules 1-11 were prose, and prose has to
# be re-read and re-implemented by hand by every person and every agent who
# wants to run a test. That is a bad place for a safety rule to live: the cost
# of following it is paid every single time, and the cost of forgetting it is a
# dead terminal. So the rules live here, once, in code, and CI, humans and
# agents all call the same thing.
#
# What the rules come to, and why:
#
#   * Per-crate, not workspace-wide. A `cargo test --workspace` that dies
#     part-way tells you nothing about which crate killed it. Per-crate runs
#     isolate the blast radius, and the failure list at the end names crates.
#
#   * Both streams redirected to a file, stdin detached from the terminal.
#     This project's code puts terminals into raw mode and writes escape
#     sequences. The log is the output surface; the terminal is not.
#
#   * Every invocation timeout-bounded. Anything that owns a pty can block
#     forever waiting for input that will never arrive.
#
#   * No `--nocapture`, ever. libtest's capture is the only thing keeping the
#     noisy tests quiet, and it is already leaky (it intercepts the `print!`
#     macros, not a direct `stdout().write_all`).
#
#   * `setsid` for artm-pty, because it forks real children and spawns `sh`.
#     setsid gives the run its own session so a child that reaches for a
#     controlling terminal finds none. This is a precaution and not a
#     guarantee -- see the artm-term note below -- but for a crate that merely
#     forks, it is the right precaution.
#
#   * Non-default features are named per crate, in CRATE_FLAGS below, because a
#     test behind a feature the default build does not enable is a test that
#     never runs and never says so.
#
#   * artm-term runs under a HARD MEMORY CAP, in its own cgroup scope where one
#     is available. It used to be refused outright; the bug behind that refusal
#     was an unbounded allocation, so a memory cap is the containment that
#     actually matches the hazard. See NEEDS_MEMCAP below.
#
#   * REFUSED still exists and is empty. The mechanism is kept because the next
#     crate to earn a refusal should get a loud one, not a quiet skip.
#
# Usage:
#   scripts/test.sh                  # every runnable crate
#   scripts/test.sh artm-core ...    # only the named crates
#   LOG_DIR=/path scripts/test.sh    # where the logs go (default: a temp dir)
#   TIMEOUT=600 scripts/test.sh      # per-crate timeout in seconds
#   MEM_CAP_MB=512 scripts/test.sh   # the cap for capped crates, in MiB
#
# Exit code is 0 only if every crate that ran passed. Attempting to run a
# refused crate is itself a failure, so a caller cannot get a green result by
# asking for the forbidden thing -- and so is a capped crate this machine could
# not contain, so a missing cap cannot quietly become no cap.

set -u -o pipefail

# ---------------------------------------------------------------------------
# Crates this script will not run, and the measured reason why.
# ---------------------------------------------------------------------------
#
# Empty, and deliberately kept. artm-term was the only entry for its whole
# existence; the mechanism below -- a named crate is a loud failure, a default
# run reports a standing exclusion -- is worth having ready for the next crate
# that earns it.
REFUSED=()

# Crates that get their own session. artm-pty forks, and its linux.rs spawns
# `sh` for the WINCH tests. artm-worktree's git_cli.rs integration tests shell
# out to the real `git` binary; those capture their own output and are not known
# to be dangerous, but AGENT.md's rule 9 says anything matching `Command::new`
# gets the full treatment and its own isolated run, and setsid costs nothing.
NEEDS_SETSID=("artm-pty" "artm-worktree")

# ---------------------------------------------------------------------------
# Crates that run under a hard memory cap, and the measured reason why.
# ---------------------------------------------------------------------------
#
# artm-term killed its controlling agent session twice, on 2026-12-10, and was
# refused by this script for it. The cause was found, fixed and CONFIRMED BY
# EXPERIMENT on 2026-12-11, and it was not a terminal bug at all:
#
#   `Compositor::diff` extended a changed span by walking a cursor forward and
#   then subtracting the trailing run of matching cells. When a changed cell was
#   followed by four or more equal ones -- a single edit on an otherwise blank
#   row, the commonest case there is -- the subtraction landed exactly on the
#   span's start, `col` stopped advancing, and the loop pushed two `RenderOp`s
#   per turn forever. Not a hang: UNBOUNDED ALLOCATION, at roughly 370 MB/s.
#
# Why that killed a terminal, and why the heaviest wrapper available did not
# help: `systemd-oomd` is active on the affected machine and there is no swap. A
# `cargo test` launched from a terminal joins THE TERMINAL EMULATOR'S OWN CGROUP
# SCOPE. `setsid` creates a new session; it does not leave the cgroup. The OOM
# killer took the scope, and the scope contained the terminal. Every recorded
# symptom follows from that: no panic reported, a log ending cleanly mid-run with
# no summary, `timeout 300` never firing, and redirecting all three descriptors
# making no difference.
#
# Confirmed both ways, each run in its own scope with swap disabled: the pre-fix
# binary running the one affected test was oom-killed at exit 137 with a 512M
# peak in 1.4s and printed no summary -- the documented signature exactly --
# while the fixed binary ran all 68 tests to a clean pass in 0.01s, both
# single-threaded and in default parallel mode.
#
# THE CAP IS NOT HERE FOR THAT BUG, WHICH IS FIXED. It is here because this
# crate's suite is the one that proved a `timeout` and a redirect do not bound
# the damage a test can do, and because the containment is what makes the NEXT
# bug of this class survivable. A capped run dies in its own scope with a
# diagnosable exit 137; an uncapped one takes the session, and you spend a day
# auditing file descriptors for a bug that never touched one.
#
# Do not remove an entry here on the grounds that the crate's tests pass.
NEEDS_MEMCAP=("artm-term")

# The cap. 2 GiB is about three orders of magnitude more than the real suite
# needs (it peaks in the low tens of MB) and small enough that a runaway dies in
# a second or two rather than filling a developer's RAM first.
MEM_CAP_MB="${MEM_CAP_MB:-2048}"

# How the cap is enforced, decided once:
#
#   systemd  -- `systemd-run --user --scope` with MemoryMax and MemorySwapMax.
#               True cgroup containment, and the only backend that bounds the
#               whole process tree rather than one process.
#   ulimit   -- `ulimit -v`, for CI containers and anywhere without a user
#               systemd manager. Weaker: it caps address space per process, so
#               an allocation failure aborts the process instead of the kernel
#               reclaiming a cgroup. Still bounded, which is the point.
#   none     -- neither works. The crate is then NOT RUN, because running it is
#               precisely the thing this entry exists to prevent.
detect_memcap_backend() {
    if command -v systemd-run >/dev/null 2>&1 &&
        systemd-run --user --scope --quiet -p MemoryMax=64M \
            true >/dev/null 2>&1
    then
        echo systemd
        return
    fi
    if (ulimit -v $((MEM_CAP_MB * 1024))) >/dev/null 2>&1; then
        echo ulimit
        return
    fi
    echo none
}

# Run a command under the cap. Never falls through to an uncapped run: a silent
# downgrade here is how a safety rule becomes decoration.
contain() {
    case "$MEMCAP_BACKEND" in
        systemd)
            systemd-run --user --scope --quiet \
                -p MemoryMax="${MEM_CAP_MB}M" \
                -p MemorySwapMax=0 \
                -p TasksMax=512 \
                -- "$@"
            ;;
        ulimit)
            (ulimit -v $((MEM_CAP_MB * 1024)) && exec "$@")
            ;;
        *)
            echo "contain: no memory-cap backend; refusing to run $*" >&2
            return 2
            ;;
    esac
}

# Build a capped crate's test binaries, then run each one inside the cap.
#
# The build happens OUTSIDE the cap on purpose. rustc and the linker legitimately
# use far more memory than any test should, so capping the compile would either
# fail honest builds or force a cap too loose to contain a runaway. `--no-run`
# compiles and does not execute, which is exactly the seam needed.
run_capped() {
    local crate="$1" log="$2"
    shift 2
    local flags=("$@")
    local build_json="$LOG_DIR/$crate.build.json"

    if ! timeout "$TIMEOUT" cargo test -p "$crate" ${flags[@]+"${flags[@]}"} \
        --no-run --color never --message-format=json \
        >"$build_json" 2>>"$log" </dev/null
    then
        echo "  build failed before any test ran" >>"$log"
        return 1
    fi

    # Every test executable of the package: the lib's unit tests AND each
    # tests/*.rs integration binary. This used to match `target.name == crate`,
    # which is only the lib target, so artm-term's tests/safety.rs -- the source
    # scans that guard the terminal -- was built and never run, while the run
    # reported a pass. `profile.test` is what marks a test harness build, and
    # the package id (either cargo spelling) pins it to this crate.
    local bins=()
    mapfile -t bins < <(python3 -c '
import json, sys
crate = sys.argv[2]
def ours(pkg):
    # New form: "path+file:///.../crates/<crate>#<ver>" or "...#<crate>@<ver>".
    # Old form: "<crate> <ver> (path+file:///...)".
    return (pkg.startswith(crate + " ") or ("/" + crate + "#") in pkg
            or ("#" + crate + "@") in pkg)
for line in open(sys.argv[1], encoding="utf-8"):
    try:
        m = json.loads(line)
    except ValueError:
        continue
    if m.get("reason") == "compiler-artifact" and m.get("executable") \
            and m.get("profile", {}).get("test") \
            and ours(m.get("package_id", "")):
        print(m["executable"])
' "$build_json" "$crate")

    if [ "${#bins[@]}" -eq 0 ]; then
        echo "  no test binaries found in $build_json" >>"$log"
        return 1
    fi

    local bin rc=0
    for bin in "${bins[@]}"; do
        echo "running (capped at ${MEM_CAP_MB}M, backend $MEMCAP_BACKEND): $bin" >>"$log"
        # Captured directly rather than inside an `if ! ...` branch, where `!`
        # would have already rewritten $? to 0.
        contain setsid timeout "$TIMEOUT" "$bin" --color never \
            >>"$log" 2>&1 </dev/null
        local status=$?
        if [ "$status" -ne 0 ]; then
            # 137 is SIGKILL, which from inside a memory-capped scope means the
            # cap did its job. Name it, because the whole point of the cap is
            # that this diagnosis is available at all.
            if [ "$status" -eq 137 ]; then
                echo "  KILLED (exit 137) -- hit the ${MEM_CAP_MB}M cap" >>"$log"
                echo "  $crate: killed at the ${MEM_CAP_MB}M memory cap" >&2
            fi
            rc=1
        fi
    done
    return "$rc"
}

# ---------------------------------------------------------------------------
# Per-crate cargo flags, which in practice means features.
# ---------------------------------------------------------------------------
#
# A plain `cargo test -p <crate>` builds the crate's DEFAULT features, and a test
# behind a non-default feature is therefore not compiled and not run -- and
# libtest says nothing, because from its point of view those tests do not exist.
# That is the same failure mode as a `tests/` directory cargo never looks in: it
# reads like coverage and is not.
#
# It had already happened here. artm-shell gates its async driver behind
# `tokio = ["dep:tokio"]`, with `default = []`, so the eight tests covering the
# driver were invisible to this script and to CI from the moment they landed. The
# crate reported a clean pass with a third of its surface uncompiled.
#
# So features are declared, per crate, here. Explicitly rather than by reaching
# for `--all-features`: that flag is right only while no two features of any
# crate conflict, and it quietly stops being right on the day one pair does,
# which is exactly the kind of latent breakage this table exists to prevent. The
# cost is one line per crate that grows a feature, and an entry here is the
# natural place to say why a feature is or is not tested.
#
# artm-proto is deliberately absent: its only feature, `json`, is on by default,
# so the default build already covers it.
declare -A CRATE_FLAGS=(
    [artm-shell]="--features tokio"
)

TIMEOUT="${TIMEOUT:-300}"
LOG_DIR="${LOG_DIR:-}"
if [ -z "$LOG_DIR" ]; then
    LOG_DIR="$(mktemp -d -t artm-test-XXXXXX)"
fi
mkdir -p "$LOG_DIR"

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$repo_root" || exit 2

is_in() {
    local needle="$1"; shift
    local hay
    for hay in "$@"; do [ "$hay" = "$needle" ] && return 0; done
    return 1
}

# The member list is derived from the directory layout rather than hard-coded,
# because the root manifest says `members = ["crates/*"]` and new crates land
# often. A hard-coded list would silently stop testing a crate the day it
# arrives, which is the worst possible failure for a test runner.
discover_crates() {
    local d
    for d in crates/*/; do
        [ -f "${d}Cargo.toml" ] || continue
        basename "$d"
    done
}

explicit=0
if [ "$#" -gt 0 ]; then
    requested=("$@")
    explicit=1
else
    mapfile -t requested < <(discover_crates)
fi

# Naming a refused crate EXPLICITLY is itself a failure. This is deliberate: if a
# caller -- a person, a CI job, or an agent that skimmed the rules -- asks for
# artm-term by name, the right answer is a non-zero exit and an explanation, not
# a silent skip that looks like a pass.
#
# A default run over every crate is different. There the refusal is a known
# standing exclusion rather than a request being denied, so it is reported at the
# end and does not fail the run; otherwise CI could never be green and the gate
# would stop being read.
refusal_requested=0
for c in "${requested[@]}"; do
    if is_in "$c" ${REFUSED[@]+"${REFUSED[@]}"}; then
        [ "$explicit" -eq 1 ] && refusal_requested=1
        [ "$explicit" -eq 1 ] || continue
        cat >&2 <<EOF
REFUSED: $c

This crate's tests are excluded by the REFUSED array in scripts/test.sh, which
records the measured reason. Read it before routing them back through here.

A named refusal is a non-zero exit on purpose: a caller asking for an excluded
crate should get an explanation, not a silent skip that looks like a pass.
EOF
    fi
done

# Decided once, and only if a capped crate is actually going to run: probing
# costs a transient scope, and most invocations of this script do not need one.
MEMCAP_BACKEND=none
for c in "${requested[@]}"; do
    if is_in "$c" ${NEEDS_MEMCAP[@]+"${NEEDS_MEMCAP[@]}"}; then
        MEMCAP_BACKEND="$(detect_memcap_backend)"
        break
    fi
done

failed=()
passed=()
skipped=()
uncontained=()

for crate in "${requested[@]}"; do
    if is_in "$crate" ${REFUSED[@]+"${REFUSED[@]}"}; then
        continue  # already reported above, and counted via refusal_requested
    fi

    log="$LOG_DIR/$crate.log"
    # Word-split on purpose: CRATE_FLAGS holds whole flag strings, and the
    # entries are literals written in this file, not anything a caller supplies.
    # shellcheck disable=SC2206
    flags=(${CRATE_FLAGS[$crate]:-})
    if [ "${#flags[@]}" -gt 0 ]; then
        printf 'test: %-16s -> %s  (%s)\n' "$crate" "$log" "${flags[*]}"
    else
        printf 'test: %-16s -> %s\n' "$crate" "$log"
    fi

    # The invocation, assembled so that every rule is visible in one place:
    #   setsid (some crates only) -- own session, no controlling terminal
    #   timeout                   -- cannot hang the caller
    #   CRATE_FLAGS               -- features, so no test goes uncompiled
    #   --color never             -- the log is parsed, not admired
    #   >log 2>&1                 -- neither stream reaches the terminal
    #   </dev/null                -- nothing can block on input
    # and notably NO `-- --nocapture`.
    wrapper=()
    if is_in "$crate" "${NEEDS_SETSID[@]}"; then
        wrapper=(setsid)
    fi

    ran=1
    if is_in "$crate" ${NEEDS_MEMCAP[@]+"${NEEDS_MEMCAP[@]}"}; then
        if [ "$MEMCAP_BACKEND" = none ]; then
            # Not a pass and not a failure of the crate: a failure of this
            # machine to offer any containment. Say which, rather than running
            # the thing the cap exists to contain.
            echo "  SKIPPED: no memory-cap backend (need systemd-run --user or ulimit -v)" >&2
            uncontained+=("$crate")
            ran=0
            outcome=1
        else
            run_capped "$crate" "$log" ${flags[@]+"${flags[@]}"}
            outcome=$?
        fi
    else
        "${wrapper[@]}" timeout "$TIMEOUT" \
            cargo test -p "$crate" ${flags[@]+"${flags[@]}"} --color never \
            >"$log" 2>&1 </dev/null
        outcome=$?
    fi

    if [ "$ran" -eq 0 ]; then
        :
    elif [ "$outcome" -eq 0 ]; then
        # A crate with no test targets at all is a pass, but a quiet one, and
        # worth distinguishing: artm-provider, artm-run and artm-sandbox are
        # declared and empty at the time of writing, and a runner that reports
        # them as "passing" overstates what was checked.
        if grep -qE '^test result: ok\. [1-9]' "$log"; then
            passed+=("$crate")
        else
            skipped+=("$crate")
        fi
    else
        status=$outcome
        if [ "$status" -eq 124 ]; then
            echo "  TIMEOUT after ${TIMEOUT}s" >&2
        fi
        failed+=("$crate")
        # Show enough of the log to act on without opening it, but not so much
        # that a noisy failure floods the caller's terminal. The log has the rest.
        tail -n 20 "$log" >&2
    fi
done

echo
echo "logs in $LOG_DIR"
[ "${#passed[@]}" -gt 0 ]  && echo "passed:  ${passed[*]}"
[ "${#skipped[@]}" -gt 0 ] && echo "no tests: ${skipped[*]}"
[ "${#failed[@]}" -gt 0 ]  && echo "FAILED:  ${failed[*]}" >&2
[ "${#uncontained[@]}" -gt 0 ] && echo "NOT RUN (no memory cap available): ${uncontained[*]}" >&2
if [ "${#REFUSED[@]}" -gt 0 ]; then
    echo "refused (standing defect): ${REFUSED[*]}"
fi

if [ "${#failed[@]}" -gt 0 ] ||
    [ "${#uncontained[@]}" -gt 0 ] ||
    [ "$refusal_requested" -eq 1 ]
then
    exit 1
fi
exit 0
