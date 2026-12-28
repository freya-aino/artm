# artm — specification

**Status: to-be, and built.** Every verb in the table below is served,
`attach` included. See [README.md](README.md) for what exists and for the
gaps that remain inside it — most of the keymap, and a lease the wire cannot
yet describe.

## Scope

The user-facing binary: the CLI, the interactive client that attaches to a
session, and the pooled-MCP stdio shim.

It owns no agent state. Everything it displays comes from
[artmd](../artmd/SPEC.md) over the socket, and everything it does to the user's
terminal goes through [artm-term](../artm-term/SPEC.md).

## Attach

The interactive path, in order:

1. Take stdin into raw mode with a `TtyGuard`. A non-tty is refused with a
   message telling the user what to run instead (`artm ls`), not by producing an
   unusable session.
2. Connect to `socket_path()`. A missing socket means either no daemon or a
   protocol major mismatch; with `daemon.autostart` the client starts one, and
   otherwise says which it was.
3. Handshake, offering this terminal's real capabilities. **Capabilities are
   negotiated here, not inferred from `$TERM`** — artm is routinely run inside
   ssh inside another multiplexer.
4. Feed arriving `GridDelta`s and `Snapshot`s into a `Grid` per pane, compose
   with `Compositor`, render with `AnsiBackend`.
5. Forward input. In insert mode, **bytes go through untouched**; the decoder
   serves the modal layer only.
6. On exit, by any path including a panic, restore the terminal.

> **This was the glue that did not exist**, and `src/attach.rs` is now it.
> Steps 1-6 are implemented and the loop is driven against the real daemon by
> `crates/artmd/tests/socket.rs`. Two deviations from the list above, both
> deliberate and both recorded in the module's own doc: the descriptor handed
> to `TtyGuard` is a duplicate of stdin rather than artm-term's `enter_stdin`,
> because `tests/safety.rs` forbids naming that function in this crate; and the
> daemon is started into its own **process group** rather than its own session,
> because `setsid` needs `pre_exec` and this crate forbids `unsafe` — a daemon
> claims no terminal, so it does not need to lead a session, and the group is
> what keeps a `^C` in the client's terminal from reaching it.
>
> `daemon.autostart` is honoured, for `attach` only. A verb that merely reports
> state must not start a daemon in order to tell you it has no sessions.

Resize: `SIGWINCH` must reach the daemon as a resize message, and the daemon's
authoritative new geometry must come back as a snapshot rather than being
assumed locally.

> **The signal is not used.** `rustix::process::sigaction` is `unsafe` and this
> workspace forbids `unsafe` outside artm-pty, so the size is re-measured on
> every wake and the poll carries a 100 ms ceiling. The requirement that
> matters — the daemon hears about the resize, and its answer rather than local
> arithmetic is what gets drawn — holds; the latency does not. The size sent is
> the *view's*, not the terminal's, because the pane layout is the client's and
> the daemon reflows the session to whatever size it is given.

Detach must leave every agent running. A client crash must be indistinguishable,
from the daemon's side, from a clean detach.

### Build identity: a daemon from another build is said

The handshake refuses only a different protocol *major*, and every build of a
release reports the same package version. A client attached to a daemon that
had run for twelve days, from forty commits earlier, and drove it for a whole
session with nothing saying why the results made no sense. So:

- **Both binaries carry a build id in their version**, `0.1.3+<id>`: in
  `--version`, `artm version`, and the handshake's `client_version` and
  `daemon_version` strings. The wire did not change; the id rides in the
  strings that were already there. `crates/artm/build.rs` (artmd's manifest
  names the same file) derives it: `ARTM_BUILD_ID` from the environment, which
  the flake sets from its revision; else the first seven digits of git's
  `HEAD`, `-dirty` when tracked files under `crates/` or the workspace manifest
  and lock differ from it; else `unknown`. Both binaries rerun it on the same
  triggers, so one `cargo build` never gives them different ids.
