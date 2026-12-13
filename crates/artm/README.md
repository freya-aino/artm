# artm

The artm client: the CLI, the client half of the wire protocol, and the
terminal workbench.

**Current state: every verb served, including `attach`.** Seventeen modules,
**339 tests, all passing** — 331 unit tests and eight source-scanning safety
tests — observed on 2026-12-13 in a run of `scripts/test.sh`. The daemon verbs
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
| `paint` | Those grids composed into the two panes and diffed by `artm_term::Compositor` | Complete |
| `workbench` | The layout: a sidebar, a view, a status row, focus and the lease | Complete |
| `keys` | artm-config's keymap joined to artm-term's decoder, with the mode switch as the floor under any mode a config strands you in | Complete |
| `status` | The roster and the status line, from `RunEvent`s | Complete |
| `spaces` | The sessions this daemon holds, from one listing and the session events after it, with the pane count a listing carries | Complete |
| `tree` | The sidebar: projects, their agents, the attached project's terminals, and how many shells are in the projects you are not in | Complete |
| `dash` | `artm dash`: the event stream folded into a roster and printed as lines | Complete |
| `attach` | The loop: one poll over the terminal and the socket, and what each wake means | Complete; the session's layout, the run controls, the views and the panel among the actions served |
| `help` | The which-key panel `<leader> ?` draws: the keymap's own bindings, laid out as a box | Complete |
| `views` | The event log `<leader> e` draws and the dashboard `<leader> d` draws, as boxes over the panes | Complete |
| `select` | A selection in the view: anchor, head, phase, the rects to highlight and the text under them | Complete |
| `cli::render_provider` | `artm provider check`, which the daemon answers | Complete |
| `out` | A duplicate of fd 1, so nothing here calls `println!` | Complete |
| `main.rs` | The binary. The only place the real terminal is claimed, and the only place a process is spawned | Complete |

## What is missing

**Most of the keymap.** `DEFAULT_BINDINGS` is 120-odd chords and
[`attach`](src/attach.rs) serves two dozen of them: the mode switches and the
one-shot prefix (which [`keys`](src/keys.rs) handles on its own),
`h`/`j`/`k`/`l` focus, `w`/`W` to move the cursor, `=` and `<C-w>`-flavoured
resize, `s`/`v` split, `x` close, `o` close-others, `z` zoom, `d` detach, `Q`
session kill, `<leader> n`/`<leader> N` to jump to whatever is waiting,
`<leader> i`/`<leader> K` to interrupt or kill the selected run, `<leader> r`
to restart it — same pane, same harness, same label — `<leader> ?`
which draws the keys themselves (see [`help`](src/help.rs)), `<leader> e` and
`<leader> d` which draw the event log and the dashboard (see
[`views`](src/views.rs)), and copy mode's `y` (`copy.yank`), which copies
whatever the mouse selected. Each leader chord is reachable from insert mode as
`<C-Space> <key>`. Everything else — copy mode and its motions, tabs, the
pickers, splits and the transcript view — names itself on the status row rather
than doing nothing, because a key that silently does nothing is
indistinguishable from a key artm never received. Copy mode's *scroll*
bindings — `<C-u>`, `<C-d>`, `g g`, `G` — are served as of 2026-12-13, now that
there is [a path for the rows](../../README.md#what-is-missing); its cursor and
its motions are not, and the scroll bindings move what the pane shows rather
than pretending to be them.

**The transcript view, and it is a protocol gap rather than a client one.**
`<leader> t` still names itself. A run's transcript is `conversation.jsonl` in
its directory on the *daemon's* host and no message carries a line of it, so
serving it means either reading a path the client may not share a filesystem
with — artm is routinely attached over ssh — or inventing a wire format here.
[SPEC.md](SPEC.md#artms-own-views) names the message that is missing.

**Three of the layout chords, and the mode behind `r`.** The session's layout
is the daemon's and [`attach`](src/attach.rs) now drives it (see
[SPEC.md](SPEC.md#the-sessions-layout)), but three of the twelve bound chords
cannot do what they say and report what is missing instead.
`H`/`J`/`K`/`L` would be `LayoutOp::Swap`, which `artmd::Daemon::set_layout`
refuses along with `Resize` and `Equalize`: artm-session exposes no way to
exchange two panes in a layout tree. `S`/`V` mean *split, then start an agent in
the new pane*, and `ClientMsg::SpawnHarness` names a session rather than a pane
— the daemon allocates one itself — so they start the agent, in a pane of its
own, and say which half did not happen. `r` enters `mode.pane_resize` and that
mode is deliberately empty: the only divider this client can move is the
sidebar's, `<C-w>` plus a direction already moves it from normal mode, and the
daemon-side resize the mode is shaped for is the one it refuses.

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

**Copy mode proper.** Selecting with the mouse is built: under
`ui.mouse = "artm"` a drag in the shell pane highlights what it covers,
releasing puts the text on the clipboard with an OSC 52, and `copy.yank` copies
the same selection from the keyboard. [`select`](src/select.rs) is the model,
`Compositor::restyle` is the highlight — the seam this file used to name as the
blocker, now in artm-term — and `clipboard::Copied` is why the status row says
what artm *sent* rather than claiming the clipboard was set: nothing replies to
an OSC 52. A selection is dropped when the pane's content moves under it or the
terminal is resized, because a selection is still anchored to screen cells and
not to lines of the transcript; what was already copied stays copied.

What is still missing is a *keyboard* way to make a selection: copy mode's
cursor, its motions, its visual modes, and search. The gap that used to block
them is closed — a client can now hold and draw a window of a pane's history —
so what is left is the cursor and the motions themselves, over a view that can
already move.

**Scrolling back is served, and what it holds is one window.** `[` enters copy
mode, `<C-u>` and `<C-d>` move half a page, `g g` and `G` go to the ends of the
retained history, and `q` or `<Esc>` returns to the live viewport. The client
keeps **no** scrollback of its own: the daemon holds it and serves a bounded
window per request, so the mirror holds exactly one snapshot's worth of rows
per scrolled pane and the live grid goes on taking deltas underneath. The
status row says how far back the view is, because a screen showing the past has
to say so.

**No worktree, no hooks, no `Passthrough` rendering.** `--passthrough`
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
mode's cursor — which is now a job in this crate rather than a gap below it,
since `mirror::ScrollView` holds the rows a cursor would move over.
`view.transcript` is the one that is blocked on the *protocol*, and
[SPEC.md](SPEC.md#artms-own-views) says exactly which message would unblock it.
The three layout chords that report themselves are blocked on the daemon
instead: `LayoutOp::Swap` and a `SpawnHarness` that can name a pane would turn
`H`/`J`/`K`/`L` and `S`/`V` into a few lines each here.

The seam that would simplify this crate **now exists and is only half used**:
`Compositor::patch` writes a caller's own cells into a rect and
`Compositor::restyle` changes the styling of a region, both applied between
`compose` and `diff`. The highlight uses the second. The first is what would
delete `paint`'s per-pane `Grid` — a terminal emulator per text pane, because
until now there was no writable screen and `Chrome::overlays` writes at column
zero, which is no use to a pane starting at column 24 — and moving the roster
and spaces panes over to it is a change with its own risk (the titles carry SGR,
the lines are sanitized and clipped on the way through the emulator) that the
mouse did not need. It is the next cleanup here.

See [SPEC.md](SPEC.md) for the to-be state.
