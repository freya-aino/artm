# artmd

The artm daemon: owns PTYs, sessions and agent state.

**Current state: it runs.** `artmd` binds its socket, serves the client,
spawns shells on real PTYs, streams grid deltas at frame rate, publishes events,
persists state, bounds each run in a cgroup leaf of its own, reloads
configuration and shuts down to policy. **258 tests** — 160 in the library plus
**14 end to end** over a real unix socket against the real `artm` client —
measured on 2026-12-13 with `scripts/test-in-container.sh artmd`, plus one
`#[ignore]`d test that writes into a real cgroup tree and runs through
[`ci/cgroup-tests.sh`](ci/cgroup-tests.sh). This
line said "115 tests, fourteen of them end to end", which was two numbers that
could not both be true: the socket tests are their own binary, so they are
alongside the 115 rather than among them. Five of those
fourteen are recent: the real attach loop driven against this daemon, `artm
provider check`, a pane asked through its own shell which session it is in —
the fact the client's nesting refusal is built on — and `ListSessionPaths`,
which hands the client the folder each session's shell is in so its spaces pane
can name a session after its project, and a harness reporting its state from a
second connection while an attached client hears the transition.

What that sentence does *not* include is in [What has never run](#what-has-never-run).

A run's state has one source: a **harness** reporting through
`ReportAgentState` — which also adopts the pane it came from as an agent, so
something nobody asked artm to start is still something artm can tell you about.
An agent started from a plain shell is noticed without a report, too: the daemon
watches each shell pane's foreground process, moves a program named in
`defaults.detect_agents` into a pane of its own with a fresh shell in its old
slot, and closes that pane when the agent exits ([src/foreground.rs](src/foreground.rs)).
This daemon's own turn loop was the other source, and it is gone: the loop is
[artm-agent](../artm-agent/README.md)'s, one process per agent. Every reported transition goes
through `RunTable::change_state` like any other, so the clock, the urgency, the
waiters and the journal are the same ones; the reason is
`Reason::HarnessReported` and the confidence is the reporter's, never improved
on here. See [SPEC.md](SPEC.md#a-state-the-daemon-was-told).

A report sent as `CheckedAgentReport` is **checked** before it is applied, which
is what a harness artm did not write needs before it can be believed. A per-source
sequence number, so a shim invoked twice cannot replay a state and two shims
cannot silence each other by racing; a claimed identity this daemon is entitled
to contradict, because it forked the process and the pid in the pane is a fact;
and a tier from the `[[harness]]` entry — `asserts = "identity"` licenses a
reporter to name the run and never its state. There is also a way to stop: a
release says the reporter is no longer speaking, distinct from falling silent,
and hands the run back to `TaskState::Unknown` because that is all this daemon
knows on its own. None of it is authentication — `SO_PEERCRED` already says the
reporter is the same user — and every rule catches a reporter that is *wrong*
rather than one that is lying.

Worktrees are **recorded** now, which is what makes `artm worktree ls` and
`artm worktree rm <id>` possible: before the table existed, a created worktree
left no trace but a pane's `cwd`, and `WorktreeId` on the wire had never carried
a value. Removal is explicit — never on a kill, never when an agent exits, never
on a prune — and a refusal names every reason at once. The decision needs `git`
and the `worktree.pre_remove` hook runs between the decision and the deletion,
so all of it happens on a blocking thread behind the `Remover` seam. See
[SPEC.md](SPEC.md#worktrees-and-the-one-destructive-thing-this-daemon-does).

`SpawnHarness` starts one of those harnesses — a program `[[harness]]` names, in
a new pane with a pty, in a worktree of its own, without moving focus. It is the
daemon's only worktree-creating path, so `git` is injected the way the prober
is; a harness that asked for a worktree and cannot have one is refused rather
than started in the directory you are working in. See
[SPEC.md](SPEC.md#starting-a-harness).

`RunControl` carries four rungs now. `Interrupt` and `Kill` signal the pane's
child, `SetLabel` renames it in the roster, and **`Restart`** ends the run and
starts the same `[[harness]]` entry again in the same pane, with the same label
and the same worktree, under a new `RunId`. Because a pane holds one pty, the
replacement is queued and forked by `pane_exited` once the old child has been
reaped — unless it is already gone, which is the common case. It refuses, by
name, a connection missing either `RUN_RESTART` or `HARNESS_SPAWN`, an agent
artm did not start (no `[[harness]]` entry, so no command to run again), and a
harness the configuration no longer has. There is deliberately no `Cancel`
beside it: see [SPEC.md](SPEC.md#restarting-a-run).

It also gets **a cgroup v2 leaf of its own**, created before the pane exists and
joined by the child between `fork` and `exec` — `memory.oom.group` so an OOM
kills the run as a unit, a `pids.max` floor, and whatever `[run]` asks for on
top. When the agent's process is gone the daemon reads `memory.peak` and
`pids.peak` onto the run record and then `cgroup.kill`s the leaf, which is what
finally kills a detached job that outlived the agent's shell. A host that
delegates no controller gets a warning and an unbounded agent; a bound somebody
*configured* and the host cannot apply refuses the spawn and names the key.

Every leaf lives inside **one** directory artm creates — `artm.<session>` — and
`HostLeaves::owns` refuses any kill or removal outside it. That is not tidiness:
a shell-launched daemon's delegated subtree is the slice the user's terminal is
in, and on 2026-12-13 a daemon from this tree spawned a harness into a leaf
created directly in that slice and the session died. The cause was never
established; the containment is the response. See
[SPEC.md](SPEC.md#where-the-leaves-go-which-cost-a-session-to-get-right).

**Every layout operation the wire can carry is served.** `Swap`, `Resize` and
`Equalize` used to be refused with the news that `artm-session` did not expose
the tree operations behind them. It did expose two of them, in weight; what was
missing was the unit and the window. `Resize`'s `delta` is **cells** now —
`LayoutTree::resize_cells` inverts the same cumulative arithmetic the layout is
computed with, so a count of one from a keymap moves the divider one column,
wherever the split is nested — and a pane may not be left narrower than one
cell, because a pane that computes to zero gets no winsize and its shell wraps
at a column nobody can see. `Swap` exchanges two panes and leaves every rect
where it was, focus included, so focus follows the pane. `Equalize` is applied
even to a window that is already even. Each of them then does what a split does:
recompute the geometry, resize every pane's grid *and* its pty, bump the epoch,
and send `Attached` with fresh snapshots. See
[SPEC.md](SPEC.md#layout-operations).

Serving them turned up the geometry itself: the area a session was laid out in
was read back out of the first pane's grid, which is the whole terminal only
until something splits. Two splits in a row therefore laid the session out in a
quarter of the screen. The daemon now records the size it was last given and
lays out in that, keeping the old inference only for a session no client has
sized yet.

**Tabs are real too.** `SetLayout` grew four more ops — `NewWindow`, `SelectWindow`,
`CycleWindow` and `CloseWindow` — so a session's second window is something that
can exist rather than a field nothing writes. A new window arrives active with a
pane and a shell in it, started in the session's own directory; cycling wraps and
the arithmetic is the daemon's, because the tab order is; closing a window ends
its panes' children with the same ladder a kill uses. The active window is the
**session's**, so one client's `<Tab>` moves every attached client's screen — the
argument, and what it costs, are in
[SPEC.md](SPEC.md#tabs-whose-window-is-active).

| Module | What it owns | State |
|---|---|---|
| `daemon` | All mutable state; `handle` and `tick`. No I/O at all | Serves every verb |
| `serve` | The tokio loop: listener, connections, clock, signals | Complete |
| `conn` | Framing, the codec, `SO_PEERCRED` | Complete |
| `clients` | Per-client negotiation, subscription, queue depth | Complete |
| `frames` | Where each client's mirror stands per pane, and what it has not been told yet | Complete |
| `lanes` | One client's outbound lanes: the reliable one, and the capacity-one render slot | Complete |
| `runs` | The run table, and `Deferred` for an answer a task finishes later | Complete |
| `provider` | The `Prober` seam: one `count_tokens` request, for `artm provider check` | Complete |
| `hooks` | The three hook points this daemon reaches, queued pure and run off-thread | Complete |
| `worktrees` | What this daemon remembers about the worktrees it made | Complete |
| `changes` | The `Sampler` seam: whether a worktree has anything in it, polled and bounded | Complete |
| `remove` | The `Remover` seam: sample, rails, `pre_remove` hook, `git worktree remove` | Complete; never run against a real repository |
| `lock` | Single-instance `flock`, stale-socket cleanup | Complete |
| `persist` | `state-<session>.json`, written atomically and durably, off the loop, only when changed | Complete |
| `addwt` | The `Adder` seam: `git worktree add` on a blocking thread | Complete; never run against a real repository |
| `cgroup` | One cgroup v2 leaf per run, inside one directory artm owns: the bounds, the peaks, `cgroup.kill`, the sweep | Complete for the leaf; the host probe is not published |

## The split everything here is built around

`Daemon` is a state machine with **no I/O and no clock**:

```text
handle(client, msg, now_ms) -> Vec<Out>
tick(now_ms)                -> Vec<Out>
```

An `Out` is one message addressed to one client. That shape is the point. The
hard questions in a daemon are *who is told* and *who must not be told* — the
second client attached to a session, the monitoring client that negotiated no
`SCROLLBACK`, the client whose socket has stopped draining — and none of them is
visible in a test that can only see one connection. `serve` is what is left once
that has been taken out: it reads the clock, awaits descriptors, and moves bytes.

The feature check happens once, in `Daemon::deliver`, rather than at each of the
fourteen sites that could produce a message. Under postcard an unnegotiated
message is not ignorable by the peer — it *mis-decodes* — so this is a
correctness filter and not a politeness.

## Three waits that live on the frame tick

The daemon has one thread and `Daemon` has no clock, so anything that has to
*wait* is a slot plus a deadline that `tick` reads. Three of them:

- **The kill ladder.** `kill_tree` sends `SIGHUP` and schedules `SIGTERM` and
  `SIGKILL`; `tick` calls `escalate_kills`, which is the only thing that
  advances them. It had no caller before, which meant every pane close was a
  hangup and nothing else — a child that trapped `SIGHUP` outlived its pane.
- **The resize slot.** One size per session, latest wins, applied once per
  tick. A client dragging an edge used to cost a grid reallocation, an epoch
  bump and a snapshot broadcast *per mouse event*.
- **The reattach winsize nudge.** Rows − 1 on attach, rows again `NUDGE_MS`
  later, so a full-screen child that reattached at an unchanged size repaints.
  The pause is the tick's; a sleep in `attach` would stall every other
  session's output.

Each is specified in [SPEC.md](SPEC.md#session-geometry) with the failure it
answers.

## A slow client is coalesced, not resynced

What used to happen when a client could not be handed a frame was that the frame
was dropped and the client was owed a snapshot — which answered a client too slow
to take a delta by sending it a full grid, and the log line said so out loud:
*"a client is behind; resyncing with snapshots instead of queueing deltas"*. That
line is gone, and so is the policy behind it.

What exists instead is two small modules and one changed habit.

`frames` holds, per client and per pane, the sequence number that client's
mirror is at and the ops it has not been told about. Staging a delta appends to
the pending ops; building a frame reads them without consuming them; and
`committed` — called by `serve::dispatch`, after the message is in a lane — is
the only thing that advances the baseline. **The refusal path is not a method.**
Leaving the state alone is the whole behaviour, and a path with no code cannot
have a bug in it.

Two consequences are worth stating because they are easy to get wrong:

- Concatenating two consecutive deltas' ops is exactly applying them in
  sequence, because `Grid::apply` is a fold over ops with no state but the grid.
  That is why coalescing is sound and why the merged frame keeps the earlier
  `base_seq`.
- Concatenating without a bound would be a memory leak with a correctness
  argument attached. Past 256 KiB of pending ops, the ops are thrown away and
  the pane owes a **repaint**: every row of the current viewport, as a delta
  from that client's own baseline. A repaint is valid from any baseline, so it
  stays a delta rather than becoming a resync — the distinction is not a word
  game, since a snapshot resets the client's sequence and a repaint does not.

`lanes` is the other half: a reliable FIFO bounded at 2 MiB whose overflow
disconnects the client, and a capacity-one render slot the daemon asks about
*before* it builds a frame. Queueing anything reliable while a frame is pending
demotes that frame into the reliable lane, so nothing overtakes it, and a demoted
frame still counts as the one frame in flight. That replaced a 256-message
channel; what is left of the channel is a one-slot `wake` through which the loop
nudges the connection task and, by dropping its end, ends it.

The whole thing comes from reading herdr — see §3.1 of the review, which also
explains why its 64 MB control budget is not a number artm wants.

## Deliberate deviations from SPEC.md

**The event loop is tokio's current-thread scheduler, not a hand-written
`epoll` loop.** That is ADR-0033, which supersedes ADR-0011; a run makes an
HTTPS call to a model provider and `reqwest` is not something one `epoll` loop
drives. The substance of the old rule survives intact: one thread owns all
mutable state and there is no locking anywhere in this crate.

**PTYs are drained on the frame tick rather than woken by `epoll`.** A pane's
output cannot reach a client faster than the tick in any case, so registering
each master fd buys latency no client can observe, at the cost of the
fd-registration dance on every pane create and close. What it costs instead is
one `read` per live pane per tick that usually returns `EAGAIN` — and, for a
pane with output waiting, reads until `EAGAIN` within a 1 MiB per-tick budget,
then drains a reaped child to EOF before closing its pty (SPEC.md, the event
loop). The mitigation
is that the tick rate is *adaptive*: with no live pane and no attached client
the loop sleeps 250 ms instead of 16 ms, so an idle daemon is not woken sixty
times a second to discover there is nothing to do. What would change the answer
is a pane that needs sub-frame latency — a terminal game, a `read` loop in a
PTY-level test — and neither exists.

**`catch_unwind` per client and per pane is not implemented.** The release
profile sets `panic = "unwind"` for it and SPEC.md requires it; what is here
instead is that a panic takes the process. This is the one requirement in that
document that was read and *not* done, because doing it properly means deciding
what a half-updated `Registry` means after a panic inside `handle`, and a
`catch_unwind` that resumes on inconsistent state is worse than a restart that
reads `state.json`.

## What has never run

- **A model call.** Not "never" so much as "not here any more": this daemon
  makes exactly one request to a provider, the `count_tokens` probe behind
  `provider.rs`, and nothing in the suite has ever let it leave the machine —
  which is why `Prober` is a trait. The turn loop that used to live here is
  `artm-agent`'s now, and what it has and has not done is recorded in
  [its README](../artm-agent/README.md).
- **A second user.** `SO_PEERCRED` is checked on every accept and refuses a uid
  that is not ours; nothing has ever connected from another uid.
- **A client that stops reading, for long enough to be disconnected.** The
  backpressure path is tested at every level it exists at — `frames` (a frame
  that was not committed leaves the baseline alone; a client that never drains
  costs a screen rather than a stream), `lanes` (capacity one, demotion,
  overflow), `Daemon` (a client whose slot is full is coalesced and its next
  delta applies to the screen it really has), `serve` (an overflowing client is
  disconnected and forgotten) — and there is one end-to-end test with two
  clients where one reads nothing until the end. **No real socket has ever
  filled**, and the 2 MiB reliable budget has therefore never been reached by
  anything but a test that set it to 300 bytes.
- **An eager spawn.** `eager.rs` decides *whether* to fill a project's agent
  pane — one per project, a concurrency limit, a doubling backoff — and nothing
  calls it. The gap is not the policy but the path: `spawn_harness` reports
  every failure to a `ClientId`, and an eager spawn has no client whose request
  should fail. Separating the spawning half from the reporting half is the next
  step, and until then no project opens with an agent in it.
- **A cgroup leaf with a real agent in it.** The leaf itself is no longer
  future work: `cgroup.rs` creates it, writes the bounds, hands the directory to
  the child to join before `exec`, reads the peaks and reclaims it, and the
  whole lifecycle is exercised against a real kernel by
  `a_leaf_is_created_bounded_read_and_removed_on_a_real_kernel`, which is
  `#[ignore]`d and runs in a container through
  [`ci/cgroup-tests.sh`](ci/cgroup-tests.sh). What has not happened is a
  *model's* command hitting one of those bounds: no run has been OOM-killed as a
  unit, no fork bomb has been stopped at `pids.max`, and no `memory.peak` has
  come back from a real build. The test that comes closest forks a shell
  (`artm-pty`, `a_child_joins_the_cgroup_it_was_given_before_it_execs`) and
  reads the counters of a cgroup nothing ran in.
- **A daemon spawning an agent on a real host.** It happened once, on
  2026-12-13: the leaf was created with its bounds, the harness started in it,
  and the terminal the daemon had been launched from died minutes later for
  reasons that were never established. That run is where the container
  directory, the `owns` guard and
  [`scripts/test-in-container.sh`](../../scripts/test-in-container.sh) come
  from, and it is the only time this daemon has bounded a real child. It has
  not been repeated, and the next repetition belongs in a container.
- **The host capability probe.** The daemon reads the one host fact it needs for
  itself — which controllers its own subtree delegates — and publishes nothing:
  `--add-seccomp-fd` acceptance, the Landlock ABI and unprivileged overlay are
  still unasked, and no agent is told any of it. Publishing rides a negotiated
  feature bit, which is the part that has not been designed. See
  [SPEC.md](SPEC.md#the-probe-and-what-it-costs-to-publish).
- **A run directory sweep.** `run.retain` and `run.retain_count` are still a
  configured policy with no sweeper, so run directories — and now the
  transcripts in them — accumulate. The cgroup half of reclamation is done and
  the filesystem half is not, which is the asymmetry to close next:
  `artm_run::transcript::is_sweepable` is the predicate it needs, written and
  tested in the crate that owns the file.

## The one poll, and what it costs

`changes.rs` asks git whether each worktree has anything in it, because nothing
anywhere pushes that fact. Two subprocesses per worktree, bounded four ways: no
client that negotiated `WORKTREE_CHANGES` means no fork at all, a 15-second
debounce per worktree, at most four worktrees per sweep taken round-robin, and
never two samples out for the same worktree. Worst case `8` forks per tick while
somebody is attached, `2n` per 15 s in the steady state.

A failed sample is an **unknown**, not a zero: it keeps whatever was last known,
and a worktree nobody has sampled is left out of the answer altogether. A
sampled, empty worktree is sent with zeros, because that is a different fact —
and it is the difference that lets `artm`'s `}` tell a user "nothing has
changed" rather than "nobody has looked yet".

[SPEC.md](SPEC.md#the-one-thing-this-daemon-polls) argues each bound and states
the cost.

## What this daemon refuses, and why

Every refusal here names what is missing rather than failing quietly.

**`RunAction::Restart`, in four cases.** A connection that negotiated neither
`RUN_RESTART` (the peer cannot decode the tag) nor `HARNESS_SPAWN` (this daemon
starts no configured commands) is told which bit it is short of; an agent artm
did not start is told it has no `[[harness]]` entry and pointed at
`artm agent spawn`; a harness since edited out of the configuration is answered
with what *is* configured. The happy path is in
[SPEC.md](SPEC.md#restarting-a-run).
Each refusal names what is missing rather than failing quietly.

**A `Scroll` into scrollback while the alternate screen is up.** The one that
is left of the two scrolling refusals. `Grid::scroll_up` archives nothing while
a full-screen program is drawing, so the rows "above" such a pane are whatever
ran *before* it: serving them would hand the user another program's screen and
call it this one's history. The refusal says so and says that
`ScrollTarget::Bottom` still works. Every other target — `Lines`, `Pages`,
`Top`, `Row` — is served, bounded by the pane's height, by what it retains and
by `artm_grid::MAX_WINDOW_ROWS`, and clamped rather than refused when it reaches
past the oldest retained line. `RequestSnapshot` with a negative `region.top` is
served the same way, and refused only when the pane retains nothing there at
all: a snapshot of zero rows is indistinguishable from a pane that went blank.

**`CreateSession` with `branch` or `from_ref`.** Creating a git worktree per
session is specified and `artm-worktree` is complete, but nothing wires the two
together. The refusal says to create the worktree and pass its path as `cwd`.

**`LayoutOp::CloseWindow` on a session's last window.** `Refused`, naming the
rule, because it is the rule that already refuses the last pane of the last
window: a session with nothing in it is not a state artm has a screen for. A
layout op never destroys a session — `artm kill` does, and so does the last
pane *exiting* (see below), but neither of those is a layout change.

## A session ends when its last pane exits

Typing `exit` in the only shell of a session used to freeze artm: the pane
exited, the daemon kept the session, a bare `artm` reattached to it, and no key
artm serves creates a pane — so the user was left looking at a dead session with
nothing to type into. A session whose panes have **all** exited now ends itself,
which detaches every attached client and, once the registry is empty, lets the
daemon shut down on its idle timer. `exit` in your last shell ending the whole
thing is what a user typing `exit` means.

Three things about it are easy to get wrong and are specified in
[SPEC.md](SPEC.md#a-sessions-lifetime-and-the-one-teardown):

- **The condition is every pane *exited*, not no panes left.** artm keeps an
  exited pane in the registry so `PaneExit` has something to name and the final
  scrollback has somewhere to live, so the pane count never reaches zero.
- **The question is asked after a pending restart is applied**, because a
  restart puts a live child back into the pane that just lost one.
- **One teardown.** `Daemon::close_session` is the only one, and `artm kill`
  goes through it too — seven things happen when a session ends, and two paths
  would be seven chances to disagree about them.

A client that negotiated `Features::DETACH_REASON` is told *why* its attachment
ended rather than simply vanishing, and prints the pane, its exit code, and that
the project ended with it. A peer without the bit gets the plain `Detached` it
has always got.

**The held state.** An agent's pane exits when the agent finishes, so the rule
on its own would delete a finished agent's scrollback at the instant the work
completed. A session whose last pane exited is therefore **held** while it is
still holding output nobody has read: it stays attachable, `artm ls` lists it
like any other session, and `artm kill` ends it. The hold is currently coarse —
seen-ness is the client's and the daemon has none, so a session that has ever
hosted a run is held indefinitely rather than released when its output is read.
That is what artm already did, so it is not a regression; releasing it is an
[open decision](SPEC.md#open-decisions).

## Named gaps

A gap with a name and a price, rather than a silence. Neither of these is a
bug to be fixed in passing; both are decisions somebody has to take.

### The `SIGHUP` startup window

**It exists.** `tokio::signal::unix::signal(SignalKind::hangup())` is called
inside `serve`, and everything `main` does before it — loading configuration,
taking the single-instance lock, reading the state file, restoring, sweeping stale
run cgroups — runs with `SIGHUP` at its **default disposition, which is
terminate**. A hangup in that window does not reload anything; it kills the
daemon. The window is short but it is not empty: it contains a lock acquisition,
a stale-socket cleanup and a `/sys/fs/cgroup` walk, and it is exactly the window
a `artmd` started from a terminal that is itself closing sits in. The same
argument applies to `SIGTERM` and `SIGINT`, whose dispositions are installed in
the same three lines.

**What closing it would cost, and why it is not closed.** Ignoring a signal
before a runtime exists means setting a disposition, which means `sigaction`.
`rustix` exposes it only as an `unsafe` call and `signal_hook` hides one behind
a safe wrapper, so either route costs artm **a second `unsafe` block, in a
second file, in a second crate**, against a budget that is spent: the whole
project has exactly one — the `pre_exec` closure in
[`artm-pty/src/spawn.rs`](../artm-pty/src/spawn.rs) — and
[`scripts/check-unsafe.sh`](../../scripts/check-unsafe.sh) enforces *one crate,
one file* as a gate rather than a convention, precisely so that adding the line
to a manifest costs a conversation. That gate is doing its job here. The
argument for spending it would go in this crate's SPEC first, and the number in
the gate would move in the same commit.

The cheap half-measures were considered and are worse than the gap. Registering
the signal streams earlier only moves the window, because something has to run
first. Re-execing under a wrapper that ignores the signal replaces one `unsafe`
block with a process. Neither is worth doing without being asked.

### A child inherits the daemon's signal dispositions

[artm-pty's SPEC](../artm-pty/SPEC.md#what-pre_exec-must-do) lists resetting
them as the fourth thing `pre_exec` must do, and it is not done, for the same
reason. In practice the daemon ignores nothing and blocks nothing, so a child
starts at the defaults anyway and the gap is latent. It stops being latent the
day anything in artm — or anything in a future tokio signal driver — starts
ignoring a signal artm later sends a pane.

## Two findings worth carrying out of this crate

**A `PaneId` is unique across this daemon, and that is not permission to name
one.** It used to be unique only within its session — `Registry::create` gave
each session its own `SlotMap`, so the first pane of every session was
`pane:0@1` — and `artm-session` fixed that where it lived: one registry-wide
allocator, nothing ever returned to it, so an id names one pane for the life of
the daemon and a closed pane's id names nothing. `Registry::find_pane` is
therefore correct now. It is still not what this crate uses. Every pane lookup
goes through `Daemon::pane_of`, which resolves through the session the client is
attached to, because that is the **access check** as well as the lookup — a
client holding a real id for a session it is not attached to gets `NotFound`,
which `a_pane_id_is_unique_across_sessions_and_still_needs_the_attachment`
pins. The daemon also persists the pane and session counters in its state file, so a
restarted daemon cannot mint a `PaneId` or `SessionId` that a restored run
record already names.

**`artm --session` does double duty.** It names the socket *and* the session to
act on, because the original design was one daemon per session. One daemon now
serves many, so `--session work` both looks for `work.sock` and means "the
session called work". Until they are separate flags, the client treats a name
the daemon does not have as an error rather than as a different socket.

## Running it

```sh
artmd --no-provider --log-file /tmp/artmd.log   # serve; reach no provider
artm ls                                      # against it
```

Logging never goes to stderr unless `--log-stderr` asks for it. A daemon started
from a client inherits that client's terminal, and a log line written onto a
composed screen corrupts the compositor's front buffer with nothing downstream
able to detect it.

[SPEC.md](SPEC.md) states what the daemon must be; where this file and that one
disagree, this one describes what exists.
