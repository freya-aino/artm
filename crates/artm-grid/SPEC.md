# artm-grid — specification

**Status: to-be.** The terminal model: what a cell is, what a delta means, and
what artm promises about emulation. For what exists today, see
[README.md](README.md).

## Scope

Terminal emulation state and everything derived from it: the cell and row model,
run-length-encoded scrollback, damage tracking, grid deltas, and snapshots.

## ADR-0005 — transport grid deltas, not raw terminal bytes

**Decision.** The daemon parses pty bytes into a grid and sends clients
*semantic deltas* of that grid. It does not forward raw terminal output.

**Why.** Coalescing. A pane producing 100 MB/s yields **60 viewport deltas per
second**, not 100 MB/s on the socket, because a delta is always computed from
current grid state rather than queued per write. A raw-byte multiplexer must
either forward everything or lie about what the client has seen. An agent that
streams tokens is exactly the workload that makes this decisive.

Two further properties fall out:

- A reattaching client gets a correct screen from a snapshot, with no replay of
  history and no "redraw and hope".
- A monitoring client can ask for run state and *no cell content at all*, which
  is what makes the status-bar and dashboard cases cheap.

**Cost, accepted.** `vte` runs the escape-sequence state machine, but every bit
of terminal *state* is ours: modes, scroll regions, saved cursor, tabs, charsets.
There is no falling back on the client's terminal to interpret something we did
not implement. This is why unimplemented sequences are **counted** in
`Unhandled` rather than silently ignored — the counters become a to-do list
written by real workloads instead of by guesswork.

**The invariant that makes it safe.** The same `Grid` type runs on both sides of
the wire: the daemon feeds it pty bytes, the client feeds it deltas. Producing
and applying a delta go through the same primitives in this crate, so the two
sides **cannot disagree about what a delta means** — by construction, not by
agreement between two implementations.

## The cell

`Cell` is **16 bytes**, pinned by a test. Size is not vanity: a 200×50 viewport
is 10 000 cells, and a daemon may hold a dozen panes plus scrollback.

`CellText` has three forms, discriminated without a tag byte:

- a single `char`;
- an index into the grid's `GraphemeArena`, marked by the top bit, for combining
  sequences that do not fit in one `char`;
- a **spacer**, the second column of a wide glyph.

The highest valid `char` must not collide with the interned flag. Colors pack
default, indexed and truecolor into the same field. `Underline` style packs into
the attribute flags without disturbing them.

## Rows, runs and damage

A row stores cells plus a damage span. Rows encode to run-length `Run`s, which
coalesce repeats; applying runs from a wider grid **clips rather than failing**.
`trimmed_len` ignores trailing blanks — agent output is mostly-blank on the
right, and that is where the compression comes from.

Grid-level damage tracks whole-grid facts. The one that matters: **a scroll is
recorded as a region shift, not as every row dirty.** Repeated scrolls of one
region coalesce; opposing scrolls cancel; two different regions force a full
repaint rather than an unsound merge. This is what keeps a streaming agent cheap
end to end.

## Scrollback

A naive `Vec<Row>` of 10 000 rows at 200 columns is **32 MiB per pane**, which
is untenable with eight agents. Therefore rows leaving the viewport are
trailing-blank-trimmed and run-length encoded.

- Eviction is triggered by a row limit *or* a byte limit, whichever comes first.
  **Both are enforced**, and the byte one is the bound that bounds memory — see
  below.
- Eviction drops **whole chunks** while a whole chunk is surplus, so the bulk
  path causes no per-row churn, and then **single rows** from the oldest end
  once dropping a chunk would throw away history the limits allowed.
- **One row always survives**, however large. A pane that retained nothing and
  reported a gap for everything would be worse than a pane one row over budget,
  and an eviction loop with no floor does not terminate.
- Truncation inserts a **marker row**, so a gap in history is never silent.

### Why a row cap is not a memory bound

