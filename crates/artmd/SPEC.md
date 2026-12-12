# artmd — specification

**Status: to-be, and largely built.** This document states what the daemon must
be; [README.md](README.md) states what it is, and names the three places they
disagree — the event loop's shape, PTY readiness, and `catch_unwind`.

Everything below is already constrained by code that exists: the token kinds in
[artm-core](../artm-core/SPEC.md#epoll-token-packing), the protocol in
[artm-proto](../artm-proto/SPEC.md), the session model in
[artm-session](../artm-session/SPEC.md), and `DaemonConfig` in
[artm-config](../artm-config/SPEC.md). The daemon is the missing consumer of all
four.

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
> What that costs, concretely: `EpollToken` and `TokenKind` in `artm-core` have
> no consumer, and the stale-generation rule below is enforced by the slot maps
> rather than by token decoding. The table is kept because it is still the right
> description of *what the daemon waits on*, and because the day a pane needs
> sub-frame latency it is the design to come back to.

**Single-threaded `epoll`.** One thread owns all mutable state; there is no
locking and no async runtime. Six fd kinds, distinguished by the packed
`EpollToken` and nothing else — no side table keyed by raw fd:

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
- Honour the negotiated feature set per client: a client without `SCROLLBACK`
  must not be sent scrollback.
- Enforce the per-client byte budget. On overflow, **drop queued deltas and
  resync with a snapshot** — never grow, never block a pane's reader. See
  [backpressure](../artm-proto/SPEC.md#backpressure).
- Publish the event stream with resumable sequence numbers, so a monitoring
  client can reconnect without replaying the world.

## Session geometry

A session has **one** size, and the daemon owns it. An `Attach` or a `Resize`
from any attached client replaces it: the session's layout is rebuilt at that
size, every pane's grid and pty is resized to match, the epoch is bumped so
deltas computed for the old geometry are discarded rather than applied, and
every attached client is sent the new layout and fresh snapshots. The size a
client sends is **the pane it is showing**'s and not its terminal's, because
the pane layout is the client's own and the daemon knows nothing about it.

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

Every pane is told the session it belongs to through `ARTM_SESSION`
(`artm_proto::SESSION_ENV`), carrying the session's **name**. That is a contract
with the client and not a convenience: a daemon that exported the id, another
variable, or nothing at all would silently turn the nesting refusal off, and the
symptom would not be an error but a terminal nobody can type into.

## The frame tick

At most one frame per client per tick, 60 Hz-ish. Per tick:

1. Drain readable ptys into their grids.
2. For each client, compute a delta per **dirty** pane only — the dirty set is a
   bitset indexed by slot, sized from `SlotMap::slot_capacity()`.
3. Coalesce screen updates.
4. Emit state transitions, which are **never droppable**.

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
- **The token is resolved, never searched.** `AGENT_ENV` carries a session and a
  pane together, and the pane is looked up *through its session*: a `PaneId`
  comes from a per-session slot map, so a search across sessions would find the
  wrong pane. A token that does not resolve is refused and named.
- **A report from a connection that did not negotiate `AGENT_STATE` is refused
  out loud**, not dropped. The delivery filter would silently discard an
  `AgentList`, and a harness whose report went nowhere would believe it had
  been heard.
- **Interrupting or killing an agent is signalling a process.** Every agent is
  a child in a pane, so `RunAction::{Interrupt, Kill}` goes to the pane's
  process group — the same thing typing `^C` into its view does. There is no
  channel to a turn loop to prefer, because there is no turn loop here.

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

`state.json` under the state directory, holding sessions, panes, runs and their
outcomes. Ids are safe to persist precisely because
[they are never reused](../artm-core/SPEC.md#typed-ids): a `RunId` in a state
file cannot later denote a different run.

Writes are atomic (write-then-rename). A corrupt state file must degrade to
"no prior state" with a warning, not prevent startup.

## What exists to build on

| Needed | Status |
|---|---|
| Event-loop token packing | [artm-core](../artm-core/README.md) — done |
| Session, window, pane, layout | [artm-session](../artm-session/README.md) — done |
| Terminal emulation and deltas | [artm-grid](../artm-grid/README.md) — done |
| Pty spawning and supervision | [artm-pty](../artm-pty/README.md) — done |
| Wire protocol and framing | [artm-proto](../artm-proto/README.md) — done |
| Worktree lifecycle and removal rails | [artm-worktree](../artm-worktree/README.md) — done, including the real `git` backend |
| The bash turn harness | [artm-shell](../artm-shell/README.md) — done, core and async driver both |
| Sandbox profile, rails and argv | [artm-sandbox](../artm-sandbox/README.md) — done; no caller |
| The model call | `artm-provider` — done |
| The turn loop | `artm-agent` — a process of its own, not this daemon's |
| Configuration and trust | [artm-config](../artm-config/README.md) — done |
| **The loop that uses all of it** | **this crate — built; see README.md** |

## Open decisions

- **Signal handling is no longer a decision, and the invariant behind it is
  gone.** This entry argued for dropping `signal-hook` in favour of a `rustix`
  `signalfd`, on the grounds that it was the sole reason `libc` was in artm's
  dependency graph. It is not: `tokio` pulls `signal-hook-registry` regardless,
  and the TLS stack pulls `libc` by a second route, so the zero-C invariant was
  spent rather than defended —
  [ADR-0034](../../SPEC.md#adr-0034--retire-the-zero-c-invariant-and-the-dependency-ceiling)
  supersedes the ADR-0015 this entry pointed at. What is actually open here is
  narrower: this crate now runs tokio's current-thread scheduler with a
  `LocalSet`
  ([ADR-0033](../../SPEC.md#adr-0033--tokios-current-thread-scheduler-with-a-localset)),
  so the question is which of tokio's signal facilities the loop uses, not
  whether to avoid one.
- **Where the hook executor lives.** This spec places it here, because hooks
  fire on daemon-side events and must not block the event loop. The alternative
  — a helper process — buys isolation at the cost of a second binary to ship and
  a protocol to define. Still unresolved, and still for the same reason: no hook
  point is implemented. `artm-run`'s `HookExecutor` exists and the daemon does
  not call it, so the decision has not had to be made.
- **Which of tokio's signal facilities.** Decided: `tokio::signal::unix::signal`
  for `SIGTERM`, `SIGINT` and `SIGHUP`, awaited as three branches of the loop's
  `select!`. No `signalfd`, no handler, and nothing to be async-signal-safe
  about, which was the whole point of the entry this replaces.
- **Scrollback has no wire path.** Not a daemon decision but it surfaces here:
  `ScrollTarget` asks for rows above the viewport and `Grid::snapshot` is
  clamped to the viewport by design, so the daemon refuses a scroll and names
  what is missing. Whoever adds the explicit scrollback request decides its
  shape — a new message behind a feature bit is the obvious candidate, since
  growing `Snapshot` would change the bytes of a message that already exists.
- **Reload granularity.** Decided as the conservative reading: a reload rebuilds
  the whole configuration atomically, and `daemon.socket` changing is reported
  in the `ConfigReloaded` event as requiring a restart rather than applied.
  `daemon.on_exit` is reported as applying from then on, not to children already
  running. Both are reported rather than silently ignored, because a user who
  edited a key and saw nothing happen has no way to tell which of the two it
  was.
