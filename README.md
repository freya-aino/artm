# artm

**A terminal multiplexer that is the agent harness.**

Most coding agents are a CLI you talk to. artm inverts that: it calls the model
provider itself, receives a structured turn decision, and runs the resulting
command in a bash shell it framed — inside a bubblewrap sandbox, in a git
worktree it made — then feeds the result back as the next turn. You attach to a
session the way you attach to tmux, and what you see is the agent's real shell,
not a transcript of one.

The point of *being* the harness rather than wrapping one is that artm never has
to guess. When the roster says a run is waiting on you, it is because the model
called `ask_user`; when it says a command failed, it is because artm read the
exit status out of band. There is no screen-scraping and no heuristic anywhere
in the tree.

Linux, Rust, 17 crates, 2,633 tests.

> **Status: it runs, you can attach to it, and it has never called a model.**
> `artmd` serves clients, owns PTYs and streams frames; `artm` talks to it; and
> `artm attach` puts the agent's real shell on your screen beside the agent that
> is waiting for you. But
> the machine this was built on has no API key, so the turn
> loop has been assembled, wired and tested — and never driven in anger. That is
> [gap 1](#what-is-missing), and it is the one thing standing between artm and
> being useful. Treat this as a working skeleton with an untested heart, not as
> a tool to adopt.

## Installing

Linux, x86-64 or aarch64. Needs `bash` and `git` on `PATH`, and `bwrap`
(bubblewrap): isolation is first-class, so the default sandbox is *required*,
and a run whose sandbox cannot be built fails rather than quietly reaching your
machine. The two ways to run unsandboxed are both deliberate and both say so —
`--no-sandbox` on the command line, or `sandbox.profile = "none"` in config.

**A release tarball** from the
[latest release](https://github.com/freya-aino/artm/releases/latest) — three
statically linked binaries, no toolchain, no glibc floor:

```sh
tar xzf artm-v*-x86_64-linux-musl.tar.gz
install -Dm755 artm-*/artm artm-*/artmd artm-*/artm-agent -t ~/.local/bin
```

**With Nix**, which also puts `bash`, `git` and `bwrap` where artm looks for
them — necessary on NixOS, where there is no `/usr/bin/git`:

```sh
nix run github:freya-aino/artm -- ls          # no install
nix profile install github:freya-aino/artm    # or keep it
```

**From source**, needing Rust 1.99 or newer:

```sh
cargo install --git https://github.com/freya-aino/artm artm artmd artm-agent
```

## Trying it

```sh
cargo build --release          # if you are working on it rather than using it

# Open it. No daemon running? It starts one. No session? It makes one, in the
# directory you are standing in.
./target/release/artm

# The rest of the verbs, none of which need a terminal.
./target/release/artm new work          # a session with a real shell in it
./target/release/artm ls --mem          # what exists, and what it costs
./target/release/artm agent spawn artm-agent --label fix   # an agent of its own
./target/release/artm agent ls                            # and what they are doing
./target/release/artm wait --label fix --timeout-ms 60000
./target/release/artm worktree ls         # what artm made, and who is in it
./target/release/artm worktree rm wt:3    # removed only because you asked
./target/release/artm kill work
./target/release/artm kill-server

# The daemon, when you would rather run it yourself -- under a service manager,
# or with a key in its environment. It claims no terminal, and it logs to a
# file rather than to stderr: a log line written onto a composed screen
# corrupts the compositor's front buffer with nothing downstream able to
# detect it.
./target/release/artmd --log-file /tmp/artmd.log &
```

`artm agent spawn <harness-or-preset> [--task T] [--opt name=value]` starts an
agent in a pane of a session, from a `[[harness]]` or `[[preset]]` entry in the
configuration, with that harness's `options` (model, effort, …) filled from
their defaults, the preset and `--opt`; the agent brings its own credential,
because an agent is a process of its own. `artmd --no-provider` serves
everything else and says up front that it can answer no provider check.

**The first agent needs one entry**, because artm ships no harness of its own:
a default that runs a program is exactly what the trust gate exists to make
deliberate. Put this in `~/.config/artm/harness.toml` (more in
[docs/examples/harness.toml](docs/examples/harness.toml)), then spawn it:

```toml
[[harness]]
name = "artm-agent"
command = ["artm-agent", "--no-worktree"]
report = "native"
worktree = true
```

```sh
./target/release/artm agent spawn artm-agent    # it opens on the vendor list
```

```sh
./target/release/artm provider check            # what a run would use
./target/release/artm provider check --probe    # and whether it actually works
```

`artm provider check` is answered by the **daemon**, which is the point: a
credential is resolved in the daemon's environment — one of its environment
variables, a file it can read, a command it can run — so a client that checked
its own would be answering a question nobody asked. It reports the kind, the
model, the effort, the endpoint, where the credential is read from, whether it
resolved, and whether this daemon starts runs at all. The credential itself is
never printed: the line says `resolved to an API key of 108 characters`, which
is enough to tell a truncated paste from a revoked key and not enough to be
one.

`--probe` makes one request — `/v1/messages/count_tokens`, which is free,
unmetered and not streamed — and reports one of five verdicts. Only
`Accepted` proves anything, and a gateway without a token counter is reported
as *the credential was NOT checked* rather than as a failure, because the
way to reach another model used to be a gateway speaking the Anthropic Messages
API. It is now `provider.vendor`, or `provider.base_url` with
`kind = "openai-compatible"`, and the gateway still works.

```sh
./target/release/artm                   # the agents on the left, the one you are looking at on the right
```

**That is the whole of it.** `artm` with no verb attaches, as `tmux` and
`zellij` do when you type their names; with no daemon it starts one
(`daemon.autostart`, which defaulted to `true` from the day the schema was
written and was honoured by nothing until the attach loop existed to need it);
and with no session it creates one in your working directory. `artm attach
<name>` still names a session, and a name that does not exist is still an
error, because the name was the request.

`artm attach` **works**, and what it draws is a sidebar and a view: every
project this daemon holds with the agents in each one and what they are doing,
and beside it whatever the cursor is on, at terminal width. One poll over the
terminal and the socket drives the mirror, the compositor, the key router and
the pane layout; the daemon's deltas arrive and are drawn, typing reaches the
pane the cursor is on, `<C-Space>` leaves insert mode and `<C-d> <C-d>` detaches
without touching a run. It is driven
against the real daemon by a test that types `echo` into a real bash and asserts
the shell's own echo reaches the composed screen.

Typing goes to your shell — `$SHELL`, not bash — because insert mode forwards
every byte untouched. Commands are reached with **`<C-Space>`**, which does two
things and lets no timeout decide between them: **one tap** opens a chord
against normal mode's keys and returns you to the shell when it resolves, so
`<C-Space> h` moves to the pane on the left and `<C-Space> n` jumps to whichever
agent is waiting on you — **every default is one key after `<C-Space>`**;
**two taps** toggle the sticky normal mode, where the same keys work without
the prefix: `h j k l` move focus — and `j`/`k` move the
sidebar's cursor when the sidebar has it — `<CR>` attaches to the project the
cursor is in, `=` puts the layout back, `<C-d> <C-d>` detaches and `Q` kills the
session. **`d` closes what the sidebar's cursor is on** — a project, a tab, an
agent or a shell — and asks first if the thing is still running, naming what
will go with it; a dead one closes without a question, and an agent that has
already ended has its pane closed rather than being killed again, so why it
failed is not overwritten. `d` used to be the
detach, one keystroke and no confirmation, one letter from the `<C-Space> d`
that opens the dashboard, which is why it is two keys now and why the letter
went to the key that needs it. `<C-Space> h` is the same in normal mode as at a
shell prompt — one sequence to learn, not one per mode. **`<C-Space> ?` draws
the keys themselves**: a box over the panes listing what may follow, read out of
the keymap the client is actually running, so a binding you added is in it. That one-tap prefix is ADR-0007's amendment: the ADR's
case against a prefix was about a *burst* of ten navigations, and it still
holds, but it said nothing about the single operation that is the common case
from a prompt.

**The mouse belongs to whoever asked for it, decided per frame.** `vim` in the
view gets tracking because it turned it on; a shell prompt asks for nothing, so
artm takes the mouse and gives you a selection that **stays inside one pane**
and copies when you let go — no key, no setting. That is `ui.mouse = "auto"`,
the default, and it works because the conflict is never simultaneous: you select
text at a prompt, not inside a full-screen program. `off` never claims the
mouse, `passthrough` is the child's own modes and leaves selection to your
terminal, `artm` takes click and drag always.

The default used to be `passthrough`, which left every drag to the host
terminal — whose selection is a rectangle of the *terminal's* screen, so with a
sidebar beside a view it splices the sidebar into every line. No renderer could
fix that; artm has to own the drag to clip it.

Drag in the view and what you cover is highlighted as you go; letting go copies
it with an OSC 52, so the text lands on the clipboard of the machine in front of
you even across ssh. Nothing replies to an OSC 52, so the status row says what
artm sent rather than claiming your terminal took it. A *mouse* selection goes
away when the pane's output scrolls under it, because screen cells are all it is
anchored to — what was already copied stays copied. A press **outside** the view
starts no selection in it, which sounds obvious and was not: every report used
to be clamped into the view's rect, so pressing in the sidebar and dragging
selected shell output the pointer had never been over.

**Or select with the keyboard.** `[` enters copy mode, where `h`/`j`/`k`/`l`,
`w`/`b`/`e`, `0`/`^`/`$`, `g g` and `G` move a cursor over the pane's history,
`v`/`V`/`<C-v>` anchor a selection the motions extend, and `y` copies it. That
cursor is anchored to a *line* of the transcript rather than to a cell of the
screen, so it stays where you put it while the shell goes on printing. `/` and
`?` open a line editor, type a pattern and artm walks the history a window at a
time until it finds it; `n` and `N` repeat it.

Two more things are worth knowing before you attach. **It serves thirteen of
the keymap's chords** and every other binding names itself on the status row
instead of doing nothing. And **it will not type into a pane that has a run in
it**: nothing on the wire carries artm-shell's lease holder, so a run's pane is
read-only and says so, while a pane with no run is yours. See
[crates/artm/README.md](crates/artm/README.md#what-is-missing).

## How it is put together

Sixteen crates. Counts are from a run of `scripts/test.sh` on 2026-12-12; none
is a `grep -c '#[test]'`.

| Crate | What it owns | Tests |
|---|---|---|
| [artm-core](crates/artm-core/README.md) | Ids, geometry, the task vocabulary, slot maps | 27 |
| [artm-config](crates/artm-config/README.md) | Layered configuration, the trust gate, the keymap | 172 |
| [artm-grid](crates/artm-grid/README.md) | Terminal emulation, scrollback, grid deltas | 94 |
| [artm-pty](crates/artm-pty/README.md) | Forking onto a PTY; child exit as a `pidfd`; the cgroup join | 40 |
| [artm-proto](crates/artm-proto/README.md) | The wire protocol, framing, negotiation | 99 |
| [artm-session](crates/artm-session/README.md) | Sessions, windows, panes, the layout tree | 72 |
| [artm-worktree](crates/artm-worktree/README.md) | Worktree lifecycle and the removal rails | 77 |
| [artm-shell](crates/artm-shell/README.md) | The framed bash: dispatch, capture, the lease | 167 |
| [artm-sandbox](crates/artm-sandbox/README.md) | The bubblewrap profile, its rails and its argv | 66 |
| [artm-term](crates/artm-term/README.md) | The local terminal: TTY, compositor, input, the clipboard | 157 |
| [artm-provider](crates/artm-provider/README.md) | The model call, SSE, interpretation, token usage, the probe, the transcript | 219 |
| [artm-run](crates/artm-run/README.md) | The turn loop, the floor queue, the ceilings, the transcript it writes | 167 |
| [artm-agent](crates/artm-agent/README.md) | The harness: one agent, one context, one chat | 253 |
| [artm](crates/artm/README.md) | The client: CLI, protocol, the sidebar and the view, the attach loop, the selection | 687 |
| [artmd](crates/artmd/README.md) | The daemon: sessions, panes, agents, the run's cgroup — and no turn loop of its own | 303 |
| [artm-paint](crates/artm-paint/README.md) | Renders artm's own screens to a picture, without a terminal | 28 |
| [artm-tests](crates/artm-tests/README.md) | Cross-crate vocabulary tests | 5 |

**2,633 tests pass and none fail**, with 30 more `#[ignore]`d because they fork
a real `bash`, a real `bwrap`, write into a real cgroup tree, or reach the real
Anthropic API — measured on 2026-12-26 with [`scripts/test.sh`](scripts/test.sh)
after the code-review fixes. The table's per-crate figures are from the same
run. On 2026-12-13
[`scripts/test-in-container.sh`](scripts/test-in-container.sh), which runs every
test binary in a container of its own and skips the one `#[ignore]`d doc test,
measured 1,953. The same script measured 1,496 before the which-key panel and 1,532 before the nine
parallel passes that closed gap 3 and served the keymap, both on the same day. The count has
gone *down* twice, which is the direction worth explaining. Four when the
daemon's turn loop was deleted: the tests that drove it were restated against
the path reality uses — a harness reporting its own state — and three of them
collapsed into one because the thing they distinguished no longer exists. Five
when `artm-core::token` was deleted: `EpollToken` was vocabulary for the
hand-written `epoll` loop that ADR-0033 replaced, nothing in the workspace had
referenced it since, and its five tests were the only thing still exercising
it.

Fourteen of `artmd`'s are **end to end over a real unix socket**, driving the
real client against the real daemon: a handshake, a session, a shell forked
onto a PTY, what that shell printed arriving in the client's own mirror as a
delta it applied, the folder each session's shell is in coming back as the
label of a project in the sidebar, a harness reporting `awaiting_input` from a
second connection while an attached client hears the transition, and — since
the attach loop exists — the whole attached client attaching, typing through
the real keymap and detaching, and `artm provider check` asked of the daemon
and rendered by the client. Nothing in that path is
substituted except the terminal's own descriptor, which is a socket pair,
because a test that claimed the tty would break the session that ran it.

## Decisions worth knowing before reading the code

The full set is indexed in [SPEC.md](SPEC.md#decision-record). These six explain
most of the shape.

**artm is the harness, not a driver of harnesses**
([ADR-0030](SPEC.md#adr-0030--artm-is-the-harness-not-a-driver-of-harnesses)).
artm used to drive *other people's* agent CLIs through a PTY and infer their
state from the bytes on screen: twenty-four rules, a priority order, a debounce
window and a flap guard, to answer one question — *is this agent waiting for
me?* Commit `e4b8176` deleted all of it, about 3,200 lines. The answer is now a
field copied from a tool call. If something in these documents sounds like the
old design, it is a bug in the document.

**What artm reports, it either did or observed.** `TaskState` opens with "these
are facts, not guesses". `Confidence` survives but was redefined: it no longer
grades how far to trust a classifier, it grades how *directly* the fact was
obtained. `Unknown` survives for exactly one case — a shell whose framing broke
— because artm would rather say "I cannot tell" than assert something false
about a run you are relying on.

**Two diff stages, on purpose** ([ADR-0013](SPEC.md#decision-record)). The
daemon sends *grid* deltas over the socket; the client composes its panes and
diffs *that* against its own screen. A pane producing 100 MB/s therefore costs
sixty deltas a second on the socket rather than 100 MB/s.

**The sandbox shares the PID namespace**
([ADR-0016](crates/artm-sandbox/SPEC.md#adr-0016--share-the-pid-namespace-do-not-unshare-it-by-default)).
The one decision that *narrows* isolation, and it was measured rather than
assumed: `--unshare-pid` gives the run's shell `$$ == 2`, after which "the shell
is at a prompt" can never be detected, and a detached job's pgid arrives as a
namespace-local integer that a host `kill` would aim at an unrelated process.
The stronger isolation would have cost the harness its ability to tell the truth.

**A credential is a reference, never a value**
([ADR-0021](crates/artm-config/SPEC.md#adr-0021--a-credential-is-a-reference-never-a-value)).
Configuration names an environment variable, a file or a command; it never holds
a secret, so `artm config dump` is always safe to paste.

**One thread owns all mutable state**
([ADR-0033](SPEC.md#adr-0033--tokios-current-thread-scheduler-with-a-localset)).
The daemon runs tokio's current-thread scheduler with a `LocalSet`. There is no
locking anywhere in `artmd`, and every crate below it owns its state behind
`&mut self`.

## What is missing

1. **No model has ever been called outside a test.** Every decision in the path
   is implemented and tested with no network: the request body, the SSE
   assembly, the interpretation, the retry rails and the ledger in
   `artm-provider`, and the loop around them in `artm-run`. The one request this
   workspace makes on purpose is the free `count_tokens` probe behind `artm
   provider check`. `artm-agent` assembles the real thing — credential, sandbox,
   a framed bash on a pty inside it, the provider, the turn loop. It now
   **opens before it can fail**: only a missing terminal or an unreadable
   configuration keeps the interface shut, and a missing credential is a line in
   the chat beside the list of vendors artm can reach
   ([ADR-0045](SPEC.md#adr-0045--artm-agent-opens-before-it-can-fail)).
   Everything past the request is untried.

   **A run can be carried on now.** `artm-agent --resume` reads a transcript
   back into a live run and `--list-resumable` says what there is, which closes
   the recovering half of
   [ADR-0040](SPEC.md#adr-0040--a-run-is-recoverable-and-the-transcript-is-what-makes-it-so)
   for a standalone agent. Since 2026-12-20 the daemon's half exists too: it
   names each harness's run directory, keeps it in `state.json`, and
   `artm agent restart <run>` (alias `resume`) on a run lost to a daemon
   restart carries its conversation on in a new pane. An orphaned run names
   that command, with its id, in `artm dash`, the event log and the attached
   client's status row. Nothing respawns unasked — a deliberate choice, not a
   gap (ADR-0040).
2. **`artm attach` has no `SIGWINCH`.** What stood here — "serves twelve chords"
   — stopped being true on 2026-12-13: the loop has an arm for 159 of the
   keymap's 160 chords, nine of them refusals that name what is missing, and the
   one chord with no arm is `<C-Space> T`, whose transcript no message carries.
   Copy mode is served, search included; see gap 3. **The `SIGWINCH` half of
   this heading is closed** as of 2026-12-15: what stood here — that a resize is
   noticed on a 100 ms tick "because `rustix`'s `sigaction` is `unsafe` and this
   tree forbids `unsafe` outside `artm-pty`" — was a true premise with a false
   conclusion. `signal_hook::flag::register` is a *safe* function; the unsafety
   is encapsulated in the lower registry layer, the handler only sets an
   `AtomicBool`, and the guard unregisters on drop. The client registers one, so
   a resize interrupts the poll instead of waiting out up to 100 ms of
   wrong-sized screen, and the tick remains as the backstop.
   The lease a client shows is also still local: nothing on the wire carries
   artm-shell's holder, so attaching to a *run's* pane is read-only by
   construction rather than by choice.
3. **Scrollback has a path to a client, and copy mode has a cursor.** Closed as
   of 2026-12-13, both halves, and what remains is a prompt rather than a
   cursor. `Grid::snapshot_window` is the explicit scrollback request that
   `Grid::snapshot`'s viewport clamp was documented as assuming: a bounded
   window ending at an anchor, clamped to what the pane retains and capped again
   at `MAX_WINDOW_ROWS`, with the region it answers with being **what was
   served** rather than what was asked for. The daemon serves every
   `ScrollTarget` — `Lines`, `Pages`, `Top`, `Row`, `Bottom` — and the client
   holds the rows in `mirror::ScrollView` and draws them; `[` then `<C-u>`,
   `<C-d>`, `g g`, `G` are the keys, which were already in the keymap with
   nothing behind them, and `q` returns to the live viewport.

   **What it cost.** No new message and no new feature bit: a `Snapshot` whose
   `region.top` is negative is a window of history, `Features::SCROLLBACK`
   already gated both the requests and the reply, and `PROTO_MINOR` did not
   move. The scroll position is the **client's**, kept per `(client, pane)` on
   the daemon as an anchor into the history rather than as an offset from the
   live bottom — so two clients on one session scroll independently and a pane
   printing under a scrolled client does not slide what that client is reading
   off the top of the screen. The client keeps no history of its own: one
   window per scrolled pane, re-asked for with `Lines(0)` when a delta says the
   pane moved, which is one request per scrolled pane per frame. One refusal is
   left and it is not plumbing — a scroll into scrollback while the **alternate
   screen** is up, because nothing is archived while a full-screen program
   draws, so those rows belong to whatever ran before it.

   **Copy mode now sits on top of that.** Its cursor is an *absolute line* of
   the transcript rather than a row of the screen — the window's own
   coordinates shift down by one every time the shell prints, so a row index
   would slide onto different text while standing still — and the motions, the
   three visual modes, `y`/`Y` and a search that walks the history a bounded
   window at a time are all served. A keyboard selection survives the pane
   printing underneath it, which the mouse's cannot, because lines are what it
   is anchored to; the mouse's is still screen cells and is still dropped when
   the content moves, and the two can never both be live.

   **Search is whole**, and the way it got there is the point: the matcher was
   built to a seam while there was no line editor in the client, and `/` and `?`
   were wired to the prompt the day one landed, without either half learning
   anything about the other. Two copy-mode bindings are refusals rather than
   gaps: `g p`/`g n` because nothing carries a prompt mark to a client and
   matching `$` against the screen is the screen-scraping
   [ADR-0030](SPEC.md) removed, and `g o` because this client starts no
   processes and nothing says what is under the cursor.
4. **Closed: a `PaneId` now means one thing for the life of the daemon.** Each
   session used to get its own pane slot map, so the first pane of every session
   was `pane:0@1` and `Registry::find_pane` searched an ambiguous key space.
   `artm-session` mints every pane id from one registry-wide allocator now, and
   **nothing is ever returned to it**: a closed pane's id resolves to *that pane
   is gone* and can never come to name a different pane, which is what makes an
   id safe to hand to an agent, a shim or a script. `find_pane` is correct
   rather than deleted. `artmd` persists the counter in `state.json` beside the
   run and worktree ones, because a restored run record names the pane it ran
   in.

   **What it cost: nothing on the wire.** A `PaneId` is the same packed `u64`
   it always was — generation 1 and an ever-climbing slot — so no golden byte
   moved, no `Features` bit was spent and `PROTO_MINOR` did not move. The fix
   is where the number comes from, not how it is encoded. Inside the crate,
   `Session::panes` is a `PaneSet` over a `BTreeMap` rather than a `SlotMap`,
   since there is no slot left to recycle, and `split` and `new_window` take
   the id the caller minted.

   **What deliberately did not change is the access check.** `artmd` still
   resolves a pane through the session the client is attached to, because that
   attachment *is* the authorization: a client naming another session's pane by
   its real id gets `NotFound`, and a unique id is not permission.
5. **A panic still takes the whole daemon.** The release profile sets
   `panic = "unwind"` so that per-client work can be wrapped in `catch_unwind`,
   and `artmd/SPEC.md` requires it. It is the one requirement there that was
   read and deliberately not done: resuming after a panic inside
   `Daemon::handle` means resuming on a possibly half-updated `Registry`. The
   root manifest's comment stated the wrapping as a present fact until
   2026-12-12, which made this the one gap in this list that the tree argued
   against; the comment now says what the profile is for and that nothing uses
   it yet.
6. **No hook has fired in anger.** Every one of the six points is wired now:
   `artm-agent` runs `run.pre_start` and `run.post_finish` inside the run's
   sandbox and `worktree.post_create` when it made the worktree; `artmd` runs
   `session.post_create`, `daemon.post_start` and its own
   `worktree.post_create` on blocking threads; and `worktree.pre_remove` runs
   inside `artm worktree rm`, between the decision and the deletion. This
   entry's headline said "one point has no caller at all" over a body that
   described all six as wired, which `artm-config`'s own
   `UNREACHED_HOOK_POINTS` settles: it is **empty**. What has never happened is
   a user's own hook running on a real machine — the paths are tested without
   forking, and the two tests that fork are `#[ignore]`d.
7. **No worktree is created for a *session*.** One is created for an agent —
   `SpawnHarness` makes it, or `artm-agent` makes its own — but
   `CreateSession`'s `branch` and `from_ref` are still refused, with a sentence
   saying to pass the worktree's path as `cwd`. The two paths want joining, and
   the question that blocks it is whose worktree a session's is when the agents
   in it have their own.
8. **No worktree has been removed against a real repository.** Both halves are
   wired: `artmd` and `artm-agent` create them, and `artm worktree rm <id>`
   removes one if every rail agrees — explicitly, never on a kill or when an
   agent exits. Every test of the removal drives a scripted `git`, because a
   test that made a repository and deleted a worktree would fork `git` four
   times, so no rail has yet refused a removal somebody actually asked for.
9. **artm-term is not wired to the wire.** It declares `artm-proto` and uses
   nothing from it; the client mirrors and the daemon diffs. That is a question
   of which crate should own the job rather than a missing capability.
10. **The screen is designed and not drawn.** Four ADRs were written on
    2026-12-14 and none of them is built: panes are outlined with their titles
    in the top edge rather than divided by one column of rule
    ([ADR-0042](SPEC.md#adr-0042--the-screen-is-framed-and-the-frame-is-the-boundary));
    a sidebar row leads with a coloured dot for the state and says which branch
    an agent is working on
    ([ADR-0043](SPEC.md#adr-0043--a-sidebar-row-is-a-dot-a-name-and-where-the-work-is));
    a drag under the default mouse mode still splices the sidebar into the
    view's lines, and the frame plus a one-off hint is the answer rather than a
    different renderer, because a host terminal selects its own screen and no
    renderer changes that
    ([ADR-0044](SPEC.md#adr-0044--a-selection-belongs-to-artm-or-to-the-terminal-and-the-frame-says-which)).
    The fourth, [ADR-0045](SPEC.md#adr-0045--artm-agent-opens-before-it-can-fail),
    **is** built — `artm-agent` opens on the vendor list and a missing key is a
    line in the interface — and so is `<CR>` on an agent in the sidebar, which
    enters the pane in insert mode. What a user still meets immediately: a
    session with no name given is still called `0`.
11. **The isolation stack is two layers deep, and two more are specified.** A
    sandboxed command is bounded by `bwrap`'s namespaces and mounts, and — since
    2026-12-13 — by a cgroup v2 leaf the daemon creates per run: `pids.max`
    against a fork bomb, `memory.oom.group` so an OOM kills the run as a unit
    rather than picking one process, whatever `[run]` configures on top, and
    `cgroup.kill` to reclaim by membership. What is still missing is both
    *self-applied* layers: no seccomp filter, so a command may call any syscall
    its uid allows, and no Landlock domain, so it may signal the user's other
    processes
    ([ADR-0016](crates/artm-sandbox/SPEC.md#adr-0016--share-the-pid-namespace-do-not-unshare-it-by-default)
    accepted that knowingly).
    [layered enforcement](crates/artm-sandbox/SPEC.md#layered-enforcement)
    specifies those two and **neither has code**; they were ordered seccomp (+1
    lock package) then Landlock (+4 and a gate argument), and that order still
    holds. The hazard this project has already been bitten by — a process killed
    for what it allocates — is now bounded for a *run*, and not for `artmd`
    itself or for a plain pane, which are the user's own processes rather than a
    model's.
    [The deferred ephemeral root](SPEC.md#considered-and-deferred-the-ephemeral-root)
    is still **deferred on purpose** — writes outside the worktree are already
    refused rather than absorbed, so it buys a better story about what a run
    leaves behind rather than a new boundary. What the memory bound bought it is
    the precondition it was waiting for: a tmpfs is RAM.
11. **`defaults.shell` was not trust-gated until 2026-12-12.** It is the
    program a plain pane spawns, so a project's own `.artm/config.toml` could
    choose what ran when you opened a pane in that project — running code by
    being cloned, which is the one thing the trust gate exists to prevent. It
    is gated now, alongside the new `defaults.harness`. Listed here rather than
    only in the commit because a security gate that gains a key was wrong about
    something, and this one was wrong on a key that reads like a preference and
    is a program name.
12. **A run directory is never reclaimed.** `run.retain` (14 days) and
    `run.retain_count` are in the schema; nothing sweeps them, and the only
    `remove_dir_all` of a run directory in the tree is a test guard. Every run
    leaves a scratch `$HOME` behind, keyed on a pid, and pids recycle. This was
    the smallest gap on this list, and it grew the day a run started writing
    its conversation into that directory: the missing sweep is now the
    retention policy for the transcript as well as for a scratch home, and the
    predicate it must use is written and tested
    (`artm_run::transcript::is_sweepable` — a `Finished` run is **not**
    terminal, because answering one puts it back to work). A run's **cgroup
    leaf** is reclaimed, which is the other half of the same policy and shows
    what the directory sweep owes: never kill, never touch what artm did not
    create, and run after the state file has been read rather than before.
13. **No model's command has met a bound.** The cgroup leaf is created,
    written, joined before `exec`, read and reclaimed, and every step is tested
    against this kernel — but no run has been OOM-killed as a unit, nothing has
    hit `pids.max`, and no `memory.peak` has come back from a real build,
    because gap 1 means no model has ever run a command here. The mechanism is
    proven and the scenario is not, which is the same sentence as gap 1 in a
    different place.
14. **A lost run is carried on when asked, and only a daemon-started one.** A
    real run appends every message to `conversation.jsonl` as the turn
    happens, and the reader that restores one — torn tail dropped, torn middle
    refused, unknown version refused — is called by `artm-agent --resume` and,
    through `ARTM_RUN_DIR`, by a harness `artm agent restart` starts on a lost
    run (gap 1). What is still missing: a run the daemon did not start, or one
    recorded before 2026-12-20, has no directory on record and is found only
    by `artm-agent --list-resumable`; and no test drives the whole loop —
    daemon restart, `restart`, a real agent reading its transcript back
    ([ADR-0040](SPEC.md#adr-0040--a-run-is-recoverable-and-the-transcript-is-what-makes-it-so)).

Smaller holes are in each crate's README, and two of those are worth reading in
their own right rather than summarised:
[artm-shell's *Limitations that are documented rather than asserted away*](crates/artm-shell/README.md#limitations-that-are-documented-rather-than-asserted-away)
— where artm cannot see what happened — and
[artm-sandbox's *Known gaps*](crates/artm-sandbox/README.md#known-gaps): two
isolation layers of four — and the two that are missing are the self-applied
ones — plus no uid mapping.

## Gates

CI is [`.github/workflows/ci.yml`](.github/workflows/ci.yml): six jobs over
eleven gates, no third-party actions beyond checkout and the toolchain, and
every gate either a `cargo` invocation or a script in `scripts/` so that a
contributor can run the identical check locally. All eleven pass as of
2026-12-20, measured on the tree, not carried forward: four of them (Formatting,
Tests, Docs, Markdown links) had gone red between 2026-12-18 and 2026-12-20 in
commits pushed straight to `main`, where a red CI run blocks nothing.
[`scripts/check.sh`](scripts/check.sh) runs those four in seconds and is the
pre-commit bar ([AGENT.md](AGENT.md)). Five gates landed red on purpose when CI
arrived, and were fixed rather than softened — the project's position being
that a gate introduced green is worth less than one that names a real defect on
the day it lands.

| Gate | State on 2026-12-11 |
|---|---|
| Build, Lints (`-D warnings`), Tests, Docs, Formatting | pass |
| Markdown links, Licences, Unsafe audit | pass — `unsafe` in 1 crate, 1 file, `artm-pty` only |
| Dependency ceiling | pass — 16 direct / 174 lock, ceilings 25 / 190 |
| Duplicate lock versions | pass — one documented exception, `base64` |

The duplicate gate is the one with an asterisk. It used to count duplicates by
grepping `Cargo.lock` — and the lock is the union over every target and feature,
so it was failing on `windows-sys`, `getrandom` and `embedded-io`, none of which
any Linux build compiles. It now asks `cargo tree --target` what is actually
built, across all three targets artm ships to, which leaves exactly one real
duplicate: `base64` 0.22.1 against 0.23.1, inside reqwest's own tree. That one
is a documented exception, and the exception is **self-expiring** — the gate
fails if the duplicate disappears while the entry remains, so it cannot outlive
its reason.

## Releases

A release train, in four steps and no bot commits to any branch:

```text
feature PR  ->  main  ->  [standing PR]  ->  release/next  ->  tag + tarball
```

Work lands on `main`. One pull request from `main` into `release/next` stays
open and accumulates everything merged after it — automatically, because its
head *is* `main`, so there is no state for
[`release-pr.yml`](.github/workflows/release-pr.yml) to keep. Merging it moves
`release/next`, and [`release.yml`](.github/workflows/release.yml) works out the
version, refuses to move a tag that already exists, builds a static musl
binary, checks that it really is static, and publishes the tag as the latest
release, with a tarball and a checksum.

It needs one repository setting that the workflow cannot grant itself:
*Settings → Actions → General → Workflow permissions → "Allow GitHub Actions to
create and approve pull requests"*. That toggle is a repository-level veto over
the token's own `pull-requests: write`, so without it the job fails with
`GitHub Actions is not permitted to create or approve pull requests`.

**Versions bump themselves, without writing to a branch.**
[`scripts/next-version.sh`](scripts/next-version.sh) takes the last `v*` tag and
bumps it; the standing pull request's title and the tag both come from it, so
the title is always the version a merge would cut. The branches are protected
against the actions bot, so the version is never committed to `main`: when the
tagged version differs from `Cargo.toml`, `release.yml` makes one commit on top
of the merge that sets it, and only the tag points at that commit. The tagged
source and the binaries' `--version` therefore agree, and `main` is never
written by automation.

The bump is a **patch** unless a commit in the release says otherwise. Prose
commit subjects leave nothing for a conventional-commit parser to read, so the
signal is a trailer — `Release-bump: minor`, `Release-bump: major`, or a
`BREAKING CHANGE:` footer on any commit in the release. Before 1.0 a breaking
change moves the minor. Nothing automated ever decides to ship 1.0.0: setting
`workspace.package.version` in `Cargo.toml` above the last tag overrides
anything derived.

So the only human act in a release is merging the standing pull request, which
is the decision of *when* to release rather than *what to call it*.

Upgrading needs `artm kill-server`: the running daemon is still the old binary,
and sessions outliving clients is the reason it exists. A client and daemon
that disagree about `PROTO_MAJOR` cannot half-talk to each other — the major
version is part of the socket path, so the client finds no socket rather than
mis-decoding a frame.

**Another provider.** `provider.kind` accepts `anthropic` and
`openai-compatible`; `mock` is still refused, because a configuration that reads
as a dry run while making live calls is the one failure here that costs money.

The second backend was never an HTTP problem. The turn decision is read out of
Anthropic `tool_use` blocks and the confidence rules depend on them, so the
obstacle was that `Model` was a closed enum of four Anthropic ids and the
`Provider` trait returns one — a closed set of model ids is a closed set of
vendors. `Model` is an open identifier now, usage is counted in tokens for every
model, and `artm-provider`'s OpenAI backend **translates the
wire and reuses the interpreter**: one decision logic, two wires, so the rule
about two actionable calls being a refusal cannot drift between them.

A vendor is therefore a base URL, a wire and an environment variable.
`provider.vendor = "groq"` is the whole configuration, and a vendor not in
artm's own table is one `[[provider.vendors]]` entry away — an id, a
`base_url`, and `api_key_env` naming the variable its key is in — listed on the
same page, switched to by the same `/vendor`, resolved by the same rules, and
replacing a built-in when it takes a built-in's id. The agent's interface writes
those entries too: `/vendor add`, `/vendor set` and `/vendor remove` edit
`provider.toml` without leaving the chat. Which models any of them
serves is **not written down anywhere**: `/model list` asks each vendor with a
key what it publishes today, because a catalogue in a binary or in a config file
is stale within a month and stale silently. See
[ADR-0048](SPEC.md#adr-0048--a-model-id-is-open-and-a-vendor-is-a-base-url).
**Still untested against any live service**, like everything else in this
column.

`Cargo.toml` used to claim "Linux, Rust, no C". That is no longer true: `libc`
arrives by two independent routes, `tokio → signal-hook-registry` and
`reqwest → rustls → ring`. The zero-C invariant was **deliberately spent** on
being able to speak TLS to a model provider —
[ADR-0034](SPEC.md#adr-0034--retire-the-zero-c-invariant-and-the-dependency-ceiling)
argues it and `scripts/check-deps.sh` enforces what replaced it. artm's own
syscalls still go through `rustix`'s pure-Rust backend, which is the part of the
rule that survives.

## Testing

```sh
./scripts/test.sh                       # all of it
./scripts/test.sh artm-core artm-shell  # or one crate at a time
```

**Use the script.** This code puts terminals into raw mode, forks children with
`pre_exec` and spawns shells; running its tests naively has twice killed the
session that started the run. The script encodes the rules once, in code: per
crate, both streams redirected to a log, stdin detached, timeout-bounded,
`setsid` where a crate forks real children, and `artm-term` under a hard memory
cap (`MEM_CAP_MB`, default 2048) because that suite is the one that proved a
`timeout` and a redirect do not bound the damage a test can do. CI calls the
same script, so a green local run and a green CI run mean the same thing. The
history is in [AGENT.md](AGENT.md), which is also the rule set for AI agents
working in this tree.

Two suites are `#[ignore]`d and run deliberately:
`crates/artm-shell/tests/real_bash.rs` (via `crates/artm-shell/ci/real-bash.sh`)
and `crates/artm-sandbox/tests/real_bwrap.rs`.

## Layout

```
SPEC.md             product-level to-be state and the decision index
AGENT.md            rules for agents working here, terminal safety first
flake.nix           the Nix package and the dev shell
.github/workflows/  ci.yml, and the two-step release train
crates/*/SPEC.md    per-component to-be state
crates/*/README.md  per-component current state
scripts/            the CI gates, each runnable on its own
docs/examples/      committed configuration layers
```

Every component carries both documents beside its code: `SPEC.md` for what must
hold of it, `README.md` for what exists. There is no separate specification
directory, and an architecture decision lives in the spec of the component it
governs.

## Licence

Dual-licensed under either of

- the MIT licence ([LICENSE-MIT](LICENSE-MIT)), or
- the Apache Licence, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE)),

at your option.