A row cap bounds a *count*, and this crate's rows do not have a common cost.
Eighty ASCII characters trailing-blank-trimmed and run-length encoded is a few
hundred bytes; eighty interned ZWJ sequences is a few thousand, because distinct
arena indices defeat run coalescing *and* fill the arena. More than an order of
magnitude, on the same row cap. So `ui.scrollback_lines` says how many lines a
pane keeps and nothing at all about how much memory that is, and
`ui.scrollback_bytes_max` is the key that does.

The row cap stays, for the thing it does bound: a pathological row *count*. Ten
million near-empty rows are cheap each and expensive together, and the row cap
is also the number a user thinks in. Ghostty keeps both for the same reason.

**What a row is charged** (`ScrollRow::bytes`), in three terms:

| Term | What it is |
|---|---|
| `size_of::<ScrollRow>()` | the row's own overhead: the boxed-slice pointer, its length, the wrap flag, in a chunk's ring slot |
| `runs.len() * size_of::<Run>()` | the cells, already trimmed and coalesced |
| `ESTIMATED_BYTES_PER_ENTRY` per interned run | the grapheme arena |

The arena term is the one the budget exists for, and dropping it under-charges a
row of distinct clusters by more than half. One run means one arena entry
exactly: runs coalesce on cell equality, and two interned cells are equal only
when they name the *same* index. So the entry count is exact and only each
entry's length is estimated — at 32 bytes, which covers a seven-scalar ZWJ
sequence and deliberately over-charges a two-scalar combining pair.

**What is approximated, and in which direction.** Over-charging is the safe
direction and the arena is why: an entry a scrolled-out row interned is *still
allocated* after that row has been evicted, until the grid next compacts the
arena, and charging for it while the row is retained is what keeps the process
near its budget in between.

**How the arena itself is bounded.** Three rules, each pinned by a test in
`grid.rs`. A cluster is at most `GraphemeArena::MAX_CLUSTER_BYTES` (32) bytes;
further combining marks are dropped and counted in `Unhandled::arena_full`
(without the cap, `e` plus N marks interned N growing copies, N² bytes).
Interning deduplicates. And the grid compacts the arena — rebuilds it from the
indices the viewport and the retained scrollback still name, remapping them —
whenever it has grown to twice what survived the last compaction and to an
eighth of the runs that compaction walked, so the garbage is a fixed fraction of
what the budget already charges and the cost per cluster is constant. RIS keeps
both the scrollback (as xterm does) and the arena its rows index into.

Not counted at all: the allocator's own
per-allocation header, `Vec` and `String` over-allocation, the chunk ring's spare
capacity, and the live viewport (`Grid::memory_bytes` reports that separately).
The budget is therefore a bound on retained *scrollback payload*, not on RSS, and
it is deliberately not exact to the byte.

**Eviction keeps the row numbering truthful.** Scrollback rows are addressable —
`snapshot_window` serves them by number and `Snapshot::dropped` is how a caller
learns how many lines sit below the oldest one it can be served. Every row
removed by either phase is counted in that number, whether it left as part of a
chunk or on its own, so the oldest row retained is always the line `dropped`
lines after the first one ever archived.

### Reading it: a bounded window, never the whole thing

`Grid::snapshot` is clamped to the viewport by design, so that an attach costs
one screen and not the transcript. That clamp was always written as assuming an
explicit request for history, and `Grid::snapshot_window` is it.

- A caller names a region whose `bot` anchors the window and passes a
  `max_rows`; the answer is at most that many rows **ending at the anchor**.
- The answer is clamped to what the grid retains and capped again at
  `MAX_WINDOW_ROWS`, which is this crate's bound and not the caller's. A request
  for fifty thousand rows is not a way to pay for fifty thousand rows.
- `Snapshot::region` is **what was served, never what was asked for**. That is
  how a caller learns there was less history than it hoped: the region it gets
  back starts later than the one it sent. `Snapshot::dropped` says how much was
  evicted below it.
