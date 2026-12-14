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

## A composed frame is writable and restylable, by rect

Everything the compositor drew used to come from a `Grid`, and a caller with
content of its own had two options: `Chrome::overlays`, which writes at column
zero, or an emulator of its own per region. The client took the second and
`crates/artm/src/paint.rs` still carries the cost — a terminal emulator per
text pane — and named this the seam that would remove it.

It is now two methods, applied to the frame **after `compose` and before
`diff`**:

- `Compositor::patch(rect, &[Cell])` writes a caller's own cells, row-major,
  clipped to the rect and to the screen. A short slice draws as far as it
  reaches; overflow is dropped rather than wrapped on to the next row.
- `Compositor::restyle(rect, Restyle)` changes the styling of cells already
  composed and keeps their glyphs.

Methods rather than more fields on `Chrome`, because the ordering against the
panes, the borders and the overlays is the whole question and a data field
would have to answer it once for every caller. A caller that wants its cells
under the status bar composes first; one that wants them over a border patches
after.

`Restyle` XORs attributes into each cell's own and may force either colour.
`Restyle::reverse()` is therefore theme-independent — it swaps whatever colours
the cell already had rather than naming colours artm would have to guess — and
it composes over already-reversed text, which comes back to normal video, the
same thing a terminal's own selection does to a reversed cursor line.

> **Normative.** A highlight **keeps the glyph and the pane's own colours.** A
> selection drawn by repainting its text in one colour would erase the
> colouring of the thing being selected, which is most of what makes a shell's
> output readable.

A region of any shape is a set of rects, and that is deliberate: it keeps the
meaning of a *text* selection — the tail of its first row, the block between,
the head of its last — in the client that has one, and out of a compositor
that should not need to know what a selection is.

## The frame is chrome, and it is composed rather than patched

