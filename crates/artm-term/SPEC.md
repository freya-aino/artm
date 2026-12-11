# artm-term — specification

**Status: to-be.** The client-side terminal: raw mode, input decoding,
compositing and rendering. For what exists today, see [README.md](README.md).

## Scope

Everything the client does to the user's actual terminal: take it into raw mode
and give it back, decode what the user typed, compose panes into a screen, diff
that against what is on screen, and write bytes.

This crate relaxes `unsafe_code` to `allow`, historically for one site: the
panic-hook tty restore path in `tty.rs`, which borrowed a raw descriptor number.
That site is gone — the hook now reaches its terminal through a
`Weak<OwnedFd>` — so the crate contains no `unsafe` and the relaxation is
currently unused. `undocumented_unsafe_blocks` remains `deny`.

## Insert mode forwards bytes untouched

artm does **not** decode and re-encode what the user typed. In insert mode the
bytes go to the pane as they arrived.

The decoder exists for the **modal layer** only: recognising `<C-Space>`, chords
and copy-mode motions. Anything it does not recognise becomes `InputEvent::Raw`
and is **passed through**, so an unfamiliar sequence from a new terminal reaches
the agent instead of being swallowed.

This is a correctness requirement, not a performance one. An agent CLI has to
feel unproxied: kitty keyboard sequences, bracketed paste, `Ctrl-C`, `Esc` and
invalid UTF-8 must all arrive unaltered. Invalid UTF-8 is passed through rather
than replaced with U+FFFD, because it may be a sequence artm has not heard of
rather than a mistake.

A runaway sequence must not buffer forever; a lone `Esc` is emitted on timeout;
`Esc Esc` produces a press immediately rather than waiting.

## Two diff stages, on purpose

The split is deliberate, not redundant:

| Stage | Question it answers | Lives in |
|---|---|---|
| Grid delta | What changed in the model? | [artm-grid](../artm-grid/SPEC.md) |
| Compositor diff | What does *this* terminal need written to it? | here |

Only the second stage knows this client's capabilities, and the two legitimately
diverge: on resize, on reattach, after a dropped-delta resync, and whenever a
foreign program scribbles on the tty. Collapsing them would mean the daemon
needing to know every attached terminal's capabilities, which is exactly the
coupling the daemon split exists to avoid.

Requirements on the compositor:

- An unchanged frame produces **no ops at all** — not an empty frame, no write.
- A one-character change produces a tiny patch.
- Short gaps between changes are **bridged** rather than skipped: roughly three
  cells is where a cursor-move sequence stops being cheaper than overwriting.
  Longer gaps are skipped with a move.
- The **cursor op comes last**, so nothing moves it again afterwards.
- Resize and explicit invalidation force a full repaint. Invalidation is the
  honest answer whenever artm cannot know what is on the screen.
- A pane larger than its rect is clipped; writing outside the screen is ignored
  rather than panicking.
- A degenerate border is skipped rather than drawn wrong.

## Capabilities are negotiated, not guessed

`TermCaps` is negotiated at attach, **not inferred from `$TERM`**. artm is
routinely run inside ssh inside another multiplexer, where `$TERM` says very
little about the real terminal at the far end. Minimal caps assume nothing;
synchronized output in particular is never assumed.

## Rendering

The ANSI backend is more than a `write!` loop in two respects:

- **SGR elision.** The backend tracks the pen it last emitted and writes an SGR
  sequence only when something actually changed. A row of identically styled
  text costs one SGR, not one per cell.
- **One write per frame.** Everything is assembled in a buffer and flushed once,
  so a slow terminal or a slow link never shows a half-drawn screen.

Also required: truecolor degrades to the 256-colour cube rather than being
dropped; colours use the shortest correct form; a scroll region is set and
immediately reset; a scroll is skipped entirely on a terminal without regions;
clearing resets the pen first; wide cells advance two columns and their spacers
emit nothing; synchronized output wraps the frame when the terminal supports it.

## Giving the terminal back

The single most user-hostile failure a terminal program can have is exiting
without restoring the terminal: no echo, no newline translation, no visible
cursor, and a panic message that is unreadable because newlines are not
translated.

Therefore `TtyGuard`:

