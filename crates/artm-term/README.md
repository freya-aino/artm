# artm-term

Client-side terminal: raw mode, input decoding, compositing and the ANSI
renderer.

**Current state: implemented, but not wired to the wire.** Every piece works and
is tested; what is missing is the connection to the protocol — this crate
declares `artm-proto` and uses nothing from it. The design is in
[SPEC.md](SPEC.md).

> **Do not run this crate's tests from an agent session.** `cargo test -p
> artm-term` has twice killed the controlling session, including under `setsid`
> with stdout, stderr and stdin all redirected away from the terminal. The cause
> is not output and is not yet understood. See [AGENT.md](../../AGENT.md).

## What is here

| Module | Contents | Tests |
|---|---|---|
| `tty` | `TtyGuard`, `RealTerminal` — raw mode, restore on drop, panic hook | 14 |
| `input` | `InputDecoder`, `InputEvent`, `MouseEvent`, `encode`, `bracketed_paste` | 21 |
| `compositor` | `Compositor`, `Screen`, `Chrome` — compose and diff | 16 |
| `render` | `RenderOp`, `RenderBackend`, `TermCaps`, `NullBackend` | 3 |
| `ansi` | `AnsiBackend` — ops to bytes | 14 |

68 tests, measured rather than remembered: `grep -c '#\[test\]'` over `src/`
gives 14 + 21 + 16 + 3 + 14, which is what the table above sums to. The 62 that
appear in `AGENT.md`, `scripts/test.sh` and the CI comments are the count as it
stood *before* Group A's tty rework added six; those are history and are correct
as history, not a disagreement with this table.

Of those 62, 53 were observed passing, including all 8 `tty` tests that existed
then; the run was killed before the remaining 9 (all in `compositor`) reported.
**The suite is therefore unverified as a whole**, and the six tty tests added
since have never been executed at all — see the warning above and
[the audit below](#the-killed-test-runs-what-the-source-says).

## What the tests pin down

Input passthrough, which is the crate's central promise:
`unrecognised_sequences_are_passed_through_rather_than_dropped`,
`invalid_utf8_is_passed_through_rather_than_replaced`,
`escape_sequences_inside_a_paste_are_not_interpreted`,
`a_runaway_sequence_does_not_buffer_forever`,
`a_sequence_split_across_feeds_still_decodes`,
`a_lone_escape_is_emitted_on_timeout`.

Giving the terminal back: `dropping_the_guard_restores_the_terminal`,
`restoring_twice_is_harmless`,
`a_non_terminal_is_refused_with_a_useful_message`,
`the_leave_sequences_undo_what_a_client_turns_on`, and
`the_leave_sequences_are_written_to_the_owned_fd_not_stdout` — a regression test
for a real bug that was writing escape sequences at whatever stdout pointed at.

Not reaching a terminal nobody gave us — the recycled-descriptor fix described
below: `the_panic_hook_does_nothing_once_the_guard_that_registered_the_fd_is_gone`,
`the_panic_hook_restores_the_terminal_while_its_guard_is_alive`,
`a_dropped_guard_leaves_no_registration_behind`,
`dropping_an_older_guard_does_not_discard_a_newer_guards_registration`,
`the_restore_path_names_no_raw_descriptor_and_opens_no_unchecked_block`,
`this_crates_tests_cannot_construct_the_permission_enter_stdin_requires`.

Rendering economy: `identical_styling_emits_one_sgr_sequence`,
`the_whole_frame_is_written_once`,
`truecolor_degrades_to_the_256_color_cube`,
`a_scroll_is_skipped_on_a_terminal_that_lacks_regions`,
`wide_cells_advance_two_columns_and_spacers_emit_nothing`.

Compositing: `an_unchanged_frame_produces_no_ops_at_all`,
`a_one_character_change_produces_a_tiny_patch`,
`short_gaps_between_changes_are_bridged_rather_than_skipped`,
`the_cursor_op_comes_last_so_it_is_not_moved_again`.

## The killed test runs: what the source says

This section is a **static** audit. Nothing in it was confirmed by running the
suite, because running the suite is the thing under suspicion.

### What was wrong, and what changed

Three things in `tty.rs` could reach a terminal nobody handed this crate. Two of
them are now closed structurally rather than guarded against:

1. **The panic hook stored a raw descriptor number.** `SAVED` held an `i32`, and
   the hook borrowed it back with `BorrowedFd::borrow_raw`. A descriptor number
   is not an identity: once the registering `TtyGuard` closed it, the kernel
   handed the same number to the next `open`. In a test binary — many threads,
   pty fixtures opened and dropped constantly — a panic from *any* test could
   therefore make the hook write the leave sequences and call `tcsetattr` on
   whatever that number had become. Under a plain `cargo test`, with the real
   terminal's descriptors in the same table, that includes the real terminal.

   `SAVED` now holds a `Weak<OwnedFd>`; the only strong reference lives in the
   guard. The upgrade inside the hook succeeds **if and only if** the guard is
   still alive, and while the upgrade is held the descriptor cannot be closed
   underneath it. A dropped guard is observably dead and the hook does nothing —
   there is no window, and no descriptor number is ever named. The registration
   also carries a generation number, so an older guard's `Drop` clears only its
   own entry and never disarms a newer guard's restore. `unsafe` is gone from the
   module entirely, which is also what fixed the `undocumented_unsafe_blocks`
   error (the old comment read `SAFETY-free:`, which the lint does not accept).

   `restore_saved_terminal` is a free function rather than the hook's body
   inline, so it can be driven from a test. Testing it through an actual panic
   would mean a test whose failure mode is corrupting the terminal it runs in.

2. **`enter_stdin` called `tcsetattr` on fd 0.** Any path reaching it outside a
   pty fixture leaves the session in raw mode: no echo, no newline translation,
   no visible cursor. It now takes a `&RealTerminal` witness whose only
   constructor, `RealTerminal::claim_from_main`, is `#[cfg(not(test))]` — so this
   crate's own tests cannot name a value of that type, and the call is
   unreachable from them at compile time. It also checks the claim instead of
   trusting it: stdin must be a terminal *and* must be the same device as
   `/dev/tty`, so a redirected stdin or somebody else's pty is refused with
   `Error::Unsupported` rather than put into raw mode.

