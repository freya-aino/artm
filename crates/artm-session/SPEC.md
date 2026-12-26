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
resizes, swaps, equalisations and normalisations — not by inspection. A layout
bug does not produce an error; it produces a corrupted screen, which is why the
invariant is checked rather than argued. The same test holds the three
invariants that travel with it: **no pane is lost, none is duplicated, and
focus never names a pane that is not in the layout.** Every one of these
operations is integer division with a remainder to place, and the cases that go
wrong are the ones nobody would write down as an example — an area narrower than
the pane count, weights that have drifted over forty operations, a divider
already at its floor.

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
- **A resize in cells is the one a user asked for.** Weight is this crate's own
  currency and means nothing to a keymap, so `resize_cells` takes the area,
  finds the divider by the same cumulative arithmetic the layout is computed
  with, moves it by that many cells, and converts back — `delta` cells is
  `delta` cells however deeply the split is nested. `dir` picks the axis and
  whether the *named pane* grows is `(dir is Right or Down) == (delta > 0)`,
  which is `resize`'s convention: one sign convention in the crate, not two.
- **The floor is one cell, and it is in cells.** `MIN_WEIGHT` keeps a weight
  non-zero and that is not the same promise: a pane with weight 1 in 1000 still
  computes to zero columns in anything narrower than a thousand, and zero is the
  size that breaks things downstream — a grid refuses an empty size, so such a
  pane keeps the winsize it had and its shell wraps where nobody can see. A more
  comfortable floor would have to be abandoned on an area smaller than
  `panes * floor`, which this crate must still tile, and a rule that stops
  holding on a small terminal is worse than a small rule that always holds. A
  request past the floor **clamps** to it rather than being refused — a held key
  means "as far as it goes" — but a request that cannot move the divider at all
  says so.
- **Swap exchanges two panes and no rects.** Every rect stays exactly where it
  was and only the pane in it changes, which is also why focus is left alone:
  focus names a pane, so it follows the pane rather than the position.
- **Equalize is idempotent and always applies.** A window that is already even,
  or holds one pane, is even afterwards; refusing would make a user press `=`
  twice to find out nothing was wrong.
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
- A window serves swap, resize and equalize over **its own** layout: both panes
  of a swap must be in that window, because the tree is per window and moving a
  pane between trees is a different operation with different consequences for
  focus and for which window a pane reports itself in. A pane the window does
  not hold is a refusal, not a silent no-op, so the daemon can say so.
- Memory accounting sums the panes, so "what is this session costing" is
  answerable without sampling the allocator.

### Tabs

A window is a tab, and the tab order **is** `windows`' order:

- A new window is **appended**, never inserted, and arrives **active** with one
  pane in it. A window with no pane has no focus, and a tab the user cannot see
  is indistinguishable from a tab that was not created.