- restores on `Drop`, **and**
- installs a process-global panic hook that restores first and then defers to
  the previous hook, because `Drop` does not run if the process aborts.

The leave sequences undo, in reverse order of how a client sets them: bracketed
paste, SGR mouse, motion tracking, drag tracking, click tracking, focus
reporting, cursor visibility, the alternate screen, then attributes. Modes are
undone **while still in raw mode**, so output processing cannot mangle them.

**Input reporting is re-emitted, not claimed.** Mouse tracking, and the SGR
encoding it is reported in, belong to whatever asked for them. A program inside
a pane turns them on with a DECSET that reaches the *daemon's* emulator rather
than the real terminal, so a client has to re-emit it or that program never
sees a report — `RenderBackend::set_input_modes` is that path, and
`AnsiBackend` writes only the difference so a caller may offer it every frame.

What a client must **not** do is enable tracking because it might want it. A
terminal whose drags are being reported to an application stops making its own
selection, so a client that grabs the mouse at attach takes select-and-copy
away from the user for as long as it is attached — and this one did, and then
discarded every drag it was sent. `enter_sequences` claims the alternate
screen, bracketed paste and focus reporting, and no mouse mode at all.

Bracketed paste and focus reporting are the client's own: its decoder consumes
both, and re-wraps a paste for the pane. A child turning them off must not turn
them off on the real terminal.

> **Normative.** The leave sequences are written to the fd the guard **owns**,
> never to `std::io::stdout()`. libtest's capture intercepts only the `print!`
> macros, so a direct `stdout()` write escapes to whatever stdout points at —
> under test, the developer's own terminal. This was a real bug; see
> `the_leave_sequences_are_written_to_the_owned_fd_not_stdout`.

> **Normative.** The panic hook reaches the terminal through an **owned handle
> it can prove is still alive**, never through a file-descriptor number. The
> registration holds a `Weak<OwnedFd>` whose only strong reference is the guard;
> the hook acts if and only if the upgrade succeeds. A descriptor number is not
> an identity — closing one returns it to the kernel's free list, and the next
> `open` in the process takes it over — so a hook that remembered a number could
> write escape sequences and call `tcsetattr` on an unrelated file, the real
> terminal included. A dropped `TtyGuard` must make that impossible, not
> unlikely. Each registration also carries a generation number, so an older
> guard's `Drop` cannot disarm a newer guard's restore.

> **Normative.** Raw mode on the process's **real** controlling terminal is
> opt-in and checked. `enter_stdin` takes a `RealTerminal` witness, whose only
> constructor is `#[cfg(not(test))]` so this crate's tests cannot reach it, and
> then verifies the claim: stdin must be a terminal and must be the same device
> as `/dev/tty`. A redirected stdin, a pty fixture or another session's terminal
> is refused with `Error::Unsupported` rather than put into raw mode and handed
> back later by somebody else's `Drop`.

`enter_raw` refuses a non-terminal fd with a useful message, which is how
`artm attach` discovers it is being run from a pipe instead of producing an
unusable session. A zero size falls back to something usable.

## Open decisions

- **This crate declares `artm-proto` and uses nothing from it.** The client's
  wire wiring does not exist: nothing here applies an arriving `GridDelta` or
  `Snapshot` to a compositor. That glue is the main work left, and it belongs
  partly here and partly in [artm](../artm/SPEC.md).
- `render.rs` contains a local `mod smallvec_shim { pub type SmallVec<T> = Vec<T>; }`
  described as a stand-in "so this module does not need another dependency" —
  while `smallvec` is already a declared dependency of this crate. Either use
  it or drop both the shim and the dependency.
- `unicode-width` is declared and unused: the compositor does no wide-char
  accounting of its own, though the grid does.
- `tracing` is declared and unused.
- **The test binary has twice killed the controlling session**, under `setsid`
  with every fd redirected away from the terminal. The raw-descriptor panic hook
  that was the prime suspect is now fixed, but the fix is unconfirmed: the hook
  only fires on a panic and neither killed run reported one. Until someone runs
  the suite in a terminal they are willing to lose, the crate's tests must not be
  run from an agent session; see [AGENT.md](../../AGENT.md) and the audit in
  [README.md](README.md#the-killed-test-runs-what-the-source-says).