- **On attach, a different build is said three ways**: in full as the opening
  toast, as a notice kept in the event log, and as `artmd is another build` on
  the status row for the whole attachment. The sentence names both builds, how
  long ago the daemon started (its socket file's age), and the remedy with its
  cost: `` `artm kill-server` then reopen to update — that ends its sessions ``.
- **No false alarms.** An `unknown` id on either side is silence. A different
  package version is a different build whatever the ids; a daemon with no `+`
  at all predates build ids and is a different build from any client that has
  one. The rules are `artm::build::compare`, with their tests.

## The panes

Two, and the division is between **lines artm composes** and **a terminal the
daemon owns**:

| Pane | What it is | Width |
|---|---|---|
| agents | Every project, the agents in each with what they are doing, and the attached project's terminals | sidebar |
| view | Whatever the sidebar's cursor is on, mirrored from the daemon's grid | the rest |

> **Amended 2026-12-28, by the user's decision.** The goal is hundreds of
> background agents that **resurface on a keypress, in a clear order**, when
> they need you — and never by themselves. So this section no longer has a
> claim order: nothing takes the view. What replaced it is an **inbox**,
> first in, first out, across every project, and `n` walks it. Requirements 1
> to 4 below are restated for that; the old text of 1 and 3 (a priority table
> of which waiting state *claims the view*, and "a cursor artm chose yields")
> is gone, and so are the layout keys of 13 and of
> [the session's layout](#the-sessions-layout). This overrides
> [ADR-0026](#adr-0026--two-keys-and-a-verb) and
> [ADR-0037](#adr-0037--one-sidebar-tree-and-the-centre-is-not-a-shell) where
> they disagree.

The requirements, in order of what breaks if they are dropped:

1. **What needs you is in an inbox, oldest first.** An agent enters the inbox
   when it starts needing you — it asked (`AwaitingInput`), it finished, it
   failed or was killed (a turn limit is a failure; an agent the daemon lost
   reads `Unknown` and counts too), or it went quiet (`Stalled`) — and the
   inbox is ordered **strictly by when each entered**, oldest first, across
   every project. Not by state, not by urgency, not by project: with hundreds
   of agents the one that has waited longest is the one to go to next, and an
   order that let a louder, newer agent jump the queue would starve the quiet
   one at the back. `Roster::inbox` is the order.

   - **Entering is not the last state change.** An agent that stalled and
     then asked has needed you since it stalled, so a move between two states
     that both want you keeps its place; only leaving the inbox forgets it.
     The time comes from the daemon's clock — the event's `ts_ms` when this
     client saw the run enter, or `AgentNote::state_since_ms` for a run that
     was already waiting when the client attached. That second case is the one
     place the two can differ (a run that went `Stalled → AwaitingInput`
     before you attached is timed from its question), and no wire field was
     added for it: `AgentNotes` already carries the time on the daemon's
     clock, and the difference is one item's place in a queue for the length
     of one attach.
   - **A question stays until it is answered.** `AwaitingInput` leaves the
     inbox when its state changes, whoever has looked at it. Everything else
     — finished, failed, killed, stalled, unknown — leaves once **this
     client** has looked at it: the view showed that agent while the terminal
     had the focus (`CSI ? 1004`, assumed for a terminal that never reports).
     Looking is the existing seen-ness, which is per client and never sent to
     the daemon; a state change is something nobody has seen, so a question
     you looked at and that then failed is back in front of you. Seen-ness
     lives in the client's memory, so a client that starts fresh finds every
     ending it has not looked at in its inbox — which is the honest answer to
     "what has happened that I have not seen".
   - **A maybe never goes ahead of a certainty.** A question artm read off a
     screen at low confidence queues, first in first out, behind every item
     artm is sure of. `n` never skips a definite question to show you a guess.
   - **The status row counts it**, `inbox 3`, beside the waiting chip and the
     other tallies, and the sidebar's dots and project counts still mark every
     waiting agent wherever it is.

2. **One cursor, one answer; `n` walks the inbox.** The sidebar's cursor
   decides what the view shows, so the two cannot disagree about which agent
   you are looking at. `<C-Space> n` moves the cursor to the oldest inbox item
   — or, from an item still in it, to the one after, wrapping — and focuses
   the view. `<C-Space> N` goes back to where the last `n` came from, even to
   a finish that has left the inbox since; with nowhere to go back to, it goes
   to the newest item.

   **`n` crosses projects.** When the next item is in a session other than
   the attached one, `n` attaches to it and the cursor lands on the agent
   when that session's `Attached` arrives (`Attachment::land_on`, the way a
   split used to remember the pane it asked for). It is the one gesture that
   re-sends a size to another session on its own — requirement 4's cost — and
   it does because it is the product's central keystroke and the user asked
   for exactly that.

   **An agent in another project switches you there when the cursor reaches
   it** (amended 2026-12-28, by the user's decision; see requirement 4). Until
   that project's layout arrives the frame is titled like any run, with the
   project after the name (`✗ typecheck · infra · failed 2m`), and under
   "switching to this agent's project" the view says what the roster carries:
   the agent's note, its branch and its token spend, each only when known.
3. **artm never moves the view by itself.** An agent that starts waiting is a
   dot in the sidebar and a count on the status row; it does not take the
   cursor, whoever put the cursor where it is. What artm does once is
   **place** it: attaching opens on the oldest inbox item in that project, or
   failing that on the session's own focused pane. At start-up the listing
   that says which agents are waiting lands a round trip after the attach, so
   the placement stays open until `AgentNotes` (or `AgentList` from a daemon
   without notes) has been adopted, and closes the moment the user moves the
   cursor; it is made where those facts arrive and never from the event
   stream. Attaching to another project with `<CR>` or the picker puts the
   cursor on the oldest inbox item in it, if there is one, once, as the
   project opens; otherwise the cursor stays where it was put. The agent stepping aside
   after you send it a message ([ADR-0026](#as-built-an-agent-started-from-a-shell))
   stays: that is the user acting, not artm.
4. **A project row is a header, and crossing into a project attaches.**
   *Amended 2026-12-28, by the user's decision.* This requirement used to
   keep the cursor free to cross projects and make going there a `<CR>` on
   the project row, so as not to reflow other clients' geometry on the way
   past. In use, that left a row you could stand on that had no screen, a
   sentence in the view, and run-scoped keys with nothing to act on. So the
   cursor **skips project rows** (`AgentTree::selectable`): they still divide
   the sidebar by project and carry its roll-up state and counts. When `j`/`k`
   land on an agent of another project, the client attaches there
   (`Attachment::attach_to_cursor_project`) and keeps the focus in the sidebar,
   so the walk goes on; the cursor stays on that agent once the layout has
   arrived, if it is still there. The cost is the one this requirement was
   avoiding: an `Attach` re-sends a size to each project crossed. `P` (the
   project picker) reaches a project with no agents in it.
5. **An agent is drawn under its own project or under `elsewhere`.** A
   `RunEvent` names a run and a pane and never the session they are in. A run
   whose pane is in the attached session's own pane set is attributed from
   that, which is arithmetic rather than a guess; anything else waits for
   `ListAgents`, and a wrong parent is never drawn.
6. **The sidebar takes no typing**, and says so rather than swallowing a
   keystroke. So the two never meet: focusing the sidebar leaves insert mode,
   and entering insert mode with the sidebar focused — `<Esc>` from normal
   mode, or the mode switch — moves the focus to the view, which is where
   typing goes. The note that says "takes no typing" names the key that works
   in the mode you are in (`l`, or `<C-Space> l`).
7. **Every pane is outlined, and the outline is geometry.** A box per pane,
   its title in the top edge, the focused pane's frame bright (colour 4) and
   every other frame dim (colour 8) — see
   [ADR-0042](../../SPEC.md#adr-0042--the-screen-is-framed-and-the-frame-is-the-boundary),
   which supersedes the single-column rule this requirement used to specify.
   The frame comes out of `Chrome::borders`, composed with the panes rather
   than patched over them, for the reason the rule already had — chrome painted
   over composed content bleeds through on the next frame that does not redraw
   it — and for a second reason implementing it turned up: **adjacent frames
   share a column**, and whichever of two neighbours patched that column second
   would win it. One compositor pass over all the frames is the only way the
   shared edge can be drawn once. Five consequences are requirements of their
   own:
   - **The content rect is the inside of the frame.** `Workbench::content_rects`
     subtracts it, and `Workbench::view_size` — the one size the daemon is sent
     — is the content, never the framed pane. A child that wraps at a column
     inside the frame wraps where the user cannot see.
   - **`MIN_COLS` × `MIN_ROWS` is 62 × 10**, which is 60 × 8 plus the frame and
     minus the rule it replaces. It is derived, and the layout refuses below it
     with the sentence it already uses.
   - **The title is clipped before the frame is.** A frame with a hole in it
     reads as a bug; a truncated title reads as a long title.
   - **Focus is a heavier line, and the colour is reinforcement.** The focused
     pane's frame is drawn with the heavy box-drawing set (`┏━┓`, `┗━┛`) in
     colour 4; every other frame is the light set (`┌─┐`, `└─┘`) in colour 8.
     Colour alone was the first draft of this requirement and it was wrong for
     the same reason the state dots were: a reader in a light terminal, or one
     who cannot tell blue from grey, has no focus indicator at all. The
     reference makes this mistake on its borders and avoids it one file over on
     its scrollbar, which changes glyph (`▐` against `▕`) rather than colour.
   - **The panes get their first row back.** The title is on the frame, so
     nothing writes one into the pane's own first line any more — which is
     where the row the frame costs comes from.
   - **The frame is the only focus indicator.** The titles stop carrying
     emphasis of their own, because two indicators that can disagree will.
     The one exception is the sidebar's `▌artm` wordmark, which is the brand
     and not part of the frame: it stays in the accent whichever pane has
     focus. The view has focus nearly always, so a wordmark in the frame's
     colour was a grey brand. The count after it fades with the frame.
8. **The sidebar has a ceiling** (`MAX_SIDEBAR_COLS`). A proportion that reads
   well at 80 columns is seventy columns of short labels at 300. A horizontal
   resize pins the sidebar where the user put it and `=` gives the ceiling
   back.
9. **The sidebar is folded from events, not polled.** One `ListSessions` and
   one `ListAgents` before the attach — while a reply is still the next thing
   on the socket — then the session and run streams, with either listing asked
   for again when something turns up that it alone can describe.
10. **A project is labelled by the folder its session's shell is in**, not by
    the session's name: a session may be called anything, and artm's own
    default names one after a branch. The path comes from `ListSessionPaths`,
    and a project whose path has not arrived — or whose daemon is too old to
    send one — is drawn under its name.
11. **A project you are not in says what is in it.** Only the attached
    project's panes are listed as rows — the daemon sends pane summaries for
    that session and no other — so every other project was a bare folder name
    however much was inside it, while `SessionSummary::panes` had carried the
    count all along and `Space::from_summary` dropped it. The row now reads
    `koki ○1 ◐1 ▫3`: the agent states first, because an agent waiting is what
    the sidebar exists to surface, then the shells. The count is **not** drawn
    for the project you are in, which lists those shells as rows underneath,
    and it is left out entirely when it is zero or not yet known — `▫0` is a
    thing the eye has to subtract, and a session learned about from a
    `SessionCreated` event has no count until a listing arrives, which is why
    `Space::panes` is an `Option` and why `Spaces::wants_counts` asks for a
    listing the same way `wants_paths` asks for a folder. A listing arriving
    mid-session is **merged**, never adopted: it carries no `cwd`, so adopting
    it would throw away every folder name the pane is drawing.
12. **A divider belongs to whoever owns the thing it divides.** `<C-w>` plus a
    direction moves the sidebar's own boundary when the focus is in the
    sidebar — the one resize that is still worth a key now the layout keys are
    gone — — that boundary is this client's and no other client can see it —
    and a divider *inside the session* when the focus is in the view, because
    that is the one the user is looking at. The session's belongs to the
    daemon and to every client attached to it, so the client sends
    `LayoutOp::Resize` and redraws from the reply rather than computing its
    own rects. The sign convention is vim's, which is what the keymap spells:
    `<C-w> +` is **taller**, `-` shorter, `>` wider, `<` narrower. The daemon's
    rule is that a pane grows when the direction and the sign agree, so
    "taller" leaves this client as `Down` with a positive delta; the key names
    the change the user wants, not the edge that moves.
13. **Removed 2026-12-28: `H`/`J`/`K`/`L`.** They swapped the view's pane with
    a neighbour in the session's layout, and the client draws one view, so the
    neighbour was never on screen. See [the session's layout](#the-sessions-layout).
14. **Whether a keystroke can reach an agent is a fact, never a guess** — and
    the fact is now short, because every agent is a child process in a pane's
    pty. A live pane takes typing; a pane whose child has exited, or one this
    client cannot see, is a refusal that names which. Nothing is inferred from
    the agent's *state*: an uncertainly-waiting agent is typeable like any
    other live pane, and what the uncertainty costs it is the announcement —
    the header says "idle" rather than "waiting on you", because artm has not
    been told that it is. This requirement used to have a third case, for an
    agent the daemon drove into a pane with no pty, and that kind of agent no
    longer exists.

## What a sidebar row says

A project is a **heading**: its name in bold and the branch its folder is on.
Under it, each row leads with a **coloured dot**, then a name, then what the row
needs to say about itself. The sidebar's frame reads `▌artm · 2 projects`; where
the frame is too narrow for that, the count is dropped whole and it reads `▌artm`,
never a word cut mid-way. [ADR-0043](../../SPEC.md#adr-0043--a-sidebar-row-is-a-dot-a-name-and-where-the-work-is)
is the argument; these are the rules.

```
 artm                         main
 ◐ review-docs                  2m
   approve: rm -rf build/?
 ◆ write-specs                  9m
   artm/specs                  ±12
 ● fix-tests                   41s
   artm/fix-1                   ±4
 ▫ shell

 koki                           ▫1
```

**Tabs are rows too, when there is more than one.** The hierarchy is project →
tab → {agents, shells}: panes carry their window in `PaneSummary::window` and an
agent is in a pane, so both group under the window they are in.

```
 artm                         main
   tab 1                        ▫1
   ▫ shell
 ◐ [tab 2]                      ▫1
   ◐ review-docs                2m
     approve: rm -rf build/?
   ◆ write-specs                9m
     artm/specs                ±12
   ▫ shell
```

- **A project with one window draws no tab row at all**, and the flat shape
  above is what it keeps. A lone tab row is a row of pane spent saying nothing,
  which is the same argument `Spaces::spans_workspaces` already made about a
  workspace header, and it transfers unchanged: the common case must look
  exactly as it did, and the nesting has to appear without the user re-learning
  the sidebar.
- **Only the attached project has tab rows.** A window is a fact this client
  learns from the panes of the session it is attached to; another project's
  windows are not in any snapshot it holds. Its agents stay directly under it,
  as they always have.
- **A tab is numbered by its position, not by its window id**, and the active
  one is in brackets — the same spelling the status row uses, because a sidebar
  drawn in one style cannot mark it with a colour a light terminal will not
  show. `crates/artm/src/status.rs`'s `tabs` has the rest of that argument,
  including why no wire type carries a window's *name*.
- **The status row keeps its `tabs 1 [2] 3`** whenever there is more than one
  tab, and draws none for one, as the sidebar draws no tab row for one. Two
  views of one fact, on purpose: the status row is the only one that survives a
  narrow or collapsed sidebar and it costs no rows at all. They cannot **disagree**, because both
  order the windows through `status::window_order` and both read the same
  adopted snapshot — so do not "fix" one of them by deleting it.
- **A tab borrows its dot from the agents in it**, by the attention order
  (`RowStatus::attention_rank`). A tab hiding a waiting agent is the failure a nested
  sidebar would otherwise introduce.
- **An agent whose pane is in no window this client holds is drawn under the
  project**, not dropped. A row that vanished because its pane had not arrived
  yet would be an agent the sidebar stopped reporting.

A row is **one line, or two when there is work to name**. The second line is the
branch and what is in it, indented under the name. The reference this was taken
from defaults its rows to exactly that shape —
`[["state_icon", "workspace"], ["branch", "git_status"]]` — and the reason is
width: a branch on the same line competes with the name and wins or loses by
accident, and the name is what the row is identified by. A row with no worktree
and no counts stays one line, because a blank second line is a row of pane
spent saying nothing.

An agent row's **first line** is the glyph, the name and **how long it has been
in that state** (`41s`, `9m`, `3h`, `2d`), counted from the daemon's timestamp
on the event that set the state and drawn only when one is known. The age is the
first token to yield. The harness's name is **not** on the row: it is
configuration, `artm agent ls` has it, and on every row it pushed the age and the
work off the line.

The **second line** says the one thing you would want to know before switching,
in this order:

1. **The agent's own note, when its state wants you** — waiting, failed or
   stalled — drawn in the state's colour. `approve: rm -rf build/?` is the whole
   reason to switch, and a sidebar that only said *waiting* made you switch to
   find out. The change count moves up to the first line rather than being lost.
2. **The agent's own note, when it finished and nobody has looked yet** (`◆`),
   dimmed rather than in the state's colour, which is for what waits on you.
   `opened 3 files, +42 -7` is what the work came to, and the branch alone sent
   you to the dashboard for it. The change count moves up, as in 1.
3. Otherwise **the branch and its change count** (`±N`, uncommitted paths plus
   commits), dimmed.
4. Otherwise a note given with a calmer state, dimmed.

The change count is a count of paths and commits, not lines: the daemon's
`WorktreeChanged` carries `uncommitted` and `commits` and nothing finer. A
`+42 −7` line diffstat on the branch line would need a sampled added/removed
pair on that message (an appended wire field, so a `PROTO_MINOR` and a feature
bit assigned centrally) and a `git diff --shortstat HEAD` per sample in the
daemon; `artm-worktree`'s `file_changes` already reads per-file numstat for
the changes pane, on request only.

A note is the harness's `--note` (`Reason::HarnessReported::detail`), shown and
never parsed, and it lasts exactly as long as the state it was reported with: a
question is not still the question once the agent is working again.

- **Column one is the state and nothing else.** A glyph two columns into a line,
  in the same colour as the text beside it, is a glyph the eye has to look for;
  the state of a run is the thing this product exists to surface. One dot, first
  column, in the state's own colour.

  "Column one" is the first column of the row's **content**, after the
  selection edge and the indentation, which are chrome. What the rule forbids
  is what it was written against — a dot buried among per-state counts and
  attachment markers, with text of the same weight on both sides of it. The
  order within the lead is settled where the width policy is: **the
  indentation yields before the glyph**, because it is recoverable from the
  rows above and a state is not.
- **Nesting is indentation**, and nothing is drawn for it. A project's agents
  and shells start under its name; a tab's start two columns in, under the
  tab's; a row's second line starts under its own name. The `├─ │ └─` trunk
  this sidebar used to draw spent three columns a level saying what indentation
  already said, and put chrome between the pane's edge and the state. **A blank
  line separates projects**, never above the first.
- **The tokens after a name are dimmed**: an age, a branch, a count. They
  qualify the name, and the name is what the eye should land on.
- **The selected row is a band with an edge.** Every line of it carries `▌`
  (`>` without the block elements) in column zero, in the row's state colour,
  and its name in bold; where the terminal draws a triple and has said how
  dark it is, the whole width also takes a background (`artm_term::Brand`'s
  `band`). The edge is what carries the selection everywhere, so it is never
  colour alone; the background is never guessed, because a wrong background is
  unreadable rather than merely ugly.
- **There is no urgency `!`.** It sat pressed against the name and read as part
  of it, and the states that are urgent are the ones whose glyph is distinct
  and whose second line is the question in their colour.
- **The colours are a closed table, not a palette**, because `TaskState` is a
  closed set. `AwaitingInput` is the one that has to be seen without looking:

  | State | Glyph | Dark | Light / unknown | Why |
  |---|---|---|---|---|
  | `AwaitingInput` | `◐` | bright yellow (11) | yellow (3) | the state the product exists for |
  | `Working` | `●` | green (2) | green (2) | going, nothing wanted |
  | `Starting` | `◌` | the terminal's own | the terminal's own | not yet anything |
  | `Idle` | `○` | the terminal's own | the terminal's own | at a prompt, nobody driving |
  | `Stalled` | `◍` | magenta (5) | magenta (5) | went quiet without asking, which may need you more than a question |
  | `Finished` | `✓` | green (2) | green (2) | done, and **seen** |
  | `Failed` | `✗` | bright red (9) | red (1) | terminal |
  | `Killed` | `⊘` | bright red (9) | red (1) | terminal, and artm did it |
  | `Unknown` | `?` | bright red (9) | red (1) | the framing broke; not a quiet state |

  `Finished ∧ ¬seen` is `◆` in the attention colour, which the bullet on it
  below explains.

  **The table is `artm_core::TaskState::glyph`'s**, and there is only one of
  them. The row drew from its own copy until 2026-12-14, with `Starting` and
  `Idle` swapped against core's — so one run appeared as `○` in the status bar
  and `◌` in the row beside it. Core now carries the vocabulary, the row defers
  to it, and the client adds only the two things `TaskState` has no word for: a
  finish nobody has looked at (`◆`), which is a fact about a *viewer*, and the
  confidence qualifier.

  **Every glyph in that table is different, and that is the requirement rather
  than an accident of filling it in.** The first draft of this table gave `●` to
  `AwaitingInput`, `Working` and `Stalled` and distinguished them by colour,
  which contradicts the bullet above it. The reference implementation ships that
  exact mistake as its default — `status_indicators = "dots"` maps working,
  blocked *and* done to one `●` — and its own settings screen offers the choice
  as "color dots `● ● ● ○ ·`" against "distinct symbols `× ◐ ✓ ○ ·`", which is a
  product admitting in its UI that its default is three identical glyphs. artm
  ships one vocabulary and it is the distinct one. See
  [herdr-review.md](../../herdr-review.md#2-the-correction-this-review-forces-on-artms-own-specs).

  **The colours are drawn, and the two columns are why the appearance
  capability exists.** `crate::status::RowStatus::colour` takes an
  `artm_term::Appearance` and answers the table above; the sidebar reaches the
  screen as `crate::paint::StyledLine`s — sequences of spans, each carrying one
  `artm_grid::Color`, which the sidebar fills with an SGR index and the agent's
  own accent fills with a triple — and `crate::paint` writes cells through
  `Compositor::patch`
  rather than feeding a per-pane terminal emulator. That is what made the two
  possible at once: a row's *text* still carries a label a model chose, so it is
  still sanitized on the way to a cell, but artm's own styling is a field beside
  that text instead of escape bytes inside it. While it had to travel as bytes,
  stripping the attacker's control characters stripped artm's as well, and the
  table was normative and undrawn.

  These are SGR indices, so the terminal's theme supplies the hues and artm
  supplies only which slot each state takes. That is a fallback, not a ceiling:
  the same review that opened artm-agent's
  [visual identity](../artm-agent/SPEC.md#the-visual-identity) work retires the
  8-colour constraint for *artm's own accent* — which is chosen and probed
  against the terminal's background, so an RGB hue is safe where a state's
  index is not. The state colours below stay indices for now, because they map
  to a closed set and the terminal's theme is the right hue for a *status*;
  the brand accent is the thing that is allowed to be a fixed hue. Most slots
  survive either background. Two do not:

  - **Bright yellow (11) on a white background is unreadable**, and it is also
    the one colour that has to be seen from across a room, so it cannot simply
    be dropped. A light terminal gets plain yellow (3): the same hue, dark
    enough against white.
  - **Dim grey (8) can vanish on either**, being near-black on a dark
    background and near-white on a light one. The quiet states therefore take
    **no colour at all** rather than a safer index. The terminal's own
    foreground is by construction readable on the terminal's own background,
    and "not yet anything" is exactly the state where a hue buys nothing and a
    bad hue costs a row.

  **`Appearance::Unknown` gets the light column**, which is not a guess dressed
  up as a default. The light column is the conservative one — unbrightened 0–7
  hues, which read against black as well as against white — whereas the dark
  column's 9 and 11 do not read against white. "Avoid the extremes" and "take
  the light column" are the same instruction here, so a terminal that would not
  answer gets a legible row rather than one that works in whichever half of the
  world artm assumed.

  **A second report repaints everything.** `CSI ? 2031 h` subscribes, so a user
  who switches their terminal to light at dusk sends a new authoritative report
  hours after the first. At that moment every coloured cell is wrong while
  nothing in the model has changed, and the compositor diffs against what it
  believes it wrote — so an ordinary repaint request would compose an identical
  frame and send nothing. A changed answer calls `Compositor::invalidate`, for
  the same reason a reattach does: artm no longer knows what is on the screen.
  An *unchanged* answer does not, because the probe's report and its OSC 11
  fallback routinely arrive in one read.

- **Colour is reinforcement and never the only carrier.** Every dot in the
  table above is a *different glyph*, so the row is readable with colour
  stripped, in a light terminal, and by a reader who cannot tell green from
  red. This is the workspace rule `artm-agent`'s SPEC already states, and it is
  the one place this design deliberately differs from the Catppuccin-themed
  reference it otherwise follows: that interface offers "compact color dots or
  distinct static symbols" as a *setting*, and artm needs no setting because
  its dots are already distinct. Now that the colour is actually drawn, that is
  an asserted property rather than a reading of the table:
  `every_row_status_is_still_distinct_with_its_colour_stripped` paints a row for
  every `RowStatus`, throws the colour away and requires the ten rows to still
  be ten different rows.
- **A finished run that has not been looked at is its own row state, not a
  colour.** `Finished ∧ ¬seen` draws `◆` in the attention colour — the same
  attention colour as `AwaitingInput`, because both mean *this row wants you* —
  and becomes `Finished`'s `✓` once the cursor has rested on it. It is a
  **distinct glyph** for the same reason every other state is.

  Seen-ness is **the client's**: a fact about a viewer rather than about a grid,
  so it is never sent to the daemon and one client looking does not clear
  another's. Two consequences, both taken from the reference after its first
  draft here got the shape wrong:

  - **It folds into one ordered status rather than decorating another.** The
    row's status is a total order — `AwaitingInput`, then `Finished ∧ ¬seen`,
    then `Working`, then `Finished ∧ seen`, then the rest — which is what lets a
    list be sorted by what wants attention and lets a project row aggregate its
    children without a second dimension to reconcile. A dot plus a modifier
    cannot be sorted.
  - **Focus clears it, and the whole window's panes clear together**, because
    looking at a window is looking at what is in it.

  Without any of this, an agent that finished while you were in another project
  looks exactly like one you read ten minutes ago.
- **A project row carries no dot and no tallies.** Every agent of every
  project is drawn under it, so they said again what the rows beneath say, and
  the status row totals them for the whole daemon. **Selected, its edge takes
  the state of what is under it**, by the attention order
  (`RowStatus::attention_rank`) — `AwaitingInput`, then `Unknown`, `Stalled`,
  `Finished`, `Failed`/`Killed`, with `Working`, `Starting` and `Idle` never
  asking. It used to also decide which pane claimed the view; since
  2026-12-28 nothing does (see [The panes](#the-panes)).
- **Confidence qualifies the dot, and keeps a column to do it in.** `Certain`
  is the dot above; `Medium` marks it `◦`; `Low` marks it `?`. The distinction
  is the point and is never dropped to save a column: reporting a maybe as a
  certainty is what [`crate::status`](src/status.rs) exists to prevent.

  **This is a correction.** [ADR-0043](../../SPEC.md#adr-0043--a-sidebar-row-is-a-dot-a-name-and-where-the-work-is)
  asked for the suffixes to go — `Medium` would draw the dot *hollow* and `Low`
  would draw it *dim* — and neither is available:

  - **Hollowness is already spent.** The vocabulary above is built out of the
    filled/hollow axis, and `●` against `○` is *exactly* `Working` against
    `Idle`. "The same dot, hollow" is another state's dot for the two states
    anybody looks at most. A hollow twin per status means twenty glyphs,
    several of them near-identical pairs (`✓`/`✔`, `✗`/`✘`), which is a worse
    answer than a second column — and it would break the requirement two
    bullets up, which is not negotiable.
  - **Dim is nothing**, for the reason the colours above are not drawn: there
    is no attribute to set. A qualifier that renders as nothing is a maybe
    rendered as a certainty.

  So the qualifier keeps its column and only its vocabulary moves towards the
  ADR: `◦` is the hollow mark the ADR named, as a mark rather than as a
  transform. `?` is unchanged, because it is the one character that reads as
  *artm is not sure* to a reader who has never seen a specification. The
  qualifier sits in the column after the glyph, which is a column the row has
  because the glyph moved out of the middle of the line and into the front of
  it — the ADR's real win.
- **An agent row says where its work is.** The branch when the agent is in a
  worktree, the path's last component when it is not, drawn after the name and
  before the change count. The client has the facts as soon as it asks:
  `RosterEntry::worktree` is the id, `WorktreeSummary` carries `branch` and
  `path`, and the attach loop must now request the worktree inventory as a
  baseline — gated on `WORKTREE_ADMIN`, absent when a daemon withholds it, and
  a row with no branch to show draws nothing rather than a placeholder.
- **A project row names its folder and its branch**, and so does the session:
  see [the naming rule](#a-session-is-named-after-its-folder). The label is the
  path's last component — the project — and at the right edge is the branch
  that folder is on, read from git's own `HEAD` (through a worktree's `gitdir:`
  pointer) by [`crate::gitref`] every few seconds, because a checkout in the
  project's shell tells nobody. `@1a2b3c4` for a detached `HEAD`; nothing
  outside a repository. The full path is `artm ls`'s to give.
- **No `◀` marks the project you are in.** The status row names it at its right
  edge, and the view's frame names what you are looking at.
- **A project you are not in counts its shells**, `▫n`, because they are not
  rows this client can list; the one you are in draws them as rows.

  **A shell row's `▫` lands in the same column as an agent's dot.** The
  qualifier column an agent spends on its confidence is a column a shell has no
  use for, and a sidebar whose first column moved about between row kinds would
  undo the whole point of putting the state in it.
- **Everything after the name is dropped before the name is.** In order of what
  a narrow pane gives up first: the change count, the shell count, the branch,
  the harness, the folder. The name and the dot are the last two things
  standing, because a row that cannot be identified cannot be acted on.

  **The rightmost token yields first and every survivor keeps a column** — the
  reference's policy, taken as a policy, because its implementation is
  licence-visible ([herdr-review.md](../../herdr-review.md#311-the-visual-language)
  §6). A surviving token is drawn whole and right-aligned rather than squeezed:
  a `±` with its number cut off is a marker claiming something it no longer
  says. The order is applied **per line**, which is where width is actually
  spent, and each line's tokens are in the global order — so a continuation's
  change count goes before the branch it qualifies, and the branch yields only
  once the count has.
- **Unknown is not zero**, for every count on the row. The rule
  `Space::panes` already follows.
- **The rows are not templated, and that is a deferral rather than a
  judgement.** The reference interpolates tokens — `state_icon`, `branch`,
  `git_status`, `agent`, `$summary`, `terminal_title` — with per-token styling
  rules, and it is a good design for a product whose users want rows to say
  things it did not think of. artm's rows have one shape and one configuration
  surface is enough; this is written down so the precedent is on record for the
  day that stops being true.

## When a state was true

Everything above is about *what* a row says. This is about *when*, which is a
different question and one artm had not asked.

**artm can be certain its model called `ask_user` and still tell the user about
a state that ended 400 ms ago.** Structured truth removes guessing what a run
is doing; it does nothing about whether the thing on screen is still the case.
[herdr-review.md](../../herdr-review.md#33-time-which-artm-has-not-thought-about)
§3.3 is the finding and this is the answer: two rules, both in the client,
because the daemon reports facts and a client decides when to believe them.

### Damp the transition whose evidence is an absence

Exactly one transition is held back: **`Working → Idle` reported as
`Reason::Quiescence`** — artm's equivalent of *the spinner stopped*. Its
evidence is an absence, which is the weakest evidence there is: no output for
longer than the shell's grace, with a foreign process group still in the
foreground of the pty. Every other reason on that same transition names
something artm *saw* — an exit status, a tool call it dispatched, framing that
stopped agreeing, a harness that said so — and is published the moment it
arrives.

A held transition is published when **two further reports agree** with it or
when **400 ms** pass, whichever comes first.

- **Two, not three.** The reference uses three, and the difference is the
  difference between a sample and a report. herdr is watching a screen: its
  three confirmations are three more looks at a spinner, and a third look is
  cheap because a fourth is already on its way. artm's evidence is a `RunEvent`
  a harness chose to send, so a second agreeing report is already much stronger
  than herdr's third sample — and there may never be a third, because a run
  that has genuinely gone idle has nothing further to report. Requiring three
  would make the deadline do all the work in every case, which is a constant
  pretending to be a mechanism. Two means one corroboration publishes
  immediately and otherwise the deadline decides.
- **400 ms**, taken from the finding itself: §3.3 opens with *"a state that
  ended 400 ms ago"*. That is the error the damping exists to avoid, so the
  damping must not spend more than it on the opposite error — a window equal to
  the complaint is the largest one that cannot be the complaint. It is also four
  of the loop's `IDLE_TICK`s, which matters because the client re-examines its
  own state at roughly 10 Hz and a deadline that is not a comfortable multiple
  of a tick has whatever length the next poll happened to be. And it sits under
  the ~500 ms at which a person stops reading a pause as *nothing has happened
  yet* and starts reading it as *this is stuck*.
- Both are tuning rather than specification, and they live beside their
  arguments in `crate::status::DAMP_CONFIRMATIONS` and
  `crate::status::DAMP_DEADLINE`.

**A transition into a state that wants the user is never damped.** Not as a
consequence of the rule above but as a rule of its own, asserted separately:
`AwaitingInput` is published the instant artm hears of it, however weak the
evidence, because a human is waiting. Never damp *needs you*; always damp
*probably done*. That asymmetry is the whole mechanism.

### The status row's chips

The mode (`NORMAL`) and the attention count (`◐ 1 waiting`) are **chips**:
reverse video, so the text is the terminal's own background on the chip's
colour. They are bold only when the colour is outside indices 0-7. Terminals
that draw bold as bright move 0-7 to 8-15 *before* reversing, so a bold chip in
colour 3, which is the amber a light palette picks, became a pale bright-yellow
field behind white text, about 1.2:1. Without bold it is 4.6:1 in artm-paint's
light palette, and the dark palette's colour 11 keeps its bold. artm-paint
brightens before it reverses too, so its light renders show what a terminal
would.

### Recompute, never replay

**The status row and every sidebar row are recomputed from live state on each
render, and never from a queued event.** A held transition is not state, so it
is not on the row; when it comes due it becomes the roster's own state and the
row is composed from the roster like every other row. Nothing is ever applied
to a line.

**At most one pending thing per run, newest replacing older.** Anything a run
reports that is not a corroboration overtakes whatever was parked for it, and
the park is dropped rather than queued behind the publish — otherwise a stale
"probably done" lands after the `AwaitingInput` that overtook it, which is the
original bug with an extra step.

### A wake deadline only moves earlier

The attach loop's timer takes the **minimum** of the deadline it holds and the
one being asked for, and **an incoming event does not postpone it**. The
reference's own test name is the argument —
`incoming_events_do_not_postpone_timer_deadline` — and the failure it prevents
is "the UI stops updating while input keeps arriving", which for a multiplexer
that is its own agent harness is an agent streaming output.

The hazard is concrete here rather than hypothetical: the damping holds a
*quiet* transition, and the thing most likely to keep this loop busy while it
is held is another run making noise. A deadline each wake pushed out by its own
interval would be a deadline that never arrives for exactly as long as there is
something to show.

## A session is named after its folder

`artm-session`'s `default_name` numbers sessions — `0`, `1`, `2` — and the
argument was that `artm attach 3` is typeable. The result is a product whose
status row says `0` and whose sidebar says `artm`, which is two names for one
thing and one of them is useless. So:

- A session created with no name is named after **the last component of its
  `cwd`**, sanitized to what a session name may contain, de-duplicated with a
  numeric suffix: `artm`, then `artm-2`.
- `artm attach <n>` keeps accepting a bare index, which is the half of the old
  argument worth keeping; it is resolved against the listing's order, not
  against a name.
- The status row, `artm ls` and the sidebar then agree, because they are all
  reading the same name. The sidebar keeps preferring the `cwd` it was told
  over the name it was given — a session the user *did* name shows that name
  only where the name is what it is for.

## The session's layout

> **Amended 2026-12-28, by the user's decision.** The split, close, zoom and
> swap keys are removed — `s` `v` `S` `V` `x` `o` `z` `H` `J` `K` `L` and `r`
> (`pane.split_*`, `pane.close`, `pane.close_others`, `pane.zoom_toggle`,
> `pane.swap_*`, `mode.pane_resize`). The client draws **one** view, so a
> split made a pane nobody could see, a zoom changed a geometry nothing here
> draws, and a swap moved a neighbour that was never on screen. A
> configuration that still binds one of them loads, says
> `… an action removed on 2026-12-28 …` among the warnings, and leaves the key
> unbound (`artm_config::keymap::REMOVED_ACTIONS`); the `pane-resize` mode
> still parses so a table naming it is not an error. What used to be the way
> out of a session whose only shell exited — `s` off the dead pane — is now
> `t`, which opens a tab with a fresh shell, or `Q`.

The two panes above are the **client's** workbench. The panes they draw from
are the **session's**, and that layout belongs to the daemon: there is no
layout tree for a session anywhere in this crate, and every change to one is a
`ClientMsg::SetLayout { window, op }` whose reply is the truth. What is left of
it in the keymap is tabs (`t`, `<Tab>`, `<S-Tab>`), `d` on a shell or a tab
row, `<C-w>` plus a direction in the view, and `w`/`W`:

1. **A layout change names a window, and the window is never guessed.** It is
   `SessionSnapshot::active_window`, kept out of the last `Attached` — the
   daemon looks the id up and refuses one it does not hold, and nothing else on
   the wire says which window a session is showing. The **pane** is the one the
   view is on, because that is the pane the user is looking at; the session's
   own focused pane is the fallback for a cursor parked on a project, and the
   active window's first pane is the fallback under that. A candidate survives
   only if the client's own pane set agrees it is in the active window.
2. **`w` and `W` move the sidebar's cursor, not the session's focus.** The same
   choice `pane.focus_*` makes, for the same reason: this client draws one pane
   at a time and the cursor is what chooses it, so a `LayoutOp::Focus` here
   would move a focus nothing on this screen follows. One cursor, one answer
   (requirement 2 of [the panes](#the-panes)) — and the pane a layout op applies
   to is the cursor's, so the two cannot disagree.

## ADR-0037 — one sidebar tree, and the centre is not a shell

**Status: accepted.** Supersedes the four-pane layout this section used to
describe.

> **Amended 2026-12-28, by the user's decision.** The cost booked below — you
> cannot see two things at once — is now the design rather than a gap: the
> split keys, which made panes in the session's layout that this one-view
> client never drew, are removed (see
> [the session's layout](#the-sessions-layout)). And the view no longer
> follows whatever is waiting: it shows what the cursor is on, the cursor
> moves only when you move it, and `n` walks a first-in-first-out inbox
> across every project (see [the panes](#the-panes)).

**Decision.** The client draws a sidebar and a view. The sidebar is one tree of
projects, the agents in them and the attached project's terminals; the view
mirrors whatever the cursor is on.

**Why the two sidebar panes became one.** They were two folds of one question —
*what is going on, and where?* — and answering it meant reading two lists and
joining them in your head: this agent is waiting, that project is the one it is
in, two lines in two panes with nothing connecting them on screen. The tree says
it once. It also subsumes three keys that were bound to pickers nobody had
built: the picker *is* the tree.

**Why the shell pane went, and what replaced the capability.** The argument for
it was good and is worth keeping in view: it attached you to the shell a run had
been working in, so you could look around before answering it — "not a
transcript of it and not a copy". What made it the *centre of the screen* was
that a run's bash was the thing you looked at. That stopped being true in two
directions at once: an agent whose interface is a chat has no `$SHELL` to show
beside it, and a harness somebody else wrote has one artm cannot see into at
all. So the pane that matters is the agent's own view, and a shell is one more
thing in a project you can select. The capability survives as a node in the
tree; the dedicated column does not.

**What this bought, concretely.** The hardest constraint in the client is gone.
Because the client sends the daemon one size per attachment and the daemon
applies it to the whole session, two mirrored panes had to be *exactly* equal in
width, a horizontal resize had to move the sidebar's boundary and then re-halve
what was left, and `halve_main` existed to keep that true. With one mirrored
pane there is one size to send and one boundary to move. Three tests went with
it, restated rather than deleted.

**And what the second layer bought it.** The harness becoming a process of its
own ([ADR-0038](../artm-agent/SPEC.md#adr-0038--the-harness-is-a-process-and-its-interface-is-a-chat))
collapsed the lease as well. An agent used to be either a child in a pty or the
daemon's own turn loop rendering into a pane that had none, and the client had
to know which before it could let you type — `AgentHost` on the wire,
`takes_input()` in the roster, a `LeaseView::Agent` meaning "read only", and a
refusal in `forward_to_pane` whose whole job was to say that answering such an
agent needed a protocol nobody had designed. All of it is gone. One kind of
agent, one rule: a live pane takes typing.

**What it costs.** You cannot see an agent and its shell at the same time, and
you cannot see two agents at once. Both are splits this layout does not have
yet; the layout algebra underneath it does, which is why the view is a leaf in a
`LayoutTree` rather than a hard-coded rect.

> **Revisited and upheld.**
> [ADR-0026](#adr-0026--two-keys-and-a-verb) asked for exactly the capability
> this paragraph books as a cost — reaching a project's shell and its agent —
> and answered it with a swap key rather than a split. So the cost above is
> still paid and the mechanism above is still unused. Worth recording that one
> of this ADR's two reasons for deleting the shell pane has weakened in the
> meantime: *"an agent whose interface is a chat has no `$SHELL` to show beside
> it"* is false for `artm-agent`, whose shell artm framed itself. The decision
> survives on its other reason and on the geometry, not on that one.

> **One gap left, and it is not in this crate.** `artmd` creates every session
> in one hard-coded workspace, so grouping projects by workspace has nothing to
> group. The grouping is implemented in `crate::spaces` and shows itself only
> when sessions genuinely span workspaces, so it starts telling the truth the
> day the daemon does.

> **The turn pane is gone too**, and earlier. What it drew — the selected run's
> name, its state with its confidence, its urgency and its exit code — went to
> the status row first, and is now on the view's frame title and the sidebar
> row, which say the same facts about what the cursor is actually on. The
> status row's copy was dropped: it fell back to the last run the cursor had
> passed, so with the cursor on a shell it said `price-format finished`, which
> read as a description of the shell. Toasts say what happened.

## ADR-0026 — two keys and a verb

**Status: accepted. The swap key is built, and so is the loop it serves: an
agent started from a shell gets a row of its own and steps aside once it has
its message (see [As built](#as-built-an-agent-started-from-a-shell) below).
The spawn key is `g`, which was built before this ADR and keeps its letter.**

> **Amended 2026-12-28, by the user's decision.** Two passages below no
> longer hold. "A later claim may move it" after a spawn: nothing claims the
> view any more — artm never moves it by itself (see
> [the panes](#the-panes)). And "the one thing it does not fix": `<C-Space> n`
> now attaches to the project its next inbox item is in and lands on the
> agent, so reaching another project's waiting agent is one keystroke rather
> than attach-then-swap. The agent stepping aside after you send it a message
> stays, because that is the user acting. The swap key goes from a shell to
> the oldest inbox item **in this project**.

**Decision.** Inside a project there are three things to reach and they are not
three of a kind. Two are **places**: the project's shell, and the agent that
wants you. One is a **verb**: start another agent. So the interface is

- **one key that swaps between places**, implemented as most-recently-used over
  the sidebar cursor's history, per project;
- **one key that performs the verb** — spawn the default harness in this
  project, with no form, and move the cursor to it;
- **the tree for everything else**, unchanged.

**What this rejects, and why.** Tabs. A tab bar was the obvious shape — a shell
tab, an agent-feedback tab, a spawn tab — and it is wrong for two reasons that
only show up when written down. The first is a category error: a tab bar is a
row of nouns, and "start a new agent" is a verb. Putting it there makes it look
like a place you can be, which is the one thing it is not. The second is that a
tab bar is a **second selector**, and
[the panes](#the-panes) require the opposite:

> **One cursor, one answer.** The sidebar's cursor decides what the view shows,
> so the two cannot disagree about which agent you are looking at.

A tab that could point somewhere the cursor is not is exactly that
disagreement. Having rejected the bar, the spawn tab's capability becomes a
keystroke and the other two become MRU, and nothing is left that needs a tab.

**Why MRU rather than a two-way toggle.** Today a project has one shell and the
agent you are looking at, so MRU and a toggle are indistinguishable — which is
the argument for MRU, not against it. The moment a project has three agents, a
toggle needs a second mechanism to answer "back to the one I was answering" and
MRU already does. Same binding, same behaviour now, no successor decision.

**Why the cursor history is per project.** The whole value of the swap key is
that it remembers where *you* were. A single global history forgets it the
moment you look at another project, which is precisely when you most want it
back. So the history is scoped to the project, and the keys themselves are not:
same bindings everywhere, acting on wherever the cursor is.

**Why the spawn key takes no form.** `artm agent spawn` has `--label` and
`--branch`, and the keystroke version uses neither. An agent with no task is
already a supported state —
[artm-agent](../artm-agent/SPEC.md#starting) makes the first message you type
the task, *"because a run needs an objective, and this is how a chat that opens
empty acquires one"*. So the thing that asks what you want is the thing that
will do it, and a dialog in front of that would be artm collecting a field in
order to pass it on. A branch per agent is configuration (`worktree = true` is
already the harness default), not a prompt.

> **Superseded 2026-12-28: the spawn key now asks two things, and the cursor
> stays put.** The user's decision: agents are started *from a list of
> different agents*, start at once **in the background**, and are come back to
> later. So `g` (`agent.spawn`) opens a picker over the configured harnesses —
> skipped when there is only one, opening on the one picked last, and marking a
> harness with no `task_args` as `can't take a task` — and then a one-line
> prompt for the task. The task goes to the harness **on its command line**
> through its `task_args`, as one argument (see
> [Harnesses](../artm-config/SPEC.md#harnesses)), never as keystrokes into its
> pane. An empty line starts it with no task, which is what `g` did before;
> `<Esc>` at either step sends nothing. `G` asks for the branch first and then
> does the same. The toast says `started <label> (background)`, and **neither
> the sidebar's cursor nor the view moves**.
>
> The argument above was that the agent itself is the thing that asks what you
> want. It is still true of an agent you are looking at, and it is false of
> one you are not: an agent started into the background with no task sits
> waiting for a first message nobody is there to type, which turns "start it
> and come back later" into "start it, go to it, type, come back". The prompt
> is one line, it is not a form, and what it collects is not passed on to a
> dialog — it is the run's objective, and the agent starts working on it while
> you do something else. The paragraph below about where the cursor lands
> describes the old verb; the cursor no longer lands on the new agent, because
> moving it there would be the opposite of "in the background".
>
> **Amended again 2026-12-28, by the user's decision: per-run options, and a
> short form behind `<Tab>`.** Different agent CLIs are configured in one place
> — each `[[harness]]` declares `options` (model, effort, permissions, …) and
> `[[preset]]` names chosen values for one harness (see
> [Harnesses](../artm-config/SPEC.md#harnesses)). The picker now lists the
> harnesses and then the presets, each row showing the values it would start
> with, compactly: `claude-deep  high · opus`. `<CR>` on a row is the fast path
> and is unchanged: the task line, then the spawn, with those values. **`<Tab>`
> on a row opens a form** of one row per option of that harness, prefilled
> from the preset or the defaults: a row with `choices` cycles with `←`/`→`
> (through "unset" too when the option has no default), a free row is edited
> like the prompt; `↑`/`↓` move between rows; `<CR>` goes on to the task line
> with the values as they stand; `<Esc>` abandons the whole spawn and sends
> nothing. It is a form after all, but a short one you ask for, over values
> that are otherwise already chosen, and it collects no field that is passed
> on to anything but the harness's own command line. The picker is skipped
> only when there is one harness, no preset and no option to change; it opens
> on the row — harness or preset — picked last. A preset is resolved on the
> client into its harness and values, and `ClientMsg::SpawnWith` carries the
> whole resolved set (`artm-proto`'s SPEC); against a daemon without
> `SPAWN_OPTIONS`, a spawn whose values are the harness's defaults goes on the
> older messages and any other is refused in a note rather than dropped.

**Where the cursor lands after a spawn, and why that is safe.** On the new
agent — which makes it *a cursor artm chose*, so requirement 3 still applies and
a later claim may move it. That is the desirable direction: you are not parked
on a fresh empty agent while something else starts waiting on you.

**What a project opens with.** Its shell, and its agent pane filled with the
default harness. "Default" was a new thing and is now
[`defaults.harness`](../artm-config/SPEC.md#harnesses), which sits beside
`defaults.shell` because they are the same question asked of the two kinds of
pane a project gives you: what does a plain pane open with, and what does an
agent pane open with. Unset means artm's own `artm-agent`, so the common
configuration is the empty one, and a name no harness defines is a warning and
an empty agent pane rather than a refusal to start.

**One** agent is spawned eagerly; the second and later ones are the verb's job,
which is also what keeps
[ADR-0040](../../SPEC.md#adr-0040--a-run-is-recoverable-and-the-transcript-is-what-makes-it-so)'s
restore bounded.

**What this costs.** You still cannot see an agent and its shell at the same
time: this decision chooses *switching* over splitting, so
[ADR-0037](#adr-0037--one-sidebar-tree-and-the-centre-is-not-a-shell) stands
unamended and its booked cost stands with it. Two mirrored panes would have
brought back the constraint ADR-0037 was glad to delete — one size per
attachment, applied to the whole session, so two mirrored panes had to be
exactly equal in width and `halve_main` existed to keep them so. A swap key
costs a keystroke; a split costs that constraint or a wire change. The
keystroke is the better trade until someone needs to *watch* an agent work while
using the shell, which is a different requirement from reaching both.

**And one thing it does not fix.** The swap key works within the **attached**
project. Only panes of the attached session can be mirrored — requirement 4 —
so reaching another project's agent is attach-then-swap. That makes the key
which crosses projects to whatever is waiting anywhere, `<C-Space> n`, the most
expensive keystroke in the interface rather than the cheapest, which is an
awkward thing for the product whose whole premise is that signal.

### As built: an agent started from a shell

**The loop.** You are in a shell. You type `claude` (or `codex`, `lumo`,
`artm-agent`, anything in
[`defaults.detect_agents`](../../docs/examples/config.toml), plus every
`[[harness]]`'s program). The agent gets its own sidebar row, with the cursor
and the view on it, and a fresh shell takes the old one's place, so there is
always a plain shell to go back to. You send the agent a message and the view
goes back to the shell while the agent works. `;` (`agent.swap`) goes back to
it. When the agent exits, its row goes.

- **The daemon notices; nothing is wrapped.** `artmd` watches each shell pane's
  foreground process group (`tcgetpgrp`, every 250 ms) and matches the leader's
  argv against the list; see `crates/artmd/src/foreground.rs`. No shell rc is
  edited and nothing has to be typed differently. A report through
  `$ARTM_AGENT` from a program holding a shell's terminal takes the same path,
  so which of the two noticed first makes no difference.
- **The pane becomes the agent's, because a process cannot move.** The agent is
  a child on the pane's pty, so the *pane* leaves the layout and becomes a run
  pane, like one `artm agent spawn` made, and a new shell is started in its
  slot, in the directory the old shell was standing in.
- **Its exit closes the pane.** When the agent's process-group leader is gone
  the run finishes and the pane, which now holds only the shell the agent was
  started from, is closed. **That shell's state goes with it**: variables
  exported and jobs started there before the agent ran are not in the new
  shell, which inherits only the directory. A stopped agent (`^Z`) is alive and
  keeps its pane.
- **"Sent a message" is the agent's word where it has one.** For an agent that
  reports its state (artm's own, or `claude` with the hooks in
  [docs/integrations](../../docs/integrations/README.md)), the view moves when
  it says it is `Working` within three seconds of an Enter this client typed
  into it, so a `/command` that started nothing leaves you where you are. For
  one that reports nothing, the Enter is all the client has, and it moves on
  that. `ui.agent_steps_aside = false` turns the move off.
- **The swap key.** From an agent row, `;` goes to the shell row you last used.
  From anywhere else it goes to the agent waiting on you, else the one you last
  looked at, else the first in this project. `.`/`,` and `n`/`N` still go
  through the rest.
- **The MRU is one shell and one agent, per client, not a per-project
  history.** That is enough for a project with one shell, which is what this
  loop produces. A per-project history is still the decision above, and is
  still unbuilt.

## With the cursor in the sidebar, the run-scoped keys act on it

The sidebar's cursor already names a run: `Attachment::selected_run` is what
`I`, `X`, `R`, `m` and `p` act on (`<C-Space> I` and so on from insert mode).

**There is no leader to drop any more.** This section used to require that,
with focus on the sidebar, the run-scoped chords lose their leader — `r`
restarts, `i` interrupts, `K` kills, `l` labels — because the leader was
ceremony when the cursor had already said which run. That was never built, and
it no longer needs to be: every default is one key in normal mode and one key
after `<C-Space>` anywhere, so the run-scoped keys cost the same in the
sidebar as in the view and mean the same in both. The letters moved to make
that possible — `R`, `I`, `X`, `m` — because `r`, `i`, `K` and `l` already meant
pane-resize, insert, swap-up and focus-right.

- **`<CR>` enters the element.** On a pane or an agent it focuses the view and
  returns to insert, which is what `i` used to be the only way to do and what
  everybody tries first. On a project it attaches, which is what it does today.
  One key, and what it means is what the cursor is on.

**This is `keymap.bind`'s `when` clause getting its first consumer, and as of
2026-12-15 it is built.** `BindSpec::when` was parsed, validated and read by
nothing; it is now parsed into `artm_config::When` at load and evaluated against
the focused pane role, which `Attachment` pushes into the router
(`InputRouter::set_focus`) once per read of the terminal — before the bytes are
decoded, so a `when` clause is never evaluated against the previous frame's
focus. Inventing a `Mode::Sidebar` was rejected: the sidebar is not a mode, it
is *where the focus is*, and a mode that the focus enters and leaves on its own
is a mode whose indicator lies.

**What the clause can and cannot express.** The resolved keymap is keyed by
`(Mode, Chord)`, so one chord in one mode has exactly one binding. `when`
therefore *narrows* a binding rather than overloading a chord, and the
consequence is a real limitation: `d` is bound under `when = { focus = "tree" }`
because `d` is bound to nothing else in the view, and a key that already has
a meaning in the view cannot be given a second one in the sidebar this way.
Keys whose meaning depends on the focus are served inside the client's own
action handlers, which already dispatch on it: `pane.focus_up` is the cursor in the sidebar and a
geometric move in the view, and `tree.enter` is the whole of `<CR>` (below). The cost of the alternative — a
map keyed by `(Mode, Chord, When)` — is booked in
[artm-config's SPEC](../artm-config/SPEC.md#adr-0007--modal-not-prefix-bound): a
user's unconditional `keys = "d"` would sit beside the default rather than
replace it, which is an override that silently does not override.

**`<CR>` enters what the cursor is on**, and it is **one** action rather than
two bindings, for the reason above: `<CR>` gets exactly one entry in normal mode.
It used to get two — `mode.insert`, then `session.attach_selected` — and the
resolved map keeps the last, so the first was dead from the day it was written.
The visible product of that collision was a key that could attach to a project
and could not enter a pane, which is the first thing anyone tries. One binding,
`tree.enter`, and the focus decides what *in* means:

| the cursor is on | `<CR>` |
|---|---|
| the view (it already has focus) | back to insert mode — the half the dead binding was reaching for |
| a project | not reachable: a project row is a header (requirement 4 of [the panes](#the-panes)); `P` picks a project |
| a tab | make it the session's active window |
| an agent or a shell | focus the view **and** return to insert |

The last row is two things in one gesture deliberately: answering an agent is
looking at it *and* typing to it, and a `<CR>` that only moved focus would leave
the user pressing `i` every single time. The elsewhere group gets a sentence
instead — it is a header, not a place, and focusing the view for it would leave
somebody typing into a pane they did not choose.

**`d` closes what the cursor is on**, which is the one element-scoped key that
*is* a keymap binding (`tree.close`). The cursor can be on four kinds of thing
and each has one honest ending: a **project** is a session, so `KillSession`; a
**tab** is a window, so `LayoutOp::CloseWindow`; an **agent** is a run, so
`RunAction::Kill`; a **shell** is a pane, so `LayoutOp::Close` — on the pane
under the *cursor*, which is what `x` cannot do, because `x` acts on the pane
the view is showing and the two come apart the moment the cursor moves without
the view following. Since 2026-12-28 the cursor no longer stops on a project
row, so the project case is reached only through the escalation below; `Q`
ends the attached project, and `artm kill <name>` any other.

**The session's only shell escalates to the project.** The daemon will not hold
a session with no panes, so closing that pane cannot be served, and the refusal
it earns names `Q` and stops — a pointer is not an answer. `d` means "get rid of
what this row stands for", and when the row is the project's only content, that
is the project: the question becomes `pane pane:0 is artm's only pane, so
closing it ends the project. Kill artm?`, and a yes sends `KillSession` rather
than a `Close` the daemon would refuse. **This asks even for an exited shell**,
which is the one place the dead-closes-without-a-question rule gives way: the
rule is that the consequence matches the row, and here the consequence is larger
than the row. The same case under the *last tab* stays a refusal, because a
session with one window and several panes loses nothing by keeping its window.

**A confirmation when it is running, and only then.** What *running* means is
written down per kind rather than guessed:

| Kind | Alive when | Source |
|---|---|---|
| agent | its `TaskState` is **not** `Finished`, `Failed` or `Killed` | the roster |
| shell | `PaneSummary::exited` is `None` | the snapshot |
| tab | any pane in it is alive, or any agent in it is | the snapshot and the roster |
| project | any agent under it is alive, or any of its shells is | the roster; see below |

`Idle`, `Stalled` and `Unknown` count as alive, which is the one judgement
here. `Idle` is between turns with the process still there and `Stalled` is a
turn running past a deadline, which is running. `Unknown` is artm **declining to
assert** a state — a shell whose framing broke — and that is not evidence of
death. The mistake is expensive in one direction only: a question about a dead
agent is friction, a silent kill of a working one is lost work.

**A project this client is not attached to always asks**, because its panes are
not in any snapshot this client holds — `PaneSummary` arrives for the attached
session only — so there is no way to know whether its shells have exited, and a
session always has at least one pane. The question says "its shells" rather
than a count, so the sentence does not claim a number the client cannot have.

**A dead thing closes without a question.** A confirmation on a finished agent is
the friction that teaches people to answer yes without reading, and then the one
that mattered goes through too.

**An ended agent is closed, not killed.** For a run that has finished, failed or
been killed, `d` closes its **pane** with `LayoutOp::Close` and says what it had
been (`closed typecheck (it had failed)`); `RunAction::Kill` goes only to a run
that is alive, and only after the question. Killing an ended run did nothing
useful and overwrote why it ended: `✗ typecheck` with `exit 2: tsc found 4
errors` under it became `⊘ typecheck` with no note, and the row stayed, because
what keeps a row is its pane. The row goes when the snapshot without the pane
arrives. The daemon keeps the run's record (it is what `R` and `artm agent ls`
read), so a later `AgentList` still names it; in the attached session an ended
run whose pane is gone is dropped again rather than drawn as a row that leads
nowhere. The pane being the session's last escalates to the project's question,
as a shell's does; a run in a project this client is not attached to gets a
sentence, because a layout request can only name the attached session's
windows. The ended run is **not** kept in the dashboard: the dashboard is the
roster, and a closed row living on there means a roster that holds rows the
sidebar, the counts and `n` must all skip.

The question is [`Overlay::Confirm`](src/attach.rs), not an `Intent` on the
prompt, and the argument is on `prompt::Confirm`: a prompt is a line editor with
a buffer and a readline keymap, so riding a confirmation on it would let a user
answer `maybe` and press `<CR>`, and the handler would have to decide what an
empty accepted line meant — which for `Intent::NewSession` already means "let
the daemon name it". The requirements either way: the question **names what will
be closed and what is in it** ("kill project artm — 2 agents, 1 shell?"), the
**default is no** so `<CR>` and `<Esc>` both answer no and only `y` is yes, and
**nothing is sent until the answer is yes** — the `Doom` value is dropped with
the overlay, so there is no half-applied state to undo because there was never
any state but that value.

**Two keys end the client, and neither is one letter.** `d` was
`client.detach`, one keystroke away from `<C-Space> D`'s dashboard; the closing
sequence is `<C-d> <C-d>`. `<C-d>` is in `keymap.passthrough.always`, which
costs nothing because that list is checked **only in insert mode** — a shell
still gets its EOF byte for byte, and `artm keys check` reports a
`PassthroughConflict` only for insert. Copy mode's `<C-d>` is a half page and is
a different mode. This replaced the detach and nothing else: `Q` still kills the
session and `artm kill-server` still ends the daemon.

A full table of what each key means on each kind of row lives in
[The keys, on screen](#the-keys-on-screen), which is also what `<C-Space> ?`
draws, so the panel and this document cannot disagree.

## Controlling a run

Every run-control key resolves "which run" the same way: the agent the sidebar's
cursor is on, else the first in the roster. One cursor, one answer — and "the one
agent there is" is what a user means when there is one. A key pressed with no
agent anywhere says so and sends nothing.

`<C-Space> I` and `<C-Space> X` send `Interrupt` and `Kill`. `<C-Space> R` sends
`Restart`, which ends the run and starts the same harness again in the same pane
with the same label; what that means precisely is the daemon's to define, and it
is defined in [artmd's SPEC](../artmd/SPEC.md#restarting-a-run).

Two requirements come out of `Restart` being newer than the message that carries
it:

- **A daemon that did not negotiate `Features::RUN_RESTART` is never sent one.**
  postcard cannot skip an unknown tag in a field any more than in a message, so
  sending one would corrupt the stream rather than be ignored.
- **That refusal must not end the attachment.** A daemon older than its client is
  a sentence in the status bar naming the bit, not a reason to drop the user back
  to a shell. This is the one place where the client checks a feature bit itself
  rather than letting `Client::request` return the error, and the reason is the
  *shape* of the failure, not the fact of it.

`<C-Space> c` is bound to `run.cancel`, and **must not** become a wire verb while
the turn loop lives in the agent's own process: cancelling a turn would be
`Interrupt` under a second name. The key must say that, naming `run.interrupt`,
rather than doing nothing or sending something indistinguishable. See
[artm-proto's SPEC](../artm-proto/SPEC.md#runrestart-and-runcancel).

## Nesting

A client **must not** attach a terminal to the session that terminal is a pane
of. It must refuse before it claims the terminal or starts a daemon, and the
refusal must name the session it is inside and an action the user can take.

Attaching from inside a pane to a **different** session **must keep working**.
It is a real workflow — a session per worktree, moved between from whichever one
is open — and it is not what this rule is about.

The client knows it is inside a pane from `$ARTM_SESSION`
(`artm_proto::SESSION_ENV`), which the daemon exports into every pane it spawns
and whose value is the session's name. That makes the variable a contract
between the two binaries, which is why its name lives in artm-proto beside the
socket path rather than in either of them.

> **Why a refusal and not a repair**, since the obvious reading of "artm inside
> artm" is that it should merely look odd. Three separate mechanisms were
> observed, and the third has no fix:
>
> 1. **The geometry collapses.** The size a client sends is its **view's**,
>    about three quarters of its terminal, and
>    [artmd](../artmd/SPEC.md#session-geometry) applies it to the whole session.
>    A nested client's terminal *is* a pane of that session, so the size it
>    measures is a function of the size it just sent: each round takes another
>    quarter off, and enough rounds from a 240-column terminal leave the session
>    under `MIN_COLS`, at which point the nested client stops drawing *and*
>    stops resizing. The outer client never puts the size back, because it
>    re-sends only when its own terminal changes. It takes more rounds than it
>    did when the client sent a third of its terminal, and arrives in the same
>    place.
> 2. **The pane renders itself.** The nested client draws its view from
>    the grid of the pane it writes into. That converges rather than amplifies —
>    the recursion is clipped by the column — but what it converges on is a
>    picture of a picture of nothing.
> 3. **Keystrokes stop reaching a shell.** The nested client holds the pane's
>    pty in raw mode, so keys the outer client forwards to that pane are read by
>    the *inner* client's router. Nothing echoes and nothing runs; and once the
>    pane's shell eventually exits, the daemon answers every further keystroke
>    with "pane … has no child to type into", which is how the bug was first
>    reported.
>
> Fixing (1) alone leaves (3), and (3) is not a bug but a fact: one terminal,
> one owner. `tmux` reaches the same conclusion and says so in the same shape.

A pane whose child has exited is a related and separate case: the client
**must** answer typing into it itself, naming the exit and a way out, rather
than relaying the daemon's per-keystroke refusal.
## Selecting with the mouse, and the clipboard

Under `ui.mouse = "artm"` the client takes click and drag tracking for itself,
and what it does with them is: click to focus a pane, drag in the view to
select, release to copy. Requirements, in the order they bite:

- **A selection is visible or it does not exist.** The highlight goes up while
  the button is still down, through
  [`Compositor::restyle`](../artm-term/SPEC.md#a-composed-frame-is-writable-and-restylable-by-rect),
  which keeps the glyphs and the pane's own colours. An invisible selection is
  worse than none: the user cannot tell it from a dead mouse.
- **The model is plain and the loop is a driver.** `src/select.rs` is anchor,
  head and phase in the *pane's* coordinate space, with no pane, socket or
  backend in it. Screen coordinates would be wrong after a resize moved the
  pane; grid coordinates would need the grid in order to draw.
- **A selection is a run of text, not a block:** the tail of its first row, the
  rows between, the head of its last, with each row's trailing blanks dropped.
  A grid row is padded to the pane's width, so keeping the padding would make
  every multi-row selection useless.
- **An empty or whitespace-only selection copies nothing and clears nothing.** A
  single click is a focus gesture, and a clipboard emptied by one loses what
  the user copied a minute ago.
- **A *mouse* selection does not survive the pane's content moving.** It is
  anchored to screen cells rather than to lines of the transcript, so a
  highlight left in place as output scrolls under it would mark cells that no
  longer hold the text it was made of. The same answer covers a resize. What was
  already copied stays copied. The **keyboard's** selection is the other
  decision: its ends are absolute lines, so it survives both, and the two are
  told apart where the content is known to have moved rather than at the
  gesture. See *Copy mode* below.
- **A keyboard selection and a mouse selection are never both live.** They
  disagree by construction — one is screen cells, the other is lines of the
  transcript — so a client holding both would highlight one region and yank
  another. One field holds whichever gesture was last made, which makes the
  state unrepresentable rather than merely avoided; it is the same mechanism
  `Attachment::overlay` uses to keep two panels from being open.
- **The copy is an OSC 52 *and* a local clipboard command, and the status row
  says what artm did on each.** Nothing replies to the sequence, so a terminal
  without the feature — or with it switched off, which several are by default —
  is indistinguishable from one that obliged, and artm must not claim otherwise.
  The helper (`wl-copy`, `xclip`, `pbcopy`, or `ui.clipboard_command`) covers
  exactly that case and only on the machine it runs on, so it is **not** tried
  in a remote session, where the clipboard the user means is at the other end.
  `ui.clipboard = "osc52"` turns it off; the rules are artm-term's and
  [specified there](../artm-term/SPEC.md#and-a-local-command-because-the-sequence-is-not-always-enough). Too much text is refused rather
  than truncated. Both rules are artm-term's and
  [specified there](../artm-term/SPEC.md#the-clipboard-is-an-osc-52-and-a-local-command-beside-it);
  a selection of one viewport cannot reach the limit, which is why the limit
  lives where it can be tested.
- **`ui.mouse = "passthrough"`, the default, keeps all of this off.** The mouse
  then belongs to the program in the pane, or, when nothing has asked for it,
  to the terminal — which is where its own copy-on-select lives, and taking
  that away to offer a worse copy of it would be a bad trade.
- **artm's own selection never crosses a pane**, which is a requirement and not
  an implementation detail: a drag that leaves the pane it began in extends to
  that pane's edge and stops.
- **A report handed to a child arrives in that child's coordinates.** When the
  pane's program holds the mouse the reports are forwarded to it, and the
  terminal wrote them in *screen* coordinates — so a pane that starts at column
  35 used to hand its child a click on its own first cell as a click
  thirty-five columns away, and every selection inside a full-screen program
  landed on text the user had not pointed at. `select::in_pane_coordinates`
  rewrites the SGR parameters into the view's frame on the way out and **drops**
  a report from outside the view rather than clamping one, which is what the
  host terminal would have done with a click outside a window. The offset is the
  identity in a full-screen layout, which is why it survived as long as it did:
  artm's own sidebar is exactly the thing that exposes it.
- **The host terminal's selection is a rectangle of the terminal's screen, and
  no renderer artm could write changes that.** With two panes side by side, a
  drag in the view splices the sidebar into every line. artm's answers are: the
  frame ([requirement 7](#the-panes)), which makes the boundary visible so the
  behaviour is explicable; `ui.mouse = "artm"`, which makes the selection artm's
  and clips it; and the status row naming that setting **once per attachment**
  the first time a `passthrough` drag crosses a boundary — once, because a hint
  that repeats is noise. Most terminals also offer a block selection on a
  modifier, usually `Alt`, which selects a rectangle inside one pane; the
  documentation says so because it is the answer that costs nothing.
  [ADR-0044](../../SPEC.md#adr-0044--a-selection-belongs-to-artm-or-to-the-terminal-and-the-frame-says-which)
  records why the default does **not** change to `artm`.

`copy.yank` copies whichever selection there is, which is the mouse's unless
copy mode made one.

## Scrolling back

The client holds **no scrollback.** The daemon holds it and serves a bounded
window per request ([artmd](../artmd/SPEC.md#scrolling-whose-position-it-is)),
and the mirror keeps one window per scrolled pane in a grid of its own. Four
decisions, each of which could have gone the other way:

- **The window is a second grid, not a write over the live one.** The live grid
  has to go on accepting deltas while the user reads the past — otherwise
  leaving the window costs a resync — and overwriting it would mean the next
  delta applied to history.
- **A viewport snapshot never ends a scroll.** It is also what a *resync*
  carries, so a client that read "back at the bottom" off the wire would lose
  the user's place every time a delta was dropped. Returning to the bottom is a
  local decision taken where the key is pressed, and the mirror is told before
  the request goes out so the screen is live by the time the next keystroke
  reaches the pane.
- **A delta stales the window rather than editing it.** A window may straddle
  the viewport boundary — a half-page scroll does — so some of its rows were
  live when it was served. The loop asks for the window again with
  `ScrollTarget::Lines(0)`, which names no row: the daemon holds the position,
  so only the daemon can be right about it.
- **Leaving copy mode returns to the live viewport.** Insert mode types into
  the pane, and a client left scrolled back would be typing into a screen it is
  not showing. Every scrolled pane is returned, not just the shown one, because
  the view can be re-bound while another pane is still scrolled.
- **A pane going to the alternate screen ends the scroll, on both sides.**
  Nothing is archived while a full-screen program draws, so the daemon refuses
  to serve history for such a pane; a client that kept its window would draw
  the shell's old output over a running editor forever, with a refusal on the
  status row for company. Checked for every scrolled pane rather than only the
  staled ones, because a dropped delta is resynced with a viewport snapshot and
  would not have staled the window.
- **A window is adopted only while one is wanted.** A scroll into history
  marks the pane as wanting one; returning to the bottom clears it. A window
  that answers a scroll the user has since abandoned arrives after the return,
  and adopting it would put the pane back into history with nothing on screen
  to say why. The wire carries no request id to match a window to its scroll,
  so the mirror drops every window it is not waiting for.
- **Each question is asked once.** A resync (`RequestSnapshot`) and a window
  refresh (`Scroll { Lines(0) }`) are recorded per pane until a snapshot for
  that pane answers them, and the baseline listings until their reply arrives
  — every message used to re-send them while the answer was in flight, which
  is load exactly when the daemon is shedding it. Everything outstanding is
  forgotten whenever an `Attached` is adopted, so a refused or lost reply
  cannot wedge a question for good. `src/pending.rs` holds the bookkeeping.

The status row says how far back the view is, read from the region the daemon
served rather than from the one that was asked for. The terminal cursor is
withheld while a pane is scrolled and copy mode is not up — the live cursor is
not on that screen — and is copy mode's own when it is.

## Copy mode

A keyboard cursor over a pane's history, the selections it makes, and a search.
`src/copy.rs` is the model and the attach loop is its driver, the way
`src/select.rs` is the mouse's. Requirements:

- **The cursor is an absolute line, and that is structural rather than
  careful.** The window a client reads is `region.top .. region.bot` in the
  pane's own coordinates and *both ends shift down by one every time the shell
  prints a line*, so a cursor stored as a row index would slide onto different
  text while standing still. `PaneMirror::scrolled_lines` counts the rows that
  have left the live viewport and `scrolled + r` is the absolute line at pane
  row `r`; a served window records the absolute line of its first row once,
  when it arrives, and every translation between the two frames goes through
  `copy::Window`. A cursor whose line is above the served window has **fallen
  off the history**, which is reported rather than clamped silently.
- **The count is the client's own and has one hole, which is named.** The
  daemon keeps the same number per client and never sends it, so the client
  counts the rows its own live grid archives. Message order makes that sound: a
  window snapshot is processed after every delta the daemon produced before
  serving it. A **dropped** delta is the hole — the rows that scrolled away
  during a resync gap were never counted — so the frame can slip by that many
  lines, and `g g`, `G` or re-entering copy mode re-pin it from a served
  window. Counted and bounded beats guessed.
- **A motion may name a line the client has not got.** `k` at the top of the
  window is the ordinary way to page backwards: the cursor moves first and
  absolutely, the loop then asks for the window containing it, and the cursor
  is already right when the rows arrive. A motion that **reads** text — the
  word and line motions — stops at the window's edge instead, because there is
  nothing there to read. A request that could not be sent pulls the cursor back
  onto the rows there are, so a daemon without `SCROLLBACK` cannot strand it.
- **`g g` and `G` ask.** How far back the retained history goes is the
  daemon's, so these are the two motions whose answer cannot be computed here.
- **`<C-u>` and `<C-d>` move the view by exactly half a page, as before.** The
  cursor comes along, but the *view* movement is not derived from where the
  cursor ended up: a cursor in the middle of the window must not make the key
  scroll sometimes and not others.
- **Three selection shapes, two of which are `select::Selection`.** A
  character-wise and a line-wise selection *are* a run of text, so their ends
  are lowered into pane rows and handed to the model that already gets rects
  and trailing-blank trimming right. A **block** is not a run of text — that
  type's own specification says a column block is a different gesture — so it
  is the one shape `copy::Visual` implements itself: one rect, and a column of
  fragments joined with newlines.
- **A visual mode is copy mode with a selection, and binds copy mode's
  motions.** They were missing rather than withheld: `v`, `V` and `<C-v>` were
  bound from the first commit and the modes they enter bound only their own way
  out, and a mode swallows every key it has no binding for. `y` takes the
  selection and ends the visual mode; `<Esc>` drops the selection and stays in
  copy mode; leaving copy mode drops the cursor, the selection and any search
  in flight, and returns the view to the live pane.
- **A selection is clipped to the rows the client holds, for the highlight and
  for the yank alike.** The client holds one window, so a `y` that copied rows
  nobody sent would be inventing them, and one that copied less than was
  highlighted would be the worse half of the same compromise.
- **A search is several bounded requests, never one big one.**
  `MAX_WINDOW_ROWS` caps a window whatever is asked for, and that cap is what
  keeps a page-up from costing the history, so `copy::Scan` matches in the
  window on hand and names the next one. One request per answer, bounded by
  `SEARCH_WINDOWS`, and a window the daemon served twice is the end of the
  history rather than a loop. The match is a plain substring: a regex is a
  dependency, a second syntax and a way to spend unbounded time on one row.
- **The line of a search comes from the one line editor there is.** `/` and `?`
  open [the line editor](#the-line-editor) carrying their direction as its `Intent`,
  and `<CR>` hands the finished line to the matcher; `<Esc>` abandons without
  searching, leaving not even an empty pattern for `n` to repeat. The two
  halves were specified on either side of one seam and joined across it, which
  is the whole argument for the capture design: a search that shipped a line
  editor of its own would have been the second one in this client.
- **Two bindings are refusals, and the refusals are the decisions.**
  - `g p` / `g n`, previous and next prompt. A prompt *is* marked in this tree
    — artm-shell frames the agent's bash with nonce-signed OSC 133 — but
    nothing carries the mark to a client: artm-grid counts OSC 133 as
    unhandled, `SnapshotRow` is runs and a wrapped flag, and so the rows a
    client holds say nothing about which of them is a prompt. Matching `$` or
    `❯` against the rendered text is the
    [screen-scraping ADR-0030 removed](../../SPEC.md). The key says what it
    would take — a prompt mark retained per row and carried in the snapshot.
  - `g o`, open under cursor. "Open" means handing something to a program, and
    this client starts no processes; a key that shelled out to `xdg-open` would
    run a program chosen by text on a screen an agent's own output controls.
    Nor does artm know what is under the cursor: a terminal that can open a
    link knows it is a link because the program said so with an OSC 8
    hyperlink, which artm-grid also does not retain. `Y` yanks the line.

## Tabs, and the cursor

`t` makes a tab, `<Tab>` goes to the next one and `<S-Tab>` to the previous one. All
three are **requests**: the active window is the session's, the daemon applies
them, and every attached client is told in the same `Attached`. The argument for
that, and what it costs, is
[artmd's](../artmd/SPEC.md#tabs-whose-window-is-active) — one client's `<Tab>`
moves the other's screen, because a window is laid out into the attachment's own
area and the grids are shared.

**[Scrolling back](#scrolling-back) went the other way and that is not an
inconsistency.** A scroll position is this client's
([ADR-0041](../../SPEC.md#adr-0041--a-view-is-the-clients-a-window-of-history-rides-snapshot))
because it is a *read* of a pane's history: two clients can hold two anchors into
one grid for the cost of two integers, and neither read changes what the other
sees. An active window is not a read — it decides which panes are sized to the
attachment and which ptys get a `SIGWINCH` — so a per-client one would be a
per-client geometry. The rule that falls out, and the one to apply to the next
piece of state: **a view of a grid is the viewer's; anything that changes a grid
is the session's.**

- **The tabs are drawn on the status row**, beside the session whose tabs they
  are. A row of their own is the alternative and it is the wrong trade here: the
  workbench carves exactly one row off the bottom and refuses a terminal under
  `MIN_ROWS` outright, so a second reserved row would come out of the view — the
  pane that holds the agent's own screen — at every height. The sidebar already
  earns its width; a tab list is a handful of digits and earns a few cells.
- **A tab is numbered by its position**, not by its window id, and **one tab is
  still drawn**: a user who cannot see that there is one tab cannot tell whether
  `t` did anything. A window's *name* is not on the wire at all — nothing but
  the active window's id and a window per pane is — so a number is the honest
  label until a message carries more.
- **The cursor follows the active window.** Requirement 3 above says artm
  never moves the cursor by itself; this is the one place it does, and it is
  not a preference. The sidebar's cursor decides what the view shows and the daemon
  sizes only the active window's panes, so a cursor left in the window you just
  left would have the client drawing a grid at a geometry the daemon is no
  longer maintaining — the two would disagree about what is on the screen. It
  moves for a tab **another client** switched to as well, which is the cost of
  the window being the session's.
- **The client sends no window op it did not negotiate.** Without
  `Features::TABS` the keys say this daemon does not serve tabs rather than
  putting a variant on the wire that the daemon can only fail to decode.
- **The client never computes which tab is next.** `CycleWindow` carries a
  signed count and the daemon does the arithmetic, because the daemon owns the
  tab order; a client that resolved it would send a stale id the moment another
  client added a tab.

## `}` and `{` — where has an agent actually done something

`<C-Space> n` moves the cursor to the next agent that is **waiting on you**.
`}` moves it to the next agent that has **changed something**, and `{` the
other way. They are the same gesture pointed at a different question, and that
is the whole of the design: one cursor, the view follows it, focus goes to the
view. A second way of moving a cursor would be a second thing to learn about a
sidebar that has one.

**What orders the list.** `Roster::sorted`, exactly as `next_awaiting` uses it,
so the cursor lands where the eye already is. A traversal with an order of its
own would look like a cursor jumping backwards. The two directions wrap and are
inverses of each other, and a first `{` lands on the far end rather than where
a first `}` would.

**What it is not filtered by.** State. An agent that has finished and left a
diff behind is the most interesting row on the list, and a dead run with
uncommitted work is precisely what somebody pressing this has lost track of.

**How it is drawn.** A project or an agent with changes carries `±n` — one
column and a number, in the vocabulary the state glyphs and `Space::shells`
already use, and under exactly the rule [requirement 11](#adr-0037--one-sidebar-tree-and-the-centre-is-not-a-shell)
states for the shell count: **drawn only when the number is known and non-zero**.
`Space::panes` is an `Option` for that reason and `Changes` is behind one here
for the same reason — a count nobody has taken and a count of zero are different
facts, and neither is a marker.

An agent's `n` is everything in its worktree added up. A project heading carries
no total: the rows under it already say it, one each.

**A change count is the first thing a narrowing row gives up**, after the age on
the line above it and before the branch it qualifies — never the name.

**Unknown draws nothing, and that is the rule the whole feature is shaped
around.** A worktree whose status has not been sampled draws exactly what a
clean one draws: nothing. The alternative is a row asserting that a repository
is clean when no `git status` has been taken, which is the one thing a client in
a tree that forbids heuristics must not do. The distinction is still carried,
and it is the *key* that says it: pressing `}` with nothing to go to says one
of three different things, because three different things are wrong.

| What is true | What `}` says |
|---|---|
| No agent is in a worktree at all — a run in the session's own folder, the common case today | names that, and how to make one |
| A worktree exists and nobody has sampled it | "no worktree has been looked at yet" |
| A daemon that withheld `WORKTREE_CHANGES` | says this daemon does not report them |
| Sampled, and nothing in any of them | "nothing has changed in any worktree" |

**It is a poll, and the client owns its own clock.** Nothing pushes a
working-tree change, so `ClientMsg::ListWorktreeChanges` goes out every
`CHANGES_POLL` (5 s) from inside the loop's own pass rather than from a timer:
the loop wakes on input, on the wire and on the idle tick, and the debounce means
a client whose terminal is busy polls no more often than one that is idle. A
detached client polls not at all, because this loop is not running. Five seconds
against the daemon's fifteen is deliberate and in that order — a client slower
than the daemon's sampler would be the one explaining the latency, which is the
one arrangement where neither interval explains what the user sees. See
[artmd's SPEC](../artmd/SPEC.md#the-one-thing-this-daemon-polls) for what the
daemon pays.

**An arriving answer never moves the cursor.** It repaints, because a `±` may
have appeared or gone. Moving the cursor on a poll would make the sidebar wander
while somebody reads it; `}` is the only thing that moves it.

**Changes belong to a worktree, not to an agent.** `RosterEntry.worktree` comes
from the inventory, and the counts come from a separate message keyed by
`WorktreeId` — because two agents can share a worktree, and a project's own
worktree has no agent to hang off at all.

**And not to a grid either, which is why the rule above does not decide this
one.** [Tabs and scrolling back](#tabs-and-the-cursor) settled that *a view of a
grid is the viewer's; anything that changes a grid is the session's*. A sampled
change count is on neither side of that line: it is a fact about a directory on
disk, which no client's view and no client's keystroke can alter, so it is held
once in the daemon and handed to whoever asks. The one thing it inherits from
the rule is the consequence — every client sees the same number, because there
is only one directory — and the one thing it does not is any reason to be
per-client. See
[artmd's SPEC](../artmd/SPEC.md#the-one-thing-this-daemon-polls).

## The keys, on screen


**A prefix that is also a binding of its own waits, then fires on the first key
that cannot continue it.** `[` is `mode.copy`, and it was the front of `[ a`
and `[ w` until every default became one key after `<C-Space>` — then the only
such collision in the default keymap, and one `artm keys check` had reported as
`Ambiguous` since the keymap was written. A user's keymap can still make one. The exact match used to
win on sight, so **the longer chords could not be typed at all**. Now the client
holds the short binding's answer while the chord is open and spends it on the
first key that cannot extend it, reading that key again afterwards in whatever
mode the short binding left behind: `[ a` is the agent motion, `[ j` is copy
mode *and* a line down, `[ /` is copy mode and a search. No key is eaten, and
nothing waits on a clock.

The cost is one keystroke of indirection on the short binding, and it is near
zero in use because `[` is always followed by something in copy mode anyway. The
panel pays it back: a pending prefix that is itself a binding gets an `(alone)`
row saying what stopping there would do, leading the list because it is what the
key by itself means. A keymap with many such prefixes is one where nothing seems
to happen when you press anything, which is why `artm keys check` still reports
them.

**A chord waits for the user.** Pressing the leader leaves it pressed: the chord
ends when a key completes it, when a key cannot continue it, or when `<Esc>`
abandons it — never on a timer. The panel below is the reason this matters,
because `keymap.which_key_delay` raises it *while a chord is pending*, and a
clock that discarded the chord after 600 ms took the leader back from under the
person reading the answer it had just drawn. `<Esc>` is reported as a
cancellation and closes the panel with it; the status row says the chord was
cancelled rather than that it was bound to nothing, because those are different
facts about different mistakes, and one of them is not a mistake.

What still has a deadline is the **decoder**: a lone `<Esc>` byte cannot be told
from the front of an escape sequence without waiting, so `keymap.timeout` holds
it for that and nothing else. The consequence is worth stating plainly — an
`<Esc>` that cancels a chord takes effect within one tick rather than instantly,
and the alternative is making every `<Esc>` in `vim` laggy, which
[ADR-0007](../artm-config/SPEC.md#adr-0007--modal-not-prefix-bound) already
refused.

**The decoder's wait is 50 ms by default, and it was 600.** Whatever arrives
inside it is read as part of the `<Esc>`, so at 600 ms closing a panel with
`<Esc>` and then pressing `D` at an ordinary typing pace sent `<M-D>`. A
terminal writes an escape sequence in one write, so the rest of a sequence is
already there when its `<Esc>` is read; the wait only helps over a link slow
enough to split one, which is what keeping the setting is for.
`<C-Space> ?` draws the keymap. The binding is
[artm-config's](../artm-config/src/keymap.rs), it has been in
`DEFAULT_BINDINGS` since the first commit, and the default keymap's own comment
promises that the agentic bindings sit under `<leader>` "where they are
discoverable via which-key". `src/help.rs` is that panel. Requirements:

- **Grouped by what a key is for**, under a heading each, in the order of
  `artm_config::Group`: *Move*, *Agents*, *Panes*, *Project*, *Search*,
  *Copy*, *Modes*. Sorted by key code, `h` "move left" sat between `G` "agent
  on a branch" and the keys after it, and the `<C-w>` family was split across
  the list. *Panes* holds what is left of the layout keys since 2026-12-28:
  tabs, `=` and the `<C-w>` resizes. Inside a group the rows are by key.
- **A binding's group comes from its action** (`Group::of`), never from a list
  per binding, so a user's own `[[bind]]` lands in the right group with nothing
  to configure. The namespace decides, except that a key which moves where you
  look — `pane.focus_*`, `tab.next`, `agent.next_pane` — is under *Move*.
- **As many columns as fit without clipping a description**, up to one a
  group; a narrower panel clips descriptions with `…`, never keys; one too
  small for even that counts what it hid on the footer.
- **Keys are in the accent colour and headings in it and bold**, so the eye
  runs down a column of keys.

What each key means on each kind of row, which is the table
[the sidebar section](#with-the-cursor-in-the-sidebar-the-run-scoped-keys-act-on-it)
refers to and which the panel must agree with because it is drawn from the same
keymap:

| Key | On a project | On a tab | On an agent | On a terminal |
|---|---|---|---|---|
| `<CR>` | attach to it | make it the active window | focus its pane, insert mode | focus its pane, insert mode |
| `d` | kill the session | close the window | kill the run | close the pane |
| `r` | — | — | restart the run | — |
| `i` | — | — | interrupt it | — |
| `K` | — | — | kill it | — |
| `l` | — | — | label it | — |
| `p` | — | — | send it a prompt | — |
| `Q` | kill the session | — | — | — |
| `t` | new tab in it | new tab in it | — | — |
| `j` / `k` | move the cursor | move the cursor | move the cursor | move the cursor |
| `n` / `N` | the inbox: oldest next / back, in any project | same | same | same |

`s` `v` `S` `V` `x` `o` `z` `H` `J` `K` `L` and `r` are not in the default
keymap since 2026-12-28 (see [the session's layout](#the-sessions-layout)); the
panel draws the keymap, so they are gone from it with nothing to keep in step.

A dash is a key that is **not bound on that row**, and an unbound key in the
sidebar says so on the status row rather than falling through to a global
action: `K` on a project must not kill a run the cursor is not on. The panel
draws the rows for what the cursor is on, so a user holding the cursor over a
project never reads about `interrupt`.

**`d` and `Q` on a project row are the same ending reached two ways**, and the
difference is which session: `Q` kills the one this client is attached to and
leaves, because there is nothing left to look at, while `d` kills the one the
cursor is on — which may be a neighbouring project — and does *not* detach. A
client that detached because the user closed somebody else's project would be a
key that did two things.

**`d` on a session's last tab is refused with a sentence**, not a question. The
daemon refuses `CloseWindow` for the last window of a session (`close_tab`,
[artmd's SPEC](../artmd/SPEC.md)), so a confirmation there would be a question
whose yes cannot be honoured. It names the rule and `Q` instead, which is what
the rest of this loop does with an impossible request.

- **The rows are the keymap's, not a written-down list.** Every row comes out
  of `Keymap::iter`, so a binding added in a user's `keymap.toml` appears, an
  unbound one disappears, and a **rebound leader moves the whole menu**. A
  help text maintained by hand would be a second source of truth, and this
  project has already found what those are worth.
- **A binding describes itself.** `desc` when the binding carries one,
  otherwise the action name with its punctuation turned into spaces —
  `agent.focus_next_awaiting` reads as "agent focus next awaiting". A table of
  prose per action is the thing that goes stale the first time somebody adds
  an action, and a row that says nothing is worse than a row that says the
  action's name.
- **Insert mode shows the menu a one-shot chord would reach.** `<C-Space> ?`
  at a shell prompt fires the action with the mode still `Insert`, and insert
  mode binds nothing by design, so the panel shows **normal mode's** leader
  menu rather than an empty box. A mode with bindings of its own and no leader
  menu — copy mode — shows what it binds.
- **It clips and says so; it does not scroll.** A panel with a cursor is a
  mode, and that mode's keys would be the ones the panel exists to explain.
  What does not fit is counted on the footer, which also names `artm keys
  list` for the whole keymap in every mode.
- **A terminal too small for a box gets no box.** The panel covers the
  sidebar's cursor and must never cover the status row, which are the two
  things on screen that say where you are. The smallest layout the workbench
  draws at all (`MIN_COLS`×`MIN_ROWS`) still gets a panel, by giving up the
  box's margin rather than its content.
- **The next keystroke closes it, and still does its job**, so the panel costs
  nothing to dismiss; `<C-Space> ?` again closes it, so the binding is a
  toggle; and a **half-typed chord leaves it up**, because pressing the leader
  with the panel open is somebody choosing from the panel. While it is up the
  terminal's cursor is hidden: a cursor under the panel is a cursor in a pane
  the user cannot see.
- **The panel is state the loop owns and the painter is handed.**
  `Painter::set_panel` takes one per frame, rebuilt from the router's own
  keymap and mode, so there is no second copy of the bindings and nothing to
  keep in step.

**No mode is a one-way door, and the mode switch is the floor.** Outside insert
mode every unbound key is swallowed, so a mode with nothing bound to leave it
could only be left by killing the client — which is what `:` did, because
command mode had no line editor and no `<Esc>` either. The keymap's half is
[artm-config's invariant](../artm-config/SPEC.md#adr-0007--modal-not-prefix-bound);
the client's half is two things. `InputRouter` treats `keymap.mode_switch` as
"return to insert" in any mode where that key is bound to nothing and starts no
chord — so a user who unbinds `<Esc>` is still not stranded, while normal mode,
where the same key is the leader, keeps its chord. And a mode this client has
nothing behind says so on the status row and names the key that undoes it, for
the same reason an unimplemented action names itself: `COMMAND` and silence is
indistinguishable from a client that has stopped responding. Command mode is off
that list now — the mode switch and its prompt are one event, so there is no
window in which the user is in a mode with nothing in it — and a prompt's own
claim on `<Esc>` is argued below rather than here, because it is the one place
in the client where `<Esc>` is deliberately *not* the pane's.

**A half-typed chord draws itself after `keymap.which_key_delay`.** The panel a
user asks for with `<C-Space> ?` is no use to the user who does not yet know
what is under the leader, which is what the delay is for: a chord left
half-typed raises the same panel unasked, showing the menu **under the prefix**
rather than the whole mode's, because the question somebody who has pressed the
leader and stopped is asking is "what is under this key". Requirements:

- It is keyed on a **chord**, not on the input layer being busy. A lone `<Esc>`
  leaves the decoder holding the front of a possible escape sequence, which is
  also "pending"; a panel raised by that would appear 400 ms after every press
  of `<Esc>` and vanish when the chord timeout released it.
- The delay is **not** bounded by `keymap.timeout`. It used to have to be
  shorter, because the chord expired at the timeout; a chord has no deadline
  now, so the defaults are 400 ms and 50 ms and the order no longer matters.
- It never replaces an overlay that is already up.

## What just happened: the toast

Every refusal, confirmation and piece of news in the attach loop is a **note**,
and a note is drawn as a toast: a box edged in artm's accent at the top right of
the view, a column in from its frame, wrapped at words to at most three lines
of at most 56 columns, the third ending in `…` when there was more. It is drawn
last, over an open panel too, because the panel is usually what was just
pressed. It lives for `NOTE_TTL` (five seconds), as the note always has.

- **A run is named by its label**, the name the sidebar and the dashboard
  show — `killing typecheck`, not `killing run:4` — and a project by its name.
  Prompt titles follow the same rule (`send to fix-cart-total`). The id is
  what is left for a run the roster has not heard of; `--json` and the logs
  keep ids. `Attachment::run_name` is the one place this is decided.
- **It is not on the status row any more.** The note was the row's last
  segment, behind the mode, the counts, the place and the lease, so on a narrow
  terminal the newest sentence was the first thing cut. The row keeps the
  standing facts; the toast says what the key just did, where the eye is.
- A view narrower than 14 columns or shorter than 3 rows has no toast; the
  note is still kept, as `Attachment::note_text`, for the tests and for the
  frame after the terminal grows.
- `artm-paint attach-toast` draws one.

The status row says who holds the view **only when your keys will not reach
it**: `read only` in a typing mode with the view focused, when its shell has
exited or there is no pane to type into. It used to name the lease in every
state, and four of five repeated the screen: `view: waiting on you` beside a
view titled `waiting 11m`, `view: yours` while typing worked, and `agents:
lease unknown — artm will not type blind` whenever the sidebar had focus, where
nobody types. The lease is derived afresh for the row as well as read, because
the stored one follows the tree's rebuilds and a shell can exit between two.

## Asking for a line, and choosing from a list

A dozen-odd of the default bindings need one of two primitives the client did
not have, and until it had them every one of them reported its own name on the
status row — `/` and `?` among them, which is why copy mode's search was built
to a seam and wired to this the day it existed rather than growing a second
editor. Both are **pure models**, like the which-key panel: text and
arithmetic, no compositor and no socket, so what they render and what a
keystroke does to them are testable without a terminal.

**One overlay at a time, and two kinds of overlay.** A prompt and a picker are
variants of the same `Option<Overlay>` [artm's own views](#artms-own-views) use,
so "two of them are up" is not a state the client can be in whichever two they
are. The difference between the kinds is one method on that enum,
`Overlay::captures`, rather than a rule restated per handler: an overlay that
**reads** is dismissed by the next keystroke, which still does its job, and an
overlay that **asks** takes the keyboard until it is answered. Every one of them
is drawn in the same box (`help::Panel::boxed`), because a box drawn two ways is
two sets of off-by-ones for a painter that writes every cell of the rect a panel
claims.

### The line editor

- **It owns the keyboard, `<Esc>` and `<C-c>` included.** The passthrough list
  exists so artm never eats the `<C-c>` that would have stopped a runaway
  command, and it is checked before the keymap for that reason. A prompt
  overrides it: a `<C-c>` pressed to abandon a prompt must not arrive in an
  agent's shell, and an `<Esc>` that reached vim would leave a box on the
  screen with no way out. `InputRouter::set_capture` is the switch, and while
  it is on the pane receives **nothing at all** — including the sequences artm
  failed to decode, which would otherwise be the one exception.
- **And it cannot strand anybody.** This is the question `:` cost a session to
  learn: a mode swallows every key it has no binding for, so a mode with
  nothing bound to leave it could only be left by killing the client. The
  argument here is stronger than a binding, which is what it has to be, because
  a binding is configurable: the two keys that end a prompt are answered by the
  prompt *itself* rather than through the keymap, so no `keymap.toml` can
  unbind them; the box is on the screen with both named on its footer; and the
  capture lives and dies with the overlay, so the client cannot be capturing
  without a box saying so.
- **Editing is by character, not by byte.** A label is whatever a user types
  and routinely is not ASCII.
- **One editor, everywhere text is typed.** The prompt, a free row of the
  options form and (for its delete keys) the picker's filter all edit through
  [`line::Line`](src/line.rs), so a key does the same thing in each. It answers
  to the keys of a GUI text field as well as readline's: `<C-BS>`/`<M-BS>` and
  `<C-Del>`/`<M-d>` delete a word, `<C-Left>`/`<C-Right>` and `<M-b>`/`<M-f>`
  move by one, `<C-u>`/`<C-k>`/`<C-w>` kill, `<C-y>` yanks the last kill back,
  and `<C-z>` undoes. The table is on the module.
- **The field does not grow as the line does.** The box is centred, so a width
  that followed the text would walk the prompt sideways across the screen on
  every keystroke; the text scrolls under a fixed field instead.
- **The cursor is in the field.** A prompt that hid it would be a box with no
  sign that it is listening — which is the opposite of the which-key panel,
  where a cursor would be blinking in a pane the panel is covering.

### The list picker

- **A row is taken by `<CR>` and abandoned by `<Esc>`**, and a choice is an
  **id** rather than a row number: a roster that changed while the box was open
  must not make the key act on a different agent from the one the user read.
- **It pages rather than scrolls.** A scroll offset is state the model could
  only keep correctly if it were told how tall the box turned out to be, which
  is decided one call later on a screen that resizes. The row's place in the
  box is `cursor % height` and nothing has to be kept in step.
- **An empty list says so**, and the only key that can mean anything on it is
  the one that puts it away.
- **A picker exists only where the client has the rows.** The agents and the
  sessions it already folds; a workspace it does not — `SessionSummary` carries
  a `WorkspaceId` and nothing on the wire names one, so the rows would be
  opaque numbers — and a worktree it could list and could do nothing with, the
  only message taking a `WorktreeId` being a removal. Those two keep the
  sidebar, and say which it is and why.
- **The current row looks like the sidebar's selected row**, in every list —
  the pickers and the dashboard alike: the brand's band across the row's
  width where there is one, the row in bold, and an accent `▌` (`>` without
  the block elements) over the box's left side on that row. It was the row in
  reverse video, which was the loudest thing on the screen and out-shouted
  the amber that means something waits on you. Nothing in a row points at it:
  the projects picker says which project you are in with a trailing `· here`,
  not a leading `▸` that reads as a second cursor.

### What the keys mean

| Key | Means |
|---|---|
| `<C-Space> m` | the label prompt, starting from the label it is replacing, sent as `RunAction::SetLabel` |
| `<C-Space> p` | a line typed into the selected agent's **own pane**, with a `<CR>` after it. Every agent is a child process in a pane's pty, so prompting one *is* typing into it, and `ClientMsg::Input` is the message |
| `<C-Space> O` | `CreateSession` with the name, in the attached session's folder, followed by an `Attach` of this client's own — the daemon answers with the session it made and leaves the attachment where it was. The reply carries no request id, so a `Ping` goes out just ahead of the `CreateSession` as a fence: the first `Attached` for another session, or the first `Error`, after its `Pong` is the answer. That `Attached` is followed and not adopted; the reply to the `Attach` is what moves the client. An `Attached` for a session nobody asked for is ignored |
| `<C-Space> F`, `<C-Space> G` | the branch for a worktree session or a worktree agent, as `CreateSession { branch }` and `SpawnHarness { branch }` |
| `:` | a command line over a **small, closed** set of commands, each spelled as the action it runs so there is one implementation per thing artm does. Anything else is refused by name, with the list. `:q` detaches and does not kill, which is the one place this differs from vim on purpose |
| `/`, `?` | a pattern to look for in the pane's history, with the direction carried as the prompt's own `Intent` so the key that opened the box is still known when the line comes back. `<CR>` hands it to [copy mode's](#copy-mode) matcher; `<Esc>` abandons without searching |
| `<C-Space> a`, `<C-Space> P` | the agent and session pickers |
| `<C-Space> b` | **refused**, and the refusal names what is missing: there is no broadcast on the wire, and a client-side fan-out would reach only the attached session's agents — the daemon resolves a `PaneId` through the attachment — while typing into whatever the rest are running, on the strength of a `TaskState` the client is explicitly not allowed to treat as a certainty |

## artm's own views

`<C-Space> e` draws the recent events and `<C-Space> D` draws the dashboard.
Both bindings are artm-config's, both have been in `DEFAULT_BINDINGS` since the
first commit, and both reported their own name on the status row until
`src/views.rs` existed. Requirements:

- **The event log is bounded, and says what it dropped.** A client that kept
  every event a daemon ever sent would grow for as long as the attachment
  lasts, which is the working day. The ring holds `views::EVENT_LOG_CAP`
  events — a constant with the reasoning on it, not a literal — and the panel's
  title reports how many fell off the end, for the same reason the roster
  reports that events were dropped on the wire. The unbounded answer is
  `artm dash`, which prints to a pipe, where a log belongs.
- **The panel is where a configuration warning lands.** `Loaded::warnings` is
  assembled with care by artm-config — an untrusted project layer names the
  `artm trust` that would load it, a dangling `defaults.harness` explains why
  the agent pane will be empty, an inert key says artm ignores it — and the
  whole client read that field in exactly one place, `artm config dump`. A user
  who typed `artm` saw none of it: their entire project configuration could be
  ignored with nothing on screen saying so, and the recovery sentence the trust
  gate was built around went to a log file or, by default, nowhere. The
  warnings are now **notices** on this panel: above the stream, marked `!`,
  counted in the title, in the order recorded rather than newest-first, and
  **outside the ring** — the cap exists to bound memory, not to let a busy
  minute push "artm is ignoring your settings" off the end of the one panel
  that would have said so. The status row carries the first warning in full
  plus a count and the chord that opens this panel, read from the keymap via
  `Keymap::chord_for` rather than written down, so a rebound leader moves the
  sentence. That note is cleared by the next prompt like any other; the notices
  stay for the attachment. The non-attach verbs say the same thing on
  **stderr** through `Output::warn`, which keeps stdout a machine contract —
  `artm config dump` used to print `# warning:` lines into its own output.
- **The lines are `dash`'s lines.** `dash::describe` turns one event into one
  sentence and both the verb and this view call it, so a line on the screen and
  a line in `artm dash | grep` cannot disagree about what happened. Newest
  first, because the reason to open a log is the thing that just happened. An
  event `dash` has nothing to say about — a metrics sample, a pane title —
  adds no line.
- **The dashboard is the roster, as a table.** Run state folded from the event
  stream is `crate::status::Roster`, which is what `dash` folds into and what
  the status row counts; the dashboard draws the same fold, so there is no
  second opinion about what a glyph means or what counts as waiting. One row
  per run across every project — state in words, agent, project, branch, time
  in state, `±`, tokens, note — in `Roster::sorted`'s order, waiting first. A
  column no run has a value for is not drawn, and a narrow screen gives up the
  note, then the branch, then the tokens, then the project, never the state or
  the name.
- **Tokens are what the agent says it has spent**, `96k in 7.2k out` as its own
  footer writes it, and an empty cell — not a zero — for a harness that does
  not count, which is every one but artm's own today. Never money: a price is
  a per-model table that changes. The client asks `ListAgentTokens` at attach
  and again after any state change, because a harness sends its count just
  ahead of the state that ends a turn; the flag is cleared by asking, so a
  change that lands while the answer is on its way is asked about once more. The caption
  counts the runs and the waiting ones; a lagged roster warns *before* them,
  because every number after it is understated.
- **The dashboard has a cursor.** It is `crate::views::Table::picker`, the
  picker the agent list uses, refreshed from the roster every frame and before
  every key so it stays live: typing filters on the whole row (`waiting`,
  a project's name), `<CR>` takes the run as `<C-Space> a` would, and `q` or
  `<Esc>` closes it. So it **captures the keyboard** like a picker, and the
  dismissal rule below does not apply to it.
- **Both are overlays over the panes, not a pane of their own.** The view pane
  is mirrored: its size is the size this client sent the daemon, and the daemon
  reflowed the whole session to it. A pane that stopped showing the mirror
  while a view was up would either hold that geometry for content that does not
  need it or renegotiate the session's geometry to open a log. An overlay costs
  the pane underneath for as long as it is up and nothing else, and it is not a
  second place the cursor can be — see *one cursor, one answer*.
- **At most one overlay is open, structurally.** The which-key panel, the event
  log, the dashboard, a prompt and a picker share one `Option<Overlay>` in the
  attach loop. A flag apiece would have made "both open" representable and left
  every handler to remember not to reach it, while the painter draws one panel
  per frame — so the second would have been invisible rather than visibly
  wrong. Opening one is an assignment, which closes whatever was there;
  pressing a view's own binding again closes it. A prompt opened over a view
  replaces it, like anything else.
- **The dismissal rule is which-key's for every overlay that only *reads*** —
  the keymap and the event log. The
  next keystroke closes whichever view is up and still does its job, an action
  closes it on its way in so the binding is a toggle, and a half-typed chord
  leaves it up. One rule because there is one field — and the one place the
  field is asked which kind it holds is `Overlay::captures`, because a prompt
  and a picker must take the keystroke instead of being dismissed by it. See
  [below](#asking-for-a-line-and-choosing-from-a-list).
- **Except `<Esc>`, which only closes.** It is the key everyone presses to
  close a box, and passing it on made normal mode's `<Esc>` leave normal mode as
  well, so the next letter — meant as a command — was typed into the pane, an
  agent's `[y/N]` included. While a reading view is up a plain `<Esc>` (no
  chord or count half-typed) closes it and is spent there:
  `InputRouter::set_dismissable` tells the router before it reads, and the
  router answers `Dispatch::Dismissed`. The footers say so:
  `<Esc> closes · other keys close it and act`.
- **No panel is cached.** Each is laid out from live state every frame — the
  keymap and the mode, the ring, the roster — so a log does not stop at the
  event it was opened on and a panel does not go on describing the mode you
  left.
- **A terminal too small for a box gets no box**, which is `help`'s answer for
  `help`'s reason: the panel must never cover the status row, and a view drawn
  over the one line that says where you are is worse than no view.

**`<C-Space> T` is still a promise, and this is exactly what is missing.** The
transcript of a run is `conversation.jsonl` in that run's directory on the
*daemon's* host — written by `artm-agent` as the conversation grows, per
[ADR-0040](../../SPEC.md#adr-0040--a-run-is-recoverable-and-the-transcript-is-what-makes-it-so)
— and **no protocol message carries a line of it**. `artm-proto` has no
transcript request and no transcript event; `RunEvent` carries state
transitions, durations and metrics, and `AgentSummary` carries what a listing
needs. So a transcript view would have to either read a path the client may not
share a filesystem with (artm is routinely attached over ssh, which is the case
the whole daemon exists for) or invent a wire format here, where the client
cannot specify one. What is needed is one request and one reply — a
`ClientMsg` naming a run and a line range, and a `DaemonMsg` carrying those
lines with the run's id and the range actually served, so a view can page
through a conversation it does not hold — plus the daemon side that reads the
file under the same ownership rules `artmd` applies to a run's directory. Until
that exists `<C-Space> T` says so in a toast ("an agent's recorded turn
cannot be shown here yet"), which is the honest answer, and the alternative — an empty box titled "transcript" — would
be a view that looks built.

## CLI surface

These verbs are already referred to by doc comments and tests elsewhere in the
workspace, so they are specified rather than optional:

| Command | Does |
|---|---|
| `artm` | No verb at all: attach, starting a daemon and creating a session if there is none |
| `artm attach [target]` | Attach to a session; with no target, the most recently *active* one |
| `artm ls` | List sessions, windows, panes and run states. Works without a tty |
| `artm trust [--allow-exec] <path>` | Approve a project config; `--allow-exec` is a separate grant |
| `artm config dump [--origin]` | Print the merged configuration; `--origin` names the file and line behind every value |
| `artm dash` | Monitoring view: run states only, no cell content |
| `artm agent ls` | Every agent this daemon knows of, in every session |
| `artm agent spawn <harness-or-preset> [--branch] [--label] [--task] [--opt name=value]...` | Start a configured harness, or a preset of one, in a pane of its own, in the background; `--task` hands it what it is for through its `task_args`, and each `--opt` sets one of its options for this run, over the preset's values and the defaults |
| `artm agent restart <run>` (alias `resume`) | `R` from the command line: restart in place, or carry a run the daemon lost on in a new pane |
| `artm agent report <state> [--note] [--derived] [--source] [--seq] [--harness] [--pid]` | What a harness says about itself, run **from inside its own pane** |
| `artm agent waiting\|working\|done` | The three of those a harness actually needs |
| `artm agent release [--source]` | This reporter is no longer speaking for the agent, which is not a state |

> `artm harness lint` and `artm mcp-shim` were in this table and are gone. The
> first replayed a transcript through a classifier's rules, and the classifier
> was deleted by
> [ADR-0030](../../SPEC.md#adr-0030--artm-is-the-harness-not-a-driver-of-harnesses);
> the second relayed MCP for a broker
> [ADR-0031](../../SPEC.md#adr-0031--drop-mcp-brokering) removed. Both were
> flagged here as this crate's pass to clean up, and this is it.

Requirements:

- Every command that can run without a terminal **must**, so artm is scriptable.
- **`artm agent report` needs nothing but `$ARTM_AGENT`.** No terminal, no
  attachment, no session name: it is run by a harness inside its own pane, and
  the token the daemon exported there names the pane it is about. Outside an
  artm pane it exits with a sentence saying so, which is what makes a shim safe
  to leave configured on a machine that is not running artm.
- A report that was **inferred** passes `--derived` and arrives as
  `Confidence::Medium`. artm draws a maybe differently from a certainty, so a
  shim that guesses stays distinguishable from a harness that knows.
- A report is answered with **the agent as the daemon recorded it**, so a
  harness can tell "heard" from "the socket ate it", and learns the run id artm
  gave it.
- **Every report carries a sequence number, whether or not the reporter asked
  for one.** The default is milliseconds since the epoch, because a shim invoked
  twice is two processes and a clock is the one counter they both read the same
  way; `--seq` is for a reporter that keeps its own, and it requires `--source`,
  because a reporter minting its own numbers must name the window it mints into.
  Replay protection that a shim has to opt into would be missing from exactly
  the shims that were written without having heard of it.
- **`--pid` is never filled in from `getpid`.** Whatever runs `artm agent
  report` is a child of the agent, so a self-reported pid would make every
  report contradict its own pane.
- **A report that asked for a rule the daemon cannot apply fails with a
  sentence naming the bit.** A plain report falls back to `ReportAgentState`
  against a daemon without `REPORT_RULES` and keeps working; one carrying a
  `--source`, a `--seq`, a claimed identity or a release does not, because
  sending the unchecked message would be artm agreeing to a defence it then does
  not apply. See
  [ADR-0045](../artm-proto/SPEC.md#adr-0045--three-rules-a-state-report-must-obey-and-a-way-to-stop).
- **`artm agent release` says nothing about the agent**, which is the point: it
  is distinct from falling silent, which is what a crashed shim also looks like,
  and from any state, which would make a reporter's departure indistinguishable
  from its judgement.
- `artm ls` and `artm dash` subscribe to the monitoring topics and request **no
  terminal content**, which is what makes them cheap.
- **`artm ls` names the daemon's build**: `artmd 0.1.3+<id>, started 12d ago`
  on stderr, followed by the attach screen's warning when it is
  [another build](#build-identity-a-daemon-from-another-build-is-said). Stderr,
  so the table on stdout stays what a script reads; `--json` carries it as
  `daemon_version` beside `sessions`.
- A refused handshake must print the actionable message the protocol produced,
  not a raw code.
- Errors name the file, the rule or the session that caused them.
- **Plain output is a terminal boundary.** Every daemon-supplied string — a
  session name, an agent's label and harness, a branch, a path, a refusal's
  text, a provider's fields — goes through `paint::sanitize` before it is
  printed, which drops every C0 and C1 control (tab and newline included) and
  the bidi overrides. An agent chooses its own label, and printed raw it could
  carry OSC 52 to the user's clipboard or forge a column. `--json` is not
  filtered: the document carries the value as it is, and serde escapes C0.
- **`artm wait` with no `--timeout-ms` has no client deadline on its reply.**
  The daemon waits as long as the run takes, so the client must too; the flat
  ten-second ceiling used to fail it with exit 1 about a run still working.
  With `--timeout-ms` the client waits that long plus the round trip. The
  handshake before either is bounded as every verb's is.

## Open decisions

- Logging goes through `tracing-subscriber`, but a client in raw mode must not
  write log lines onto the composed screen: logs go to a file or to stderr
  *before* raw mode is entered, never to the alternate screen.
