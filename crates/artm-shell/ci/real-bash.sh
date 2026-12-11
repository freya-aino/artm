#!/bin/sh
# Run artm-shell's real-bash suite the only way it may be run.
#
# The seven tests in tests/real_bash.rs fork an interactive bash onto a real
# PTY. That is the riskiest code this crate has and the one thing no amount of
# unit testing covers — the rc file is a promise to another program, and that
# program changes between distributions and major versions — so the tests are
# #[ignore]d by default and run deliberately, through this script.
#
# Four things are not negotiable, and the reason they are in a script rather
# than in a comment is that a comment can be half-followed:
#
#   setsid        a new session, so a test that confuses a terminal cannot
#                 confuse the one that started it;
#   timeout       anything owning a PTY can block forever on input that will
#                 never come;
#   >log 2>&1     the log is the output; the terminal is not a display surface
#                 for this project's processes;
#   </dev/null    nothing reads from the invoking terminal.
#
# And one prohibition: never --nocapture, never --show-output. Capture is what
# keeps a forked shell's bytes out of the terminal, and AGENT.md rule 3 forbids
# passing them anywhere in this repository.
#
# Usage: crates/artm-shell/ci/real-bash.sh [timeout-seconds]
# Exit status is the test run's own, so CI can use it directly.

set -eu

secs="${1:-120}"
log="${ARTM_REAL_BASH_LOG:-${TMPDIR:-/tmp}/artm-shell-real-bash.$$.log}"

status=0
setsid timeout "$secs" cargo test -p artm-shell --test real_bash -- \
    --ignored --color never >"$log" 2>&1 </dev/null || status=$?

# The log, not the terminal, was the test run's output; printing it afterwards
# is safe because it is a file at rest by now, and CI needs to see it.
cat "$log"

if [ "$status" -eq 124 ]; then
    echo "real-bash timed out after ${secs}s (status 124)" >&2
fi
exit "$status"