3. **The tests raced on the global slot.** `SAVED` is one slot for the whole
   process and libtest runs tests in parallel; two guards entering raw mode at
   once already interleaved. That was invisible while no test inspected the slot.
   The tty tests now serialise on a module-local `TEST_GLOBALS` mutex.

No `std::io::stdout()` or `stdin()` write exists anywhere in `src/`; the only
`tcsetattr`, `isatty` and descriptor-level writes in the crate are in `tty.rs`,
and after this change all of them go through a descriptor the caller owns.
`artm_pty::open_pty`, which the tty fixtures use, opens its pair with `O_NOCTTY`
and does not fork, so it cannot acquire or disturb a controlling terminal.

### The nine compositor tests

`an_unchanged_frame_produces_no_ops_at_all`,
`a_one_character_change_produces_a_tiny_patch`,
`explicit_invalidation_forces_a_repaint`,
`long_gaps_are_skipped_with_a_cursor_move`, `resizing_forces_a_repaint`,
`short_gaps_between_changes_are_bridged_rather_than_skipped`,
`synchronized_output_wraps_the_op_list`,
`the_cursor_op_comes_last_so_it_is_not_moved_again`,
`the_first_frame_is_a_full_repaint`.

Read in full, **none of them can reach a file descriptor at all.** Every one is
pure in-memory arithmetic: they construct a `Compositor`, feed bytes to an
`artm_grid::Grid`, call `compose`, `diff`, `resize`, `invalidate` or `set_cursor`,
and assert on the returned `Vec<RenderOp>`. They never construct a `TtyGuard`,
never open a pty, never spawn a process, never touch `stdout`, and the whole
`compositor` module imports nothing that performs I/O. They cannot have written
to the terminal themselves.

