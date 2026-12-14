# artm-term

Client-side terminal: raw mode, input decoding, compositing and the ANSI
renderer.

**Current state: implemented, but not wired to the wire.** Every piece works and
is tested; what is missing is the connection to the protocol — this crate
declares `artm-proto` and uses nothing from it. The design is in
[SPEC.md](SPEC.md).

> **The cause of the killed sessions was found, fixed and confirmed on
> 2026-12-11: an infinite loop in `Compositor::diff` that allocated two render
> ops per turn until `systemd-oomd` killed the cgroup — which, for a test
> launched from a terminal, is the terminal's own scope.** `setsid` never helped
> because it changes the session and not the cgroup. The suite passed 68/68 when
> the fix landed, and 90/90 now.
> `./scripts/test.sh` now runs this crate under a hard memory cap; see
> [Running this crate's tests](#running-this-crates-tests) and
> [AGENT.md](../../AGENT.md).

## What is here

| Module | Contents | Tests |
|---|---|---|
| `tty` | `TtyGuard`, `RealTerminal` — raw mode, restore on drop, panic hook | 16 |
| `input` | `InputDecoder`, `InputEvent`, `MouseEvent`, `Wheel`, `encode`, `bracketed_paste` | 30 |
| `compositor` | `Compositor`, `Screen`, `Chrome`, `Frame`, `Weight`, `Restyle` — compose, frame, patch, restyle, encode and commit | 31 |
| `clipboard` | `osc52`, `base64`, `Copied` — the clipboard, and what artm can honestly claim about it | 7 |
| `render` | `RenderOp`, `RenderBackend`, `TermCaps`, `NullBackend` | 3 |
| `ansi` | `AnsiBackend` — ops to bytes, the input-reporting modes, the clipboard | 21 |
| `appearance` | `Appearance`, `AppearanceProbe` — asking the terminal whether it is light or dark, and the luminance fallback when it will not say | 10 |
| `render_prof` | Opt-in diff counters: scanned cells, changed cells, changed runs, bytes emitted | 4 |

**122 tests, all passing** on 2026-12-12 through `./scripts/test.sh artm-term`,
which runs the suite under the memory cap. Sixteen of those are new, and they
cover the three things copy-on-select needed from this crate and did not have:

- **A frame a caller can write into and restyle.** `Compositor::patch` and
  `Compositor::restyle`, applied between `compose` and `diff`. This was the
  seam `crates/artm/README.md` named: there was no writable screen here, so a
  client with content or a highlight of its own had `Chrome::overlays` at
  column zero or an emulator per region. The highlight is a `Restyle` rather
  than a cell write because it has to keep the glyphs *and* the pane's own
  colours; see [SPEC.md](SPEC.md#a-composed-frame-is-writable-and-restylable-by-rect).
- **A clipboard, by OSC 52,** with a base64 encoder checked against the vectors
  in RFC 4648 (a dependency would have gone against the workspace's ceiling for
  twenty lines of code). Nothing replies to an OSC 52, so `Copied` makes a
  caller say what artm *sent*; text over the limit is refused rather than
  truncated, because half a command on the clipboard looks like a whole one.
- **A mouse report that can tell a drag from a press.** `MouseEvent` masked the
  button to two bits and so dropped the motion bit and the wheel bit; a drag
  looked like a press and a wheel notch looked like a left click. `motion`,
  `wheel` and the modifier bits are decoded now, with `is_press`, `is_drag` and
  `is_release` over them.

The five tests before those pin a behaviour that was wrong rather than missing,
and are the other half of the same story: `enter_sequences` used
to turn on drag tracking at attach whatever anybody wanted, and the client then
discarded every drag. A terminal whose drags go to an application stops making
its own selection, so the user lost select-and-copy and no program gained a
mouse. Tracking now moves through `RenderBackend::set_input_modes`, which the
client calls every frame with what the pane's child has asked for — the modes
were already on the wire in `Snapshot.modes` and `GridOp::Modes` and nothing
read them — and the backend writes only the difference. `mode_sequences` turns
SGR on before tracking and off after it, because a report in the old encoding
arriving while the new one is expected decodes to the wrong cell.
The 68th full run was this crate's first ever; the audit of what used to stop it
is [below](#the-killed-test-runs-what-the-source-says). The 69th test came from
the client: `diff` swaps the front and back buffers, so `back_buffer()` after a
`diff` is the frame *before* last, and the client read it as though it were the
one just drawn. `front_buffer()` now exists for that caller and the swap is
pinned by a test.

## Outlined panes, and the connectivity map that draws them

`Chrome::borders` was declared with the compositor and never used: it took
`(Rect, bool)`, drew a box with four corners, and no caller ever passed it a
rect. It now takes a `Frame` — a rect, a `Weight`, and an optional title — and
the client's pane boundaries come through it
([ADR-0042](../../SPEC.md#adr-0042--the-screen-is-framed-and-the-frame-is-the-boundary)).

What changed about the drawing is that there is no longer a glyph per case.
Each frame records which way its line continues out of each of its own border
cells, the records from every frame are OR-ed together, and the glyph is chosen
from the four booleans at the end. Two consequences, neither of them written
anywhere as a rule:

- **Adjacent frames share a column.** The sidebar's right-hand edge *is* the
  view's left-hand edge, and the cells where that divider meets the top and
  bottom edges collect arms from both frames, so they come out as tees.
- **Three panes meeting a divider need no special case.** `up | down | right` is
  what `├` means. The table is read, not consulted.

The weight is the caller's word, not a `focused` flag: this crate is told how
heavy to draw and never what focus means. Heavy is U+2501's set in bright 4,
light is U+2500's in dim 8, and a junction between the two is heavy, because the
alternative is a focused frame with a light notch in it. The one-armed stubs at
U+2574 are in the table too — a real case, not a defensive one, for a frame
drawn against the screen's own edge.

```text
┌ agents ──────────┳ view ━━━━━━━━━━━━━━━━━━┓
│ ▸ work ◀         ┃ $ cargo test -p artm   ┃
│   ▫ pane 0       ┃                        ┃
└──────────────────┻━━━━━━━━━━━━━━━━━━━━━━━━┛
```

A title rides the top edge, padded as `" {} "`, clipped to `width - 4` before
anything is drawn and dropped entirely below five columns; a rect too small to
be framed is drawn without one and keeps all of itself as content.

Two things came with it that are not about frames at all. **A resize no longer
clears the screen** — it repaints every cell, which it was already going to do,
and the erase it used to emit first was one frame of blank screen on a terminal
being dragged by its corner. **`encode` is split from `commit`**, so a write
that fails leaves the compositor still believing the previous frame is on the
screen; a frame adopted and then not written is a screen permanently missing
exactly those cells.

## artm now asks which kind of terminal it is in

artm says in three SPECs that a distinction a reader must not miss has to be a
glyph rather than a colour, *because a user in a light terminal cannot see the
colour*. It had never once asked which kind of terminal it was in, so the rule
had an assumption under it. `appearance.rs` asks: `CSI ? 996 n` outright,
`CSI ? 2031 h` to be told when it changes, and `OSC 11 ; ?` for the background
colour as a fallback, since far more terminals answer that than answer the
first.

Three things about it are decisions rather than transcription.

**A terminal that answers nothing is `Unknown`.** Not `Dark`. Guessing dark is
how a user in a light terminal gets an interface they cannot read, and when the
guess is wrong it is invisible — it looks exactly like a terminal that answered.
`Appearance::default()` is `Unknown` too, so a struct literal cannot put the
guess back.

**The replies go through the input decoder**, because a terminal's answer
arrives on the same file descriptor as the user's typing and interleaved with
it. A second reader for one sequence would have to take bytes out of the stream
the decoder is already reading. That meant the decoder finally gained an `OSC`
state, which it had never had: an `OSC` used to decode as `Alt+]` followed by
its own text, arriving as keystrokes.

**The threshold is derived, not chosen.** `relative_luminance` is the one copy
of that arithmetic in this workspace, and the point at which it flips is where
black text and white text are equally readable — `√0.0525 − 0.05 ≈ 0.1791` out
of WCAG's own contrast formula — rather than the midpoint of a scale. That is
the question a caller is actually asking.

The `2031` subscription is one entry on the terminal's mode stack and it is
given back: `enter_sequences` sets it, and it is the *first* of `TtyGuard`'s
leave sequences, because it is the one mode there that makes the terminal keep
sending. A multiplexer that exited without undoing it leaves the shell
underneath reading `CSI ? 997 ; n` as keystrokes every time the user changes
their theme.

The replies are consumed at `InputRouter::appearance()` rather than forwarded
to a pane, and the first caller is `artm`'s sidebar, whose row colours are a
function of the appearance. It needed nothing new from this crate:
`Compositor::patch` lets a caller write its own cells, which is how a row
carries a style at all, and
[SPEC.md](SPEC.md#what-the-first-caller-needs) lists what else a palette
wants. The one thing easy to get wrong there is the fourth item — the answer
can change hours in, so a palette must repaint on a second report rather than
read the appearance once at attach — and that one is now asserted in `artm`.

## A profiler for the compositor's diff

`render_prof.rs` reports four numbers, and they are the four that say whether a
compositor diff is working: cells scanned, cells changed, changed **runs**, and
bytes emitted. The third is the one that is easy to leave out and the one that
earns its place — forty single-cell changes and one forty-cell change have the
same `changed_cells` and nothing like the same cost — and the fourth is the
answer the other three are predicting.

Off unless `ARTM_RENDER_PROF` says otherwise, resolved once through a
`OnceLock<bool>`, so a disabled call site costs one atomic load; `timer()`
returns an `Option` that is `None` when off, which is what makes an instrumented
call site two lines with no `if`. It reports through `tracing` and never to
`stdout`, which in a crate that owns a terminal fd is a rule rather than a
preference — and a source-level test fails the build if a write to either stream
comes back.

Two things in it are this tree's requirements rather than the reference's. The
names are pinned by a test, because a run profiled today is compared with one
profiled next month by grepping for exactly these strings. And the figures are
assertable: `Compositor::encode_with_stats` hands back the three the diff owns
and `AnsiBackend::last_frame_bytes` the one the backend owns, whether or not the
profiler is on, because a number that can only be read out of a log is a number
nobody can check. The counts themselves are gathered unconditionally — none of
them needs a per-cell counter, so a branch in the diff's inner loop would cost
more than it saved and would put a conditional in the hot path the profiler
exists to measure.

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

Asking the terminal what it looks like, and being honest when it will not say:
`both_appearance_replies_decode_to_an_appearance_event`,
`an_appearance_reply_interleaved_with_typing_loses_neither`,
`a_terminal_that_answers_nothing_is_unknown_rather_than_dark`,
`the_luminance_fallback_decides_both_ends_correctly`,
`the_luminance_fallback_splits_the_greys_either_side_of_the_threshold`,
`a_report_outranks_an_inference_in_either_order`,
`an_osc_artm_did_not_ask_for_is_passed_through_rather_than_dropped`,
`a_reply_inside_a_paste_is_not_interpreted`,
`the_appearance_subscription_is_given_back_on_exit`,
`the_subscription_set_at_entry_is_the_one_undone_at_exit`.

The profiler, which has to be free before it is useful:
`the_profiler_records_nothing_when_it_is_disabled`,
`the_four_counters_report_what_they_claim_for_a_known_diff`,
`the_metric_names_are_stable_and_greppable`,
`the_profiler_never_writes_to_stdout`.

Compositing: `an_unchanged_frame_produces_no_ops_at_all`,
`a_one_character_change_produces_a_tiny_patch`,
`short_gaps_between_changes_are_bridged_rather_than_skipped`,
`the_cursor_op_comes_last_so_it_is_not_moved_again`,
`resizing_repaints_without_blanking_the_screen`,
`encoding_a_frame_without_committing_it_leaves_the_baseline_alone`.

The frames, which are assertions on the actual glyphs rather than on the fact
that something was drawn: `two_frames_sharing_a_column_join_at_their_corners`,
`three_panes_meeting_a_divider_come_out_as_a_tee_with_no_special_case`,
`focus_changes_the_weight_of_the_line_and_not_only_its_colour`,
`a_junction_between_a_focused_frame_and_an_unfocused_one_is_drawn_heavy`,
`a_title_rides_the_top_edge_with_the_rule_held_off_it`,
`a_title_is_clipped_to_four_columns_short_of_the_frame_and_dropped_below_five`,
`a_rect_too_small_for_a_frame_is_drawn_without_one`.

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

**These were the tests that killed the session, and the reason took so long to
find is that the search was for the wrong kind of damage.** Read in full, none of
them can reach a file descriptor — which was true, verified, and a dead end.
Every one is
pure in-memory arithmetic: they construct a `Compositor`, feed bytes to an
`artm_grid::Grid`, call `compose`, `diff`, `resize`, `invalidate` or `set_cursor`,
and assert on the returned `Vec<RenderOp>`. They never construct a `TtyGuard`,
never open a pty, never spawn a process, never touch `stdout`, and the whole
`compositor` module imports nothing that performs I/O. They cannot have written
to the terminal themselves.

They did not need a descriptor. `Compositor::diff` extended a changed span by
walking a cursor `end` forward, counting the trailing run of matching cells in
`same`, and then subtracting: `let end = end - same`. When a changed cell is
followed by four or more equal cells, `same` reaches 4 exactly as the loop
breaks, so `end - same == start`, `col = end` does not advance, and the outer
`while col < back.len()` runs forever — pushing a `MoveTo` and a `Cells` onto
`ops` on every turn. Not a hang: **unbounded allocation**, at roughly 370 MB/s.

A single edit on an otherwise blank row is enough to trigger it, which is why
these particular tests are the ones that never reported.
`a_one_character_change_produces_a_tiny_patch` changes `"hello world"` to
`"hello worlds"` on an 80-column row: one differing cell at column 11, then 68
identical blanks.

### Does the fix explain the kills?

**The `TtyGuard` fix did not. The `Compositor::diff` fix does, and it was
confirmed by experiment on 2026-12-11.** What follows is kept because the
reasoning that pointed at the descriptor was sound and still wrong, which is the
part worth remembering.

The recycled-descriptor hook fitted several of the observed facts — indifferent
to where stdout points, acting on the real terminal's descriptor table, capable
of wedging a session rather than merely printing noise — and it was the only code
here that could touch a descriptor it had not been given. It was a real bug and
worth fixing on its own merits. It was never the cause of the kills: **neither
killed run reported a panic, and the hook only ran on a panic.** That
contradiction was in this file all along and is what should have redirected the
search.

What the search missed is that a process can be killed for what it *allocates*,
not only for what it *writes*. The decisive facts are environmental and none of
them are in this crate:

- `systemd-oomd` is active, and `SwapTotal` is 0.
- A `cargo test` launched from a terminal joins **the terminal emulator's own
  cgroup scope** (here `app-niri-alacritty-*.scope`).
- `setsid` creates a new session. It does not leave the cgroup. This is why the
  most careful run in the record — `setsid`, all three descriptors redirected —
  died exactly like the careless one.

So the OOM killer took the scope, and the scope contained the terminal. Every
documented symptom follows: no panic, a log ending cleanly mid-run with no
summary, `timeout 300` never firing, and redirection making no difference.

**The confirmation**, run on 2026-12-11 with both versions built from the same
tree and each run inside its own `systemd-run --user --scope` with
`MemorySwapMax=0`:

| Version | Cap | Result |
|---|---|---|
| Pre-fix, the one affected test | 512M | **`oom-kill`**, exit 137, 512M peak in 1.4s, no summary printed |
| Fixed, whole suite, `--test-threads=1` | 2G | **68 passed, 0 failed, 0.01s** |

1.4 seconds to 512 MB is ~370 MB/s, which fills 32 GB in about ninety seconds —
consistent with two runs that got most of the way through a suite before dying.

### The fix

`end` now means *one past the last cell known to differ*, so it cannot retreat to
`start` and `col` always advances. A `debug_assert!(end > start)` states the
invariant in the code. The cheap-seek behaviour is unchanged: an interior run of
up to three matching cells is still bridged because a later differing cell pushes
`end` past it, and a longer run still ends the span and costs a cursor move.

### Running this crate's tests

**69 passed, 0 failed, 0 ignored** — 2026-12-11, single-threaded, 0.01s. The
first full run in the crate's history was the 68 of them that existed that
morning.

Use `./scripts/test.sh`, which no longer refuses this crate and instead runs it
under a hard memory cap: it builds the test binaries outside the cap, then runs
each inside a `systemd-run --user --scope` with `MemoryMax` and
`MemorySwapMax=0`, falling back to `ulimit -v` where no user systemd manager
exists, and failing the run outright if neither is available. `MEM_CAP_MB` sets
the cap (default 2048).

That cap is not there for the bug above, which is fixed. It is there because
this suite is the one that proved a `timeout` and a redirect do not bound the
damage a test can do.

## Known gaps

- **No protocol wiring.** `artm-proto` is a declared dependency with no uses;
  nothing applies a `GridDelta` or `Snapshot` from the daemon.
- `render.rs` ships a `smallvec_shim` placeholder (`type SmallVec<T> = Vec<T>`)
  while `smallvec` is already a dependency.
- `unicode-width` is declared and unused. `tracing` no longer is: `render_prof`
  reports through it, and it is the only thing this crate may report through.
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
