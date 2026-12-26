# artm

The artm client: the CLI, the client half of the wire protocol, and the
terminal workbench.

**Current state: every verb served, and 159 of the keymap's 160 chords.** Nineteen modules,
**562 tests, all passing** — 554 unit tests and eight source-scanning safety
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
| `pending` | What the attach loop has asked the daemon and not yet heard back about, so each resync, refresh and listing is sent once, and the fence that ties a `CreateSession` to its answer | Complete |
| `paint` | Those grids composed into the two panes and diffed by `artm_term::Compositor` | Complete |
| `workbench` | The layout: a sidebar, a view, a status row, focus and the lease | Complete |
| `keys` | artm-config's keymap joined to artm-term's decoder, with the mode switch as the floor under any mode a config strands you in | Complete |
| `status` | The roster, the status line and the tab bar, from `RunEvent`s and the session snapshot | Complete |
| `spaces` | The sessions this daemon holds, from one listing and the session events after it, with the pane count a listing carries | Complete |
| `tree` | The sidebar: projects, their agents, the attached project's terminals, and how many shells are in the projects you are not in | Complete |
| `dash` | `artm dash`: the event stream folded into a roster and printed as lines | Complete |
| `attach` | The loop: one poll over the terminal and the socket, and what each wake means | Complete; the session's layout, the run controls, the views, the prompts, the pickers and the tabs among the actions served |
| `help` | The which-key panel `<C-Space> ?` draws, and the box every overlay is drawn in | Complete |
| `views` | The event log `<C-Space> e` draws and the dashboard `<C-Space> D` draws, as boxes over the panes | Complete |
| `prompt` | The line editor: a caption, one editable line, `<CR>` and `<Esc>` | Complete |
| `picker` | The list picker: rows, a cursor, `<CR>` takes one | Complete for the two lists the client holds |
| `select` | A selection in the view: anchor, head, phase, the rects to highlight and the text under them | Complete |
| `copy` | Copy mode's cursor as an absolute line, its motions, the three visual shapes and a search that walks the history a window at a time | Complete; `g p`/`g n`/`g o` are refusals by design |
| `cli::render_provider` | `artm provider check`, which the daemon answers | Complete |
| `out` | A duplicate of fd 1, so nothing here calls `println!` | Complete |
| `main.rs` | The binary. The only place the real terminal is claimed, and the only place a process is spawned | Complete |

## What is missing

