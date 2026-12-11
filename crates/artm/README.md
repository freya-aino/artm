# artm

The artm client: the CLI, the client half of the wire protocol, and the
three-pane terminal.

**Current state: talking to a real daemon.** Eleven modules, **187 tests, all
passing** — 180 unit tests and seven source-scanning safety tests — observed on
2026-12-11 in a run of `scripts/test.sh`. The daemon verbs are additionally
driven against the real `artmd` over a real socket by
`crates/artmd/tests/socket.rs`.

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
| `dash` | `artm dash`: the event stream folded into a roster and printed as lines | Complete |
| `out` | A duplicate of fd 1, so nothing here calls `println!` | Complete |
| `main.rs` | The binary. The only place the real terminal is claimed | `attach` stops after `connect` |

## What is missing

**The attach loop.** Every other daemon verb is served: `cli::run_remote`
connects, handshakes, sends one request and renders the reply, and `artm ls`,
`new`, `run`, `wait`, `kill` and `kill-server` all work against a running
`artmd`. `artm attach` is the one that does not. It checks that stdin is a
terminal, connects, claims the terminal — and then returns
`Error::Unsupported`, because the loop that would join `keys`, `mirror`,
`paint` and `client` into a running terminal is not written. Every piece it
needs is here and tested; what is missing is the ~200 lines that drive them off
one poll.

That is now the only gap. `artm dash` used to be the other one, and the way it
failed is worth keeping: it is a daemon verb that is a *stream* rather than a
request and a reply, it was routed through `run_remote` anyway, and so it
blocked for the ten-second reply timeout waiting for an answer to a `Subscribe`
the daemon is right never to send. It lives in `dash` now, is refused by name in
`run_remote`, and `crates/artmd/tests/socket.rs` drives it over a real socket.

Two notes on what the green suite does and does not prove. The protocol half is
tested against [`transport::loopback`], an in-process peer whose reads return
`WouldBlock` when it has said nothing — which is how the partial-read and
silent-peer paths get tested at all — and, since the daemon exists, against a
real socket from `artmd`'s side. And `--session` still names both the socket and
the session to act on; see `crates/artmd/README.md`.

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

The attach loop, in `main.rs`. It is the only part of this crate with no
counterpart now, and for the first time it has something to attach to.

The seam that would simplify this crate is in `paint`: each locally composed
pane owns a whole `Grid` — a terminal emulator per text pane — because
artm-term exposes no writable screen and `Chrome::overlays` writes at column
zero, which is no use to a pane starting at column 24. A `Compositor` that let a
caller write cells into a rect would delete that.

See [SPEC.md](SPEC.md) for the to-be state.
