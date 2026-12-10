# AGENT.md

Instructions for AI coding agents working in this repository.

## The terminal is the thing under test — treat it as hostile

artm is a terminal multiplexer. Its code puts terminals into raw mode, writes
escape sequences, forks children with `pre_exec`, and spawns shells. Several of
those paths reach the **real** terminal rather than a test fixture, so running
the test suite or a binary naively will corrupt or kill the agent session that
started it.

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
tool an agent has here.

The nine tests that never reported, all in `compositor.rs`, are the place to
start looking: `an_unchanged_frame_produces_no_ops_at_all`,
`a_one_character_change_produces_a_tiny_patch`,
`explicit_invalidation_forces_a_repaint`,
`long_gaps_are_skipped_with_a_cursor_move`, `resizing_forces_a_repaint`,
`short_gaps_between_changes_are_bridged_rather_than_skipped`,
`synchronized_output_wraps_the_op_list`,
`the_cursor_op_comes_last_so_it_is_not_moved_again`,
`the_first_frame_is_a_full_repaint`.

Known hazards in this tree:

- `TtyGuard` installs a process-global panic hook that stores a **raw** `i32` fd
  in the `SAVED` static. Tests create guards over PTY fixtures that are then
  closed, so `SAVED` can outlive its fd and the number gets recycled. A later
  panic makes the hook write escape sequences and call `tcsetattr` on whatever
  that fd number now refers to — under a plain `cargo test` with stderr on the
  terminal, plausibly the terminal itself. This is an open bug, not a quirk.
- `TtyGuard` used to write its leave-sequences to `std::io::stdout()` instead of
  the fd it owns (libtest's capture only intercepts the `print!` macros, not a
  direct `stdout().write_all`, so they reached the real terminal). Fixed: it now
  writes through `write_all_fd` to the guard's own fd, covered by
  `the_leave_sequences_are_written_to_the_owned_fd_not_stdout`. Do not
  reintroduce a `stdout()` write in this crate.
- `TtyGuard::enter_stdin()` calls `tcsetattr` on fd 0. If any code path reaches
  it outside a pty fixture, the session's terminal is left in raw mode: no echo,
  no newline translation, no visible cursor.
- `artm-pty` forks, and `linux.rs` spawns `sh` for its WINCH tests.
- `artm` / `artmd` are meant to own a tty and run until signalled.

## Rules for running anything

1. **Always redirect both streams to a file and detach stdin.** Never let the
   project's bytes reach the session's terminal:

   ```sh
   timeout 600 cargo test --workspace >/tmp/artm-test.log 2>&1 </dev/null
   ```

   Then read the log with `tail` / `grep`. The log is the output; the terminal
   is not a display surface for this project's processes.

2. **Always use `timeout`.** Anything that owns a pty can block forever waiting
   for input that will never come.

3. **Never pass `-- --nocapture` or `--show-output`** in this repo. Capture is
   the only thing keeping the noisy tests quiet, and it is already leaky.

4. **Run per-crate before running the workspace.** This isolates a breakage to
   one crate instead of losing the whole run:

   ```sh
   for p in artm-core artm-config artm-grid artm-proto artm-session artm-agent; do
     timeout 300 cargo test -p "$p" >>/tmp/artm-test.log 2>&1 </dev/null || echo "FAIL $p"
   done
   ```

   `artm-pty` is safe this way (23 tests, passes under `setsid` + redirect).
   `artm-term` is not to be run at all — see the hard rule above.

5. **Never run `artm attach`, `artmd`, or any binary that takes over a tty in
   the session shell.** If a manual run is genuinely needed, give it its own
   session and its own pty and keep it off the controlling terminal:

   ```sh
   setsid timeout 30 ./target/debug/artmd --foreground >/tmp/artmd.log 2>&1 </dev/null
   ```

   Prefer a unit or integration test over a manual run; prefer `MockSupervisor`
   over a real PTY.

6. **Do not use `ls` in this repository.** The user's shell aliases it to
   `eza --icons --group-directories-first`, which consults git status; with no
   `.gitignore` and a 2.1 GB untracked `target/`, it walks the whole build tree
   and never returns. Use `find . -maxdepth 1 -mindepth 1 -printf '%y %p\n'`
   instead. (`find -type f` alone hides empty directories, and several of this
   project's unfinished parts *are* empty directories — use `-type d -empty`
   when surveying.)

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

## If the terminal does break

Recovery, in order:

```sh
stty sane
printf '\033[?1049l\033[?25h\033[?1000l\033[?1002l\033[?1003l\033[?1006l\033[?2004l\033[0m'
```

Then report what command caused it before retrying anything.

## Fixing the cause, not just guarding it

A test or guard that writes to the real terminal is a bug in this project, not
an environment quirk. When you hit one, prefer fixing it — write to the owned
fd, inject the output sink, gate the panic hook behind a flag — over adding
another layer of redirect.
