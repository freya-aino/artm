# artm

The artm client: the CLI, the client half of the wire protocol, and the
three-pane terminal.

**Current state: built and tested against an in-process peer; no daemon to talk
to.** Ten modules, **172 tests, all passing** — 165 unit tests and seven
source-scanning safety tests — observed on 2026-12-11 in a run of
`scripts/test.sh`.

| Module | What it is | State |
|---|---|---|
| `cli` | Every verb clap parses, and the local ones it answers without a daemon | Complete |
| `client` | The handshake, the request/reply pairs, the event stream | Complete against `transport::loopback` |
| `transport` | `Duplex`: a blocking byte channel. The real one is a `UnixStream`; the tested one is in-process | Complete |
| `mirror` | An arriving `Snapshot` or `GridDelta` applied to a local `Grid` | Complete |
| `paint` | Those grids composed into three panes and diffed by `artm_term::Compositor` | Complete |
| `workbench` | The layout: three panes, a status row, focus and leases | Complete |
| `keys` | artm-config's keymap joined to artm-term's decoder | Complete |
| `status` | The roster and the status line, from `RunEvent`s | Complete |
| `out` | A duplicate of fd 1, so nothing here calls `println!` | Complete |
| `main.rs` | The binary. The only place the real terminal is claimed | Stops at `connect` |

## What is missing

**A peer.** `artm attach` checks that stdin is a terminal, resolves the socket
path, and returns `Error::Unsupported` naming why there is nothing there:
`artmd` is `fn main() {}`. Everything the client would then do — handshake,
snapshot, delta application, compositing, input routing, the event stream — is
implemented and exercised against [`transport::loopback`], an in-process peer
whose reads return `WouldBlock` when it has said nothing, which is how the
partial-read and silent-peer paths get tested at all.

So the honest summary is: this crate has never spoken to another process. Its
failure mode when it does is unknown, and no test here can find it.

## The safety suite

`tests/safety.rs` reads this crate's own source rather than exercising it,
because the dangerous things a terminal client does are dangerous *precisely*
because a test cannot safely do them: a test that put fd 0 into raw mode to
prove raw mode works would leave the session that ran `cargo test` with no echo
and no cursor. artm-term makes `TtyGuard::enter_stdin` unreachable from its own
tests by requiring a witness whose constructor is `#[cfg(not(test))]` — but a
dependency is never compiled with `cfg(test)`, so from here the witness is
always available and the discipline has to be local.

The scans read **code, not comments**. The file that performs a dangerous call
is exactly the file whose module doc should explain it, and a guard that forbids
naming `enter_stdin` in prose forbids documenting the one call it exists to
protect. `main.rs`'s module doc names both `claim_from_main` and `enter_stdin`,
deliberately.

## Where to start

The daemon. There is no slice of this crate left that can be finished without
one; see [artmd/SPEC.md](../artmd/SPEC.md).

The seam that would simplify this crate is in `paint`: each locally composed
pane owns a whole `Grid` — a terminal emulator per text pane — because
artm-term exposes no writable screen and `Chrome::overlays` writes at column
zero, which is no use to a pane starting at column 24. A `Compositor` that let a
caller write cells into a rect would delete that.

See [SPEC.md](SPEC.md) for the to-be state.
