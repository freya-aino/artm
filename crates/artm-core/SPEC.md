# artm-core — specification

**Status: to-be.** This document states what this crate is *for* and what must
hold of it. For what exists today, see [README.md](README.md).

## Scope

The shared vocabulary every other artm crate agrees on: typed ids, terminal
geometry, the one error type that crosses crate boundaries, task state, and the
generational slot map the daemon's correctness depends on.

This crate performs **no I/O and makes no syscalls**, and never will. That is
not an aesthetic preference: it is what makes the slot map and the id packing
testable as pure logic, and that is where the daemon's nastiest bug class
lives. `unsafe_code` is `forbid`den here with no exceptions.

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
  8 bytes. An id is cheap enough to put on the wire or in a JSON state file.
- **Ids are never reused**, even though slots are, because the generation
  differs. A `RunId` written into `state.json` must never later refer to a
  different run. This is a persistence guarantee, not an optimisation.
- **`Display` is `prefix:slot`** — `pane:3`, not a UUID — because a user types
  these at a prompt. The generation is deliberately hidden from `Display`: only
  one generation of a slot is ever live, so showing it would be noise. `Debug`
  shows it, because a developer debugging aliasing needs it.
- **Serde is transparent**: an id serialises as its packed integer, nothing more.

## The slot map

`SlotMap<K, V>` exists in artm rather than as a dependency for one reason: artm
hands its keys out — over the wire to clients, and into `state.json` — and must
detect a stale one addressing a recycled slot. The failure it prevents is
specific: a pane dies, its slot is reused by a new pane, and a request naming
the dead pane writes into the live one.

The rationale used to be narrower. The hand-written `epoll` loop stored keys
*inside* `epoll_data`, so the hazard was a queued event for a dead fd. That loop
is gone — [ADR-0033](../../SPEC.md#adr-0033--tokios-current-thread-scheduler-with-a-localset)
— and the hazard is not: it moved from the kernel's event queue to every id artm
has ever published, which is strictly more places.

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
- Insert panics only on exhaustion: more than `u32::MAX` slots, or a generation
  past `u16::MAX`. Both need four billion live panes or 65 535 insert/remove
  cycles on one slot respectively.

## epoll token packing — deleted, 2026-12-12

This section used to require an `EpollToken` type: `epoll` returns one 64-bit
word per event, and artm packed fd kind, slot and generation into it so the
daemon needed no side table keyed by raw fd. Six kinds had stable
discriminants — `Listener`, `Client`, `Pty`, `Exit`, `Timer`, `Wake`.

**The type is gone and so is the requirement.**
[ADR-0033](../../SPEC.md#adr-0033--tokios-current-thread-scheduler-with-a-localset)
replaced the hand-written loop with tokio's current-thread scheduler, and a word
nobody packs needs no packing rules. `artm-core::token` survived that ADR by a
commit and then by several more: 134 lines and five tests that no crate outside
the module referenced, re-exported from `lib.rs`, still opening with a paragraph
about a mechanism the daemon does not have. It is deleted rather than kept
against a future need, because nothing distinguished "kept deliberately" from
"forgotten" and a reader rebuilding the daemon's design out of this crate was
rebuilding the one from two ADRs ago.

What the daemon waits on is now described in one place, by
[artmd](../artmd/SPEC.md#the-event-loop), which also keeps the six-kind table as
the design to return to if a pane ever needs sub-frame latency. The
stale-generation rule the packing supported is unaffected: it is enforced by the
slot maps above, which is where it always actually lived.

Exit is still a `pidfd` rather than a signal — see
[artm-pty](../artm-pty/SPEC.md#exit-is-an-fd-not-a-signal), which is the live
statement of that decision.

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
  The signed row is **load-bearing on the wire**: a `DaemonMsg::Snapshot` whose
  `region.top` is negative is a window of a pane's history, and the sign is the
  only thing that distinguishes it from live state. Scrollback therefore needed
  no message of its own — see
  [artm-proto](../artm-proto/SPEC.md#scrollback-rides-snapshot-and-spends-nothing).

## The error type

One error enum crosses crate boundaries: `Io`, `Protocol`, `NotFound`,
`WouldBlock`, `Capacity`, `Unsupported`, `Config`, `Refused`. It is deliberately
small. Richer context belongs in `tracing` spans, not in nested enums nobody
matches on.

Three variants carry policy rather than information:

- **`WouldBlock`** is not a failure. Callers on the daemon's loop thread read it
  as "re-arm and move on", and must never log it as an error. `is_would_block()`
  recognises it through an `Io` wrapper too, because `EAGAIN` arrives both ways.
- **`Capacity`** means a bounded buffer filled. Output paths respond by dropping
  and resyncing; input paths respond by failing loudly, because dropped
  keystrokes are worse than a visible error.
- **`Refused`** means a safety rule stopped a destructive operation, and the
  string **names the rule**, so the user learns which invariant blocked them
  rather than that something went wrong.

**A ninth variant is specified and not built: the environment did not hold what
the configuration pointed at.** `Config` currently carries both "this file is
wrong" and "this file is right and the machine is not set up", and those are
different facts to a caller:
[ADR-0045](../../SPEC.md#adr-0045--artm-agent-opens-before-it-can-fail) routes
one to the shell and the other into an interface that opens anyway, which it
cannot do while both arrive as `Config`. The case that forced it is
`artm_run::resolve_credential`, which reports a `$ANTHROPIC_API_KEY` that is
simply unset as `invalid configuration`; `bwrap` not being installed is the same
class. The requirements on it, whatever it ends up called:

- It means **the configuration is valid and the machine does not satisfy it**.
  A key that is not a key, a TOML file that does not parse and a value out of
  range all stay `Config`.
- Its string names **what is missing and where to put it**, the way `Refused`
  names its rule.
- **A caller routes on the variant and never on the message text**, which is
  what makes this a type change rather than a rewording.

## Task state


**One glyph vocabulary for the workspace, and it is `TaskState::glyph`.** The
status bar, `artm dash`, the pane borders and the sidebar all draw from it. They
did not always: the client kept a second table and had `Starting` and `Idle` the
other way round, so a single run drew as `○` in one place and `◌` in another.
The assignment here is the one that reads — `◌` is a dotted circle, a thing not
yet formed; `○` is an empty one, a prompt with nobody at it — and a consumer that
needs something this enum cannot say, such as *a finish nobody has looked at*,
adds its own glyph beside this table rather than forking it.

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
  dependencies come out. The hard ceiling that made this urgent was retired with
  [ADR-0034](../../SPEC.md#adr-0034--retire-the-zero-c-invariant-and-the-dependency-ceiling),
  but the rule that replaced it is sharper about exactly this case: a dependency
  with no consumer is the cheapest kind to spend.