They can still *trigger* the old bug rather than contain it: a failing assertion
in any of them is a panic, and a panic is what armed the old hook. So the nine
are better read as the tests that had not yet reported when the process died
than as the tests that killed it — libtest prints each result as it completes,
and these are simply the ones still outstanding.

### Does the fix explain the kills?

**Partly, and not conclusively.** Say so plainly rather than closing the file.

The recycled-descriptor hook is a mechanism that fits several of the observed
facts: it is indifferent to where stdout and stderr point, which is why `setsid`
with all three descriptors redirected did not help; it acts on the *real*
terminal's descriptor table because the test binary inherits it; and
`tcsetattr(TCSAFLUSH)` plus a burst of escape sequences on an unrelated
descriptor is the kind of thing that can wedge or tear down a session rather than
merely print noise. It is also the only code in this crate that was capable of
touching a descriptor it had not been given.

What does not fit: the hook only runs on a **panic**, and neither killed run
reported a failing test before it stopped. Either a panic occurred and the
process died before libtest could report it, or the kills have a second cause
this change does not address — for instance something in `tcsetattr` against a
descriptor shared with the session, or the agent harness reacting to the
terminal's state rather than the process dying on its own.

Evidence that would settle it, in order of cheapness:

- Run the suite once in a throwaway terminal with `RUST_BACKTRACE=1` and
  `--test-threads=1`, and keep the full log. A panic that the old hook could
  have acted on will be visible; a clean 68/68 with no panic says the hook was
  never the trigger.
- Run it under `strace -f -e trace=ioctl,openat,close,write -o trace.log`. The
  old bug is a `TCSETSF`/`write` on a descriptor that was never opened by the
  test fixtures; the new code should show no `ioctl` on any descriptor outside a
  pty pair the run itself opened.
- Compare against `git show HEAD~1 -- crates/artm-term/src/tty.rs` reverted in a
  scratch worktree. If the old file kills the session and the new one does not,
  under the same terminal, that is the confirmation.

### Status: still unverified

**This crate's test suite has not been run.** Every change here was validated by
`cargo check -p artm-term --all-targets`, `cargo check --workspace
--all-targets` and `cargo clippy -p artm-term --all-targets`, all of which are
clean; none of them execute a test. The six new tty tests in particular have
never been executed.

A human should run `cargo test -p artm-term` **once, in a throwaway terminal they
are willing to lose**, capture the log, and record the result here. Until then
the hard rule in [AGENT.md](../../AGENT.md) stands unchanged.

## Known gaps

- **No protocol wiring.** `artm-proto` is a declared dependency with no uses;
  nothing applies a `GridDelta` or `Snapshot` from the daemon.
- `render.rs` ships a `smallvec_shim` placeholder (`type SmallVec<T> = Vec<T>`)
  while `smallvec` is already a dependency.
- `unicode-width` and `tracing` are declared and unused.
- `unsafe_code` is **no longer relaxed here**: `6502acb` set it back to the
  workspace-wide `forbid` once Group A removed the crate's last `unsafe`, and
  `[lints.rust]` in `Cargo.toml` now re-states `forbid` with the argument for
  why the relaxation is not needed. Earlier copies of this section claimed the
  crate still allowed `unsafe` and that the lint comment cited artm-pty's
  `src/spawn.rs`; neither is true at this commit, and
  `scripts/check-unsafe.sh` is the gate that would notice if it stopped being
  true — it expects exactly one crate relaxing the lint (artm-pty) and exactly
  one file containing an `unsafe` construct (`crates/artm-pty/src/spawn.rs`).
  Note that the gate counts a locally re-stated `forbid` as *not* a relaxation,
  which is precisely the case this crate is.
