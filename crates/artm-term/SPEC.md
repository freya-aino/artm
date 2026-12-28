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
- Resize and explicit invalidation force a full repaint — every cell of every
  row, blanks included, because what is on the screen is not known. They differ
  in one op: **invalidation erases first and a resize does not.** A resize
  repaints by definition, since the front buffer is a different shape and
  nothing in it matches, and an erase in front of a total repaint buys exactly
  one frame in which the screen is blank. On a terminal being dragged by its
  corner, that frame is the flicker. Invalidation keeps the erase because it is
  the answer to *somebody else* having written to this terminal, and only an
  erase covers what artm does not believe it owns.
- **Encoding a frame and committing it are separate.** `encode` produces the
  ops and changes nothing; `commit` adopts the composed frame as what the
  terminal is showing. `diff` is the two together for a caller whose write
  cannot fail. A caller writing to something that can — a pipe, an ssh link —
  calls them around the write, because a frame adopted and then not written
  leaves the screen permanently missing exactly those cells: every later diff
  compares against a screen that was never drawn and finds nothing to say about
  them. `encode` is idempotent, so the remedy for a failed write is to not
  commit.
- A pane larger than its rect is clipped; writing outside the screen is ignored
  rather than panicking.
- A rect too small for a frame is drawn **without** one rather than with half of
  one.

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

## A styled line is the type that keeps the drawing out of the terminal

`line::StyledLine` is a row of spans, each carrying its text and its style **side
by side**. Two things depend on that being a field rather than an escape
sequence inside the string, and they are different things.

**Sanitising.** Some of what artm draws contains text artm did not write: a
run's label comes from a model, a command's output from a program. That has to
be stripped of anything that steers a terminal. If artm's own styling travelled
as escape bytes in the same string, stripping the attacker's sequences would
strip artm's too — which is exactly what happened for as long as the client's
locally composed panes went through a private emulator, and is why those panes
had no colour at all. The text is sanitised where it becomes cells; the style
cannot be touched by it.

