# artm-pty — specification

**Status: to-be.** What this crate is for and what must hold of it. For what
exists today, see [README.md](README.md).

## Scope

PTY allocation and child supervision: open a pty pair, spawn a child on it,
read and write its bytes, resize it, signal it, and learn when it exits.

This is the riskiest code in artm and the only place with substantive `unsafe`.
Everything above the `PtySupervisor` trait is testable without forking.

## The zero-C rule

artm makes Linux syscalls through `rustix`'s `linux_raw` backend, which issues
them directly from Rust on x86-64 and aarch64, so **no code in artm needs a C
library**. This crate is where that claim is won or lost in terms of *syscalls*,
so it carries the only relaxation of the workspace's `unsafe_code = "forbid"`.

It is not, however, where the claim is currently lost. `libc` reaches the graph
through `artmd`'s unused `signal-hook` dependency; `rustix` is clean. See
[ADR-0015](../../SPEC.md#adr-0015--proposed-handle-signals-without-signal-hook).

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

The mock is not a convenience. It is how the session, daemon and agent layers
get tested without forking, and in particular how **harness state detection
becomes reviewable instead of a matter of opinion**: a recorded transcript
replays through a mock pane and the resulting state timeline is asserted. See
[artm-agent](../artm-agent/SPEC.md).

## Open decisions

- `thiserror` is a declared dependency and unused; this crate funnels through
  `artm_core::Error`. Either a local error enum materialises or the dependency
  comes out.
- The `[lints.rust]` comment in `Cargo.toml` cites `src/tty.rs` as the second
  audited `unsafe` site. That file is in **artm-term**, not here. The comment is
  shared boilerplate between the two crates that relax `unsafe_code`, and it is
  wrong in both: this crate has `spawn.rs` and no `tty.rs`, artm-term has
  `tty.rs` and no `spawn.rs`. Each should name only its own.
