# artm-session — specification

**Status: to-be.** The session, window and pane model, and the layout algebra.
For what exists today, see [README.md](README.md).

## Scope

Sessions, windows, panes, the layout tree, and the registry of live sessions.

Pure data and pure logic: **no syscalls, no I/O**. A pane holds an opaque
[`PtyHandle`](../artm-pty/SPEC.md#handles-and-recycling) but never calls through
it. That is what lets the layout algebra be property-tested exhaustively without
forking a single process, and it is a constraint on this crate, not an accident
of its current state.

## The tiling invariant

Everything else here rests on one property:

> For any area, the rects computed for the live panes **exactly tile** it. No
> overlaps, no gaps, no pane outside the area.

This is enforced by a property test over random sequences of splits, closes,
resizes and normalisations — not by inspection. A layout bug does not produce an
error; it produces a corrupted screen, which is why the invariant is checked
rather than argued.

Geometry is integer and clamped
([artm-core](../artm-core/SPEC.md#geometry)). Odd sizes must still tile
exactly: the remainder goes somewhere deterministic rather than being lost.

## Layout algebra

- A **same-axis split becomes a sibling**, not a nested split. Nesting on every
  split would make a row of four panes four levels deep, and resize behaviour
  would depend on the order they were created in.
- A **cross-axis split nests**, because that is what the user asked for.
- **Closing collapses single-child splits**, so the tree does not accumulate
  degenerate nodes over a long session.
- Closing **reassigns the freed space** rather than shrinking the total.
- Closing the **last pane is refused** — a session with no panes is not a state
  artm has a screen for. The refusal is a
  [`Refused`](../artm-core/SPEC.md#the-error-type) naming the rule.
- **Resize moves weight** between siblings and may not **starve** a pane to
  nothing; resizing along the wrong axis does nothing rather than guessing.
- `equalize`, `swap`, `normalize` and pane cycling must all preserve the tiling.
  Cycling wraps in both directions. `normalize` flattens nesting without
  breaking the tiling.
- **Neighbours follow geometry, not tree position.** "The pane to my left" means
  the one occupying the space to the left, which is what a user means and is not
  always the tree sibling.

## Panes

A pane is one terminal owning one pty, with a kind: a plain shell, or a viewer
that artm renders itself.

- **Title precedence is fixed**: an explicit user name, then the OSC title the
  program set, then a default derived from the kind. A user who named a pane
  must not have that name overwritten by a program.
- **A pane holds an agent exactly when it holds a run.** There is no agent
  *kind*: there used to be, meaning "artm's own turn loop renders here and
  there is no pty", and that kind of pane stopped existing when the harness
  became a process of its own
  ([ADR-0038](../artm-agent/SPEC.md#adr-0038--the-harness-is-a-process-and-its-interface-is-a-chat)).
  An agent is a child in a pty like any other child, so the fact that
  distinguishes its pane is the `run` field — which `artm-proto`'s
  `PaneSummary` already puts on the wire — and not a second copy of it buried
  in a kind that could disagree.
- A viewer pane names a view that something still owns. There is no cache report
  and no MCP status view, because the pivot deleted both of those subsystems.
- Feeding output marks the pane **dirty**; the daemon's frame tick consults
  that rather than diffing every pane every tick.
- A pane is **alive until it records an exit**, and an exit is a recorded fact,
  not an inference from a failed read.

## Windows and sessions

- A session is detachable and **survives client exit**. That is the whole point
  of the daemon split; nothing in this crate may assume a client is attached.
- A new session starts with one window and one pane.
- **Zoom** makes one pane take the whole area. Splitting **cancels zoom**,
  because otherwise the new pane is invisible and the user thinks the split
  failed.
- Closing the last pane of the last window is refused, as above.
- Closing moves focus to a **surviving neighbour**, chosen by geometry.
- Resizing a session resizes **every visible grid**, so a reattach at a new size
  cannot leave a stale pane.
- Memory accounting sums the panes, so "what is this session costing" is
  answerable without sampling the allocator.

## The registry

Naming is a user-facing surface and is specified tightly:

- Duplicate names are **refused**.
- Unnamed sessions get **typeable numbers**, not UUIDs.
- Lookup accepts a name, an `id:` form, or a bare number.
- An **explicit numeric name wins over slot lookup**, so a user who named a
  session `3` gets that session.
- An explicit name colliding with an auto-generated name is refused rather than
  shadowing it.
- `most_recent` tracks **activity, not creation**, because that is what
  `artm attach` with no argument should pick.

The registry also answers the cross-cutting questions the agentic layer asks:
which sessions use a given worktree, which panes live inside a path (both needed
by [worktree removal](../artm-worktree/SPEC.md#worktree-removal-rails)), where a
pane is across all sessions, and how many runs are in each state.

Detaching a client removes it **everywhere** — no dangling client ids in
windows the client happened to be viewing.

## Open decisions

- `Registry`, `Session` and `Window` are owned by
  [artmd](../artmd/SPEC.md) now: every session, pane and layout the daemon
  serves is one of these, and the client sees them only as `artm-proto`
  summaries. What is still unexercised is the *window* half — nothing creates a
  second window in a session, so the layout algebra is tested here and never
  driven there.
- `tracing` is a declared dependency and unused; `smallvec` is used by
  `layout.rs`.
