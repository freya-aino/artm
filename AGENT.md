# AGENT.md

Instructions for AI coding agents working in this repository.

## The terminal is the thing under test — treat it as hostile

artm is a terminal multiplexer, and it is now also the harness that runs an
agent's commands. Its code puts terminals into raw mode, writes escape
sequences, forks children with `pre_exec`, forks interactive shells onto PTYs,
and launches sandboxed processes. Several of those paths reach the **real**
terminal rather than a test fixture, so running the test suite or a binary
naively will corrupt or kill the agent session that started it.

## Do not run `artm-term`'s tests from an agent session

**Hard rule, no exceptions.** `cargo test -p artm-term` (and therefore
`cargo test --workspace`) has killed the controlling agent session twice, on
2026-12-10. The second time it was run as

```sh
setsid timeout 300 cargo test -p artm-term >log 2>&1 </dev/null
```

— its own session, no controlling terminal, all three fds redirected away from
the tty — and the session died anyway. **The cause is therefore not output, and
is not currently understood.** Both runs died part-way: 53 of 62 tests reported
`ok`, the log ended cleanly mid-run, and the process never printed a summary,
which is the signature of the process being killed rather than failing.

Until someone diagnoses this, an agent must not run that test binary by any
means. Ask the human to run it in a throwaway terminal they are willing to lose,
and to paste the result. Static reading of the module is fine and is the only
tool an agent has here. `scripts/test.sh` refuses the crate outright, and
refuses it *loudly* — naming `artm-term` makes the script exit 1 with the full
explanation, so a caller cannot get a green result by asking for the forbidden
thing, while a default all-crates run reports it as a standing exclusion without
failing.

### What has been fixed since, and why the rule has not changed

The prime suspect this file used to name has been found and fixed. It is worth
knowing exactly what that does and does not buy, because the temptation to treat
a plausible explanation as a confirmed one is the whole risk here.

**Fixed** (commits `bee85cf` and `6502acb`). `TtyGuard`'s panic hook used to
store a **raw** `i32` fd in a process-global `SAVED` static and borrow it back
when a panic arrived. A descriptor number is not an identity: once the
registering guard closed it, the kernel handed that number to the next `open`,
and the hook would then write nine escape sequences and call `tcsetattr` on
whatever had inherited it — plausibly, under a plain `cargo test`, the real
terminal. `SAVED` now holds a `Weak<OwnedFd>` whose only strong reference lives
in the guard, so the upgrade inside the hook succeeds **if and only if** the
guard is still alive, and the hook is inert once the guard is dropped. No
descriptor number is named anywhere in the module. Each registration carries a
generation number, so an older guard's `Drop` clears its own entry rather than
disarming a newer guard's restore. `enter_stdin` now takes a `RealTerminal`
witness whose only constructor is `#[cfg(not(test))]`, so this crate's tests
cannot name a value of that type and the call is unreachable from them **at
compile time**; it also verifies the claim, refusing unless stdin is a terminal
*and* the same device as `/dev/tty`. That removed the crate's last `unsafe`
block, and the crate-level `unsafe_code = "allow"` was taken back in the next
commit.