**The screen this crate is specified to draw.** Four ADRs landed on 2026-12-14
and two of them are implemented, so `SPEC.md` is ahead of `src/` in three
places and this is the list: panes are still divided by a one-column rule rather than
outlined with their titles in the top edge ([SPEC](SPEC.md#the-panes),
requirement 7); the run-scoped chords still want
their leader with the cursor in the sidebar — `keymap.bind`'s `when` clause
**does** have a consumer now, and the reason those five letters are still not
bound under it is that the resolved keymap holds one binding per
`(mode, chord)`, so binding `r` in the sidebar would take `mode.pane_resize`
away from the view
([SPEC](SPEC.md#with-the-cursor-in-the-sidebar-the-run-scoped-keys-act-on-it)). `<CR>`
is no longer on this list: it is served inside the client as `tree.enter`, which
is the shape the remaining five will take if they are ever served at all; and a
drag under `ui.mouse = "passthrough"` still splices the sidebar into the view's
lines with nothing said about it
([SPEC](SPEC.md#selecting-with-the-mouse-and-the-clipboard)). `MIN_COLS` and
`MIN_ROWS` are still 60 × 8 and the frame makes them 62 × 10.

**`<CR>` goes into whatever the cursor is on.** In the view it is the way back
to insert; on a project it attaches; on a tab it makes that window the session's
active one; on an agent or a shell it focuses the view *and* returns to insert,
because answering an agent is looking at it and typing to it. One action and not
two bindings, because `<CR>` was listed **twice** in normal mode — `mode.insert`
and then `session.attach_selected` — and the resolved map keeps the last, so the
half that entered a pane was dead from the day it was written. `Keymap::check`
could never have caught it: by the time it runs there is one binding and nothing
to compare against. [`keymap`](../artm-config/src/keymap.rs) now asserts the
property on the table itself, which is where a duplicate is still visible.

**One chord of the keymap, and seven honest refusals.** `DEFAULT_BINDINGS` is
158 chords and [`attach`](src/attach.rs) has an arm for 157 of them — a figure
that was *twelve* on 2026-12-13 before nine parallel passes landed, and the
count is a measurement rather than a claim: the script behind it diffs the
action names `action()` and [`copy`](src/copy.rs) match against the keymap's
own table. Seven of those arms are **refusals that name what is missing** rather
than keys that work: `<C-Space> c` (there is no cancel rung — see
[artm-proto's SPEC](../artm-proto/SPEC.md)), `<C-Space> b` (no broadcast on the
wire), `g p`/`g n` and `g o` (artm-shell
marks prompts with a nonce-signed OSC 133 and nothing carries the mark to a
client; and artm starts no processes), and `S`/`V`, which do the agent half of
*split-then-spawn* because `SpawnHarness` names a session rather than a pane.
What the rest serve: the mode switches and the
one-shot prefix (which [`keys`](src/keys.rs) handles on its own),
`h`/`j`/`k`/`l` focus, `w`/`W` to move the cursor, `=` and `<C-w>`-flavoured
resize, `s`/`v` split, `x` close, `o` close-others, `z` zoom, `<C-d> <C-d>` detach
(`d` was the detach until 2026-12-15 — one keystroke, no confirmation, and one
letter from `<C-Space> D`'s dashboard — and `d` now closes what the sidebar's
cursor is on), `Q` session kill, `<C-Space> n`/`<C-Space> N` to jump to whatever is waiting,
`<C-Space> I`/`<C-Space> X` to interrupt or kill the selected run, `<C-Space> R`
to restart it — same pane, same harness, same label — `<C-Space> ?`
which draws the keys themselves (see [`help`](src/help.rs)), `<C-Space> e` and
`<C-Space> D` which draw the event log and the dashboard (see
[`views`](src/views.rs)), and the whole of copy mode — its cursor, every
motion, the three visual modes, `y`, `Y`, and `/`, `?`, `n`, `N` (see
[`copy`](src/copy.rs)), the prompt and the pickers behind `m`, `p`,
`O`, `F`, `G`, `a`, `P` and `:` (see [`prompt`](src/prompt.rs) and
[`picker`](src/picker.rs)), and `t`/`<Tab>`/`<S-Tab>` for tabs. Every one of these is
one key in normal mode and reachable from insert mode as `<C-Space> <key>`. A key that silently does
nothing is indistinguishable from a key artm never received, which is why even
the refusals say something.

**The transcript view, and it is a protocol gap rather than a client one.**
`<C-Space> T` still names itself. A run's transcript is `conversation.jsonl` in
its directory on the *daemon's* host and no message carries a line of it, so
serving it means either reading a path the client may not share a filesystem
with — artm is routinely attached over ssh — or inventing a wire format here.
[SPEC.md](SPEC.md#artms-own-views) names the message that is missing.

**One of the layout chords, and the mode behind `r`.** The session's layout is
the daemon's and [`attach`](src/attach.rs) now drives all of it (see
[SPEC.md](SPEC.md#the-sessions-layout)): splits, close, close-others, zoom,
`H`/`J`/`K`/`L` to swap with the neighbour the client resolves itself, and
`<C-w>` plus a direction, which moves the sidebar's boundary from the sidebar
and a divider inside the session from the view. One chord still cannot do what
it says. `S`/`V` mean *split, then start an agent in the new pane*, and
`ClientMsg::SpawnHarness` names a session rather than a pane — the daemon
allocates one itself — so they start the agent, in a pane of its own, and say
which half did not happen. `r` enters `mode.pane_resize` and that mode is
deliberately empty: `<C-w>` plus a direction already moves every divider there
is from normal mode, and a sticky mode for one of them would be a second way to
do one thing.

**The two input primitives are built**, and with them the keys that were waiting
on a line of text or a list. [`prompt`](src/prompt.rs) is the line editor and
[`picker`](src/picker.rs) is the chooser; both are pure models drawn in
[`help`](src/help.rs)'s box, and an open one owns the keyboard outright —
`InputRouter::set_capture`, which overrides even the passthrough list, for the
reasons [`prompt`](src/prompt.rs)'s module doc argues. Served now: `<C-Space> m`
(`run.set_label`), `<C-Space> p` (`run.send_prompt`, which types the line into the
agent's own pane and submits it), `<C-Space> O` (`session.new`), `<C-Space> F` and
`<C-Space> G` (the branch for a worktree session or a worktree agent), `:`
(a command line over `:detach`, `:new`, `:label`, `:kill-session` and `:keys`,
with anything else refused by name), and the agent and session pickers
(`<C-Space> a`, `<C-Space> P`). `keymap.which_key_delay` is read as well: a chord
left half-typed raises the keys on its own, showing the menu under the prefix.

Three of the twelve still name themselves, each for a stated reason.
`agent.broadcast` is **refused**: there is no broadcast on the wire and a
client-side fan-out would reach only the attached session's agents while typing
into whatever the rest are running (see `BROADCAST_REFUSAL` in
[`attach`](src/attach.rs)). `workspace.picker` and `worktree.picker` keep the
sidebar redirect, because nothing on the wire names a workspace and nothing
takes a `WorktreeId` but a removal — and since 2026-12-20 they are **not bound
by default** (they were `<C-Space> M` and `<C-Space> f`): a key in the which-key
panel whose only answer is that it does nothing is documentation wearing a
keybinding. A user who binds them gets the redirect. And `<C-Space> F`'s message goes out intact
but **this daemon refuses it** — `CreateSession { branch }` is answered with
"this daemon does not create worktrees yet", because artm-worktree's create path
is not wired to session creation — so the key works as far as this crate's half
goes and the refusal arrives on the status row.

**Tabs exist in two places and tab *names* do not.** `t`, `<Tab>` and `<S-Tab>` send
`LayoutOp::NewWindow` and `LayoutOp::CycleWindow` to the daemon — the active
window is the session's, so a tab change is a request and not a local move — and
the tabs are drawn on the status row as `tabs 1 [2] 3`, numbered by position
with the active one bracketed. They are numbers because no wire type carries a
window's name; that argument is in
[SPEC.md](SPEC.md#tabs-and-the-cursor).

Since 2026-12-15 they are **also rows in the sidebar**, as
`Node::Tab(WindowId)`, and the hierarchy under a project with more than one
window is project → tab → {agents, shells}. A project with **one** window draws
no tab row, which keeps the common case exactly as it was — a lone tab row is a
row of pane spent saying nothing, the same argument `Spaces::spans_workspaces`
already made about a workspace header. Only the **attached** project has tab
rows, because a window is a fact this client learns from that session's panes.
Two views of one fact is deliberate: the status row is the only one that
survives a narrow or collapsed sidebar, and they cannot disagree because both
order the windows through `status::window_order` and read the same snapshot.

On a tab row `<CR>` sends `LayoutOp::SelectWindow` and `d` sends
`LayoutOp::CloseWindow`, which is the key for closing a tab that this document
said did not exist. The daemon refuses the **last** window of a session, so `d`
there is answered with that rule and `Q` rather than with a confirmation whose
yes cannot be honoured. All four window ops ride `Features::TABS`, and the bit
is checked before the send: postcard cannot skip a variant tag an old peer has
never heard of, so an ungated send would corrupt the stream rather than be
ignored.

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

**Selecting, with either hand.** Under `ui.mouse = "artm"` a drag in the shell
pane highlights what it covers and releasing puts the text on the clipboard
with an OSC 52. [`select`](src/select.rs) is that model,
`Compositor::restyle` is the highlight, and `clipboard::Copied` is why the
status row says what artm *sent* rather than claiming the clipboard was set:
nothing replies to an OSC 52. A mouse selection is dropped when the pane's
content moves under it or the terminal is resized, because its ends are screen
cells; what was already copied stays copied.

**Copy mode is built.** `[` enters it and the cursor is placed where the shell
left one; `h`/`j`/`k`/`l`, `w`/`b`/`e`, `0`/`^`/`$`, `g g`, `G`, `<C-u>` and
`<C-d>` move it; `v`, `V` and `<C-v>` anchor a selection the motions extend;
`y` copies it, `Y` copies the cursor's line, and `q`/`<Esc>` leaves. The cursor
is an **absolute line** rather than a row index — [`mirror`](src/mirror.rs)
counts the rows that leave the live viewport and `copy::Window` is the one
place the two frames are translated — so it stays on its text while the pane
prints underneath it, and a cursor that falls below the served window is
reported as having fallen off the history rather than quietly moved. A keyboard
selection and a mouse selection cannot both be live: one field holds whichever
gesture was last made.

Character-wise and line-wise selections are lowered into pane rows and handed
to [`select`](src/select.rs), which already gets a run of text right; a **block**
is the one shape that type declines, so [`copy`](src/copy.rs) implements it —
one rect, and a column of fragments.

**Search is whole.** `/` and `?` open [`prompt`](src/prompt.rs) — the one line
editor in this client — carrying the direction as the prompt's `Intent`, and
`<CR>` hands the line to `copy::Scan`, which walks the history a bounded window
at a time; `n`/`N` repeat it and `<Esc>` abandons without searching. The two
halves were built on either side of a seam, `Attachment::submit_search`, and
joined without either learning anything about the other: the prompt knows what a
line is and nothing about rows, the scan knows what a match is and nothing about
keys.

**Two copy-mode bindings are refusals, on purpose.** `g p`/`g n` would be
previous and next shell prompt: artm-shell marks prompts with nonce-signed
OSC 133, but artm-grid counts OSC 133 as unhandled and no snapshot carries a
per-row mark, so a client's rows say nothing about which of them is a prompt —
and matching `$` against the rendered screen is the screen-scraping ADR-0030
removed. `g o` would open what is under the cursor: this client starts no
processes, and nothing says what is under the cursor either, since OSC 8
hyperlinks are not retained. Both keys say what it would take.

**Scrolling back holds one window.** The client keeps **no** scrollback of its
own: the daemon holds it and serves a bounded window per request, so the mirror
holds exactly one snapshot's worth of rows per scrolled pane and the live grid
goes on taking deltas underneath. The status row says how far back the view is,
because a screen showing the past has to say so.

**No worktree, no hooks, no `Passthrough` rendering.** `--passthrough`
is forwarded to the daemon and negotiated, and the `Passthrough` messages that
come back are dropped: the differential harness they exist for is not built.

The gap that used to be here was the loop itself, and the way the one before it
failed is worth keeping. `artm dash` is a daemon verb that is a *stream* rather
than a request and a reply, it was routed through `run_remote` anyway, and so it
## What a sidebar row says, and when it was true

A row leads with a **glyph in its first column of content** and every state has
one of its own: `◐` awaiting, `●` working, `◌` starting, `○` idle, `◍` stalled,
`◆` a finish nobody has read, `✓` one they have, `✗` failed, `⊘` killed, `?`
unknown. Colour reinforces the glyph and comes from
[`RowStatus::colour`](src/status.rs), which is now drawn: a row reaches the
screen as [`paint`](src/paint.rs)'s `StyledLine` — a sequence of spans, each
with at most one SGR index — and the sidebar's cells are written through
`Compositor::patch` instead of being fed to a terminal emulator per pane. The
text in a span is still sanitized, because it carries a label a model chose;
what changed is that artm's own styling is a field beside that text rather than
escape bytes inside it, and those two used to be mutually exclusive.

The table is a function of `artm_term::Appearance`, because SGR indices do not
all survive both backgrounds: bright yellow (11) is the attention colour on a
dark terminal and unreadable on a white one, so a light terminal gets plain
yellow (3); dim grey (8) can vanish on either, so the quiet states take the
terminal's own foreground instead of an index. A terminal that will not say
gets the light column, which is the one whose hues read against both. And
because `CSI ? 2031 h` means the terminal can answer again hours later, a
changed answer invalidates the whole screen — the glyphs are identical, so a
diff would find nothing to send.

That the sidebar is fully readable with every one of those colours stripped is
still the whole argument for the vocabulary being distinct rather than coloured,
and it is now asserted as a property over every `RowStatus` rather than read off
the table.

```
 ◐ artm ◀                      ±16
   ~/src/artm
 ├─◐ !review-docs       artm-agent
 │    artm/docs
 ├─◆  write-specs           claude
 │    artm/specs               ±12
 ├─●  fix-tests             claude
 │    artm/fix-1                ±4
 └─▫  shell
   koki                         ▫1
   ~/src/koki
```

Five things in that sketch are the whole feature:

- **A row is one line, or two when there is work to name.** The second line is
  where the work is — the branch, or the path's last component for a detached
  `HEAD` — indented to the name's own column. A row with no worktree stays one
  line, because a blank second line is a row of pane spent saying nothing. The
  branch comes from the **worktree inventory**, which the attach loop did not
  request at all until now: `RosterEntry::worktree` is an id and the branch is
  on `WorktreeSummary`. It is asked for as a baseline, gated on
  `WORKTREE_ADMIN`, and a daemon that withholds the bit leaves the second line
  undrawn rather than drawing a placeholder.
- **A finish nobody has read is its own status**, `◆`, in its own place in one
  total order — `AwaitingInput`, then `Finished ∧ ¬seen`, then `Working`, then
  `Finished ∧ seen`, then the rest — so the list sorts by what wants attention.
  Seen-ness is the **client's** and is never sent to the daemon; the cursor
  resting on a row is the look that clears it, and the whole window's panes
  clear together.
- **A project row borrows the worst of its children**, by the same claim order
  that decides which pane claims the view. A project with nothing under it
  draws no dot, because `○` would be a claim nobody made.
- **The rightmost token yields first and every survivor keeps a column**:
  change count, then shells, then branch, then harness, then folder. The glyph
  and the name are the last two standing, and within the lead the *trunk*
  yields before the glyph — indentation is recoverable from the rows above and
  a state is not.
- **Nesting keeps its trunk.** A child's first line carries `├─` or `└─` and its
  continuation lines carry a bare `│`. The continuation is the detail people
  get wrong.

And the row says **when**, not only what. artm could be certain its model called
`ask_user` and still report a state that ended 400 ms ago, so two rules apply
([SPEC](SPEC.md#when-a-state-was-true)):

- **The transition whose evidence is an absence is damped.** A `Working → Idle`
  reported as `Reason::Quiescence` — nothing happened for a while — is held
  until two further reports agree or 400 ms pass. Every other reason on that
  transition names something artm *saw* and publishes at once. **A transition
  into a state that wants the user is never held**, however weak its evidence:
  never damp *needs you*, always damp *probably done*.
- **Rows recompute from live state, never from a queued event.** A held
  transition is not state, so it is not on a row; when it comes due it becomes
  the roster's own state and the row is composed from the roster like any
  other. At most one pending thing per run, newest replacing older.

The loop's wake deadline is a **monotonic minimum** — the smaller of what it
holds and what is asked for — and absorbing an event does not touch it. Without
that, a run streaming output would defer the deadline for exactly as long as
there was something to show, which is the "UI stops updating while input keeps
arriving" failure under a different name.

## `}`, and the rule under it

`}` and `{` move the sidebar's cursor to the next agent that has changed
something, the way `<C-Space> n` moves it to the next one waiting on you. A
project or an agent with changes carries `±n` on its row — after the agent
states and the shell count, in that order, so it is the first thing a narrowing
pane gives up.

The rule worth knowing before reading the code: **unknown draws nothing, and so
does clean.** A worktree nobody has sampled and a worktree with nothing in it
look identical on the row, because the alternative is a row claiming a
repository is clean when no `git status` has been taken. The difference is
carried by the key instead — pressing `}` with nowhere to go says something
different for "no agent is in a worktree", "nobody has looked yet" and "nothing
has changed".

It is a poll. Nothing pushes a working-tree change, so the client asks every
`CHANGES_POLL` from inside the loop's own pass, and a detached client asks not
at all. [SPEC.md](SPEC.md#-and---where-has-an-agent-actually-done-something)
argues the ordering, the drawing and the three sentences.

## `artm agent report`, and what it now has to say

A report is how a harness or a shim speaks for a run, and it was trusted
completely. It carries three things it did not: a `--source` and a `--seq`, so a
shim invoked twice cannot replay a state and two shims cannot silence each other
by racing; `--harness` and `--pid`, which the daemon is entitled to
**contradict**, because artm forked the process and a reporter's belief about
itself is weaker evidence than the pane artm launched; and the knowledge that a
`[[harness]]` entry may license it to name the run and never its state. There is
also `artm agent release`, for a reporter saying it has stopped speaking — which
is not a state and not silence.

The default sequence number is the wall clock, and nothing has to ask for it: a
defence a shim must opt into is missing from the shims written without having
heard of it. `--seq` requires `--source`, since a reporter minting its own
numbers must name the window it mints into. `--pid` is never filled in from
`getpid`, because whatever runs this is a *child* of the agent.
[ADR-0045](../artm-proto/SPEC.md#adr-0045--three-rules-a-state-report-must-obey-and-a-way-to-stop)
argues all of it; [SPEC.md](SPEC.md#cli-surface) lists the flags.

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
name and a place to go. The two primitives the keymap kept asking for are
built, so a key that wants a line of text or a list is a few lines in `action`
rather than a module: `tab.*` is the obvious next user of the prompt, and a
harness picker the obvious next user of the list.
`view.transcript` is the one that is blocked on the *protocol*, and
[SPEC.md](SPEC.md#artms-own-views) says exactly which message would unblock it.
`S`/`V` are what is left of the layout chords, and they are blocked below this
crate: `SpawnHarness` names a session and the daemon allocates the pane, so
there is no way to start a harness in a pane that already exists.

## The panes are framed

Each pane is outlined, the outline carries the pane's name on its top edge, and
its weight says which pane has focus — heavy for the focused one, light for the
other
([ADR-0042](../../SPEC.md#adr-0042--the-screen-is-framed-and-the-frame-is-the-boundary)).

```text
┌ agents ──────────┳ view ━━━━━━━━━━━━━━━━━━┓
│ ▸ work ◀         ┃ $ cargo test -p artm   ┃
│   ▫ pane 0       ┃                        ┃
└──────────────────┻━━━━━━━━━━━━━━━━━━━━━━━━┛
 NORMAL  waiting on you
```

This replaced a vertical rule down each pane's last column plus a title written
into each pane's first line. The two of them did one job between them — a line
that fills a pane cannot run into the pane beside it — and could not say which
pane had focus. What is worth knowing about the replacement:

- **`Workbench::frames` is geometry and `paint` only turns it into cells.** The
  frames go to the compositor as `Chrome::borders`, all of them at once,
  because the sidebar's right-hand edge *is* the view's left-hand edge: two
  neighbours patched one at a time would both write that column.
- **`content_rect` is the inside of the frame, and `view_size` is the content.**
  That number is the one the daemon is sent, and it is what every child in the
  pane wraps its lines at.
- **The panes got their first row back**, so the sidebar draws one more line of
  tree than it used to.
- **The minimum terminal is now 62 × 10**, up from 60 × 8, and the layout
  refuses below it naming both that and the size you have.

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
