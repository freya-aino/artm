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

Every child gets a `pidfd`, which becomes readable when it exits. The daemon
registers it with `epoll` like any other descriptor
([`TokenKind::Exit`](../artm-core/SPEC.md#epoll-token-packing)).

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

Three things, in order, between fork and exec:

1. **Create a new session** (`setsid`), so the child is a session leader.
2. **Attach the pty as the controlling terminal**, so job control, `/dev/tty`
   and `SIGWINCH` work for the child and everything it spawns.
3. **Reset signal dispositions** inherited from the daemon, so a child does not
   start life ignoring signals artm later sends it.

A child that is not a session leader with the pty as its controlling terminal is
a bug, not a degraded mode: interactive agent CLIs depend on it.

## Handles and recycling

A `PtyHandle` is a generational handle in the same spirit as
[the slot map](../artm-core/SPEC.md#the-slot-map): an operation on a stale handle
must be **rejected**, never applied to whichever pane recycled that slot. An
operation on an unknown handle reports `NotFound` rather than panicking.

## Killing

`kill_tree` **escalates**: the polite signal first, then, after a grace period,
`SIGKILL`. A child that ignores the first signal must still stop. Because the
child is a session leader, signalling targets the whole process group, so an
agent's own subprocesses do not survive it.

`ExitStatus` follows shell conventions: `128 + signal` for a signalled child, so
a caller comparing against 130 for an interrupt sees what it expects.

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
