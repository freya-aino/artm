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
| `tty` | `TtyGuard` — raw mode, restore on drop, panic hook | 8 |
| `input` | `InputDecoder`, `InputEvent`, `MouseEvent`, `encode`, `bracketed_paste` | 21 |
| `compositor` | `Compositor`, `Screen`, `Chrome` — compose and diff | 16 |
| `render` | `RenderOp`, `RenderBackend`, `TermCaps`, `NullBackend` | 3 |
| `ansi` | `AnsiBackend` — ops to bytes | 14 |

62 tests. 53 were observed passing, including all 8 `tty` tests; the run was
killed before the remaining 9 (all in `compositor`) reported. **The suite is
therefore unverified as a whole** — see the warning above.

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

Rendering economy: `identical_styling_emits_one_sgr_sequence`,
`the_whole_frame_is_written_once`,
`truecolor_degrades_to_the_256_color_cube`,
`a_scroll_is_skipped_on_a_terminal_that_lacks_regions`,
`wide_cells_advance_two_columns_and_spacers_emit_nothing`.

Compositing: `an_unchanged_frame_produces_no_ops_at_all`,
`a_one_character_change_produces_a_tiny_patch`,
`short_gaps_between_changes_are_bridged_rather_than_skipped`,
`the_cursor_op_comes_last_so_it_is_not_moved_again`.

## Known gaps

- **No protocol wiring.** `artm-proto` is a declared dependency with no uses;
  nothing applies a `GridDelta` or `Snapshot` from the daemon.
- `render.rs` ships a `smallvec_shim` placeholder (`type SmallVec<T> = Vec<T>`)
  while `smallvec` is already a dependency. This is also the source of the
  standing `unreachable_pub` warning.
- `ansi.rs` has an unused `CellText` import — the other standing warning.
- `unicode-width` and `tracing` are declared and unused.
- The `Cargo.toml` lint comment cites `src/spawn.rs`, which is in artm-pty, not
  here.