`Chrome::borders` and `Compositor::draw_border` have existed since this
compositor was written and no caller has ever given them a rect. The client's
move to outlined panes
([ADR-0042](../../SPEC.md#adr-0042--the-screen-is-framed-and-the-frame-is-the-boundary))
is that caller, and it puts requirements on this crate rather than on itself:

- **A border is composed with the panes, before the diff.** It is part of the
  frame, not decoration over it, for the reason the client's rules already had:
  chrome patched over composed content bleeds through on the next frame that
  does not redraw it. `Chrome::borders` is therefore the way to ask for one, and
  `patch` is not.
- **Focus is a glyph set first and a colour second**: the focused rect is drawn
  with the heavy box-drawing characters in bright (4), every other with the
  light ones in dim (8). This requirement said "two colours and nothing else"
  until the review on 2026-12-14, and that was wrong for the reason this
  workspace states everywhere else: a distinction a reader must not miss is a
  different glyph, because a user in a light terminal cannot see the colour. The
  cost that argued for colour-only — a terminal that renders a heavy box badly
  renders it badly everywhere — is real and is the lesser harm: a slightly ugly
  frame still says which pane has focus, and an invisible one does not.
- **The two sets are the caller's, not this crate's.** A border is asked for
  with its weight, so a client that wants one weight everywhere says so, and
  this crate never infers a visual meaning from a flag called `focused`.
- **Adjacent frames share their edge.** Two panes side by side draw one column
  between them, not two, and the corners where their edges meet join (`┬`, `┴`,
  `├`, `┤`, `┼`) rather than overdrawing each other. The mechanism is a
  **connectivity map**: each border cell records which of up/down/left/right the
  line continues in, and the glyph is chosen from those four booleans at the end.
  Three panes meeting a divider then come out right with no special case, and the
  heavy/light focus sets are two lookups over one map rather than two drawing
  paths. (The idea is the reference implementation's; the table is artm's own —
  see [herdr-review.md](../../herdr-review.md#6-licence-register).) The caller passes rects; it
  is this crate that knows what a cell already holds, so joining is **its**
  job. A frame that looks like two walls with a corridor between them is
  chrome spending columns to say nothing.

  A design worth naming because it chose the other way: herdr's `ui.pane_gaps`
  defaults to `true` and "keeps split panes visually separated instead of
  sharing divider borders". That is the right default for a screen of many
  agent panes, where a shared edge makes two agents look like one pane split in
  half. artm's client draws two panes — a sidebar and a view — so sharing the
  edge costs nothing in legibility and buys a column that the view's content
  gets instead.
- **A title rides the top edge**, given with the rect, clipped to what the edge
  can hold minus its corners, and drawn in the frame's own colour. A frame with
  a gap in it reads as a rendering fault; a truncated title reads as a long
  title.
- **A rect too small for a frame is drawn without one** rather than drawn
  wrong: under two columns or two rows there is nothing but corners, and the
  existing early return stays.

> **Normative.** A border is **never drawn over a cell a pane composed**, and a
> pane is never composed over a border. The caller's content rect excludes the
> frame; this crate does not clip it there as a courtesy.

## The clipboard is an OSC 52, and nothing comes back

`RenderBackend::set_clipboard` asks the terminal to set the user's clipboard.
OSC 52 rather than a clipboard library because artm is routinely a client at
the far end of an ssh connection, where there is no display at either end that
a library could reach and the clipboard the user means is the one in front of
them. The sequence crosses ssh, screen and another multiplexer for free, and
needs nothing but the terminal the client already owns.

> **Normative.** A caller reports what artm **sent**, never that the clipboard
> was set. There is no reply to an OSC 52, so a terminal that does not
> implement it — or has it switched off, which is a sensible default and a
> common one, since the same mechanism can be used to *read* a clipboard — is
> indistinguishable from one that obliged. `clipboard::Copied` exists so that
> distinction cannot be lost in a `bool`.

> **Normative.** Text over `clipboard::MAX_BYTES` is **refused, not
> truncated**, and nothing is written. Past the terminal's limit the tail is
> dropped and whatever is left of the base64 is pasted as garbage or printed on
> the screen. Truncating to fit is worse than refusing: half a command on the
> clipboard looks like a whole one, and the user finds out by running it. The
> limit is derived from the longest sequence this crate will emit, so the two
> cannot drift, and it is enforced in the backend rather than at the call site
> so a caller cannot bypass it by forgetting.

The base64 is written here rather than taken from a crate: the workspace has a
dependency ceiling (`scripts/check-deps.sh`), this is twenty lines, and the
test checks it against the vectors printed in RFC 4648 rather than against
another implementation.

## A mouse report carries what a selection needs

`MouseEvent` used to mask the button to its low two bits, which threw away the
SGR report's motion bit (32) and its wheel bit (64). A drag was therefore
indistinguishable from a press and a wheel notch decoded as a left click, so a
client that anchored a selection on a press and extended it on anything else
would have had the user's scroll silently replace their selection. `motion`,
`wheel` and the modifier bits are now decoded, and `is_press` / `is_drag` /
`is_release` are the three questions a selection asks.

Passthrough is unaffected and still lossless by *not decoding*: under
`ui.mouse = "passthrough"` the decoder leaves the sequence alone and the bytes
reach the pane exactly as the terminal wrote them.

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

- **This crate declares `artm-proto` and uses nothing from it.** The wiring it
  was declared for was built next door instead: `artm`'s `mirror.rs` applies an
  arriving `GridDelta` or `Snapshot` to a grid and composes from it, which works
  and is tested. So the question is no longer "who writes the glue" but "which
  crate should own it" — and until that is answered, the dependency is unused
  and should either be spent or dropped. See [artm](../artm/SPEC.md).
- `render.rs` contains a local `mod smallvec_shim { pub type SmallVec<T> = Vec<T>; }`
  described as a stand-in "so this module does not need another dependency" —
  while `smallvec` is already a declared dependency of this crate. Either use
  it or drop both the shim and the dependency.
- `unicode-width` is declared and unused: the compositor does no wide-char
  accounting of its own, though the grid does.
- `tracing` is declared and unused.
- ~~**The test binary has twice killed the controlling session.**~~ **Closed,
  2026-12-11; the suite is in the test gate and passes 90.** Kept here because
  the shape of the mistake is the open decision that survives it. This bullet
  blamed the raw-descriptor panic hook, called the fix unconfirmed, and named
  the right contradiction without following it: the hook fires only on a panic
  and neither killed run reported one. The cause was `Compositor::diff`
  allocating at roughly 370 MB/s until `systemd-oomd` took the cgroup — which,
  for a test launched from a terminal, is the terminal's own scope, so `setsid`
  and the redirected descriptors were never going to help. **What is still
  open is the containment, not the bug**: `scripts/test.sh` caps this crate's
  memory because a cap is what matches an unbounded allocation, and a crate that
  needs the cap removed has to argue for it. See [AGENT.md](../../AGENT.md) and
  [README.md](README.md#does-the-fix-explain-the-kills).
