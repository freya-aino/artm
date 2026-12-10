# artmd

The artm daemon: owns PTYs, sessions and agent state.

**Current state: empty.** `src/main.rs` is literally:

```rust
fn main() {}
```

The crate declares twelve dependencies — `artm-core`, `artm-config`,
`artm-grid`, `artm-pty`, `artm-proto`, `artm-session`, `artm-agent`, `clap`,
`rustix` (with the `event`, `net`, `process`, `time`, `fs` and `pipe` features),
`signal-hook`, `tracing`, `tracing-subscriber` — and uses **none** of them.

0 tests, because there is nothing to test.

## What is missing

Everything: the epoll loop, pty ownership, the frame tick, client serving, the
handshake, run-state sampling, signal handling, config reload, hook execution,
and state persistence. [SPEC.md](SPEC.md) states what each of those has to do,
and which existing crate already provides the pieces.

This absence is why so much of the rest of the workspace has no consumer:
`EpollToken` and `TokenKind`, `Registry`, `Session`, `Window`, `FrameReader`,
`FrameWriter`, `LayoutOp`, `RunAction`, `Subscription`, and most of
`Config` — all implemented, all tested, all waiting for this binary.

## Where to start

The first vertical slice worth building, in order:

1. Bind the socket at `socket_path()` under `lock_path()`; run the handshake;
   answer `ListSessions` with an empty list. That alone exercises framing,
   codecs, negotiation and the error paths end to end.
2. Create a session with one pane over `LinuxPtySupervisor`; register the pty fd
   and the pidfd with `epoll`; feed bytes into a `Grid`.
3. Add the `timerfd` frame tick and send `GridDelta`s to an attached client.
4. Only then: run state, hooks, persistence.
