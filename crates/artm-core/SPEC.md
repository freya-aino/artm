# artm-core — specification

**Status: to-be.** This document states what this crate is *for* and what must
hold of it. For what exists today, see [README.md](README.md).

## Scope

The shared vocabulary every other artm crate agrees on: typed ids, terminal
geometry, the one error type that crosses crate boundaries, task state, and the
two data structures the daemon's event loop depends on for correctness.

This crate performs **no I/O and makes no syscalls**, and never will. That is
not an aesthetic preference: it is what makes the slot map and the epoll token
packing testable as pure logic, and those two are where the daemon's nastiest
bug class lives. `unsafe_code` is `forbid`den here with no exceptions.

Nothing in this crate may depend on another artm crate. It sits at the bottom.

## Typed ids

Seven id types: `WorkspaceId`, `WorktreeId`, `SessionId`, `WindowId`, `PaneId`,
`RunId`, `ClientId`.

There used to be an eighth, `CacheRootId`. The pivot deleted the cache subsystem
and the config rework deleted its schema, leaving the id referenced by nothing,
so it has been removed rather than left as a type that documents a feature artm
no longer has. If caches return, the id is three lines of `define_id!`.

Each packs a slot index and a generation into one `u64`:

```
generation << 32 | (slot + 1)
```

Normative consequences, each of which other crates rely on:

- **The `+1` keeps the value non-zero**, so `Option<Id>` is niche-optimised to
  8 bytes. An id is cheap enough to put on the wire, in a JSON state file, or
  inside an `epoll_data` word without a side table.
- **Ids are never reused**, even though slots are, because the generation
  differs. A `RunId` written into `state.json` must never later refer to a
  different run. This is a persistence guarantee, not an optimisation.
- **`Display` is `prefix:slot`** — `pane:3`, not a UUID — because a user types
  these at a prompt. The generation is deliberately hidden from `Display`: only
  one generation of a slot is ever live, so showing it would be noise. `Debug`
  shows it, because a developer debugging aliasing needs it.
- **Serde is transparent**: an id serialises as its packed integer, nothing more.

## The slot map

`SlotMap<K, V>` exists in artm rather than as a dependency for one reason: the
daemon stores keys *inside* `epoll_data` and must detect a stale event on a
recycled slot. The failure it prevents is specific — a pane dies, its slot is
reused by a new pane, and a queued event for the dead fd writes into the live
one.

Requirements:

- `get` on a stale key returns `None`. Never the wrong value.
- Generation parity encodes occupancy: **even is vacant, odd is occupied**,
  incremented on both insert and remove, so a key minted before a removal can
  never match again.
- Generations **saturate** rather than wrap. A wrap would reintroduce exactly
  the aliasing this type exists to prevent.
- Slot indices are stable, and `slot_capacity()` is exposed so callers can size
  bitsets indexed by slot — the daemon's dirty-pane set does this.
- `insert_with` exists because panes and sessions store their own id and so
  cannot be constructed before a key is allocated.
- `get_raw(slot, generation)` is the decode path from an `epoll_data` word.
- Insert panics only on exhaustion: more than `u32::MAX` slots, or a generation
  past `u16::MAX`. Both need four billion live panes or 65 535 insert/remove
  cycles on one slot respectively.

## epoll token packing

`epoll` returns one 64-bit word per event. artm packs three things into it —
fd kind, slot, and that slot's generation — so the daemon maintains no side
table keyed by raw fd.

Six kinds, with stable discriminants: `Listener = 1`, `Client = 2`, `Pty = 3`,
`Exit = 4`, `Timer = 5`, `Wake = 6`. `Exit` is a `pidfd`; see
[artm-pty](../artm-pty/SPEC.md) for why exit arrives as an fd rather than a
signal. `Timer` and `Wake` are singletons: one `timerfd` drives the frame tick
and every deadline, one `eventfd` wakes the loop from worker threads and the
signal handler.

A word that does not decode to a known kind yields `None`. The daemon logs and
drops such an event; it must never guess. A zero word is never a valid token.

## Geometry

Columns and rows are `u16` because no terminal is larger and the saving matters
in `Cell`-adjacent structures. Required properties:

- `area()` widens to `usize`, so a 65535×65535 size cannot overflow.
- `right()`/`bottom()` widen to `u32`, so edges cannot overflow at `u16::MAX`.
- Splits **clamp** rather than overflow, and the results exactly tile the
  original — no gaps, no overlap, nothing escaping the parent. The layout tree
  in [artm-session](../artm-session/SPEC.md) rests on this.
- Empty rects never intersect anything, including themselves.
- `Region` indexes rows with `i64`, where row 0 is the top of the viewport and
  `-1` is the most recently scrolled-out line. `top` inclusive, `bot` exclusive.

## The error type

One error enum crosses crate boundaries: `Io`, `Protocol`, `NotFound`,
`WouldBlock`, `Capacity`, `Unsupported`, `Config`, `Refused`. It is deliberately
small. Richer context belongs in `tracing` spans, not in nested enums nobody
matches on.

Three variants carry policy rather than information:

- **`WouldBlock`** is not a failure. Callers on the epoll thread read it as
  "re-arm and move on", and must never log it as an error. `is_would_block()`
  recognises it through an `Io` wrapper too, because `EAGAIN` arrives both ways.
- **`Capacity`** means a bounded buffer filled. Output paths respond by dropping
  and resyncing; input paths respond by failing loudly, because dropped
  keystrokes are worse than a visible error.
- **`Refused`** means a safety rule stopped a destructive operation, and the
  string **names the rule**, so the user learns which invariant blocked them
  rather than that something went wrong.

## Task state

`TaskState` lives here rather than in whichever crate decides it, because
several crates must agree on it: artm-proto puts it on the wire, artm-run
decides it, artm-shell reports what the shell did, and artm-term renders it. One
definition, no conversions.

Eight states: `Starting`, `Working`, `Idle`, `AwaitingInput`, `Stalled`,
`Finished`, `Failed`, `Killed`, plus `Unknown`.

- **These are facts, not guesses.** artm is the harness: it dispatched the
  command, it holds the turn decision, and it read the exit status out of band.
  `AwaitingInput` means the model returned a question, not that a rule matched a
  prompt-shaped line on a screen.
- **`Unknown` is a first-class answer**, not an error, and it survives for
  exactly one case: a shell whose framing broke, which artm-proto reports as
  `Reason::FramingLost`. artm would rather say "I cannot tell" than assert
  something false about a run someone is relying on. It is also the `Default`,
  so a state nobody has set yet reads as unknown rather than as `Starting`.
- **`Finished` is deliberately not terminal.** A finished run can be resumed:
  answering it puts it back to work. Only `Failed` and `Killed` are terminal.
- `AwaitingInput` is the state the whole product exists to surface.
- Every state has a distinct glyph, because they share a status bar.

`Confidence` orders `Low < Medium < Certain` and records how directly a fact was
observed, not how much a classification is trusted — an exit status read out of
band is `Certain`, a turn's text recovered from a rendered screen is not.
Consumers choose their own threshold: a status bar shows a `Low` reading and
says so, a desktop notification does not fire on one. `Urgency` decides how
loudly a change is announced. `OutcomeClass` distinguishes a clean exit from an
interrupt (typically 130) from a signal.

## Open decisions

- `bitflags` and `smallvec` are declared dependencies of this crate and unused.
  Either a flags type and a small-vector field materialise here, or both
  dependencies come out. The workspace manifest commits to a dependency
  ceiling, so this is not cosmetic.