**Portability.** A span says *bold*, *dim*, *the terminal's colour 4*. It says
nothing about SGR, about bytes, or about how any of that is achieved. Along with
`RenderOp`, this is where the claim in
[ADR-0049](../../SPEC.md#adr-0049--the-drawing-is-a-cell-grid-and-that-is-a-choice-with-a-boundary)
is cashed: a renderer that is not a terminal consumes the same spans and never
sees an escape sequence.

The colour is an **SGR index** and not an RGB triple, which is a decision rather
than a limitation: an index means the user's own theme picks the hue, so artm
never fights a theme it cannot see. `None` is the terminal's own foreground
rather than a neutral grey, because a grey that reads on one background is
invisible on the other.

It lives in this crate rather than in a client because two interfaces needed it
— the multiplexer's sidebar and `artm-agent`'s transcript — and a second
definition of "a line with colours in it" is how two interfaces of one product
start looking like two products. `Compositor::draw_line` is the seam that writes
one into a composed frame; `Chrome::overlays` remains for the case it was built
for, a whole row in one style.

## The frame is chrome, and it is composed rather than patched

`Chrome::borders` existed from the compositor's first commit, drew a box with
four corners, and no caller ever passed it a rect: the client drew its pane
boundaries by patching a column of `│` over the composed frame instead. It now
carries the panes' outlines, and it has to, because **adjacent frames share a
column**. Two neighbours patched one at a time would both write that column and
the second would win; only a pass that can see every frame at once can join
them.

The mechanism is a **connectivity map**, and it is the whole of why there are no
junction cases:

1. Each frame records, for every cell of its own outline, which of up, down,
   left and right its line continues in. A horizontal run continues sideways
   towards the next cell of the same edge and turns at the corners, so nothing
   draws a corner — a corner is the cell that is on two edges.
2. The records from every frame are OR-ed together. The column two side-by-side
   panes share collects arms from both.
3. **The glyph is chosen from the four booleans at the end.** Three panes
   meeting a divider come out as `├` because `up | down | right` is what `├`
   means, not because anything here noticed that there were three panes.

> **Normative.** The glyph table is one map read twice: each arm pattern names
> its light glyph and its heavy one, and the weight picks a side. Two tables
> would be two places to get U+2534 wrong.

> **Normative.** This crate is given a **weight**, never a flag called
> `focused`. The caller knows what focus means on its own screen; this crate
> knows what a heavy line looks like. Colour reinforces the weight — bright 4
> heavy, dim 8 light — rather than carrying the distinction alone, so a frame
> still reads as focused where the palette has been recoloured. A junction
> between a heavy frame and a light one is drawn heavy: the alternative is a
> focused frame with a light notch in the middle of its own edge, which reads as
> a rendering fault rather than as a boundary.

A frame may carry a **title**, which rides its top edge: padded as `" {} "` so
the line never touches the text, budgeted at `width - 4` columns, dropped
entirely below five, and drawn in the frame's own colour because a title is part
of the frame. The budget is applied **before anything is drawn**, so the clip is
a decision about the title rather than a corner the title happened to survive —
a frame with one end missing reads as a broken pane, and a shortened name reads
as a shortened name.

A frame whose rect cannot hold an outline contributes nothing at all, and such a
rect keeps all of itself as content. `Frame::content_of` is that arithmetic in
one place, so a caller cannot disagree with the compositor about which cells are
the inside.

This requirement said **"focus is two colours and nothing else"** until
2026-12-14, and that was wrong for the reason this workspace states everywhere
else: a distinction a reader must not miss is a different glyph, because a user
in a light terminal cannot see the colour. The argument that was made for
colour-only — a terminal that renders a heavy box badly renders it badly on
every pane — is true, and is the lesser harm: a slightly ugly frame still says
which pane has focus, and an invisible one does not.

The connectivity map is the reference implementation's idea; **the glyph table
is artm's own**, derived from the Unicode box-drawing block rather than
transcribed, for the reason
[herdr-review.md's licence register](../../herdr-review.md#6-licence-register)
gives. That review also records the design that chose the other way: herdr's
`ui.pane_gaps` defaults to keeping split panes visually separated instead of
sharing a divider, which is right for a screen of many agent panes — a shared
edge makes two agents look like one pane split in half — and wrong for a screen
of two, where sharing costs nothing in legibility and buys the view a column.

## The clipboard is an OSC 52, and a local command beside it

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

### And a local command, because the sequence is not always enough

The normative rule above is also the complaint it produces: a terminal with
OSC 52 switched off reports a copy every time and leaves the clipboard
unchanged every time, and artm cannot tell the two apart. `clipboard::Helper` is
the other route — `wl-copy`, `xclip`, `xsel`, `pbcopy`, or whatever
`ui.clipboard_command` names — and the two are used **together**, not as
alternatives, because they fail in opposite situations and neither failure is
visible from here. `ui.clipboard = "osc52"` turns the helper off; `auto`, the
default, uses both.

> **Normative.** A **remote session gets no helper.** `clipboard::candidates`
> returns nothing when `SSH_CONNECTION` or `SSH_TTY` is set, because the local
> clipboard is then the wrong machine's: putting the text there while reporting
> success is worse than not trying, and the OSC 52 is the only route that
> crosses. This is the same reasoning the sequence was chosen for, applied to
> its companion.

> **Normative.** The text goes to the command's **standard input**, and its
> standard output and standard error go to `null`. Stdin is the one interface
> every clipboard tool agrees on, so there is no placeholder to substitute and
> no way for a selection containing a quote to become part of a command line.
> The redirection is what keeps a child of a process holding a terminal in raw
> mode away from that terminal — a tool that printed a warning into it would
> scribble over the frame, and one that inherited stdin would compete for the
> user's keystrokes. `tests/safety.rs` fails the build if either goes away, and
> if anything else in this crate grows a spawn.

> **Normative.** The child is **never waited for in a way that can block.**
> `xclip` and `xsel` own the X selection by staying alive until something else
> takes it, so a `wait()` would hang the interface until the user's next copy;
> `wl-copy` and `pbcopy` exit at once, and which one a machine has is not
> knowable in advance. The helper writes the text, closes the pipe, and asks
> `try_wait` once: a child that has already failed is reported with its status,
> and one still running is reported as having taken the text, because it read
> the pipe. Unreaped children are collected on the next copy and a helper that
> never drains stops being spawned, so a long session cannot become a process
> table.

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

## artm asks the terminal whether it is light or dark

artm states in three SPECs that **a distinction a reader must not miss is a
glyph, not a colour, because a user in a light terminal cannot see the colour.**
The rule is right. Until this landed, nothing in this workspace had ever asked
which kind of terminal it was in, so the rule's premise was an assumption with a
rule built on top of it.

`appearance.rs` asks, and there are two questions because there are two kinds of
answer:

| Question | Sequence | Answer |
|---|---|---|
| What are you? | `CSI ? 996 n` | `CSI ? 997 ; 1 n` dark, `CSI ? 997 ; 2 n` light |
| Tell me when that changes | `CSI ? 2031 h` | the same reply, unasked, on a theme change |
| What colour is your background? | `OSC 11 ; ? ST` | `OSC 11 ; rgb:…` — the fallback |

> **Normative.** A terminal that answers nothing is **`Unknown`**, not `Dark`.
> Guessing dark is how a user in a light terminal gets an interface they cannot
> read, and the guess is invisible when it is wrong: it looks exactly like a
> terminal that answered. `Unknown` is the honest third answer and it is the one
> that lets a caller choose something legible on both. `Appearance::default()`
> is `Unknown` for the same reason — a struct literal must not be able to
> reintroduce the guess.

> **Normative.** The replies are decoded by `InputDecoder`, with everything else
> the terminal sends. A terminal's answer arrives on the same descriptor as the
> user's typing and interleaved with it, so a second, private reader for one
> sequence would have to take bytes out of the stream this decoder is reading,
> and the two would disagree about where a sequence ended. The decoder gained an
> `OSC` state for this, which it had never had: an `OSC` used to decode as
> `Alt+]` followed by its own text as keystrokes.
>
> That state is also entered by a real `Alt+]`, so it times out with the chord
> timeout: an `OSC` still open when `flush_timeout` fires was a keypress, and
> it is delivered as `Alt+]` followed by the bytes after it decoded as keys. A
> terminal's reply arrives whole and terminated, well inside the timeout. A
> bracketed paste is bounded the same way: it is delivered as a paste at
> `MAX_PASTE` (16 MiB) or at the idle timeout if its end marker never comes.

> **Normative.** A composed row never holds half of a double-width glyph. A
> lone `WIDE` cell is drawn two columns wide and shifts the rest of the row
> right; a lone spacer draws nothing and shifts it left. `compose`, `patch` and
> `Screen::write_str` repair the rows they touch, turning an orphaned half into
> a blank in its own style; a diff span is widened so it never starts on a
> spacer or splits a glyph; and the ANSI backend draws any half that still
> reaches it as one blank column.

> **Normative.** There is **one** relative-luminance function, in
> `appearance::relative_luminance`. The review that prompted this records that
> the reference project carries three independent copies of the same
> constant-laden arithmetic; three copies are three chances for one to drift,
> and the drift is invisible because each copy looks right on its own.

> **Normative.** The `2031` subscription is **one entry on the terminal's mode
> stack and it is given back.** `AnsiBackend::enter_sequences` sets it and
> `TtyGuard`'s leave sequences undo it, first in the list, because it is the one
> mode there that makes the terminal keep *sending*: a multiplexer that exited
> without undoing it leaves the shell underneath reading `CSI ? 997 ; n` as
> keystrokes every time the user changes their theme.

Both queries go out together rather than the colour query being held back until
the first times out. One round trip instead of two and no timer, at the cost of
one short sequence to a terminal that was going to answer properly — and because
either can therefore arrive first, `AppearanceProbe` holds the precedence:
**a terminal's own report beats an inference from its colour, in either order of
arrival**, and a *later* report replaces an earlier one, which is the whole
reason to subscribe. A probe that let the newest answer win would flicker on
exactly the terminals that are best at this.

The threshold is **not** `0.5`. A background is light when black text on it
reads better than white text, and WCAG's contrast ratios say exactly where that
crossover is: `(L + 0.05)² = 1.05 × 0.05`, so `L = √0.0525 − 0.05 ≈ 0.1791`.
Choosing the crossover rather than the midpoint of a scale matters because the
crossover is the decision a caller is actually making.

### What the first caller needs

The first caller arrived: `crate::status::RowStatus::colour` in the `artm`
crate takes an `Appearance` and the sidebar draws it, so the list below is no
longer a forecast. Nothing in *this* crate changed to make that possible —
`Compositor::patch` and `InputRouter::appearance()` were already the two things
it needed — which is the useful fact about it. What a palette needs from this
crate:

1. `InputRouter::appearance()` — already wired, in `crates/artm/src/keys.rs`.
   The replies are **consumed** there and never forwarded to a pane: artm asked
   the question, and a child's own query reaches the daemon's emulator rather
   than this decoder.
2. `AppearanceProbe::is_authoritative()`, to tell "this terminal says it is
   light" from "artm thinks it is", which a caller offering a `--theme`
   override wants to report differently.
3. `AppearanceProbe::background()`, the colour itself rather than the verdict: a
   theme that blends with the user's background needs the background.
4. **A repaint when it changes.** The subscription means the answer can arrive
   at any time, including hours in. A palette that reads the appearance once at
   attach has implemented the query and not the subscription; the caller has to
   `Compositor::invalidate` on a second report, because every cell on the screen
   is now the wrong colour and the compositor has no way to know it. This was
   named here as the item easiest to miss and the first caller did not miss it:
   `artm`'s attach loop invalidates on a *changed* answer and not on a repeated
   one, since the report and its OSC 11 fallback routinely land in one read.

## Measuring the diff: `render_prof`

The compositor's whole claim is that a one-character change costs a
one-character write, and nothing here could tell you whether that held on a real
screen rather than in a test somebody wrote by hand. `render_prof` answers it
for the frames an agent is producing right now, in **four numbers**:

| Metric | What it tells you |
|---|---|
| `render.scanned_cells` | how much screen was considered |
| `render.changed_cells` | how much of it moved |
| `render.changed_runs` | how *fragmented* the movement was |
| `render.bytes_emitted` | what the terminal actually received |
| `render.encode_us` | and how long deciding took |

`changed_runs` is the one that is easy to leave out and the one that earns its
place: forty single-cell changes and one forty-cell change have the same
`changed_cells` and nothing like the same cost. `bytes_emitted` is the answer the
other three are predicting, and the only one the terminal sees.

> **Normative.** Off by default. `ARTM_RENDER_PROF` turns it on, resolved once
> through a `OnceLock<bool>`, so a call site costs one atomic load. `timer()`
> returns an `Option` that is `None` when disabled, which is what makes an
> instrumented call site two lines with no `if` in it and no second code path to
> get wrong.

> **Normative.** It reports through `tracing` — `info`, target
> `artm_term::render_prof`, one line per second — and **never to `stdout`**.
> This crate owns a terminal file descriptor: a `print!` here lands in the
> middle of the frame it was measuring, and a direct `stdout()` write escapes
> libtest's capture into the developer's own terminal. That is not
> hypothetical; see `the_leave_sequences_are_written_to_the_owned_fd_not_stdout`
> and the rule in [AGENT.md](../../AGENT.md). A source-level test fails the
> build if a write to either stream comes back.

> **Normative.** The metric names are the interface. A run profiled today is
> compared with a run profiled next month by grepping for these strings, so
> `METRICS` lists them in a fixed order, a test pins the spellings, and a rename
> is a silent break of every saved comparison rather than a build failure.

The four counts are gathered **unconditionally**, which is a deliberate
departure from gating everything. None of them needs a per-cell counter:
scanned cells is the screen's area, and changed cells and changed runs
accumulate once per emitted span — of which a quiet frame has none and a busy
frame has a few dozen. A branch inside the diff's inner loop to save four
additions per frame would cost more than it saved and would put a conditional in
the hot path this exists to measure. `Compositor::encode_with_stats` returns
those three alongside the ops, so a test can assert that the figures reported
are the figures the diff produced; a profiler whose numbers are only ever read
out of a log is a profiler nobody can check. The fourth belongs to the backend,
because only the backend knows it, and `AnsiBackend::last_frame_bytes` exposes
it whether or not the profiler is on, for the same reason.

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
- ~~`tracing` is declared and unused.~~ **Closed:** `render_prof` reports
  through it, which is also the only thing this crate may report through.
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