- Window ids come from one allocator in the [registry](#the-registry) and
  nothing is ever returned to it — the same rule pane ids follow, and for a
  second reason here — so ids increase with creation order and therefore with
  tab position. That is an invariant other components depend on,
  not an implementation detail: no wire type carries a window's *name* or its
  *position*, so a client infers tab order from the ids in a snapshot. Appending
  a window anywhere but the end would renumber the tabs a user can see.
- Cycling **wraps** in both directions and takes a signed count, because `<Tab>`
  is how you get round a session and a last tab that swallowed the key would be
  indistinguishable from a key that is not bound.
- Changing which window is active **cancels zoom**, for the reason splitting
  does: a zoom names a pane of the window it was made in, and carrying it across
  would hide every pane of the window you just moved to.
- Closing a window closes **every pane in it** and hands the pane ids back,
  because their children are not this crate's to end — a `Pane` holds a
  `PtyHandle` and never calls through it. The tab to the left of the gap becomes
  active, which is where every tabbed thing leaves you.
- Closing a session's **last window is refused**. This is the same rule as
  closing the last pane of the last window and must stay the same rule: a
  session with nothing in it is not a state artm has a screen for, and nothing
  in this crate may produce one.
- **Every window tiles its own area**, not only the active one. A tab is laid
  out the moment it is selected, so an inactive window with a broken layout is a
  screen that breaks when you switch to it. A pane belongs to **exactly one**
  window, and no window holds a pane the session has not registered: that is
  arithmetic, so it is property-tested rather than argued.

## The registry

### A pane id means one thing forever

**Pane ids come from one allocator in the registry, and no id is ever reused.**
That is a guarantee this crate makes to everything above it, not an
implementation detail:

- A `PaneId` is unique **across the daemon**, not within a session. It used to
  be the latter — every session had its own pane slot map, so the first pane of
  every session was `pane:0@1`, and `find_pane` searched a key space in which
  one id named as many panes as there were sessions.
- **Closing a pane returns nothing to the allocator.** The counter only climbs.
  So a closed pane's id resolves to *that pane is gone* and can never come to
  mean a different pane — which is the property that makes an id safe to hand to
  an agent, a shim or a script. A number spent on an operation that then failed
  is spent; a 32-bit slot space is cheap and a retargeted id is not.
- **It is minted before the session is borrowed**, by the caller, and handed to
  `split` and `new_window`. A session that numbered its own panes is exactly
  what the ambiguity was.
- `restore_pane_slot` resumes numbering where a previous process left off and
  **never moves backwards**, for the same reason `artmd`'s run counter does: a
  state file claiming less than has already been handed out is a stale write.
  A slot no id can be packed from (`u32::MAX`) is **refused**, and minting is
  fallible — `new_pane_id` returns `Error::Capacity` once the space is spent —
  rather than a panic on the next split that takes every session down with it.
- **Session ids follow the same rule.** They used to come from a slot map,
  which hands a freed slot back and started at `sess:0` on every daemon start,
  so a persisted run record's session id came to denote the first session the
  next daemon made. They now come from a never-reused counter that `artmd`
  persists and restores through `next_session_slot` / `restore_session_slot`.
- **Nothing on the wire changed.** A `PaneId` is the same packed `u64`
  ([artm-core](../artm-core/SPEC.md#typed-ids)) it always was, with generation 1
  and an ever-climbing slot, so `Display` is still `pane:7` and no golden byte
  moved. The fix is *where the number comes from*, not how it is encoded, which
  is why it cost no protocol minor.
- **`find_pane` is therefore correct**, and is still not an authorization.
  `artmd` resolves a pane through the session the asking client is attached to,
  and that attachment *is* the access check; unique ids are not permission to
  name somebody else's pane, and a client naming a real id for a session it is
  not attached to gets `NotFound`.

This is arithmetic, so it is property-tested rather than argued: over random
create, split, new-window, close and kill sequences across several sessions, no
id is ever issued twice and no two live panes share one.

Naming is a user-facing surface and is specified tightly:

- Duplicate names are **refused**.
- Unnamed sessions are named after **the folder they are in** — the last
  component of `cwd`, sanitized to what a name may hold, de-duplicated with a
  numeric suffix (`artm`, then `artm-2`). They used to get typeable numbers
  (`0`, `1`, `2`), and the argument was that `artm attach 3` has to be typeable;
  the result was a product whose status row said `0` while its sidebar said
  `artm`, which is two names for one thing and one of them carries no
  information. See
  [ADR-0043](../../SPEC.md#adr-0043--a-sidebar-row-is-a-dot-a-name-and-where-the-work-is).
- **A bare number still resolves**, against the listing's order, which is the
  half of the numbering argument worth keeping: `artm attach 3` works whatever
  the sessions are called.
- A folder whose name is already taken, or which sanitizes to nothing (`/`, a
  path of separators), falls back to the numbering — it is a fallback now
  rather than the rule, and the name it produces is still typeable.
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
pane is across all sessions — exactly one can answer, see above — and how many
runs are in each state.

Detaching a client removes it **everywhere** — no dangling client ids in
windows the client happened to be viewing.

## Open decisions

- `Registry`, `Session` and `Window` are owned by
  [artmd](../artmd/SPEC.md) now: every session, pane and layout the daemon
  serves is one of these, and the client sees them only as `artm-proto`
  summaries. The *window* half is exercised now: `artmd` serves
  `LayoutOp::NewWindow`, `SelectWindow`, `CycleWindow` and `CloseWindow`, so a
  session's second window is something a keystroke produces. What a window still
  has that nothing reads is its **name** — `artm` draws tabs by position,
  because no wire type carries the name and a field for one would be a breaking
  change under postcard. Naming a tab is a message of its own when somebody
  wants it.
- `tracing` is a declared dependency and unused; `smallvec` is used by
  `layout.rs`.
