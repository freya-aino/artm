# artm-pty — specification

**Status: to-be.** What this crate is for and what must hold of it. For what
exists today, see [README.md](README.md).

## Scope

PTY allocation and child supervision: open a pty pair, spawn a child on it,
read and write its bytes, resize it, signal it, and learn when it exits.

This is the riskiest code in artm and the only place with substantive `unsafe`.
Everything above the `PtySupervisor` trait is testable without forking.

## The syscall rule, and the invariant it used to serve

artm makes Linux syscalls through `rustix`'s `linux_raw` backend, which issues
them directly from Rust on x86-64 and aarch64, so **no code artm wrote needs a C
library**. This crate is where that claim is won or lost in terms of *syscalls*,
and it carries the **only** relaxation of the workspace's
`unsafe_code = "forbid"` — one block, the `pre_exec` closure in `spawn.rs`.
artm-term gave its relaxation back when its panic hook stopped holding a raw
descriptor, so "the two crates that relax `unsafe_code`" is now one.

> **The wider zero-C invariant is retired**, and this section no longer asserts
> it. `libc 0.2.191` is a normal dependency of the workspace by two independent
> routes — `tokio -> signal-hook-registry -> errno` and
> `reqwest -> hyper-rustls -> rustls -> ring -> getrandom` — because talking to a
> model provider means TLS. It was spent deliberately; see
> [ADR-0034](../../SPEC.md#adr-0034--retire-the-zero-c-invariant-and-the-dependency-ceiling),
> which also supersedes the ADR-0015 this paragraph used to point at. What
> survives, and what this crate is still accountable for, is the narrower claim
> above: artm's own syscalls stay in pure Rust.

`fork` is the one thing `rustix` deliberately does not expose, and hand-rolling
`forkpty` would be a mistake. Instead `std::process::Command` performs the fork
and exec, and a `pre_exec` closure does the three things that must happen in
between. That closure is the project's only substantive `unsafe`, and it is
audited and unit-covered.

Nothing else in this crate may be `unsafe`. `undocumented_unsafe_blocks` is
`deny`, not `warn`.

## Exit is an fd, not a signal

Every child gets a `pidfd`, which becomes readable when it exits, and this
crate hands it out through `exit_fd` so a caller can register it for read
readiness like any other descriptor. `artm-shell`'s driver does exactly that —
an `AsyncFd` per backgrounded job — and `artmd` does not: it reaps on the frame
tick, for the same reason it drains ptys there, which
[artmd's README](../artmd/README.md) argues for and bounds. So the `pidfd` is
the mechanism this crate provides and one of its two consumers currently uses.

The hand-written loop that used to decode a packed `TokenKind::Exit` for this is
gone with
[ADR-0033](../../SPEC.md#adr-0033--tokios-current-thread-scheduler-with-a-localset),
and the decision below never depended on how the fd was registered.

The consequence is the point: **artm installs no `SIGCHLD` handler and inherits
none of the async-signal-safety problems that come with one.** A reaper that
must be careful about what it may call is replaced by an ordinary readable fd.
Reap with `waitid` once it fires.

## Everything is non-blocking

`read` and `write` return [`Error::WouldBlock`](../artm-core/SPEC.md#the-error-type)
rather than blocking, because they run on the daemon's single event-loop thread.
A blocking pty read would stall every other pane and every connected client.

The pty controller fd must therefore be non-blocking from the moment it is
opened — not set later, where a single read between open and configuration could
hang the loop.

## What `pre_exec` must do

Between fork and exec, in order:

1. **Join the cgroup leaf**, when the caller named one. Only the write: the
   descriptor is opened before the fork, because opening a path here would mean
   building a `CString`, and nothing in this closure may allocate.
2. **Create a new session** (`setsid`), so the child is a session leader.
3. **Attach the pty as the controlling terminal**, so job control, `/dev/tty`
   and `SIGWINCH` work for the child and everything it spawns.
4. **Reset signal dispositions** inherited from the daemon, so a child does not
   start life ignoring signals artm later sends it.

A child that is not a session leader with the pty as its controlling terminal is
a bug, not a degraded mode: interactive agent CLIs depend on it.

**Why the cgroup write is here and not in the caller.** Membership is
inherited, so a bound written after the child has forked does not cover what it
already started — the failure that looks like it worked. A parent writing the
child's pid into `cgroup.procs` after `spawn` returns leaves exactly that
window open. `0` is cgroup v2's word for *the writing process*, so no pid has to
be formatted in a closure that cannot allocate. Who decides what the leaf
contains is [artmd](../artmd/SPEC.md#the-runs-cgroup-and-the-host-probe)'s;
what this crate owes is the ordering, and a leaf that cannot be opened is a
**failed spawn** rather than a child that quietly starts unbounded — the daemon
is the only thing that can decide what an unbounded run costs, and it cannot
decide it once the child is running.

## Handles and recycling

A `PtyHandle` is a generational handle in the same spirit as
[the slot map](../artm-core/SPEC.md#the-slot-map): an operation on a stale handle
must be **rejected**, never applied to whichever pane recycled that slot. An
operation on an unknown handle reports `NotFound` rather than panicking.

## Killing

`kill_tree` **escalates**: `SIGHUP`, then `SIGTERM`, then `SIGKILL`, each with
its own grace. A child that ignores the first signal must still stop. Because
the child is a session leader, signalling targets the whole process group, so an
agent's own subprocesses do not survive it.

`ExitStatus` follows shell conventions: `128 + signal` for a signalled child, so
a caller comparing against 130 for an interrupt sees what it expects.

### Three details, each of them a bug somebody already had

The ladder itself is obvious; what makes it correct is not. All of it is safe —
`rustix::process::{kill_process, kill_process_group, test_kill_process}` and
ordinary file I/O against `/proc` — and [`src/kill.rs`](src/kill.rs) is the
whole of it. **Nothing in it may become `unsafe`.**

1. **The process group first, the `/proc` scan as the fallback.** One `killpg`
   ends the overwhelming majority of panes, because `setsid` made the child the
   leader of its group as well as its session. But a grandchild that called
   `setpgid`, or that was orphaned and re-parented to init, has **left the
   group while staying in the session**, and `killpg` misses it entirely. So
   every rung *after* the first walks `/proc` for this session's members and
   signals by pid anything whose pgid is no longer the pane's. The walk is paid
   only when a rung has already failed; herdr pays it on every close, and a
   multiplexer closing twenty panes at logout does not need twenty process-table
   walks for a case that has not happened.
2. **Liveness treats `EPERM` as alive.** `kill(pid, 0)` answering `EPERM` means
   the process exists and this uid may not signal it — a setuid child is still a
   child. Only `ESRCH` is a death. An unexpected errno is read as alive too,
   because a sweep that guesses "gone" skips the survivor it exists to find.
3. **An already-reaped child is never probed.** The `pidfd` watcher sets a flag
   the moment `reap` collects a status, and a ladder past that flag sends
   nothing and reads nothing — not on `kill_tree`, not on any later tick. This
   is both the short-circuit that keeps an ordinary close at one syscall and
   the thing that makes the probe safe at all: artm stops asking about a pid
   **before** `waitpid` makes that number reusable, so it can never signal
   whichever process the kernel next hands it to.

### The grace is the caller's tick, not a sleep

`kill_tree` sends only the first rung and returns. `escalate_kills` sends the
rest, and a caller that never calls it **gets `SIGHUP` and nothing else** —
which is a pane close that silently leaves a child behind whenever that child
trapped the hangup. `artmd` calls it from the frame tick, which at 60 Hz polls
finer than the ladder's graces; `next_kill_deadline` is there for a caller that
would rather arm a timer. Blocking inside `kill_tree` is not an option: the
daemon has one thread and every other pane is on it.

### Two ladders, and which is which

This one ends a **pane**: its child, its group, its session, no survivors.
`artm-shell`'s `InterruptLevel` ladder (`^C`, `^\`, `SIGTERM`, `SIGKILL`) ends a
**turn** and must leave the shell standing, which is why its first two rungs are
control *bytes* written to the pty rather than signals — the line discipline
delivers those to the foreground group only. Confusing the two costs either an
agent that will not die or a shell whose accumulated state is gone. They share
no code on purpose.

### What is deliberately not here

Point 4 of [what `pre_exec` must do](#what-pre_exec-must-do) — resetting the
signal dispositions the child inherits — **is not implemented, and cannot be
without spending the project's `unsafe` budget a second time.** `rustix` exposes
`sigaction` only as an `unsafe` call and `signal_hook` hides one; either way
`scripts/check-unsafe.sh` would have to allow a second file. In practice the
daemon ignores nothing, so a child inherits default dispositions and the gap is
latent rather than live. `artmd`'s README records the one place it is not
latent, under *Named gaps*.

## Configuration

`PtyConfig` assembles argv, environment and window size. Required behaviour:

- An empty argv is a **config error, not a panic**. It is reachable from a
  harness TOML, so it must fail cleanly with a message naming the harness.
- `TERM` is set to a value artm can actually emulate. Advertising more than
  `xterm-256color` makes children emit sequences the grid does not yet handle;
  see [artm-grid](../artm-grid/SPEC.md).

## The test seam

`PtySupervisor` is a trait with two implementations: `LinuxPtySupervisor` (real)
and `MockSupervisor` (scripted byte streams, injectable spawn failures,
recorded writes and signals).

The mock is not a convenience. It is how the layers above get tested without
forking, and the reason is now stronger than the one originally given here. That
reason was that a recorded transcript replayed through a mock pane made *state
detection* reviewable rather than a matter of opinion; there is no classifier to
make reviewable any more. What replay is for instead is the **protocol between
artm and the shell it framed**: `crates/artm-shell/tests/transcript.rs` drives a
whole multi-turn session through `MockSupervisor`, reading back what artm
actually wrote and answering with the bytes and control records a real bash
produces, at several chunk sizes — because a mark split across two reads is the
classic way framing breaks. The rc file is a promise to another program, and
nothing else checks that both halves still agree. See
[artm-shell](../artm-shell/SPEC.md).

## Open decisions

- `thiserror` is a declared dependency and unused; this crate funnels through
  `artm_core::Error`. Either a local error enum materialises or the dependency
  comes out.
- Resolved, and recorded because it was wrong for a while: the `[lints.rust]`
  comment in `Cargo.toml` used to cite `src/tty.rs` as a second audited
  `unsafe` site. That file is **artm-term**'s and this crate has never had one.
  The comment was boilerplate shared between the two crates that relaxed
  `unsafe_code`; there is only one such crate now — `6502acb` put artm-term
  back to `forbid` — so the comment names `src/spawn.rs` and nothing else, and
  `scripts/check-unsafe.sh` pins the count at one crate and one file.
