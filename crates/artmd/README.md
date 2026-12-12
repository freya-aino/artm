# artmd

The artm daemon: owns PTYs, sessions and agent state.

**Current state: it runs.** `artmd` binds its socket, serves the client,
spawns shells on real PTYs, streams grid deltas at frame rate, publishes events,
persists state, reloads configuration and shuts down to policy. **115 tests**,
fourteen of them end to end over a real unix socket against the real `artm`
client — measured on 2026-12-12 with `scripts/test.sh artmd`. Five of those
fourteen are recent: the real attach loop driven against this daemon, `artm
provider check`, a pane asked through its own shell which session it is in —
the fact the client's nesting refusal is built on — and `ListSessionPaths`,
which hands the client the folder each session's shell is in so its spaces pane
can name a session after its project, and a harness reporting its state from a
second connection while an attached client hears the transition.

What that sentence does *not* include is in [What has never run](#what-has-never-run).

A run's state now has two sources, and they stay distinguishable: this daemon's
own turn loop, and a **harness** reporting through `ReportAgentState` — which
also adopts the pane it came from as an agent, so something nobody asked artm to
start is still something artm can tell you about. Every reported transition goes
through `RunTable::change_state` like any other, so the clock, the urgency, the
waiters and the journal are the same ones; the reason is
`Reason::HarnessReported` and the confidence is the reporter's, never improved
on here. See [SPEC.md](SPEC.md#a-state-the-daemon-was-told).

`SpawnHarness` starts one of those harnesses — a program `[[harness]]` names, in
a new pane with a pty, in a worktree of its own, without moving focus. It is the
daemon's first worktree-creating path, so `git` is injected the way the launcher
is; a harness that asked for a worktree and cannot have one is refused rather
than started in the directory you are working in. See
[SPEC.md](SPEC.md#starting-a-harness).

| Module | What it owns | State |
|---|---|---|
| `daemon` | All mutable state; `handle` and `tick`. No I/O at all | Serves every verb but `Scroll` |
| `serve` | The tokio loop: listener, connections, clock, signals | Complete |
| `conn` | Framing, the codec, `SO_PEERCRED` | Complete |
| `clients` | Per-client negotiation, subscription, queue depth | Complete |
| `runs` | The run table, the `Launcher` seam, and `Deferred` for an answer a task finishes later | Complete |
| `launch` | The real assembly: worktree → sandbox → bash → provider | Built, never reached a model |
| `lock` | Single-instance `flock`, stale-socket cleanup | Complete |
| `persist` | `state.json`, written atomically | Complete |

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
one `read` per live pane per tick that usually returns `EAGAIN`. The mitigation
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

- **A model call.** `launch.rs` assembles the real thing — credential, sandbox
  backend, `plan_shell`, a bash on a PTY, `AnthropicProvider`, `artm_run::step`
  — and every failure *before* the fork is ordered to happen on the caller's
  thread, so a run that cannot start fails at `artm run` with a sentence. That
  path is confirmed: with no `ANTHROPIC_API_KEY` the client gets *"the provider
  credential is environment variable $ANTHROPIC_API_KEY, which is not set in the
  daemon's environment"* and the run is recorded as failed. What has never
  happened is the step after it. There is no test and there cannot be a useful
  one, which is why `Launcher` is a trait.
- **A second user.** `SO_PEERCRED` is checked on every accept and refuses a uid
  that is not ours; nothing has ever connected from another uid.
- **A client that stops reading.** The backpressure path is tested at the
  `Daemon` level (a full queue drops the delta and owes a snapshot) and at the
  `Connection` level (a 4 MiB budget drops the queue and sets `needs_resync`).
  No real socket has ever filled.

## What this daemon refuses, and why

Both refusals name what is missing rather than failing quietly.

**`Scroll`, except `ScrollTarget::Bottom`.** `Snapshot` is the only message that
carries rows, and `artm_grid::Grid::snapshot` is **clamped to the viewport** by
design — "scrollback is fetched with explicit requests, not smuggled into a
snapshot" — and the explicit request was never added. So there is no wire type
that can carry the answer to a page-up. Answering with the viewport would draw
the present as the past; `RequestSnapshot` with a negative `region.top` is
refused for the same reason.

**`CreateSession` with `branch` or `from_ref`.** Creating a git worktree per
session is specified and `artm-worktree` is complete, but nothing wires the two
together. The refusal says to create the worktree and pass its path as `cwd`.

**`LayoutOp::Resize`, `Swap` and `Equalize`.** `artm-session`'s `LayoutTree`
exposes split, close, focus and zoom. The other three need tree operations that
do not exist there.

## Two findings worth carrying out of this crate

**A `PaneId` is only unique within its session.** `Registry::create` gives each
session its own `SlotMap`, so the first pane of every session is `pane:0@1`.
`Registry::find_pane` therefore searches an ambiguous key space, and a daemon
that used it would write one session's input into another's pane by numeric
coincidence. Every pane lookup here goes through `Daemon::pane_of`, which
resolves through the session the client is attached to — which is also the
access check, which is why it is one function. The ambiguity itself is
`artm-session`'s to fix.

**`artm --session` does double duty.** It names the socket *and* the session to
act on, because the original design was one daemon per session. One daemon now
serves many, so `--session work` both looks for `work.sock` and means "the
session called work". Until they are separate flags, the client treats a name
the daemon does not have as an error rather than as a different socket.

## Running it

```sh
artmd --no-runs --log-file /tmp/artmd.log   # serve, but refuse to start runs
artm ls                                      # against it
```

Logging never goes to stderr unless `--log-stderr` asks for it. A daemon started
from a client inherits that client's terminal, and a log line written onto a
composed screen corrupts the compositor's front buffer with nothing downstream
able to detect it.

[SPEC.md](SPEC.md) states what the daemon must be; where this file and that one
disagree, this one describes what exists.