- One window may straddle row zero, serving history above and live rows below,
  because a half-page scroll is exactly that shape.
- A row the grid cannot produce encodes as an **empty row rather than being
  skipped**: a window's rows are positional, and dropping one would shift
  everything after it with nothing to say so.
- `snapshot` itself is unchanged, and a test holds it to that. Every existing
  caller still gets the viewport whatever region it names.

## Deltas and snapshots

- **Deltas are lossy by design.** Under backpressure the daemon drops queued
  deltas and resyncs with a snapshot. See
  [artm-proto](../artm-proto/SPEC.md#backpressure).
- **Snapshots are authoritative.** Restoring one must reproduce the grid
  exactly, including modes and cursor.
- A delta carries a weight, so the frame budget can be enforced without
  serialising first.
- An idle grid produces an **empty** delta, not a no-op frame.
- `Bell` is reported once per batch however many times it rang.

## Emulation requirements

Normative behaviour, each pinned by a test:

- **Deferred wrap**: reaching the last column does not scroll until the *next*
  glyph arrives. Getting this wrong misplaces the cursor for every full-width
  line an agent prints.
- With autowrap off, the last column is overwritten in place.
- A wide glyph occupies two cells, the second being a spacer.
- A combining mark attaches to the preceding cell.
- Scroll regions confine line feeds; insert and delete line respect the region.
- Save and restore cursor round-trips.
- Title comes from OSC 0 and OSC 2, clamped to `MAX_TITLE_BYTES` (4 KiB) on a
  character boundary, so a title can never push a snapshot past the wire's
  payload cap.
- An OSC string longer than `MAX_OSC_BYTES` (16 KiB) is aborted, not acted on,
  and its remaining bytes are discarded up to its terminator. `vte`'s `std`
  buffer has no cap of its own, so `Grid::feed` shadows the parser's OSC state
  (`OscGuard`) and injects a CAN at the cap; `tests/osc_memory.rs` feeds 100 MB
  of one OSC and checks the resident set.
- An escape sequence split across two `feed` calls still parses.
- Unhandled sequences are counted, never fatal.
- A one-column grid does not panic; a zero size clamps to one; a 65 535-column
  grid does not overflow tab-stop arithmetic.

## Resize

A resize resets the scroll region to the whole screen, both edges, as xterm
does.

Resize **truncates and clamps the cursor**. Rewrap is **refused rather than
approximated**: `Reflow` reports that it will not, instead of silently producing
a plausible-looking but wrong screen. Reflowing requires knowing which line
breaks were soft, and artm does not yet track that; guessing corrupts exactly
the long agent output a user most wants to keep.

## Serving the layers above

Two accessors exist for consumers rather than for rendering:

- `tail_lines` returns **content, not geometry** — the rendered screen tail,
  with spinner redraws and ANSI noise already resolved rather than left for the
  consumer to defeat. This accessor was written for the deleted state
  classifier, which matched regexes against it. artm is the harness now and
  guesses at nothing from the screen
  ([ADR-0030](../../SPEC.md#adr-0030--artm-is-the-harness-not-a-driver-of-harnesses)),
  so the accessor's remaining consumer is the one it should always have had:
  turning a full-screen program's redraw bytes into text worth spending a
  model's context on. `artm-shell` specifies that substitution as
  `TextSource::Rendered` and cannot perform it, because it has no seam into this
  crate — see its
  [limitations](../artm-shell/README.md#limitations-that-are-documented-rather-than-asserted-away).
  That seam is the work this accessor is waiting for.
- `text_region` joins lines with newlines, for copy mode and for transcripts.

Memory accounting is reported per grid, so the daemon can answer "what is this
session costing" without sampling the allocator.

## Open decisions

- `unicode-segmentation` is a declared dependency and unused: combining marks
  are currently attached per `char` as `vte` delivers them, with no grapheme
  segmentation pass. Either segmentation lands or the dependency comes out.
- `smallvec` is declared and unused here.
