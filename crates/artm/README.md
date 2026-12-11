# artm

The artm client: the CLI, the client half of the wire protocol, and the
three-pane terminal.

**Current state: every verb served, including `attach`.** Twelve modules,
**235 tests, all passing** — 227 unit tests and eight source-scanning safety
tests — observed on 2026-12-12 in a run of `scripts/test.sh`. The daemon verbs
are additionally driven against the real `artmd` over a real socket by
`crates/artmd/tests/socket.rs`, and so, now, is the attach loop: one test there
types `echo` into a real bash through the real keymap and asserts the shell's
own echo arrives as a delta and is composed onto the screen.

| Module | What it is | State |
|---|---|---|
| `cli` | Every verb clap parses, the default when none is typed, and the local ones it answers without a daemon | Complete |
| `client` | The handshake, the request/reply pairs, the event stream | Complete against `transport::loopback` |
| `transport` | `Duplex`: a blocking byte channel. The real one is a `UnixStream`; the tested one is in-process | Complete |
| `mirror` | An arriving `Snapshot` or `GridDelta` applied to a local `Grid` | Complete |
| `paint` | Those grids composed into three panes and diffed by `artm_term::Compositor` | Complete |
| `workbench` | The layout: three panes, a status row, focus and leases | Complete |
| `keys` | artm-config's keymap joined to artm-term's decoder | Complete |
| `status` | The roster and the status line, from `RunEvent`s | Complete |
| `dash` | `artm dash`: the event stream folded into a roster and printed as lines | Complete |
| `attach` | The loop: one poll over the terminal and the socket, and what each wake means | Complete; a dozen of the keymap's actions served |
| `cli::render_provider` | `artm provider check`, which the daemon answers | Complete |
| `out` | A duplicate of fd 1, so nothing here calls `println!` | Complete |
| `main.rs` | The binary. The only place the real terminal is claimed, and the only place a process is spawned | Complete |

## What is missing

**Most of the keymap.** `DEFAULT_BINDINGS` is 120-odd chords and
[`attach`](src/attach.rs) serves twelve of them: the mode switches and the
one-shot prefix (which [`keys`](src/keys.rs) handles on its own),
`h`/`j`/`k`/`l` focus, `=` and `<C-w>`-flavoured resize, `d` detach, `Q`
session kill, `<leader> n`/`<leader> N` to jump to whatever is waiting, and
`<leader> i`/`<leader> K` to interrupt or kill the selected run. Each leader
chord is reachable from insert mode as `<C-Space> <key>`. Everything else — copy mode and its motions, tabs, the pickers,
splits, which-key, the transcript and event-log views — names itself on the
status row rather than doing nothing, because a key that silently does nothing
is indistinguishable from a key artm never received. Copy mode in particular
needs scrollback, and [scrollback has no path to a client](../../README.md#what-is-missing).

**A resize is noticed on a tick, not on a signal.** `SIGWINCH` is the obvious
mechanism and `rustix`'s `sigaction` is `unsafe`, which this workspace forbids
outside artm-pty. So `Terminal::screen_size` is re-measured on every wake and
the poll has a 100 ms ceiling, which bounds the delay rather than removing it.
A client whose terminal was resized follows within a tick; it does not follow
instantly.

**The lease is still a local stand-in.** Nothing on the wire carries
artm-shell's `Holder`, so the loop types into a pane only when it can prove
nobody is driving it — a pane with no run in it — and otherwise says *lease
unknown — artm will not type blind* and refuses. That is the honest reading of
what the protocol says today, and it is the one place where attaching to a
*run's* pane is read-only. It becomes a decoding problem the day
`DaemonMsg` carries the holder; see [`workbench`](src/workbench.rs).

**A selection of artm's own.** `ui.mouse = "artm"` enables click and drag
tracking and the loop uses the click to focus a pane; a *drag* does nothing
with it yet. Copy-on-select needs three things: a selection model, a visible
highlight, and OSC 52 to put the text on the clipboard. The highlight is the
blocker and it is the seam named at the end of this file — `Painter` composes
whole grids and cannot restyle a region, because artm-term exposes no writable
screen. An invisible selection would be worse than none.

**No worktree, no hooks, no scrollback, no `Passthrough` rendering.** `--passthrough`
is forwarded to the daemon and negotiated, and the `Passthrough` messages that
come back are dropped: the differential harness they exist for is not built.

The gap that used to be here was the loop itself, and the way the one before it
failed is worth keeping. `artm dash` is a daemon verb that is a *stream* rather
than a request and a reply, it was routed through `run_remote` anyway, and so it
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

The keymap, in `attach::Attachment::action`. Every unserved action already has a
name and a place to go, and the ones worth having next are the pickers and copy
mode — the second of which is blocked on scrollback rather than on this crate.

The seam that would simplify this crate is in `paint`: each locally composed
pane owns a whole `Grid` — a terminal emulator per text pane — because
artm-term exposes no writable screen and `Chrome::overlays` writes at column
zero, which is no use to a pane starting at column 24. A `Compositor` that let a
caller write cells into a rect would delete that.

See [SPEC.md](SPEC.md) for the to-be state.
