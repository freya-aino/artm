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
#   * artm-term is refused outright. Not skipped quietly: refused, loudly, with
#     the reason. See REFUSED below.
#
# Usage:
#   scripts/test.sh                  # every runnable crate
#   scripts/test.sh artm-core ...    # only the named crates
#   LOG_DIR=/path scripts/test.sh    # where the logs go (default: a temp dir)
#   TIMEOUT=600 scripts/test.sh      # per-crate timeout in seconds
#
# Exit code is 0 only if every crate that ran passed. Attempting to run a
# refused crate is itself a failure, so a caller cannot get a green result by
# asking for the forbidden thing.

set -u -o pipefail

# ---------------------------------------------------------------------------
# Crates this script will not run, and the measured reason why.
# ---------------------------------------------------------------------------
#
# artm-term: its test binary has killed its controlling agent session TWICE, on
# 2026-12-10. The second time it was invoked as
#
#     setsid timeout 300 cargo test -p artm-term >log 2>&1 </dev/null
#
# -- its own session, no controlling terminal, all three file descriptors
# redirected away from the tty -- and the session died anyway. The cause is
# therefore NOT output, and is NOT UNDERSTOOD. Both runs died part-way: 53 of 62
# tests reported `ok`, the log ended cleanly mid-run, and no summary was ever
# printed, which is the signature of a process being killed rather than failing.
# The nine tests that never reported are all in `compositor.rs`.
#
# Reaching for a heavier wrapper is not the answer, because the heaviest wrapper
# available did not help. Until someone diagnoses the mechanism, this crate's
# tests are run by a human in a throwaway terminal they are willing to lose, or
# not at all.
#
# A PARTIAL FIX HAS SINCE LANDED, AND THE REFUSAL STILL STANDS. The prime
# suspect was `TtyGuard`'s process-global panic hook, which stashed a raw `i32`
# descriptor in a static that could outlive its descriptor; a later panic then
# wrote escape sequences and called `tcsetattr` on whatever the recycled number
# named, plausibly the real terminal. The registration now holds a
# `Weak<OwnedFd>`, so the hook is inert exactly when its guard is gone.
#
# That is a real bug genuinely fixed, and it is NOT evidence that the killings
# are over, for one specific reason the crate's own SPEC.md states: the hook only
# fires on a panic, and NEITHER killed run ever reported one. So the mechanism
# that was fixed may not be the mechanism that did the killing. Re-enabling on
# the strength of a plausible-but-unexercised explanation would be betting a
# human's session on a hypothesis. The next step is a human running the suite in
# a terminal they are willing to lose and reporting what happens -- not an agent
# quietly deleting a line from this array.
#
# THIS EXCLUSION IS A STANDING DEFECT, NOT A SETTLED ARRANGEMENT. An excluded
# crate is untested code with a comment in front of it. The 62 tests in artm-term
# cover raw mode, input decoding, compositing and the ANSI renderer -- the parts
# of this project most likely to break a user's terminal -- and nothing in CI
# currently looks at them. When the mechanism is understood, this entry comes
# out, and whoever removes it should delete this comment with it rather than
# soften it.
REFUSED=("artm-term")

# Crates that get their own session. artm-pty forks, and its linux.rs spawns
# `sh` for the WINCH tests. artm-worktree's git_cli.rs integration tests shell
# out to the real `git` binary; those capture their own output and are not known
# to be dangerous, but AGENT.md's rule 9 says anything matching `Command::new`
# gets the full treatment and its own isolated run, and setsid costs nothing.
NEEDS_SETSID=("artm-pty" "artm-worktree")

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
    if is_in "$c" "${REFUSED[@]}"; then
        [ "$explicit" -eq 1 ] && refusal_requested=1
        [ "$explicit" -eq 1 ] || continue
        cat >&2 <<EOF
REFUSED: $c

Its test binary has killed its controlling session twice (2026-12-10), including
under \`setsid\` with every file descriptor redirected away from the terminal.
The cause is not output and is not understood, so there is no wrapper this
script can offer that has not already failed.

If you need these tests run, run them yourself in a terminal you are willing to
lose, and paste the result. Do not route them back through this script.

See the REFUSED block in scripts/test.sh and the hard rule in AGENT.md.
EOF
    fi
done

failed=()
passed=()
skipped=()

for crate in "${requested[@]}"; do
    if is_in "$crate" "${REFUSED[@]}"; then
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

    if "${wrapper[@]}" timeout "$TIMEOUT" \
        cargo test -p "$crate" "${flags[@]}" --color never >"$log" 2>&1 </dev/null
    then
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
        status=$?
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
if [ "${#REFUSED[@]}" -gt 0 ]; then
    echo "refused (standing defect): ${REFUSED[*]}"
fi

if [ "${#failed[@]}" -gt 0 ] || [ "$refusal_requested" -eq 1 ]; then
    exit 1
fi
exit 0
