# artmd — specification

**Status: to-be, and largely built.** This document states what the daemon must
be; [README.md](README.md) states what it is, and names the places they
disagree — the event loop's shape, PTY readiness, `catch_unwind`, and now
[the run's cgroup](#the-runs-cgroup-and-the-host-probe), which is
specified here and unbuilt there.

Everything below is already constrained by code that exists: the ids and slot
maps in [artm-core](../artm-core/SPEC.md), the protocol in
[artm-proto](../artm-proto/SPEC.md), the session model in
[artm-session](../artm-session/SPEC.md), and `DaemonConfig` in
[artm-config](../artm-config/SPEC.md). The daemon is the consumer of all four.

## Scope

One process that owns the pty for every pane, runs terminal emulation, holds
session state, decides run state, and serves clients over a unix socket.

Sessions **survive client exit**. That is the reason the daemon exists, and it is
the premise behind `DaemonExitPolicy::Keep` being the default: losing an hour of
agent work to a daemon restart would be worse than leaving an orphan process.

## The event loop

> **Superseded in its mechanism, kept in its substance.**
> [ADR-0033](../../SPEC.md#adr-0033--tokios-current-thread-scheduler-with-a-localset)
> replaced the hand-written `epoll` loop with tokio's current-thread scheduler
> and a `LocalSet`, because a run makes an HTTPS call to a model provider and
> `reqwest` is not something one `epoll` loop drives. **One thread still owns
> all mutable state and there is still no locking**, which was always the
> substance of this section.
>
> What that costs, concretely: `EpollToken` and `TokenKind` in `artm-core` were
> left with no consumer, and the stale-generation rule below is enforced by the
> slot maps rather than by token decoding. Those two types have since been
> **deleted** —
> [artm-core § epoll token packing](../artm-core/SPEC.md#epoll-token-packing--deleted-2026-12-12)
> records what they required — so the table below is the only description of the
> six fd kinds left in the tree. It is kept because it is still the right
> description of *what the daemon waits on*, and because the day a pane needs
> sub-frame latency it is the design to come back to.

**Single-threaded `epoll`.** One thread owns all mutable state; there is no
locking and no async runtime. Six fd kinds, distinguished by a packed token and
nothing else — no side table keyed by raw fd:

| Kind | Readable means |
|---|---|
| `Listener` | A client is connecting |
| `Client` | A client sent bytes |
| `Pty` | A pane produced output |
| `Exit` | A child exited (`pidfd`); reap with `waitid` |
| `Timer` | The frame tick, or a deadline expired |
| `Wake` | A worker thread or the signal handler wants attention |

Requirements:

As built, the first five rows are tokio's reactor and its `interval`, and the
sixth is a channel. `Pty` is the one row that is *not* a wake-up: panes are
drained on the tick. See README.md for why, and for what it costs.

**A pane is drained until its pty would block, within a budget.** Each tick
reads a pane until `EAGAIN`, EOF or `PTY_TICK_BUDGET` (1 MiB) bytes, whichever
comes first — never "until the first short read", which on a pty is every read:
a master hands over about 4 KiB per `read` whatever the buffer. The budget is
what stops one pane that writes without pause from starving the others and the
frame. A child that has been **reaped is drained to EOF** — bounded by
`PTY_EXIT_DRAIN` (16 MiB) — **before** its pty is closed, because the output a
process prints on its way out (the compiler error, the test summary) is exactly
what somebody is waiting to read, and closing the master discards it.

- **One `timerfd`** drives the frame tick *and* every deadline
  (`shell.turn_deadline`, `run.stalled_after`, `run.retain` sweeps). Not a timer
  per concern. The list used to say "debounce windows"; there is no debounce any
  more, because a state change is now a fact artm already holds rather than a
  verdict worth waiting to see repeated.
- **One `eventfd`** is the only way anything off-thread gets the loop's
  attention — including the signal handler, which therefore needs to be nothing
  more than a write.
- A token that does not decode to a known kind is **logged and dropped**, never
  guessed at.
- A stale generation on a decoded token means the event belongs to a dead pane
  whose slot was recycled: drop it. This is the bug class
  [the slot map](../artm-core/SPEC.md#the-slot-map) exists to make detectable.
- Every call into a pty is non-blocking; `WouldBlock` means re-arm and move on.

## One bug must not cost hours of agent state

> **Not implemented.** The profile sets `panic = "unwind"` for this and the
> requirement stands; what exists is a process that dies on a panic and a
> `state.json` that the next one reads. The reason it was left is in README.md:
> `catch_unwind` around `Daemon::handle` resumes on a `Registry` that may be
> half-updated, and deciding what that means is the work, not the wrapping.

The release profile sets `panic = "unwind"` deliberately, because the daemon
**wraps per-client and per-pane work in `catch_unwind`**. A terminal-emulation
bug in one pane, or a protocol bug with one client, must not destroy the state
of every other session in the process.

A caught panic must: log with the pane or client identity, mark that one pane
broken (or disconnect that one client), and leave everything else running.

## Serving clients

- Listen on
  [`socket_path()`](../artm-proto/SPEC.md#the-major-version-lives-in-the-socket-path),
  which contains the protocol major version, guarded by `lock_path()` so two
  daemons cannot race for one socket.
- Run the handshake in the specified check order, authorisation first.
- **Say which build this is.** `HelloOk`'s `daemon_version` and `--version` are
  `DAEMON_VERSION`, `0.1.3+<id>`, the id from the build script this crate
  shares with artm. The client holds it against its own and says so when they
  differ; see artm's
  [build identity](../artm/SPEC.md#build-identity-a-daemon-from-another-build-is-said).
  The socket is bound once, at start, so its file's age is this daemon's age,
  which is how a client says how old it is without asking.
- Honour the negotiated feature set per client: a client without `SCROLLBACK`
  must not be sent scrollback.
- Give each client **lanes, not a queue**: a reliable lane that is never
  dropped and whose overflow disconnects that client, and a capacity-one render
  slot. Never grow, never block a pane's reader, and never answer a slow client
  with more bytes than the frame it could not take. See
  [the frame tick](#the-frame-tick) and
  [backpressure](../artm-proto/SPEC.md#backpressure).
- **A connection that fails on a write ends the same way one that fails on a
  read does**: the daemon is told the client is gone. Which half of a dead
  socket is noticed first is a race, and a client the daemon still thinks is
  attached is a client it keeps computing frames nothing will ever deliver.
  **Every** way a handshaken connection ends sends that `Gone`, including an
  error that used to leave the task with `?`.
- **A protocol error ends the connection**, after the client is sent an
  `Error` saying why. Carrying on is not an option: the bad frame is never
  consumed, so every later read would report it again while the reader's buffer
  grew with whatever the client kept sending.
- **A write waits for the socket at most `FLUSH_STALL` (30 s) without
  progress**, and not at all once the loop has dropped the connection. A client
  that has stopped reading otherwise holds its task in `writable()` forever,
  never noticing it was disconnected and never sending `Gone`.
- Publish the event stream with resumable sequence numbers, so a monitoring
  client can reconnect without replaying the world.

## A session's lifetime, and the one teardown

A session ends in exactly two ways, and **both go through one function**,
`Daemon::close_session`:

1. somebody killed it — `ClientMsg::KillSession`;
2. its **last pane exited**, so it ended itself.

A session's end is seven things, and the reason there is one teardown is that
seven is seven chances for two code paths to disagree. Every surviving child is
killed with the grace; every run in it that is still going is concluded with an
outcome, so an `artm wait` is answered rather than left blocked on a session
that no longer exists — and a run that had already ended (`Finished`, `Failed`,
`Killed`) keeps the outcome it ended with, rather than having a `Success`
rewritten as `UserAbort`; each run's cgroup leaf is queued for reclaim *after* the kill grace,
never now; every attached client is detached and told why if it negotiated
`Features::DETACH_REASON`; the session leaves the registry; `areas`,
`pending_size` and `winch_nudge` drop their entries; and `idle_since_ms` is set
the moment the registry empties.

### Why a session ends when its last pane exits

Typing `exit` in the only shell of a session used to **freeze artm**. The pane
exited, the daemon kept the session, a bare `artm` reattached to it, and no key
artm serves creates a pane — so the user sat looking at a dead session with
nothing to type into. Ending the session detaches them; because the teardown
sets `idle_since_ms` when the registry empties, the daemon then shuts down on
its idle timer. The daemon going away is **part of the cure**, not a side
effect of it: `exit` in your last shell ending the whole thing is what a user
typing `exit` means.

The condition is **every pane has exited**, never *no panes left*. artm keeps an
exited pane in the registry on purpose — that is what `PaneExit` names and where
the final scrollback lives — so a session's pane count never reaches zero, and a
rule phrased that way would never fire at all.

The question is asked **after** a pending restart has been applied and reads its
result. A restart puts a live child back into the pane that just lost one, so a
session asked before it would tear down a pane that was about to be refilled.

### The held state: a session that is still holding output

An agent's pane exits **when the agent finishes**. Under the rule alone, a
worktree session holding one finished agent would delete itself, and its
scrollback, at the instant the work completed — destroying exactly the output
the user was waiting for. That is a worse bug than the freeze. So:

> A session whose last pane has exited is **held** while it is still holding
> output nobody has read, and ends when it is not.

A held session is an ordinary session with every pane exited:

- it **stays attachable**, which is the entire reason it is held — reading the
  output is the point, and attaching shows the final scrollback;
- `artm ls` lists it as an ordinary row: its exited panes are still counted,
  `attached` is zero, and its run states carry the `✓` of the finish. Nothing
  marks it as held, because saying so would mean a new field on
  `SessionSummary`, whose fields are positional on the wire;
- it ends with `artm kill`, like any other session.

**The hold is currently coarse, and the daemon cannot yet make it finer.** The
concept it wants is the client's `RowStatus::Unseen` — `Finished ∧ ¬seen`, the
`◆` glyph for a finish nobody has read — but **seen-ness is the client's and
never the daemon's**: it is a fact about a person in front of a screen, there is
no field for it on a run record, no `ClientMsg` carries it, and one client
looking must not clear another's. So the daemon asks the question it *can*
answer — has this session ever hosted a run — which is the same rule with
seen-ness pinned to "never seen". It errs only towards holding, so it can never
delete output; what it cannot do is **release**.

The cost, stated plainly: a session that has ever hosted a run never ends
itself, even after its output has been read, and can sit held indefinitely if
nobody ever looks. That is what artm did before this rule existed, so it is not
a regression — it is a cure that does not reach that case yet. Releasing a held
session the moment its finish is read needs seen-ness to reach the daemon, which
is a protocol addition and is an open decision rather than a done one.

## Session geometry

A session has **one** size, and the daemon owns it. An `Attach` or a `Resize`
from any attached client replaces it: the session's layout is rebuilt at that
size, every pane's grid and pty is resized to match, the epoch is bumped so
deltas computed for the old geometry are discarded rather than applied, and
every attached client is sent the new layout and fresh snapshots. The size a
client sends is **the pane it is showing**'s and not its terminal's, because
the pane layout is the client's own and the daemon knows nothing about it.

**A client's size is clamped to `MAX_COLS` × `MAX_ROWS` (1000 × 500)** where
it arrives — `CreateSession`, `Attach` and `Resize` — and again where it is
applied. It is a number off the wire that becomes an allocation in every pane,
and a single `Resize` to 65535 × 65535 used to ask for tens of gigabytes: an
OOM, which on a host with `systemd-oomd` can take the terminal's scope with it.
Clamped rather than refused, because a client on an absurdly large terminal can
do nothing useful with an error; it gets a session that fits in the corner of
its screen. No real terminal comes near either bound.

This is the "last client to resize wins" rule, stated because its consequences
are easy to meet and hard to guess at:

- Two clients of different sizes do not converge on a compromise and do not
  fight either. Each sends a size only when its own terminal changes, so the
  most recent one governs and the other sees a session that does not fit its
  column. tmux's alternative — the smallest attached client wins, with the
  others letterboxed — is a different policy, not a bug fix, and choosing it
  belongs to this crate's own pass rather than to a client-side change.
- A client whose terminal *is* a pane of the session it resizes has closed a
  feedback loop: the size it measures next is the one it just sent, divided by
  three. The session collapses in two rounds and sticks there. The daemon cannot
  detect this — it has no idea which pane a client is running inside — so the
  refusal lives in the client, keyed on the `ARTM_SESSION` the daemon exports.
  See [artm's SPEC](../artm/SPEC.md#nesting).

The size is a **record**, not an inference. It used to be read back out of the
first pane's grid, which is the whole area only until something splits — after
one split that grid is half the screen, so the next layout operation laid the
session out in half a terminal and the one after that in a quarter. The daemon
remembers what it was last given and lays out in that; a session no client has
sized yet falls back to the old inference, because a restored session's grids
are the only record of a size anything was ever shown at.

### A resize storm collapses to one applied size

A client dragging a window edge emits a resize per mouse event. Applied on
arrival, each one costs a grid reallocation in **every** pane of the session, an
epoch bump, and an authoritative snapshot to every attached client — so a
one-second drag costs sixty rebuilds of a screen nobody is ever shown, and
pushes sixty `SIGWINCH`es at a full-screen child that will redraw for each.

So the daemon holds **a slot per session, not a queue**: `Resize` writes the
size and returns nothing, and the frame tick applies whatever the slot holds.
The size written last before the tick is the one applied and the ones before it
are discarded unread. A queue would pay for every intermediate size; dropping
the storm would leave the session at a size its client is not. A slot does
neither, and it costs the resize at most one frame of latency.

Returning nothing is not a protocol change: a resize to the size the session
already is has always returned nothing, so a client that waited for a reply here
was already broken. An `Attach` still resizes **synchronously**, because the
snapshots that follow it must already be at the new geometry, and it clears the
slot — a size queued by the attachment that has just ended describes a screen
nobody is looking at.

### A reattach nudges the children into repainting

A full-screen child — an editor, a pager, a TUI agent — draws on `SIGWINCH` and
otherwise assumes its screen is still what it last drew. A client that detaches
and reattaches at the **same** size gets no `SIGWINCH` at all, because the
resize correctly finds nothing to change: the daemon's grid is right and the
client paints from the snapshot, but the child never redraws, so whatever it was
holding off-grid stays gone until the user resizes the window by hand.

The fix is to change the winsize and change it back: rows − 1, a pause, then
rows. **The pause is the part that cannot be copied literally.** A sleep in
`attach` would sit on the one thread that drains every pane, so one client
reattaching would stall every other session's output for its duration. So the
first half is armed in `attach` — one `tcsetwinsize` — and the restoring half
runs from the **frame tick** `NUDGE_MS` later. Nothing waits, and no pane's I/O
path is behind a sleep.

The daemon's own grids are deliberately untouched by both halves: this is a pair
of `SIGWINCH`es aimed at the child, not a geometry change, so no epoch is bumped
and no client is told anything. A pane one row tall is skipped, having no row to
spare.

### Layout operations

Every `LayoutOp` the wire can carry is served: `Split`, `Close`, `Focus`,
`FocusDir` and `Zoom` change which panes there are or which one is looked at,
and `Swap`, `Resize` and `Equalize` change where they are.

- **`Swap`** exchanges two panes of one window, leaving every rect exactly where
  it is. Focus is not moved, so it follows the pane rather than the position: a
  user swapping the focused pane is moving the thing they are working in.
- **`Resize`'s `delta` is in cells**, not in the layout tree's weight. A count
  from a keymap means columns or rows, and only the area the session is laid out
  in can say what a column is worth in weight. `dir` picks the axis; whether the
  named pane grows is `(dir is Right or Down) == (delta > 0)`, which is
  [artm-session](../artm-session/SPEC.md#layout-algebra)'s existing convention
  and not a second one.
- **`Equalize`** is always applied, including to a window that is already even
  or holds one pane: `=` asks for an even layout, which is then true either way,
  and a refusal would make a user press it twice to learn that nothing was
  wrong.
- Every one of them is followed by the same work a split is: geometry
  recomputed, **every pane's grid and pty resized**, the epoch bumped, and
  `Attached` plus fresh snapshots sent to every attached client. A pane whose
  rect grew and whose child was not told its winsize is a shell wrapping at a
  column the user cannot see.
- A pane the attached session's window does not hold — including one named by a
  perfectly valid id belonging to *another* session — does not apply, and the
  refusal names the op. Pane ids used to be per session, so that refusal was
  partly a disambiguation; a `PaneId` is unique across this daemon now, so it is
  purely an access check, the same way a `WindowId`'s is. Resolving through the
  attachment is the only path a client has to a pane, which is what keeps the
  lookup and the check one thing.

Every pane is told the session it belongs to through `ARTM_SESSION`
(`artm_proto::SESSION_ENV`), carrying the session's **name**. That is a contract
with the client and not a convenience: a daemon that exported the id, another
variable, or nothing at all would silently turn the nesting refusal off, and the
symptom would not be an error but a terminal nobody can type into.

## Scrolling: whose position it is

A session has one size and one grid per pane, and the daemon owns both. A
**scroll position is not part of either.** It is kept per `(client, pane)` on
`ClientState`, and the pane's grid never moves.

The alternative — a position on the pane — fails the same test session geometry
passes: two clients are attached to one session, and one of them pressing
page-up would drag the other's screen backwards through the transcript with
nothing on that screen to explain it. Geometry is the daemon's because a grid
has to have *one* size; a view is the viewer's because a read of a grid costs
nothing and can be two different reads at once.

What that buys, and what it costs:

- A client scrolls, and no other client is sent anything at all. The pane keeps
  printing for everyone.
- The position is stored as an **anchor into the history** — the absolute count
  of lines that have ever left the viewport, minus the offset — and not as an
  offset from the live bottom. An offset would be a lie the moment the pane
  printed: the window would slide down the transcript and the user would watch
  what they were reading walk off the top while the daemon reported the same
  position. Anchored, the window holds still and the offset is what grows.
- The daemon does not push a refreshed window. A client whose scrolled view the
  pane has printed underneath sends `ScrollTarget::Lines(0)`, which is "serve
  the window where I already am": the daemon holds the position, so only the
  daemon can be right about it. One request per scrolled pane per frame, and
  only while something is scrolled.
- Every target is clamped to what the pane retains, and the reply's region is
  **what was served**. A scroll that hit the oldest retained line is an answer
  and not an error, because a page-up at the top of the history does nothing in
  every terminal there has ever been.
- A view belongs to an attachment: `Attach` and `Detach` both clear it. The
  snapshots that follow an attach are the live viewport, and a remembered
  position would have the daemon serving the past to a client painting the
  present.

## Tabs: whose window is active

**The active window is the *session's*, not the client's.** One client pressing
`<Tab>` moves every attached client's screen, and that is the decision rather than
a limitation of where the field happens to live.

The argument is [Session geometry](#session-geometry). A session has **one** size and the daemon
owns it; the layout is rebuilt at that size and only the **active window's**
grids and ptys are resized to match. A per-client active window would therefore
mean per-client geometry over one shared set of grids — two clients looking at
two windows, each of which the daemon would have to maintain at a different
size, over `Pane` objects there is exactly one of. That is not a field move; it
is a second session model.

**And the section directly above decided the other way, for state that costs
nothing.** A scroll position is the *client's*: it is an offset into a pane's
own history, two clients can read one grid at two anchors at once, and keeping
one per `(client, pane)` costs a couple of integers on `ClientState`. An active
window is not a read of anything — it decides which panes get the attachment's
size and which ptys are sent a `SIGWINCH` — so a per-client one is a per-client
*geometry*, which is the thing geometry's own section says a session has exactly
one of. The two answers differ because the two pieces of state differ in what
they cost to duplicate, and that is the test to apply to the next one: a view of
a grid is the viewer's, and anything that changes the grid is the session's.

It also has to agree with what is already shared. A session's **focused pane**
and its **zoom** are the session's today: `LayoutOp::Focus` from one client
moves the other's cursor, and nobody has argued that is wrong. A tab that was
private while the focus *inside* that tab was shared would be the inconsistent
answer — switching tabs would be invisible to the other client and then every
subsequent focus change would arrive for a window it is not looking at.

The cost, stated so it is not discovered: **two people on one session cannot
read two tabs at once.** The way to do that is two sessions, which is what the
sidebar is for. The consequence for a client is a rule rather than a
preference — a client must move its own cursor to the new window's focused pane
whenever an `Attached` reports a window it was not showing, including one
another client switched to. See
[artm's SPEC](../artm/SPEC.md#tabs-and-the-cursor).

What the daemon serves, and the refusals:

- `LayoutOp::NewWindow` appends a window with one pane and a shell in it, makes
  it active, and starts the shell in the **session's** directory rather than the
  focused pane's: a new tab is new work, while a split is a second view of the
  same work.
- `LayoutOp::SelectWindow` makes the window the message names active;
  `LayoutOp::CycleWindow { delta }` moves along the tab order, **wrapping**, and
  the arithmetic is the daemon's because the order is.
- `LayoutOp::CloseWindow` closes the window and every pane in it, and **ends
  their children** with the same ladder and grace `KillSession` uses — the pane
  records are gone from the registry afterwards, so that is the last moment
  anything knows the handles existed.
- A session's **last window is not closable**: `ErrorCode::Refused`, naming the
  rule. This is the same rule as artm-session's refusal of the last pane of the
  last window, and it must stay the same rule — a layout operation never
  destroys a session, `KillSession` does, and a user has to say so.
- A window of another session is a `NotFound`, resolved through the attachment
  like every pane is. A `WindowId` is unique across this daemon, so the lookup
  is not ambiguous; refusing it is an access check and not a disambiguation.
- A window op from a connection that did not negotiate `Features::TABS` is
  refused **out loud** with `FeatureNotNegotiated`, like `ListAgents` is.
  Applying it and answering with an `active_window` the client has no vocabulary
  for would be worse than refusing.

## The frame tick

At most one frame per client per tick, 60 Hz-ish. Per tick:

1. Advance every pane's kill ladder whose grace has expired.
2. Apply at most one coalesced resize per session.
3. Restore any reattach winsize nudge whose pause is up.
4. Drain readable ptys into their grids.
5. For each client, compute a delta per **dirty** pane only — the dirty set is a
   bitset indexed by slot, sized from `SlotMap::slot_capacity()`.
6. Coalesce screen updates.
7. Emit state transitions, which are **never droppable**.

Steps 1 to 3 are here rather than where they are asked for because each of them
is a **wait**, and the daemon has one thread. The tick is the only clock it
turns, so it is the only place a wait can be spent without a pane's I/O path
sitting behind it.

**Step 1 is not optional.** `artm-pty`'s `kill_tree` sends `SIGHUP` and
schedules the rest; a caller that never calls `escalate_kills` gets the hangup
and nothing else, which is a pane close that silently leaves a child behind
whenever that child trapped it. At 60 Hz this polls finer than the ladder's
graces. See [artm-pty](../artm-pty/SPEC.md#killing).

The tick rate and the coalesce window used to be `monitor.tick` and
`monitor.screen_coalesce`. They are **not configurable at this commit**:
`[monitor]` went with the classifier and `artm-config` v2 refuses the section
outright (`a_pre_pivot_section_is_no_longer_a_key_this_build_accepts`). The
requirement above is a requirement on the loop, not on a key; deciding whether
these become config again, and under which section, belongs to this crate's own
pass.

A pane producing 100 MB/s must cost 60 deltas per second, not 100 MB/s on the
socket. That property belongs to [artm-grid](../artm-grid/SPEC.md#adr-0005--transport-grid-deltas-not-raw-terminal-bytes);
the daemon's job is not to defeat it by queueing per write.

### A slow client is coalesced, never resynced

The delta is computed **once per pane** — `take_delta` resets the grid's damage,
so computing it per client would hand the second client an empty delta — and
then it is **staged per client**. Each client has its own baseline per pane, and
the baseline advances only when a frame has been **accepted for sending**. A
frame that could not be queued leaves the baseline where it was, so the ops stay
pending and the next frame that client receives is a correct delta from the last
frame it really got. Requirements:

- A client whose render slot is occupied is **not sent a frame and not sent a
  snapshot**. It is coalesced: it misses intermediate frames, and every frame it
  receives applies cleanly. Answering a client too slow to take a delta with a
  full grid is strictly more bytes and is the thing this replaces.
- **Computing a delta and adopting it as a baseline are two steps.** The second
  happens at the transport, in queue order, so a snapshot that follows a delta
  replaces the baseline that delta advanced — which is what the receiving mirror
  does with them.
- **A client's lag costs a screen, not a stream.** Coalescing is bounded: past
  the cap the pending ops are discarded and the pane owes a *repaint*, a delta
  carrying every row of the current viewport. A repaint is valid from any
  baseline, so it is still a delta and still travels on the render slot. A
  stalled client must never grow the daemon's memory, and unbounded
  concatenation would be exactly that.
- **A drained slot re-renders for that client.** A client that missed a frame
  gets the next one when its slot frees, not when the pane next happens to
  change — otherwise a shell that printed its last line and went quiet leaves
  that client a frame behind indefinitely. The re-render is for the client that
  needed it and for nobody else.
- **What still resyncs**, because these are not backpressure: a new attachment,
  an epoch change (a resize or a layout rebuild), a client asking for a snapshot
  after refusing a delta, and a frame the transport refused although it had said
  its slot was free.

### The lanes, and what bounds each

The outbound side of a connection is two structures with three semantics:

| Lane | Holds | Bound | Overflow |
|---|---|---|---|
| reliable | everything that is not a frame | 2 MiB of estimated bytes | **disconnect**, with a sentence |
| render | one frame | **one frame**, wherever it is sitting | refuse; the daemon coalesces instead |

- The reliable lane **never drops a message that carries state**. A client that
  cannot be told about a transition has a view that will be wrong indefinitely,
  so ending its connection is the honest outcome and reconnecting costs one
  snapshot. The single exception is a payload the protocol itself marks
  droppable — a metrics sample, a worktree status a later read supersedes.
- **2 MiB**, and the number is a decision. The lane cannot drop, so the only
  remaining bound is one that ends the connection; it is paid per client; and
  its traffic is replies, event batches and snapshots, which is dozens of
  snapshots or thousands of replies deep at this size. A client further behind
  than that is not slow, it is gone. herdr buffers 64 MB here, which is a budget
  for a daemon that would rather hold a client's whole session than let go of it.
- **Order is preserved against the reliable lane by demotion.** A snapshot, an
  `Attached` with a new epoch or a pane's raw passthrough bytes must not be
  overtaken by a frame computed before them, so queueing reliable traffic while
  a frame is pending moves that frame to the back of the reliable lane first. A
  demoted frame still counts as *the* frame in flight, or a client with chatty
  replies would accumulate one frame per reply.
- **Raw passthrough bytes are reliable traffic**, not droppable. A byte stream
  has no snapshot that repairs a hole in it, so a client that asked for one and
  cannot read it is disconnected rather than quietly corrupted.

## Run state

> **Superseded by the pivot, and not yet rewritten.** This section described
> the daemon sampling each agent pane and feeding a classifier — rendered screen
> tail, quiet time, CPU share, exit status, required-MCP liveness — and owning a
> `StateMachine` per run with debounce and flap windows. None of that exists.
> artm is the harness
> ([ADR-0030](../../SPEC.md#adr-0030--artm-is-the-harness-not-a-driver-of-harnesses)):
> it dispatches the command and reads the exit status out of band, so
> `TaskState` is a fact rather than a verdict, `MonitorConfig` is gone from the
> schema, and what the daemon owns per run is now only bookkeeping: the turn
> loop is a separate process
> ([ADR-0038](../artm-agent/SPEC.md#adr-0038--the-harness-is-a-process-and-its-interface-is-a-chat)).
> Rewriting this section is this crate's own pass's job.
>
> The two paragraphs that used to follow this note outside the quote are pulled
> inside it, because they asserted the same dead design in the present tense
> rather than describing it: "`AwaitingInput` at high urgency must reach a
> subscriber without waiting for the debounce window", and "transcripts are
> persisted up to `monitor.transcript_max` ... retained per `runs_retain` and
> `runs_retain_count`". There is no debounce window to beat, `artm harness lint`
> is a pre-pivot subcommand, and none of those three keys exists: the surviving
> facts are `run.transcript_max`, `run.retain` and `run.retain_count` on
> `RunConfig`.

What survives of that section, stated as narrowly as it can be without guessing
at the rewrite: a state transition is **persisted and published**, and
`AwaitingInput` is the one that must reach a subscriber promptly, because a user
waiting on an agent is the case the product exists for. A finished run's
transcript and journal are bounded by `run.transcript_max` and expire under
`run.retain` / `run.retain_count`, whichever bites first.

### A state the daemon was told

A run's state has exactly one source: a **harness** reporting it through
`ClientMsg::ReportAgentState`, which
[ADR-0036](../artm-proto/SPEC.md#adr-0036--a-harness-reports-its-own-state-artm-never-infers-one)
governs. There used to be a second — this daemon's own turn loop, reporting
through an in-process `Update` channel — and it is gone, which is why the rules
below are now the only rules. What this daemon owes that decision:

- **Every reported transition goes through `RunTable::change_state`**, like
  every other one, so `duration_in_prev_ms` is computed from the daemon's clock
  rather than the reporter's, `urgency_of` applies, waiters settle, and the
  event is journalled. A second path for reported states would be a second set
  of those rules to keep in step.
- **The reason is `Reason::HarnessReported` and the confidence is the
  reporter's.** Nothing here upgrades a `Medium` to a `Certain`; a shim that
  inferred a state says so, and the client is entitled to draw it as a maybe.
- **A pane with no run is adopted on its first report**, which is how an agent
  nobody asked artm to start becomes an agent artm can tell you about. The run
  id is minted from `RunTable::next_id` like any other, because run ids are
  persisted and never reused, and the record is restored by `persist.rs` with
  its harness name, if it has one.
- **Except that a shell pane is not turned into an agent in place.** When the
  reporter is a program holding a plain shell's terminal (its foreground group
  is not the shell), the agent moves out: the pane becomes the run's and leaves
  the layout, and a fresh shell takes its slot. The foreground watch does the
  same thing without a report, for any program in `defaults.detect_agents`, and
  closes the pane again when the agent's group leader is gone; see
  `src/foreground.rs` and
  [artm's SPEC](../artm/SPEC.md#as-built-an-agent-started-from-a-shell). A
  report from the shell prompt itself (a shim run by hand) still adopts the
  pane where it is, and every adoption sends attached clients the pane set
  again, which it did not do before 2026-12-21 — so the pane was drawn both as
  a shell and as "run N" until something else rebuilt the layout.
- **The token is resolved, never searched.** `AGENT_ENV` carries a session and a
  pane together, and the pane is looked up *through its session*. That used to
  be because a `PaneId` came from a per-session slot map and a search would
  find the wrong pane; ids are unique daemon-wide now, so the reason is the
  remaining one: checking the pane against the session the token names is what
  makes a token for one pane useless against another. A token that does not
  resolve is refused and named.
- **A report from a connection that did not negotiate `AGENT_STATE` is refused
  out loud**, not dropped. The delivery filter would silently discard an
  `AgentList`, and a harness whose report went nowhere would believe it had
  been heard.
- **A report that carries the three rules is checked before it is applied.**
  `ClientMsg::CheckedAgentReport`, on `Features::REPORT_RULES`, is the same
  report with a `source`, a `seq`, a claimed identity and the option of a
  release, and this daemon owes each of them an answer. The checks run in one
  order and the order is normative: **identity, then tier, then the sequence
  window**, because a refused report must never advance the window — a reporter
  whose stale number was recorded on its way to being refused for naming the
  wrong pane would have silenced itself for every later report. The window lives
  on `RunRecord::reporters`, keyed by the reporter's own name for itself and
  never globally, so two shims on one agent cannot silence each other. It is not
  persisted, which is stated as a hole: a daemon restart forgets every window.
- **A contradicted identity is refused, with both halves named.** This daemon
  forked the agent, so the pid in the pane and the `[[harness]]` entry it was
  started from are facts rather than readings. A claim it cannot check — a pane
  somebody started by hand has no harness name here — is neither believed nor
  refused, because adopting it would make `AgentSummary::harness` mean both
  "artm knows" and "artm was told" in one field.
- **A reporter may be licensed to name the run and never its state.**
  `asserts = "identity"` on the `[[harness]]` entry, and the daemon refuses the
  state while **keeping** the label and the note: naming the run is what that
  tier is for, and refusing the whole message would throw away the one thing the
  reporter was entitled to say.
- **A release hands the run back to what this daemon knows**, which while the
  pane's child is alive is nothing: `TaskState::Unknown` at
  `Confidence::Certain` with `Reason::HarnessReported { detail: None }` — a
  harness said so, and what it said was nothing. It also clears that source's
  window, which is the one way back for a reporter whose counter restarted.
  [ADR-0045](../artm-proto/SPEC.md#adr-0045--three-rules-a-state-report-must-obey-and-a-way-to-stop)
  argues all four, including why none of them is an authentication mechanism.
- **Interrupting or killing an agent is signalling a process.** Every agent is
  a child in a pane, so `RunAction::{Interrupt, Kill}` goes to the pane's
  process group — the same thing typing `^C` into its view does. There is no
  channel to a turn loop to prefer, because there is no turn loop here.

  That last sentence is also why **there is no `RunAction::Cancel`**. Abandoning
  a turn while the run lives is a different rung from `Interrupt` only if
  something on this side knows what a turn is, and nothing here does: the loop
  is the agent's own process and a signal is all this daemon can send it. A
  verb that decoded to "send `SIGINT`, again" would be a wire value with no
  referent, which is the thing ADR-0022 spent a renumbering to be rid of. See
  [artm-proto's SPEC](../artm-proto/SPEC.md#runrestart-and-runcancel).

### Restarting a run

`RunAction::Restart` ends the run and starts the same `[[harness]]` entry again
**in the pane the old agent was in**, with the same label and the same worktree,
under a new `RunId`. What it owes:

- **Both bits, and a sentence for whichever is missing.**
  `Features::RUN_RESTART` is what keeps a peer that cannot decode the tag from
  ever receiving one; `Features::HARNESS_SPAWN` is what licenses starting a
  command out of this daemon's configuration at all. A restart is both, so it
  needs both, and a deployment that withheld `HARNESS_SPAWN` to start nothing
  must not be talked into starting something by a different message asking.
- **An agent artm did not start cannot be restarted.** Its `RunRecord` carries
  no harness name, so there is no argv to run again, and the refusal says so and
  names `artm agent spawn`. Deriving one from the pane — re-running its shell,
  say — is the class of guess ADR-0030 deleted 874 lines of regular expressions
  to be rid of, and it would be no better for being short.
- **A harness edited out of the configuration since the run started is a
  refusal**, listing what is configured now, because the user's next move is to
  pick one of them. The argv is read from `[[harness]]` again at respawn time
  rather than copied when the restart was asked for, so a `SIGHUP` in between is
  honoured.
- **The replacement waits for the old child to be reaped.** A pane holds one
  pty, and reaping happens on a later tick in `drain_ptys`, not inside the
  `RunControl` that asked — so the request is recorded and `pane_exited` applies
  it, after the exit has been published. A client must not be shown a
  replacement for something it still believes is alive. When the old child is
  *already* gone, which is the common case because a restart is usually what you
  press after an agent died, nothing is waited for.
- **The old run is concluded when the restart is asked for**, `Killed` with
  `OutcomeClass::UserAbort` and a stop reason, for the reason a `Kill` concludes
  then: the decision was taken there, and a roster should show a run ending when
  it was ended. A run already over is not concluded twice.
- **No worktree is made and no pane is created.** The worktree is reused because
  the work is in it and artm makes one because somebody asked; the pane is
  reused because a replacement in a new pane would leave the user looking at the
  dead one, which is "spawn another" wearing the word "restart". Focus does not
  move, exactly as a spawn's does not.
- **A new `RunId`, never the old one.** This is a second run, and a run id is
  never reused. Two runs therefore name one pane over its life, which is why
  `RunTable::by_pane` resolves to the live one and only falls back to the most
  recent — the caller reading a dead run's cgroup peaks wants the fallback, and
  the live agent must not lose its leaf to it.

### Starting a harness

`ClientMsg::SpawnHarness` starts a program this daemon's configuration names, in
a new pane of a session. What it owes:

- **The program comes from `[[harness]]`, never from the client.** A client that
  could hand over an argv would make this a remote execution service rather
  than a multiplexer, and the trust gate on the configuration side would be
  pointless.
- **The pane is an ordinary pane with a pty**, because a harness is a child
  process whose bytes are its own. Every pane with an agent in it is now this
  kind of pane; nothing renders into a pane from inside this daemon.
- **Focus does not move.** "Into the background" is what the message means, and
  the agent becomes visible through the event stream the asking client is
  already subscribed to — `PaneCreated`, then `RunEvent::Started`.
- **A run record is made at spawn, not at the harness's first report**, so the
  agent is in the inventory the moment it exists and carries the name of the
  harness it came from. That name is what an adopted pane cannot have.
- **A harness that asked for a worktree and cannot have one is refused.** The
  refusal names the cause git gave and the way out (`worktree = false`). The
  isolation is the reason an agent can be left alone, and starting one in the
  directory you are working in while mentioning it in a note is how a working
  tree gets lost.
- **The worktree is attempted before the pane exists**, because it is the part
  that fails for reasons outside artm, and a pane created first would have to be
  unwound. A `git` that fails after the pane is spawned leaves nothing behind
  either: the pane is removed and the failure is the client's answer.
- **`git worktree add` runs off the loop thread** (`addwt.rs`). A checkout of a
  large repository is seconds, and it used to run inside `handle`, freezing every
  session in the daemon. The daemon computes the path, hands an `AddJob` to the
  `Adder`, and returns; the real adder runs `git` on a blocking thread and
  `serve` hands its answer to `Daemon::worktree_added`, which records the
  worktree and starts the harness, reading the session and the `[[harness]]`
  entry again because seconds may have passed. The asking client's reply goes
  out then. Tests keep an inline adder over their scripted `git`.
- The git backend is **injected**, like the prober, because it is one of the two
  things in the daemon that reach outside the process — and both answers have to
  be reachable in a test with neither a repository nor a network in sight.

## What this daemon no longer does

It used to run the turn loop itself: `SpawnRun` created a pane with no pty,
`launch.rs` resolved a credential, built a sandbox, forked a framed bash and
called Anthropic, and an `Update` channel carried every state change back. All
of it is gone. `SpawnRun` is refused with a sentence naming `artm agent spawn`,
and the loop lives in [artm-agent](../artm-agent/SPEC.md) — one process per
agent, with its own worktree, its own sandbox and its own chat.

What that buys, stated plainly because it is the point of the rewrite: this
daemon holds **no credential, no model client and no sandbox**, an agent is a
child process like any other pane's, and an agent surviving the thing that
started it stopped being a special case.

### The one thing that still reaches a provider

`artm provider check` resolves a credential and makes one free `count_tokens`
request, behind the `Prober` seam in `provider.rs`. It stays here rather than
moving because the question is about an *environment* — which credential
resolves, which endpoint this machine can reach — and a harness this daemon
spawns inherits exactly that environment. A client cannot answer it: it has no
credential, and giving one a TLS stack is what
[ADR-0035](../artm-provider/SPEC.md) confined to a single leaf crate.

**This is a wart, and it is named rather than hidden.** It is the only reason
`artmd` still depends on `artm-provider` and on two functions out of `artm-run`
(`settings::anthropic_config` and `resolve_credential`). The strictly correct
version asks the thing that actually calls the model, as `artm-agent --check`,
and lets the daemon drop both dependencies. That is the follow-up; removing a
working verb from `artm` is a decision rather than a cleanup, so it is not done
quietly here.

## Worktrees, and the one destructive thing this daemon does

`SpawnHarness` makes a worktree and **records it** (`worktrees.rs`), which is
what makes it nameable: `artm worktree rm` takes an id, and before the table
existed the only trace of a created worktree was a pane's `cwd`. `WorktreeId` on
`SessionSummary` and `AgentSummary` had therefore never once carried a value.

**Removal is explicit, and that is a product decision rather than an
implementation gap.** artm removes a worktree because somebody asked:
`artm worktree rm <id>`. Not when a session is killed, not when an agent exits,
not on an age-based prune. A kill is a routine keystroke and an agent that
exited is often exactly the one whose work has not been looked at yet, so a
side-effect removal would eventually delete something somebody wanted on a day
they were not thinking about worktrees. The automatic cases can be added later;
a deletion that happened on its own cannot be taken back.

What the daemon owes a removal:

- **The decision needs git, so it does not happen here.** `check_removable` with
  no status refuses with `StatusUnknown` — *no status means no decision* — and a
  path `git worktree list` does not report is a directory artm must not delete.
  Both are subprocesses, the `worktree.pre_remove` hook between them is a third,
  and `git worktree remove` is a fourth. So `Daemon::handle` does the pure part
  — resolve the record, count the sessions working inside it, decide `explicit`
  — and hands a self-contained `remove::Job` to the `Remover` seam, which runs
  it on a blocking thread. One reply, on the deferred channel, exactly like the
  provider probe.
- **The hook runs between the decision and the deletion**, which is what forces
  that shape. A `pre_remove` hook queued the way the other points are queued
  would run *after* the removal it was meant to precede: not a late hook but a
  wrong one. And a failing `pre_remove` hook stops the removal, because such a
  hook exists to save something — push a branch, copy a cache — and deleting
  afterwards would destroy exactly what it was protecting.
- **A refusal carries every reason.** The rails compute all of them, and
  reporting the first would send a user round the loop once per reason.
- **`git worktree remove` runs in the repository**, never in the worktree:
  deleting the directory a process is standing in is how a shell ends up with a
  cwd that does not exist. That is also why a record keeps the repo path — a
  worktree does not name its own origin anywhere artm can read cheaply.
- **The record is dropped only when the removal is confirmed**, through a second
  channel from the blocking thread. A record dropped optimistically would be a
  worktree artm had made and could no longer name.
- **The listing is completed by the daemon, not by the thread.** The thread
  knows what happened to one worktree; only the daemon knows what is left, and a
  listing assembled on that thread would answer with a copy of state it does not
  own.
- **Removing is its own feature bit** (`WORKTREE_ADMIN`, bit 20). Listing rides
  the same bit, because a client that may not remove is still entitled to be
  told what exists — but a deployment that should hand out no removals withholds
  one bit and loses only this.
- **Worktrees survive a restart** where sessions do not, for the same reason
  sessions do not: a pty is a descriptor and a worktree is a directory. The id
  counter is restored with them, because the id is what a removal request names.

## The one thing this daemon polls

Everything else `artmd` knows is pushed to it. A pty writes, a child exits, a
harness reports a state; the daemon folds it and publishes an event. **Nothing
pushes a working-tree change.** There is no inotify artm could trust across a
network filesystem, no hook a user has not installed, and no `RunEvent` that
could honestly carry it — so the only way to know whether an agent has done
anything in its worktree is to ask git, and the only way to keep knowing is to
ask again. `changes.rs` is that, and the whole of its design is about not asking
often.

**What one sample costs.** Two `git` subprocesses per worktree: a
`status --porcelain=v2 --untracked-files=normal` and a `rev-list --count`. The
status is the expensive half on a large repository, and it is expensive in a way
artm cannot bound — it is a tree walk against an index artm did not write.
[artm-worktree's SPEC](../artm-worktree/SPEC.md#what-a-sample-costs) says what
those two invocations are and what was left out of them to make a poll
affordable.

**What bounds it.** Four things, and each is a different kind of bound:

1. **Nobody watching, nothing sampled.** The sweep runs only while a client that
   negotiated `Features::WORKTREE_CHANGES` is connected. A daemon left running
   overnight with no client attached forks nothing at all — which is the common
   case for a daemon that has been up for a week — and the first sweep goes out
   the moment somebody who could be shown the answer connects. This bound lives
   in `Daemon::poll_worktrees` rather than in the sampler, because it is about
   who is listening and only the daemon knows that.
2. **A debounce per worktree.** `POLL_INTERVAL_MS` is 15 s, matching the figure
   `artm-worktree`'s own module doc has named since that crate was written. It
   is measured from when a sample *finished*, so a slow sample lengthens the gap
   after it rather than being asked for again the moment it lands.
3. **A cap per sweep.** `MAX_PER_SWEEP` is 4, so a daemon with forty worktrees
   spreads its forks across ticks instead of launching eighty subprocesses in
   one. The cap is taken round-robin by id, because `BTreeMap` iterates in id
   order and a cap that always took the lowest ids would mean the fortieth
   worktree was never sampled at all.
4. **One sample in flight per worktree.** The case where asking again is worst
   is a sample that is slow, and this is what stops it.

The worst case is `2 × MAX_PER_SWEEP` forks per tick while somebody is looking,
and `2n` forks per 15 s in the steady state for `n` worktrees. Nothing is
configurable yet, and that is named rather than papered over with a key nobody
has asked for.

**Which side of the grid rule it falls on: neither.**
[Tabs and scrolling back](#tabs-whose-window-is-active) arrived at *a view of a
grid is the viewer's; anything that changes a grid is the session's*, and a
sampled change count answers to neither clause — it is a fact about a directory
on disk, not about a grid at all, so no client's view of it and no client's
keystroke can make it differ from any other client's. It is therefore held once,
in the daemon, like the worktree table it hangs off, and handed to whoever asks:
not because the rule puts it on the session's side, but because there is only
one directory and nothing to duplicate. The rule's test — *what does it cost to
keep one per client?* — comes out as "a second `git status` per client for an
identical answer", which is the clearest possible no.

**It is a seam for the reason removal is.** The work blocks and
`Daemon::handle` must not, so a `changes::Job` owns everything the thread needs,
the thread answers with a `changes::Sample`, and the daemon absorbs it on its own
thread. The default `Sampler` is `NoSampler`, which samples nothing: a daemon
that was never given a way to ask git anything reports every worktree as unknown,
which is the honest answer rather than a stub.

**A sample is pulled, never pushed.** A finished sample sends no message to
anybody; it changes what the *next* `ListWorktreeChanges` answers. Pushing one
would make the daemon's sampling clock the client's redraw clock, and a worktree
whose files are being written continuously would then repaint every sidebar in
the process.

**Unknown is carried end to end.** A failed sample is a `None`, which clears the
in-flight flag and leaves whatever was last known in place — overwriting it would
let one unreadable moment erase a fact that is still true. A worktree that has
never been sampled is **omitted** from `DaemonMsg::WorktreeChanges` entirely,
because there is no field in which an absence of information could be mistaken
for a zero. A sampled worktree with nothing in it is sent, with zeros, because
that is a different fact and the client says something different about it.

**Changes are a message, not a field.** `WorktreeSummary` was the obvious place
for two counters and is the wrong one: minor 7 already ships `WorktreeList`
under `WORKTREE_ADMIN`, and under postcard a new field cannot be feature-gated,
so an old client would decode the count as somebody's `in_use_by`. The bit is
its own (`WORKTREE_CHANGES`, bit 21) for a second reason as well — answering
this is what costs the `git status` above, so a deployment that would rather not
pay for it withholds exactly this and keeps the listing.

## The run's cgroup, and the host probe

**Status: required by
[ADR-0039](../../SPEC.md#adr-0039--how-a-run-is-isolated-and-who-applies-what).
The leaf is implemented; the probe and the directory sweep are not** — this
section states what the daemon must do; [README.md](README.md) states what it
does. It was briefly ADR-0025; the decision that these belong here is ADR-0039's
rules 2 and 3, and what follows is the obligation rather than the argument.

Of the three responsibilities below, responsibility 1 landed in `cgroup.rs`: a
leaf per run, the bounds written before anything is forked into it, the peaks
read after, `cgroup.kill` to reclaim, and a sweep for what a dead daemon left
behind. Responsibility 2 is read-only and private — the daemon asks which
controllers its own subtree delegates and tells no agent anything.
Responsibility 3 has no implementation at all.

Three responsibilities that look like they belong to a run belong to the daemon
instead:

1. **One cgroup v2 leaf per run.** The daemon creates it, writes the bounds,
   moves the agent into it, reads the peaks afterwards, and kills it to reclaim.
2. **The host capability probe**, once at startup, published to agents.
3. **Reclamation** of run directories, on the `run.retain` policy that the
   schema already configures.

**Why these, and why here.** Not by preference —
[ADR-0039](../../SPEC.md#adr-0039--how-a-run-is-isolated-and-who-applies-what) gives the two
rules that decide it. *Reclamation goes where survival is guaranteed*: an agent
cannot clean up after being `SIGKILL`ed, and this daemon outlives every agent by
design, which is the whole reason it exists
([ADR-0010](#scope)). *Detection goes where it happens once*: a host fact asked
per run is waste, and two runs disagreeing about the same host is a bug with no
good failure mode.

This does **not** reopen [what this daemon no longer does](#what-this-daemon-no-longer-does).
The daemon still holds no credential, no model client and no sandbox — and it
holds no seccomp filter and no Landlock domain either, because
[layered enforcement](../artm-sandbox/SPEC.md#layered-enforcement)
shows those are self-applied and *cannot* be imposed from here. The line this
ADR draws is sharper than "daemon-side things": **the daemon holds host levers,
never policy about a model's command.** A cgroup is a lever. A filter is policy.

### Where the leaves go, which cost a session to get right

**Every leaf lives inside one directory artm created, and artm may touch
nothing else.** The daemon resolves a *base* — its own cgroup when that
delegates controllers, which is what a systemd user service with
`Delegate=yes` gives it, otherwise the parent that does — and then creates
`artm.<session>` in it. Leaves are children of that container, never siblings
of what was already in the base, and `HostLeaves::owns` refuses every
`cgroup.kill` and every `rmdir` for a path that is not one of those children.

Three reasons, and the first was learned the expensive way:

1. **A shell-launched daemon's base is the slice holding the user's own
   applications.** On this development host it resolves to
   `…/user@1000.service/app.slice`, which is where the terminal emulator's own
   scope lives. On 2026-12-13 a daemon from this tree was started from a working
   session, a harness was spawned into a leaf created directly in that slice,
   and the session died. The cause was never established — the daemon's log
   shows it receiving `SIGTERM` as its scope was torn down, which is as
   consistent with the terminal dying first as with it dying because of
   artm — and the response is not a better diagnosis. It is that a mechanism
   whose worst failure is killing the user's login session may not be one path
   bug away from doing so. Inside a container directory, the worst a path bug
   can reach is a run.
2. **Two daemons do not collide.** Run ids are minted per daemon, so `run:0`
   served by one daemon is a different run from `run:0` served by another. The
   container carries the session name, which is already the thing that makes two
   daemons two daemons.
3. **Reclamation has one place to look.** The sweep reads the container and
   nothing else, so a cgroup that was in the base before artm arrived is never
   even considered.

**artm does not restructure a tree it shares.** Making the daemon's own cgroup
usable would mean moving the daemon into a leaf and enabling controllers above
it — the documented delegation recipe, and the kernel requires it, because a
cgroup may have member processes *or* controllers enabled for its children and
not both. Where the cgroup above is a session's slice, that would reorganise the
tree the user's terminal is in, and artm refuses: it takes the base as it finds
it, or it bounds nothing and says so. The one exception is a **cgroup namespace
root**, which only exists inside a container and which nothing else is sharing;
there the daemon does move itself into `artm.supervisor` first, which is what
lets artm bound its runs when it is itself containerised.

### What is written, and why `memory.oom.group` is the interesting one

Measured on the development host: the user's cgroup subtree is delegated with
`cpu io memory pids`, and an unprivileged leaf was created and removed with no
root and no `systemd-run`. So this needs no privilege artm does not have and no
dependency at all — it is `write` to `/sys/fs/cgroup`, which `std::fs` already
does. That measurement is now a test
(`a_leaf_is_created_bounded_read_and_removed_on_a_real_kernel`), which runs in
a container and nowhere else.

| File | Written | Why |
|---|---|---|
| `memory.max`, `memory.swap.max` | per run | the bound the deferred ephemeral root's rule 14(../../SPEC.md#considered-and-deferred-the-ephemeral-root) is a precondition for |
| `pids.max` | per run | a fork bomb is a model-written command's cheapest accident |
| `cpu.max` | per run | optional; a runaway build should not take the machine |
| `memory.oom.group = 1` | per run | **see below** |

`memory.oom.group` makes the kernel kill the cgroup **as a unit** when it hits
the limit, rather than picking one process. That turns an OOM from "some of the
run died and the rest is now reporting on a world that changed under it" into
one unambiguous event. It is this project's recorded lesson expressed as a
kernel setting: `AGENT.md` concluded that a process can be killed for what it
allocates, not only for what it writes, and the reason that incident was hard to
diagnose is that the kill left no coherent account of itself. A run that dies
whole produces a fact; a run that dies in part produces a guess, and
[`Confidence`](../artm-core/SPEC.md#task-state) says artm does not trade in
those.

### What is read: two new facts in the `Certain` class

`memory.peak` and `pids.peak` after the run exits. These are observed
out-of-band kernel counters, which puts them in the same evidence class as an
exit status — not the command's opinion of itself. They belong on the run record
and in whatever the roster shows about a finished run.

They are on the run record (`RunRecord::peak_memory`, `peak_pids`) and in the
log, and **not on the wire**: a client is told nothing about them yet, because
an additive field rides a negotiated feature bit and no bit has been designed
for this. Read at the moment the agent's *process* is gone rather than when the
run reaches a terminal state, because `Finished` is not terminal — a run whose
leaf was reclaimed when it finished would come back, on being answered, to a
bound that no longer exists.

Note for whoever implements the reporting: `memory.current` is **not** the same
question. It includes reclaimable page cache and is a poor measure of pressure.
`memory.peak` is the one worth keeping.

### `cgroup.kill` resolves an interaction two ADRs could not

[ADR-0016](../artm-sandbox/SPEC.md#adr-0016--share-the-pid-namespace-do-not-unshare-it-by-default)
shares the PID namespace, because out-of-band supervision needs host pids.
[the deferred ephemeral root](../../SPEC.md#considered-and-deferred-the-ephemeral-root) wants the
kernel to reclaim an ephemeral root when the namespace dies. Those two meet
badly: a **detached job** can outlive the run's shell and pin the mount open,
and `--die-with-parent` covers the parent exiting rather than a child surviving.

`cgroup.kill` kills every member of the leaf **by membership rather than by
pid**. So it is immune to the thing ADR-0016 gave up (no PID namespace needed)
and to the thing pids are bad at (reuse — the hazard
[artm-core](../artm-core/SPEC.md#the-slot-map)'s generations exist for, in a
place where artm does not control the numbering). The daemon therefore gets
container-grade teardown **while ADR-0016 stands unchanged**, which is the rare
case where a decision's cost is refunded by a mechanism neither ADR knew about.

`cgroup.freeze` is in the same leaf and is not claimed here. Pausing an agent
rather than killing it is a plausible roster action and a product decision, so it
is named in *Open decisions* rather than specified.

### Ordering, and the one thing that cannot be done late

**How membership is actually joined, which is the one place this could be
written wrong and look right.** The daemon does not write the child's pid into
`cgroup.procs` after `Command::spawn` returns: between `exec` and that write is
a window in which the agent can fork, and its descendants would then be outside
the bound. Instead the daemon hands the leaf's path to `artm_pty::PtyConfig`,
which opens `cgroup.procs` **before** the fork and writes `0` — cgroup v2's word
for *the writing process* — from inside the `pre_exec` closure, at a moment when
the writing process has no descendants at all. The ordering below is therefore
enforced by the mechanism rather than by the daemon remembering it.

Membership is inherited, so the leaf must contain the agent **before the agent
spawns anything**:

> create the leaf → write the bounds → move the agent in → the agent restricts
> itself ([layered enforcement](../artm-sandbox/SPEC.md#layered-enforcement))
> → the agent spawns `bwrap`

Move it later and the already-running descendants are outside the bound, which
is the failure mode that looks like it worked. This interleaves with the agent's
startup sequence and neither owns the whole of it;
[artm-agent](../artm-agent/SPEC.md) does.

### Recovery, and the one way this sweep can destroy something

[ADR-0040](../../SPEC.md#adr-0040--a-run-is-recoverable-and-the-transcript-is-what-makes-it-so)
makes a run recoverable, which puts reclamation and recovery on **the same
mechanism pointed in opposite directions**. The sweep below deletes run
directories; a run directory now holds the transcript that is the only thing a
re-spawned agent can be rebuilt from.

So the rule: **a run directory is swept only when the run is terminal *and*
past the horizon.** `Finished` is **not terminal** — answering a finished run
puts it back to work, which
[artm-core](../artm-core/SPEC.md#task-state) states and this daemon's own
`RunTable` relies on. A sweep that treated `Finished` as done would delete the
transcript of the agent the human was about to answer. That is the worst
available failure in this design and it is one `matches!` away at all times.

**The predicate is already written, so the sweep does not get to re-derive it.**
`artm_run::is_sweepable(state, age_ms, retain_ms)` is the whole rule as a pure
function, with `terminal_for_retention` beside it enumerating all eight states
explicitly rather than matching a few and defaulting the rest. Its tests include
`a_finished_run_is_never_sweepable_because_answering_it_resumes_it`. This
section used to end "named here so that it is a test rather than an incident";
it is a test now, and the sweep's job is to call it rather than to agree with
it.

Restore is also **bounded**, because the interface fills every project's agent
pane: *N* projects restored means *N* agents re-spawned, each resolving a
credential and each wanting a cgroup leaf. All three bounds are **implemented**
in `eager.rs` as a pure function of counters and a clock — one agent per
project, at most `MAX_CONCURRENT_EAGER` in flight, and a doubling per-project
backoff from 2s to 5m on a spawn that fails. What is **not** wired is the caller:
nothing asks `EagerPolicy::admit` yet, because that means spawning a harness
from a path with no client to report to, which is the next paragraph's problem.

`Admitted` is a value that must be handed back rather than a `bool`, so the
in-flight count is only correct if every admission is resolved exactly once —
the type is what makes forgetting to report an outcome a compile-time shape
rather than a slow leak of spawn slots.

**An eager spawn must not fail the thing that triggered it.** `spawn_harness` is
client-driven: it gates on `HARNESS_SPAWN` negotiation and reports every failure
to a `ClientId`. An eager spawn has no client whose request should fail — a
project must open whether or not its agent does, for the same reason a dangling
`defaults.harness` is a warning rather than a refusal to load. So the wiring
needs the spawning half of `spawn_harness` separated from its reporting half,
with eager failures becoming an event and a log line instead of an error on
somebody's `CreateSession`. A multiplexer that will not multiplex because an
agent is misconfigured has chosen the wrong thing to protect.

And the honesty rule does not bend: a re-spawned agent is **not** `Working`,
because nothing is working on it yet. `RunEvent::Orphaned` keeps its meaning for
a run with no replayable transcript; recovery is a second answer, not a
replacement for the first.

### Reclamation, which is currently a configured policy with no implementation

`run.retain` (14 days) and `run.retain_count` exist in the schema. Measured on
2026-12-12: nothing sweeps them, and the only `remove_dir_all` of a run
directory in the tree is a `#[cfg(test)]` guard. So every run leaves a scratch
`$HOME` behind, keyed on a pid, and pids recycle — and, since
[ADR-0040](../../SPEC.md#adr-0040--a-run-is-recoverable-and-the-transcript-is-what-makes-it-so)
landed its writing half, a conversation too.

**The cgroup half of this is done and it sets the pattern.** A leaf is
reclaimed when its run's process ends, and a sweep at startup removes the leaves
a dead daemon left behind. Two rules came out of writing it that the directory
sweep should inherit: a sweep **never kills** — it removes only what is already
empty, so a mistake in the live-run list cannot cost an agent — and it touches
only what carries artm's own prefix, because a delegated subtree holds other
people's cgroups too.

The sweep belongs on the frame tick's deadline set, where
[the one `timerfd`](#the-frame-tick) already drives `shell.turn_deadline` and
`run.stalled_after` and where this document already lists "`run.retain` sweeps".
Two obligations that are easy to get wrong:

- **A run directory is reclaimed, not discarded.** It is the export surface
  a deferred ephemeral root would rely on for post-mortem evidence, so the policy is retention with a
  horizon, never deletion at run end.
- **Reclaim the cgroup leaf too.** An empty leaf is cheap but not free, and a
  daemon that accumulates thousands of them has turned a reclamation mechanism
  into a leak.

### The probe, and what it costs to publish

The daemon probes the four facts
[artm-sandbox names](../artm-sandbox/SPEC.md#probing-and-degrading-honestly) —
`--add-seccomp-fd` acceptance, Landlock ABI, unprivileged overlay, cgroup
delegation — and publishes them. On the wire that is additive, so by
[artm-proto's rule](../artm-proto/SPEC.md#feature-negotiation) it rides a
negotiated feature bit; `PROTO_MAJOR` is still 0, which is the cheap window for
getting its shape right.

There is a precedent and it is honest about itself: [the free provider
probe](#the-one-thing-that-still-reaches-a-provider) is a wart because it asks
an environment question from the wrong process. This probe is the same *shape*
with the opposite justification — the daemon is the right process to ask a
**host** question, because every agent it spawns runs on that host, and because
asking once is what makes two runs agree.

### A killed leaf's `rmdir` is retried

`rmdir` straight after `cgroup.kill` usually fails with `EBUSY`: the kernel
tears a killed cgroup's members down asynchronously. Such a leaf is queued and
its `rmdir` retried once a tick, through the same `HostLeaves::owns` guard as
every other destructive call, for up to `RMDIR_RETRIES` (about ten seconds);
one still there after that is something holding it, and is left to the next
startup sweep rather than retried forever. It used to wait for a restart.

### Blocking I/O, named rather than discovered

These are small synchronous `std::fs` writes on the current-thread runtime, the
same trade [ADR-0033](../../SPEC.md#adr-0033--tokios-current-thread-scheduler-with-a-localset)
makes explicit and `persist::save` already takes. They are bounded — a handful
of files per run, not a function of how much the daemon holds — which is more
than can be said for the state file. The retention sweep is **not** bounded that
way: it walks a directory whose size grows with history, so it belongs on a
blocking thread like the hooks, not inline on the tick.

## Hooks run off the daemon's thread

Three of `artm-config`'s six hook points are this daemon's: `daemon.post_start`,
`session.post_create`, and the `worktree.post_create` that fires when
`SpawnHarness` makes a worktree. What this daemon owes them:

- **A hook never runs on the event loop.** `Daemon::handle` takes one message
  and returns the messages it produced, with no I/O and no clock; a hook is a
  subprocess whose timeout `artm-run` polls with `std::thread::sleep`, and
  calling that from `handle` would stop every session in the daemon for up to
  thirty seconds. So the daemon **queues** a `hooks::Dispatch` and stays pure,
  `serve` drains the queue after each message, and each hook runs on a blocking
  thread.
- **A dispatch owns everything the hook will name.** It crosses a thread
  boundary, so it carries a point and a bag of strings rather than a borrow of
  the session it came from. Copying them while the session is in scope is also
  the only way they can be *right*: a hook that ran a second later must not
  describe a session as it is then.
- **All three points are host hooks**, which is what makes `spawn_blocking`
  available at all: there is no run here to borrow a sandbox profile from, and
  `worktree.post_create` exists in order to touch the worktree that was just
  made. A sandboxed point arriving here would need that argument made again, not
  assumed — `artm-sandbox`'s backends are `!Send`.
- **Nothing is queued when nothing is configured**, so a daemon without hooks
  pays nothing and `serve` has nothing to drain.
- **`on_failure = "fail"` cannot undo what already happened here.** The session
  exists and its client has been told; the hook is journalled and logged at
  error level, and that is the whole of what this daemon can do about it.
  Holding the reply until the hook finished would be the thirty-second stall
  above, and killing a session the user asked for because a `direnv allow`
  exited non-zero is a worse product than telling them it did. A hook that must
  finish *before* an agent starts is `run.pre_start`, which the agent's own
  process runs inside the run's sandbox.
- **A reload changes the next hook, never a running one.** `serve` refreshes its
  copy of the specs after a `SIGHUP`; a hook already on a thread was started
  under the configuration that asked for it, which is the same discipline
  `RunSettings` follows.
- **The journal goes to the log.** No protocol message describes a hook, and
  inventing one before anybody has run a hook in anger would be guessing at the
  shape.

## Signals and reload

- `SIGHUP` reloads configuration **atomically**: a new configuration is built
  off to the side and swapped in only if it is complete, so a broken edit cannot
  half-apply to a live session. See
  [artm-config](../artm-config/SPEC.md#reload-is-atomic).
- `SIGTERM`/`SIGINT` shut down per `daemon.on_exit`: `Keep` leaves children
  running and reparented (the default), `Hup` sends `SIGHUP` to every pane's
  process group.
- A shutting-down daemon **refuses new clients** rather than accepting them into
  a dying process.
- The signal handler writes to the `eventfd` and does nothing else. artm
  installs no `SIGCHLD` handler at all; exit arrives as a `pidfd`.
- `daemon.watch_config` makes reload automatic; the atomicity requirement is
  what makes that safe to offer.
- **A `SIGHUP` arriving before the runtime starts kills the daemon**, because
  the disposition that turns it into a reload is installed inside `serve` and
  everything before that runs at the default. This is a known, unclosed gap
  rather than an oversight; what closing it would cost is in
  [the README](README.md#named-gaps).

## Hooks

`HookSpec` is parsed, validated and trust-gated by artm-config today and
executed by nothing. The executor belongs here:

- Hook points are named (`run.pre_spawn`, `worktree.post_create`, …).
- A hook may only run if its config layer was granted `allow_exec`. The
  [trust gate](../artm-config/SPEC.md#the-trust-gate) is not advisory.
- A hook's failure must not take down the daemon, and a hook must not be able to
  block the event loop: run it off-thread and report completion through the
  `eventfd`.

## Persistence

`state-<session>.json` under the state directory — one file per `--session`,
because two daemons with different session names are independent and sharing
one file had each overwrite the other's every ten seconds. The name is
percent-encoded outside `[A-Za-z0-9._-]`. The `state.json` every daemon used to
share is adopted by the default session's daemon on its first start, and by no
other. The file holds sessions, panes, runs and their outcomes. Ids are safe to
persist precisely because
[they are never reused](../artm-core/SPEC.md#typed-ids): a `RunId` in a state
file cannot later denote a different run.

That guarantee is a counter as well as a generation, so the counters are
persisted too: `next_run_slot`, `next_worktree_slot`, `next_pane_slot` and
`next_session_slot`, each restored with a never-backwards `max`. The pane and
session ones are the subtle members, because panes and sessions are the things a
restart does **not** bring back: every `RunState` names the pane and session its
run was in, so a daemon that restarted their numbering at zero would have those
ids denote panes and sessions it creates afterwards. Session ids used to come
from a slot map that started at 0 on every start; they now come from a counter
like pane ids. A counter no id can be packed from (`u32::MAX`) is refused with a
warning, and minting is fallible rather than a panic.

**A run directory is never reused, whatever the counter says.** It is named
`artmd-<run id>`, so a lost counter would send the next run into an old run's
directory and the agent would resume a conversation that is not its own. Two
things stop that: at startup the run counter is raised past every `artmd-*`
directory on disk, and each mint skips an id whose directory already exists.

Writes are atomic **and durable**: a temporary file, `fsync`, rename, `fsync`
of the directory. They run on a blocking thread, one at a time, and only when
the snapshot differs from what was last written, so an idle daemon writes
nothing. A corrupt or foreign-version file degrades to "no prior state" with a
warning, not a refused start — and is **moved aside** to
`state-<session>.json.corrupt-<ms>` rather than overwritten by the next save.

**Concluded runs are pruned.** Past the most recent 200 concluded runs, the
oldest are forgotten — never one that is live, one whose pane still exists, or
one a pending restart, cgroup reclaim or `artm wait` names. Only the record
goes; the run directory stays. A pruned run cannot be carried on with `R` from
the roster, because that resolves the directory through the record, but its
transcript is still listed by `artm-agent --list-resumable`, which is what the
daemon's refusal for a run it has no record of points at.

## What exists to build on

| Needed | Status |
|---|---|
| Ids, geometry, task state, slot maps | [artm-core](../artm-core/README.md) — done; the event-loop token packing this row used to name was [deleted with its mechanism](../artm-core/SPEC.md#epoll-token-packing--deleted-2026-12-12) |
| Session, window, pane, layout | [artm-session](../artm-session/README.md) — done |
| Terminal emulation and deltas | [artm-grid](../artm-grid/README.md) — done |
| Pty spawning and supervision | [artm-pty](../artm-pty/README.md) — done |
| Wire protocol and framing | [artm-proto](../artm-proto/README.md) — done |
| Worktree lifecycle and removal rails | [artm-worktree](../artm-worktree/README.md) — done, including the real `git` backend |
| The bash turn harness | [artm-shell](../artm-shell/README.md) — done, core and async driver both |
| Sandbox profile, rails and argv | [artm-sandbox](../artm-sandbox/README.md) — done, and called by `artm-agent` and `artm-run`'s `lifecycle`, though **not by this daemon**, which holds no sandbox |
| The model call | `artm-provider` — done |
| The turn loop | `artm-agent` — a process of its own, not this daemon's |
| Configuration and trust | [artm-config](../artm-config/README.md) — done |
| **The loop that uses all of it** | **this crate — built; see README.md** |

## Open decisions

- **`artm provider check` is Anthropic-shaped and a run is not.** This is a
  regression in truthfulness rather than in function, and it is the worst kind
  this verb can have: its entire purpose is to report *what a run would use*,
  and since
  [ADR-0048](../../SPEC.md#adr-0048--a-model-id-is-open-and-a-vendor-is-a-base-url)
  a run resolves its provider through `artm_run::settings::resolve_provider`,
  while this verb still calls `anthropic_config` directly.

  For a configuration naming `vendor = "groq"` the check therefore reports
  Anthropic's endpoint, resolves `provider.credential` rather than the vendor's
  own variable, and `--probe` sends a Groq key to
  `api.anthropic.com/v1/messages/count_tokens` and reports the 401 as though it
  told you something. Every one of those is wrong in the same direction:
  confidently, about the thing the verb exists to be confident about.

  **The fix is not just a function swap**, which is why it is recorded here
  rather than done in passing. `ProviderStatus` is a wire type with no field
  for a vendor, so saying which one is in force costs a field, a feature bit
  and a `PROTO_MINOR` — a shared number space, allocated centrally and never
  derived from what looks free (`AGENT.md`). And `probe_body` is Anthropic's
  free `count_tokens` call, which has no equivalent on the OpenAI wire: the
  cheapest honest probe there is a one-token completion, which is **not** free,
  so `--probe` either spends a fraction of a cent or reports *not checked* for
  every vendor but one. That is a product decision, not an implementation
  detail.

  Until then the verb is accurate for `kind = "anthropic"` with no `vendor`,
  and `docs/examples/provider.toml` says so where a user would meet it.



- **How a held session is released.** A session whose last pane has exited is
  [held](#the-held-state-a-session-that-is-still-holding-output) while it is
  still holding output nobody has read, and the rule that belongs there is the
  client's `RowStatus::Unseen` — `Finished ∧ ¬seen`. The daemon holds no
  seen-ness and nothing on the wire carries any, so what is implemented is that
  rule with seen-ness pinned to "never seen": correct in the safe direction,
  unable to release. Closing it means a client telling the daemon that a finish
  has been read, which is an appended `ClientMsg`, a feature bit and a
  `PROTO_MINOR` — values that are
  [assigned centrally](../../AGENT.md#working-in-parallel-files-merge-number-spaces-do-not)
  and are deliberately not taken here. The alternative worth weighing first is
  whether the daemon should hold seen-ness at all: it is per *viewer*, so one
  client looking must not clear another's, and a daemon-side set keyed by client
  is a second answer to a question the client already answers.
- **Where the hook executor lives. Decided by use:** here, in-process, which is
  what this spec argued for — hooks fire on daemon-side events and must not
  block the event loop. The alternative, a helper process, would have bought
  isolation at the cost of a second binary and a protocol. This entry said the
  decision "has not had to be made" because nothing called the executor; the
  daemon calls it now (`hooks.rs`), firing `session.post_create`,
  `daemon.post_start` and `worktree.post_create` on blocking threads, which is
  the concession the no-blocking rule extracts in exchange. What is unresolved
  is only whether a hook that must *refuse* something can be served that way:
  `worktree.pre_remove` is the one such point and it runs in `artm worktree rm`,
  not here.
- **Signal handling. Decided:** `tokio::signal::unix::signal` for `SIGTERM`,
  `SIGINT` and `SIGHUP`, awaited as three branches of the loop's `select!`. No
  `signalfd`, no handler, and nothing to be async-signal-safe about. This
  replaces two superseded entries, and the one they argued over is worth keeping
  in one sentence: the case for a `rustix` `signalfd` was that `signal-hook` was
  the sole reason `libc` was in the graph, which was never true — `tokio` pulls
  `signal-hook-registry` regardless and the TLS stack pulls `libc` by a second
  route, so the zero-C invariant was spent rather than defended
  ([ADR-0034](../../SPEC.md#adr-0034--retire-the-zero-c-invariant-and-the-dependency-ceiling)).
  One consequence reaches the project's only `unsafe` block: the `pre_exec`
  SAFETY comment in `artm-pty` argues that the absent `sigprocmask` reset is
  safe because nothing blocks signals, and it is this choice that has to keep
  being true for that to hold.
- **Whether the scroll position should ever be the pane's.** Settled for now as
  the client's — see [below](#scrolling-whose-position-it-is) — and the case for
  the other answer is not nothing: `tmux` puts copy mode on the *pane*, so two
  people pairing in one window see the same thing scroll. artm's panes are
  routinely one agent each and its clients are routinely one person each, so the
  cost of the pane answer (one user's page-up moving another's screen with
  nothing on it to explain why) is worse here than the cost of the client answer
  (two people pairing cannot point at the same line). If artm ever grows a
  deliberate "follow that client" mode, this is the decision it reopens.
- **How a project's cwd is tracked.** A project is labelled by the folder its
  session's shell is in, published through `ListSessionPaths`, and
  [ADR-0026](../artm/SPEC.md#adr-0026--two-keys-and-a-verb) wants that label to
  follow a `cd` the user types. Two mechanisms, and the decision is which cost
  to pay. A **precmd hook** in the user's own `$SHELL` is precise and means artm
  writing into zsh, fish or bash startup — this daemon owns an rc file for the
  *framed* bash and nothing for an interactive shell, and injecting into one is
  the kind of act `artm trust` exists to make deliberate. **Polling
  `/proc/<pid>/cwd`** on the frame tick is a `readlink` per attached session per
  tick, needs no shell-specific code, works for any `$SHELL`, and is one tick
  late. The second looks right — artm stays out of the user's shell
  configuration, which matters more here than the precision — but it is a
  syscall per session per tick on the loop that serves every client, so it wants
  measuring before it is specified rather than after.
- **Can an agent run with no daemon to ask?**
  [the run's cgroup](#the-runs-cgroup-and-the-host-probe) has the
  daemon probe host capabilities once and publish them, and `artm-sandbox` keeps
  its own `probe` as the implementation. Whether an agent may be launched
  *without* a daemon — and so must fall back to probing for itself, and must
  bound itself with no delegated cgroup leaf — decides whether that fallback is
  a supported configuration or dead code. It also decides whether the resource
  bounds are a guarantee or a best effort, which is not a detail:
  rule 14 of
  [the deferred ephemeral root](../../SPEC.md#considered-and-deferred-the-ephemeral-root) makes a
  memory bound a *precondition* for the ephemeral root, and a precondition that
  only sometimes holds is not one.
- **`cgroup.freeze`: a roster action or nothing.** The leaf the daemon creates can
  freeze a run without killing it, which would let a user pause an agent that is
  spending money or thrashing a disk and resume it. That is a product decision
  about what the roster offers, not a daemon mechanism question, and it also
  needs an answer for what a frozen run's `TaskState` is — `Stalled` is a
  statement about the model, not about artm having pressed pause, so this
  probably wants a state of its own and that is a wire change.
- **Where `worktree.pre_remove` runs.** It runs inside `artm worktree rm` — a
  destructive decision, with rails, executing in the client, which is the least
  durable of the three processes. If the client dies between the hook and the
  removal, nothing resumes and nothing reports. By
  [ADR-0039](../../SPEC.md#adr-0039--how-a-run-is-isolated-and-who-applies-what)'s second
  rule that belongs here, with the client asking for it; the counter-argument is
  that a hook which exists to *refuse* a removal wants to be near the person who
  typed the command. Not decided. Noted because the current placement was never
  argued — it is where the verb happened to be built.
- **Reload granularity.** Decided as the conservative reading: a reload rebuilds
  the whole configuration atomically, and `daemon.socket` changing is reported
  in the `ConfigReloaded` event as requiring a restart rather than applied.
  `daemon.on_exit` is reported as applying from then on, not to children already
  running. Both are reported rather than silently ignored, because a user who
  edited a key and saw nothing happen has no way to tell which of the two it
  was.