**Not confirmed as the cause.** The hook only ran on a **panic**, and *neither
killed run reported a failing test before it stopped*. Either a panic occurred
and the process died before libtest could report it, or the kills have a second
cause this change does not address. `crates/artm-term/README.md` says so
explicitly and is the authority; read
[its audit](crates/artm-term/README.md#does-the-fix-explain-the-kills) before
reasoning about this.

**Also established, and it narrows the search.** The nine tests that never
reported, all in `compositor.rs` — `an_unchanged_frame_produces_no_ops_at_all`,
`a_one_character_change_produces_a_tiny_patch`,
`explicit_invalidation_forces_a_repaint`,
`long_gaps_are_skipped_with_a_cursor_move`, `resizing_forces_a_repaint`,
`short_gaps_between_changes_are_bridged_rather_than_skipped`,
`synchronized_output_wraps_the_op_list`,
`the_cursor_op_comes_last_so_it_is_not_moved_again`,
`the_first_frame_is_a_full_repaint` — were read in full and **none of them can
reach a file descriptor at all.** Every one is pure in-memory arithmetic over a
`Compositor` and a `Grid`; they never construct a `TtyGuard`, open a pty, spawn
a process or touch `stdout`, and the module imports nothing that performs I/O.
They are therefore better understood as **the tests still outstanding when the
process died** than as the tests that killed it — libtest prints each result as
it completes. They can still *trigger* the old hook, because a failing assertion
is a panic and a panic is what armed it.

**Three pieces of evidence would settle it**, in order of cheapness:

1. Run the suite once in a throwaway terminal with `RUST_BACKTRACE=1` and
   `--test-threads=1`, keeping the full log. A panic the old hook could have
   acted on will be visible; a clean run with no panic says the hook was never
   the trigger.
2. Run it under `strace -f -e trace=ioctl,openat,close,write -o trace.log`. The
   old bug is a `TCSETSF`/`write` on a descriptor the fixtures never opened; the
   new code should show no `ioctl` on any descriptor outside a pty pair the run
   itself opened.
3. Revert `crates/artm-term/src/tty.rs` to its pre-`bee85cf` state in a scratch
   worktree and compare, in the same terminal. If the old file kills the session
   and the new one does not, that is the confirmation.

Until one of those exists, the hard rule above stands unchanged.

## Known hazards in this tree

Ordered by how badly they end.

- **`artm-term`'s test binary.** See the hard rule above. It is the only thing in
  this repository an agent may not run at all.
- **`crates/artm-shell/tests/real_bash.rs` forks an interactive bash onto a real
  PTY.** Its 8 tests are `#[ignore]`d, which is the right default and not a
  suggestion. There is exactly one supported way to run them:
  `crates/artm-shell/ci/real-bash.sh [timeout-seconds]`, which wraps the run in
  `setsid timeout … >log 2>&1 </dev/null` and prints the log afterwards. Do not
  invoke the test binary by hand. The module's own doc comment suggests
  `-- --ignored --nocapture`; the `--nocapture` half is **forbidden** here (rule
  3), and `crates/artm-shell/tests/safety.rs` fails the build if any file in that
  crate suggests it again.
- **`crates/artm-sandbox/tests/real_bwrap.rs` launches real sandboxed
  processes** through `bwrap`. Its 9 tests are `#[ignore]`d. All stdio is captured
  by `SandboxBackend::run`, so nothing attaches to the session's terminal, but
  they still fork: run them as
  `setsid timeout 120 cargo test -p artm-sandbox --test real_bwrap -- --ignored
  >/tmp/artm-bwrap.log 2>&1 </dev/null`.
- **`crates/artm-worktree/tests/git_cli.rs` spawns `git`** and creates and
  removes scratch directories under the temp dir. Harmless to the terminal, but
  it is real I/O against real repositories, so `scripts/test.sh` runs the crate
  under `setsid` alongside `artm-pty`.
- **`artm-pty` forks**, and `linux.rs` spawns `sh` for its WINCH tests.
- **`artm` / `artmd`** are meant to own a tty and run until signalled. Neither
  does anything yet (`fn main() {}`), which is the only reason running them is
  currently harmless.
- **`TtyGuard::enter_stdin()` used to call `tcsetattr` on fd 0** and leave the
  session in raw mode. It is now unreachable from that crate's tests at compile
  time (see above), so this is a historical hazard rather than a live one — but
  do not reintroduce a path that configures a terminal nobody handed the code.
- **`TtyGuard` used to write its leave-sequences to `std::io::stdout()`** instead
  of the fd it owns; libtest's capture intercepts the `print!` macros but not a
  direct `stdout().write_all`, so they reached the real terminal. Fixed, and
  covered by `the_leave_sequences_are_written_to_the_owned_fd_not_stdout`. **Do
  not reintroduce a `stdout()` write in any crate that owns a terminal fd.**

## Rules for running anything

**These rules are implemented in [`scripts/test.sh`](scripts/test.sh) — call it
instead of re-deriving them.** `scripts/test.sh [crate...]` runs each crate's
tests per-crate, redirected, with stdin detached, timeout-bounded, without
`--nocapture`, under `setsid` where a crate forks real children, and refuses
`artm-term` outright. CI calls the same script, so a green local run and a green
CI run mean the same thing. Reach for a bare `cargo test` only when you are
changing the script itself. The rules below are the reasoning behind it, and
remain normative where the script is silent.

The script runs under `setsid` for both **`artm-pty`** (it forks real children
and spawns `sh` for the WINCH tests) and **`artm-worktree`** (its `git_cli.rs`
shells out to real `git`). It writes a log per crate into `$LOG_DIR` — a fresh
`mktemp -d` unless you set it — and prints the path, so a run that dies leaves
its evidence behind.

1. **Always redirect both streams to a file and detach stdin.** Never let the
   project's bytes reach the session's terminal:

   ```sh
   timeout 600 cargo test -p some-crate >/tmp/artm-test.log 2>&1 </dev/null
   ```

   Then read the log with `tail` / `grep`. The log is the output; the terminal
   is not a display surface for this project's processes.

2. **Always use `timeout`.** Anything that owns a pty can block forever waiting
   for input that will never come.

3. **Never pass `-- --nocapture` or `--show-output`** in this repo. Capture is
   the only thing keeping the noisy tests quiet, and it is already leaky.

4. **Run per-crate before running the workspace.** This isolates a breakage to
   one crate instead of losing the whole run. `scripts/test.sh` does this by
   construction; the equivalent by hand is:

   ```sh
   for p in artm-core artm-config artm-grid artm-proto artm-session \
            artm-worktree artm-shell artm-sandbox artm-tests; do
     timeout 300 cargo test -p "$p" >>/tmp/artm-test.log 2>&1 </dev/null \
       || echo "FAIL $p"
   done
   ```

   `artm-pty` and `artm-worktree` are safe this way under `setsid` + redirect.
   `artm`, `artmd`, `artm-provider` and `artm-run` have no tests at all.
   `artm-term` is not to be run at all — see the hard rule above.

   `artm-shell` declares 8 further tests behind `--features tokio` which a
   default run does not build; they use a pipe-backed supervisor and fork
   nothing.

5. **Never run `artm attach`, `artmd`, or any binary that takes over a tty in
   the session shell.** If a manual run is genuinely needed, give it its own
   session and its own pty and keep it off the controlling terminal:

   ```sh
   setsid timeout 30 ./target/debug/artmd --foreground >/tmp/artmd.log 2>&1 </dev/null
   ```

   Prefer a unit or integration test over a manual run; prefer `MockSupervisor`
   over a real PTY.

6. **Do not use `ls` in this repository.** The user's shell aliases it to
   `eza --icons --group-directories-first`, which consults git status and walks a
   multi-gigabyte `target/`, and never returns. Use
   `find . -maxdepth 1 -mindepth 1 -printf '%y %p\n'` instead. (`find -type f`
   alone hides empty directories, and several of this project's unfinished parts
   *are* empty directories — use `-type d -empty` when surveying.)

7. **Never `pkill -f <pattern>` where the pattern could appear in your own
   command line.** `pkill -f` matches the agent's own shell process and kills
   the call. Target a PID.

8. **Never run interactive or pager-spawning commands.** Use `git --no-pager`,
   `cargo ... --color never` when parsing, and `| cat` where a pager may appear.

9. **Before running a test you have not read, grep it.** Anything matching
   `stdout()`, `stdin()`, `enter_stdin`, `isatty`, `tcsetattr`, `set_panic_hook`
   or `Command::new` outside a pty fixture gets the full redirect treatment and
   its own isolated run.

10. **Background runs are not an exception.** A backgrounded command still shares
   the terminal; redirect it exactly the same way.

11. **`setsid` is a precaution, not a guarantee.** It did not save the session
   from `artm-term`'s tests. Treat a command that has once killed a session as
   unrunnable until the mechanism is understood, rather than reaching for a
   heavier wrapper.

12. **Use a private `CARGO_TARGET_DIR` when several agents share this
   repository.** A shared target directory has been observed serving another
   branch's test binary as fresh, which inflates a test count and sends you
   chasing errors that are not in your tree. If a figure looks wrong, re-measure
   into a target directory nobody else is writing.

## If the terminal does break

Recovery, in order:

```sh
stty sane
printf '\033[?1049l\033[?25h\033[?1000l\033[?1002l\033[?1003l\033[?1006l\033[?2004l\033[0m'
```

Then report what command caused it before retrying anything. If the run was
started through `scripts/test.sh`, the per-crate logs in `$LOG_DIR` survive the
session — the script prints the path before it runs anything, precisely so that
a killed run still leaves a record of how far it got.

## Fixing the cause, not just guarding it

A test or guard that writes to the real terminal is a bug in this project, not
an environment quirk. When you hit one, prefer fixing it — write to the owned
fd, inject the output sink, make the dangerous constructor unnameable from tests
— over adding another layer of redirect. The `Weak<OwnedFd>` fix in `artm-term`
and the `RealTerminal` witness are both examples of what that looks like: the
hazard is removed structurally rather than defended against, and
`crates/artm-shell/tests/safety.rs` is an example of the next best thing, a test
that fails the build when the hazard is reintroduced.
