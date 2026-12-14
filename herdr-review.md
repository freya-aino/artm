# herdr, read as source — a review for artm

**What this is.** A review of [herdr](https://github.com/herdrdev/herdr) 0.9.5
(Apache-2.0), read as code rather than as documentation, for ideas artm should
take, adapt or refuse. Five reviewers read one slice each of a read-only clone:
the client's visual language, agent-state detection, the daemon and protocol,
the terminal core, and the configuration and engineering practice. Every claim
below carries the `path:line` it came from so it can be checked rather than
believed. Nothing was built or run.

**Date:** 2026-12-14, against commit `master` as fetched that day. herdr is
under active development and its docs site was at 0.9.5 while the README's demo
was 0.4.0; treat every line reference as a reading with a date, the way
`AGENT.md` asks of this tree's own measurements.

---

## 1. What herdr is, in artm's vocabulary

| | herdr | artm |
|---|---|---|
| shape | daemon + thin clients over a Unix socket | daemon + clients that hold a composed screen |
| hierarchy | Session (a *named daemon*) → Workspace → Tab → Pane | Daemon → Session → Window → Pane |
| the agent | a CLI herdr does **not** own; herdr owns its terminal | a process artm starts and whose provider it calls itself |
| terminal core | `libghostty-vt`, 356k lines of **Zig** behind bindgen | `artm-grid`, pure Rust, one `unsafe` block in the workspace |
| language total | ~293k lines Rust + ~356k Zig vendored | ~16 crates of Rust |
| extension | plugins: manifest + spawned argv, no sandbox | none |
| remote | `ssh host herdr remote-client-bridge`, same protocol | none |
| persistence | JSON snapshot + restore, panes relaunched | none |
| platforms | Linux, macOS, Windows | Linux |

**The one-sentence difference.** artm *is* the harness, so its state is
structured by construction. herdr observes harnesses it does not own, so it
built a ladder of evidence. Everything interesting in this review follows from
that one fact, in both directions.

---

## 2. The correction this review forces on artm's own specs

Three findings land on ADRs written in this tree on 2026-12-14, **before** the
code was read. They are artm's errors, not herdr's.

1. **artm's state table has three identical glyphs.**
   [ADR-0043](SPEC.md#adr-0043--a-sidebar-row-is-a-dot-a-name-and-where-the-work-is)
   assigns `●` to `AwaitingInput`, `Working` and `Stalled`, separated by colour,
   under a heading that says colour must never be the only carrier. herdr ships
   exactly that mistake as its **default**: `status_indicators = "dots"` maps
   working, blocked *and* done to `●` (`src/client/shell.rs:184-196`),
   distinguished by yellow/red/teal, while the correct `symbols` set
   (`× ◐ ✓ ○ ·`) is opt-in. Their own settings UI shows the two side by side as
   `"color dots  ● ● ● ○ ·"` versus `"distinct symbols  × ◐ ✓ ○ ·"`
   (`src/client/shell/settings_overlay.rs:167`) — they know the first row is
   three identical glyphs. **artm ships one vocabulary, and every state is a
   different glyph.**
2. **ADR-0042 says focus is "two colours and nothing else … not a doubled
   line".** Same error. herdr's border focus is colour-only
   (`src/ui/panes.rs:589-604`) — and herdr does better one file over: its pane
   scrollbar changes *glyph* on focus, `▐` against `▕`
   (`src/ui/scrollbar.rs:171-175`). Focus is glyph weight **and** colour.
3. **"Unseen `Finished` draws in the accent" is the weaker design.** herdr folds
   seen-ness into the status itself: `pane_attention_priority` ranks
   `Blocked=4, (Idle,¬seen)=3, Working=2, (Idle,seen)=1, Unknown=0`
   (`src/workspace/aggregate.rs:50-58`). One ordered status rather than a dot
   plus a modifier — it gives a total order to sort by, gives a collapsed parent
   row something to aggregate, and costs one glyph slot instead of two.
   Clearing is behavioural and worth copying exactly: focus clears it, and the
   whole tab's panes clear together (`src/workspace.rs:451-459`).

---

## 3. Take — ranked by what it fixes

### 3.1 Commit-on-send, which deletes artm's resync path

`src/server/headless/render.rs:963-987`. herdr computes a client's delta but does
**not** advance that client's baseline until the frame is in the socket queue;
on a full queue the only action is `defer_full_render()`, baseline untouched. A
slow client is therefore **coalesced, never resynced** — it misses intermediate
frames and every frame it receives is a correct delta from the last one it got.
artm drops and resyncs, which sends a full grid to the one client already too
slow to keep up. The refactor is small: split "compute delta" from "adopt delta
as the baseline".

**Implemented** — *"Coalesce a slow client instead of resyncing it"*. Two
structures carry three semantics, because artm has no graphics channel and so
its reliable lane is also its ordered lane. The baseline commits **at the
transport**, in queue order, so a frame the socket refused leaves it where it
was. One departure from herdr, and it is the interesting one: pending ops are
**merged** rather than re-diffed against a per-client grid — sound because
`Grid::apply` is a fold — bounded at 256 KiB, past which the pane owes a
**repaint**: every row of the viewport as a delta from that client's own
baseline, which is still a delta on the render slot rather than a resync.
Unbounded concatenation would have been a memory leak with a correctness
argument attached.

Its writer queue is four lanes with different semantics
(`src/server/client_transport.rs:299-320`): reliable control that is never
dropped and whose overflow **disconnects the client rather than blocking the
daemon**; a single latest-wins state slot that records how many controls
preceded it so it cannot overtake its own preconditions; a **capacity-one**
render slot ("so slow clients cannot build lag"); and an ordered lane for
graphics that demotes a pending render to keep order. Their 64 MB control budget
is too generous — pick single-digit MB.

**Implemented** — *Coalesce a slow client instead of resyncing it*. `artmd` now
keeps a per-client baseline per pane in `frames.rs` and advances it only when a
frame has been accepted into a lane, so a client that could not be handed one is
coalesced into rather than resynced; the log line *"a client is behind;
resyncing with snapshots instead of queueing deltas"* is gone. Two differences
from herdr. artm merges **ops** rather than re-diffing against a per-client
grid, which is sound because `Grid::apply` is a fold — and is therefore bounded
at 256 KiB, past which the pane owes a *repaint*, every row of the viewport as a
delta from that client's own baseline, so a client's lag costs a screen and not
a stream. And artm needed two lanes rather than four: the reliable lane **is**
the ordered lane, because there is no graphics channel, and a pending frame is
demoted into it rather than overtaken. The reliable budget is **2 MiB**,
disconnecting on overflow, for the reason the review gives. `artm-proto`'s rule
was not deleted but **scoped**: drop-and-resync is what a `FrameWriter` — a byte
queue with no state behind it — can do, and was never the daemon's policy; both
SPECs now say so in those words.

### 3.2 Three rules for `artm agent report`

artm already distinguishes observed from `--derived`. herdr's reporting path has
three things artm's does not, each ~10 lines:

- **Per-source monotonic sequence numbers** (`src/terminal/state.rs:1897`,
  `:2111`). A shim invoked twice can replay or reorder; a late report is
  dropped. artm has the same exposure today.
- **Identity from the process table outranks identity from the report**
  (`known_agent_label_conflicts_with_detected_agent`, `src/terminal/state.rs:1853`).
  A hook naming a different agent than the process table shows is **rejected**.
  artm launches the process, so its identity is strictly better than any shim's;
  it should refuse a contradicting report rather than believe it.
- **Trust tiers on the reporter.** Three of them: full-lifecycle, trusted over
  the screen (`src/detect/mod.rs:335-347`); session-identity-only, which **may
  name the session and never the state** and is refused outright if it tries
  (`src/detect/mod.rs:349-359`, `state.rs:866-868`); and reserved-native, whose
  state reports are downgraded to session reports (`src/app/actions.rs:1521-1527`).
  `--derived` cannot express "this shim may say which session but not what
  state".

And one shape: an **explicit release** — OSC `state=clear`,
`pane.release_agent` — distinct from falling silent (`src/pane/osc.rs:615-621`).

**Implemented**, all four, by *Check a state report before believing it* —
`ClientMsg::CheckedAgentReport` on `Features::REPORT_RULES` (bit 24), `PROTO_MINOR`
11, `asserts = "state" | "identity"` on `[[harness]]`, and `artm agent release`.
Two tiers rather than three, and the sequence number is the reporter's: see
[ADR-0045](crates/artm-proto/SPEC.md#adr-0045--three-rules-a-state-report-must-obey-and-a-way-to-stop).

### 3.3 Time, which artm has not thought about

The sharpest finding in the review. **artm can be certain its model called
`ask_user` and still tell the user about a state that ended 400 ms ago.**
Structured truth removes guessing *what*; it does nothing about *when*. herdr has
two independent anti-flap mechanisms and both generalise:

- **Damp the transition whose evidence is an absence.**
  `should_hold_working_to_idle` (`src/pane/agent_detection.rs:38-75`) fires on
  exactly one transition — working → plain idle, not backed by a visible signal,
  no agent change, no process exit — and holds the publish until 3 further
  observations agree or 700 ms pass. **`→ Blocked` is never damped**, because a
  human is waiting. The asymmetry is the part to copy: never damp "needs you",
  always damp "probably done".
- **Re-validate at delivery, do not replay.**
  `src/client/shell/notification_policy.rs:318-369` recomputes from live state
  when a parked notification comes due and **drops it silently** if the pane is
  no longer in that state, with `AwaitingSnapshot` as a third outcome distinct
  from valid/stale and a bounded retry. One pending item **per pane**, newest
  evicting older (`:112-127`); cancelled on pane death and on focus.

artm has no notifications and should keep it that way, but the status row is the
same question in different clothes: **recompute from live state on each render,
never from a queued event.**

**Implemented** — *Lead a row with its state, and hold the state that is only
silence*. Both rules, in the client. `Roster::should_hold` fires on exactly one
transition — `Working → Idle` reported as `Reason::Quiescence`, artm's "the
spinner stopped" — and holds it until **2** further reports agree or **400 ms**
pass; two rather than herdr's three because artm's evidence is a report a
harness chose to send rather than another look at a screen, and a run that has
genuinely gone idle may never send a third. 400 ms is taken from this section's
own opening sentence: a window equal to the complaint is the largest one that
cannot be the complaint. `→ AwaitingInput` is never held, asserted on its own
and not as a consequence. The second rule needed no repair and now has a test
that says so: the status row was already a function of the roster, and the
damping queue is per-run with the newest replacing the older, so a stale
"probably done" is dropped rather than landing after the question that overtook
it.

### 3.4 Pane ids that stay valid — artm's gap 4

`src/workspace.rs:1145-1152`, `:150-172`. Public pane and tab numbers are
**never reused**: unregistering drops the mapping, the counter only climbs, and
restore bumps the global counter past the highest restored id with a CAS loop.
So `w3:p7` means one thing forever. artm's `PaneId` is unique only within its
session ([gap 4](README.md#what-is-missing)); this is the pattern that makes an
id safe to hand to an agent, and it is ~30 lines.

**Implemented** — *Mint a pane id that means one thing forever*. One allocator
in `Registry`, nothing ever returned to it, and the counter persisted in
`state.json` so a restored run record's pane id cannot be minted again; artm's
equivalent of the CAS loop is a never-backwards `max`, because one thread owns
the registry. No wire change: the representation was already fine, only the
minting was not. The access check stayed where it was — `artmd` still resolves
a pane through the client's attachment, because a unique id is not permission.

### 3.5 Two protocol tests worth more than their length

- **Assert each enum variant's integer tag by name**
  (`src/protocol/wire.rs:1957-2010`): `TerminalHello == 0`, `Input == 1`,
  `ClientShellHello == 11`.

  **Correction, on reading artm's own tests: artm already has this, and a
  stronger form of it.** `pin_tags` in `crates/artm-proto/tests/golden.rs:79`
  asserts the tag of every variant of `ClientMsg`, `DaemonMsg`, `LayoutOp`,
  `ScrollTarget` and `HelloError` by position, with the failure message naming
  the variant and telling the reader to append instead — and each list is
  **backed by an exhaustive match**, so adding a variant is a *compile error in
  the test file* rather than a test that keeps passing while covering less than
  it claims. herdr's version is a flat list of assertions and has no such guard.
  Nothing to implement; the finding stands as a check that was already made.
- **Reject trailing bytes** (`src/protocol/wire.rs:1698-1710`): assert the
  decoder consumed exactly the claimed frame length. Postcard will happily stop
  early, so a corrupted prefix or two concatenated payloads decodes quietly.

  **Implemented** — *"Refuse a frame the decoder did not finish reading"*.
  `PostcardCodec::decode` now takes the value and checks the remainder, because
  the length prefix has already said how long the message is: bytes left over
  mean the frame and the value disagree. The case that motivated it is not
  corruption but a peer encoding a **newer, longer** form of a message whose
  prefix this build still recognises — ignoring the tail decodes a truncated
  value and calls it a success.

Their own golden comment is the right rule and artm should adopt the wording:
*"A mismatch requires a new named codec; do not update a v1 digest to bless a
wire change"* (`wire.rs:1863-1866`).

### 3.6 Scrollback bounded in bytes, not rows

`src/config/model.rs:1054-1056` — `scrollback_limit_bytes`, default 10 MB, with
`#[serde(alias = "scrollback_lines")]`: they **migrated from a line count to a
byte budget** and kept the old key working. artm bounds by rows, and with a
grapheme-interning arena a row's cost varies by more than an order of magnitude,
so a row cap does not bound memory. Keep a row cap alongside, as Ghostty does
(`PageList.zig:618-623`).

**Implemented** — *"Charge scrollback for the arena it fills"*. `Limits` already
carried a `max_bytes` field and `artmd` already passed `ui.scrollback_bytes_max`
through, and neither bounded anything: `ScrollRow::bytes` counted the run array
alone, so a row of distinct interned clusters was charged under half of what it
cost, and eviction only ever dropped a *whole chunk* while more than one chunk
existed — so a budget was unenforced below 512 rows and overshot by an unbounded
amount above. A row is now charged for its own overhead, its runs, and 32 bytes
per interned run for the arena entry the row is the only referrer to; eviction
drops whole chunks while a whole chunk is surplus and then single rows from the
oldest end, keeping one row always, and counts every one of them in
`Snapshot::dropped`. The default is 10 MiB per pane, herdr's own figure, against
`artm-grid`'s own argument that 32 MiB per pane is untenable with eight agents.
Kept approximate on purpose: the arena is never compacted, so a cluster outlives
the row that was charged for it, and over-charging is the only direction that
keeps the process near its budget.

### 3.7 Search must honour the snapshot discipline — their counter-example

`src/pane/terminal.rs:501-510` reads **all** rows (`screen_text_rows()` =
`(0, usize::MAX)`), allocates three vectors per cell, flattens to
`LogicalTextLine { text: String }`, and regex-scans every line — **per search
keystroke**, at a 10 MB default scrollback. The `limit` parameter caps the
returned window, not the scan. They bound a streaming search API from the engine
(`ghostty_search*`, 17 references in `bindings.rs`, **zero** in `lib.rs`) and
ignored it.

artm's 1024-row snapshot cap exists so an attach never costs the history. Search
must obey the same cap: walk windows, return `(row, col)` pairs with a
continuation token, never materialise a string for history you are not
examining. Take their *scroll vocabulary* though — `TerminalScrollbar { total,
offset, len }` plus `total_rows()` / `scrollback_rows()`
(`crates/ghostty-vt/src/lib.rs:348-353`, `:1251`) is the minimal state a client
needs to ask for the right window.

### 3.8 Process handling, all of it translatable to safe `rustix`

Sixteen production `unsafe` blocks in their `src/pty/` **all have safe `rustix`
counterparts**; adapting the design costs artm no unsafe.

- **Reap with a pidfd, not SIGCHLD** (`src/pty/backend/linux.rs:18`). There is no
  SIGCHLD handler anywhere in herdr. The test name is the argument:
  `closed_pane_children_are_reaped_when_blocking_pool_is_busy` (`:65`) — with a
  saturated blocking pool a `spawn_blocking(child.wait())` never runs and the
  pane never reports death. `rustix::process::pidfd_open` is safe and
  `linux_raw`-native.
- **The SIGHUP escalation ladder** (`src/pane.rs:1817`, from `Drop`): HUP → TERM
  → KILL with a 250 ms grace each, polled at 20 ms, short-circuited by an
  `AtomicBool` the pidfd watcher sets. Liveness is `kill(pid, 0)` **treating
  `EPERM` as alive**. The pid set comes from a `/proc` scan for the session id
  (`src/platform/linux.rs:801`), which catches orphaned grandchildren that
  re-parented to init and left the pgid — `killpg` misses those. artm should try
  the pgid first and fall back to the scan.
- **`close_range(3, u32::MAX, CLOSE_RANGE_CLOEXEC)`** instead of their
  `read_dir("/dev/fd")` inside `pre_exec` (`vendor/portable-pty/src/unix.rs:152`),
  which allocates in a context that must be async-signal-safe. Their `pre_exec`
  *sequence* is otherwise the right one to copy (`:232-285`): reset six signal
  dispositions to `SIG_DFL`, empty the signal mask, `setsid`, `TIOCSCTTY`.
- **Latest-wins resize coalescing** (`src/pty/actor/unix.rs:202`): the pending
  resize is a `Mutex` slot, not a queue, so a drag storm collapses.
- **Ignore SIGHUP before the runtime starts** (`src/platform/unix_common.rs:354-398`):
  the tokio signal stream is not polled until the runtime is up, so a SIGHUP
  during startup kills the daemon at its default disposition. Install SIGWINCH
  with `SA_RESTART` for the same class of reason (`src/platform/mod.rs:443`).
- **Identify attaching clients with `SO_PEERCRED`** (`src/platform/linux.rs:714`)
  rather than trusting the handshake; `rustix::net::sockopt::get_socket_peercred`
  is safe.

**Taken, in `Adopt the ladder herdr paid for, and name the signal it cannot
buy`.** The ladder now has all three rungs with a grace each, advanced from
`artmd`'s frame tick — which had no caller before, so every pane close was a
`SIGHUP` and nothing else — and all three of the details above: the pane's own
pgid first with the `/proc` scan as the fallback **only after a rung has
failed**, rather than herdr's walk on every close; `EPERM` counted as alive;
and a reaped child never probed, which is also what makes the probe safe
against a recycled pid. Latest-wins resize coalescing is a slot per session
applied on the tick; the reattach nudge is armed on attach and restored from
the tick, because the pause herdr sleeps for cannot sit on the one thread that
drains every pane. All of it is safe `rustix` and ordinary file I/O: the
project's `unsafe` count did not move.

**Refused, and recorded rather than done.** `close_range` in `pre_exec` was
already unnecessary — artm's one `unsafe` block walks no directory and
allocates nothing, so there was nothing to replace. **Ignoring `SIGHUP` before
the runtime starts is the one item declined.** The window is real and confirmed
in this tree, and it is now a named gap in
[artmd's README](crates/artmd/README.md#named-gaps) with its price: a second
`unsafe` block in a second file in a second crate, or a dependency that hides
one, against `scripts/check-unsafe.sh`'s enforced count of one each. Resetting
a child's inherited signal dispositions is declined for the same reason and
recorded beside it. Spending that budget is a decision for the maintainer, not
for a pass that was asked for a ladder.

### 3.9 Configuration: the asymmetry

`src/config/io.rs:131-181` versus `:245-386`. At **startup** a parse failure
discards the whole config and uses defaults. On **live reload** a parse failure
keeps the running config, and a bad *section* reverts only that section — a typo
in `[ui]` cannot cost you your keybindings. Correct and non-obvious: a running
multiplexer must never lose a working config to a half-saved file, and a fresh
start has no good config to keep.

Paired with the diagnostic shape, which artm's status row should copy verbatim:
one line naming **the file, the consequence, and the next command** —
`"config.toml invalid; using defaults; herdr config check"`
(`src/config/io.rs:202-243`). Unknown keys are reported with a dotted path via
`serde_ignored` and never fatal (`:528-540`).

Reject the parts around it: a hand-maintained allowlist of their own config
sections (`io.rs:7-20`), substring-matching their own diagnostics to categorise
them (`src/config.rs:58-64`), and no `schema_version` at all — artm's is the
better trade.

### 3.10 Engineering practice

- **Deterministic architecture tests instead of wall-clock limits.**
  `AGENTS.md:59-61` states it — *"Prefer deterministic operation or architecture
  tests to wall-clock CI limits. Performance benchmarks are supporting evidence,
  not substitutes for behavioral coverage"* — and
  `scripts/test_ui_hot_path_architecture.py` enforces it as its own gate. The
  companion rule is to name the **frequency × cardinality** of any work reachable
  from the render path (`AGENTS.md:38-64`). This is the most portable idea in
  their practice and artm can enforce it in `scripts/`.
- **Reaping discipline, which is additive to artm's caps.** They spawn real
  servers in real PTYs across 22.5k lines of tests and have **no memory cap, no
  container and no per-test timeout** — their isolation is `nextest`'s
  process-per-test plus a once-installed panic hook, `atexit`, ctrl-c handler,
  a 1 s watchdog thread, and `.herdr-test-owner-pid` marker files so the watchdog
  can tell a live owner from a dead one (`tests/support/mod.rs:565-587`,
  `:614-637`). **That protects against orphans; artm's cgroup cap protects
  against runaway memory.** Each covers the other's blind spot — take both.
- **They do not snapshot-test the TUI**, and that is deliberate: no `insta`, no
  golden frames. Rendering correctness is held by a purity rule — *"render is
  pure: `compute_view()` mutates, `render(&AppState)` only draws"*
  (`AGENTS.md:31`) — and the state machine is tested over the real protocol.
  artm should resist golden-frame tests for the same reason.
- **`AGENTS.md` is scoped by audience** (`:7-24`): four tiers, each requiring the
  reader to *verify* which tier applies before following it, defaulting to the
  most restricted when a check cannot be made. Instructions addressed to everyone
  are instructions the wrong reader follows.
- **Destructive-config etiquette** (`src/cli.rs:333-408`): validate, dry-check
  the *result*, write a timestamped backup, print the exact undo command, print
  the follow-up command.
- **Never touch the changelog in feature work** (`AGENTS.md:229`), so long-lived
  branches cannot conflict over one shared file. Free, and it removes a class of
  rebase pain.

### 3.11 The visual language

- **Borders by connectivity map** (`src/ui/panes.rs:554-803`): mark each border
  cell with which directions the line continues in, then map four booleans to a
  glyph. That is how `┬ ┴ ┼` come out right where three panes meet, with no
  special cases, and it is where a heavy/light focus table plugs in. artm's
  [artm-term SPEC](crates/artm-term/SPEC.md) requires joined corners; this is
  the mechanism.
- **Title in the top edge, three rules** (`src/ui/panes.rs:24-31`): pad as
  `" {} "` so the rule never touches the text, budget `width - 4`, and drop the
  title entirely below 5 columns.
- **`pane_outer_borders`** (`:245-258`): strip the edges of panes on the bounding
  box, so "outline the splits, not the screen" is one flag rather than a pane kind.
- **Ask the terminal whether it is light or dark** (`src/terminal_theme.rs:8-78`):
  `CSI ? 2031 h` to subscribe, `CSI ? 996 n` to query, `CSI ? 997;1n|2n` in reply,
  with a luminance fallback computed from the OSC 11 background. The difference
  between "we chose a dark palette" and "we asked".

  **Implemented** — *"Ask the terminal what colour it is, and say so when it
  will not"*. `crates/artm-term/src/appearance.rs`, with the replies decoded by
  `InputDecoder` rather than by a private reader of one sequence — which is what
  made the decoder finally grow an `OSC` state, having previously decoded one as
  `Alt+]` followed by its own text as keystrokes. Three departures. A terminal
  that answers nothing is **`Unknown`**, not `Dark`, and `Appearance::default()`
  is `Unknown` too, so a struct literal cannot reintroduce the guess; the review
  calls the three copies of the luminance arithmetic a drift risk, so artm has
  exactly one, and the threshold is **derived** rather than picked — the
  crossover where black text and white text are equally readable, `√0.0525 −
  0.05`, out of WCAG's own contrast formula, which is the question a caller is
  actually asking rather than the midpoint of a scale. Both queries go out
  together rather than the colour query waiting on a timeout, so
  `AppearanceProbe` holds the precedence: a report beats an inference in either
  order of arrival, and a later report replaces an earlier one. The `2031`
  subscription is one entry on the terminal's mode stack and it is given back,
  first in `TtyGuard`'s leave sequences, because it is the one mode there that
  makes the terminal keep *sending*. **artm has no palette** (§4.12 names
  herdr's hue-named slots as the reason not to copy theirs either), so nothing
  is wired into the drawing; the capability stops at `InputRouter::appearance()`
  and [artm-term's SPEC](crates/artm-term/SPEC.md#what-the-first-caller-needs)
  states what the first caller will need — including the item easiest to miss,
  that a palette must repaint on a *second* report rather than read the
  appearance once at attach.

  **And now it has a consumer** — *"Draw the row's colour, and ask the terminal
  which one"*. `crate::status::RowStatus::colour` takes an `Appearance` and the
  sidebar draws it, which also forced the style channel the colour had nowhere
  to travel through: a row is `crate::paint::StyledLine`s rather than a
  `String`, written into cells by `Compositor::patch`, so the per-pane terminal
  emulator is gone and sanitising applies to a span's text without taking
  artm's own styling with it. The palette is **two columns, not one**, which is
  the capability earning itself: bright yellow (11) is the attention colour on
  dark and unreadable on white, and dim grey (8) vanishes on both, so the quiet
  states take the terminal's own foreground and `Unknown` takes the light
  column — the one whose unbrightened hues read against either background —
  rather than guessing dark. The item this review called easiest to miss is
  asserted: `a_second_appearance_report_repaints_every_coloured_cell` switches
  the terminal to light hours in and requires `Compositor::invalidate`, because
  the glyphs are identical and a diff would otherwise send nothing.
- **A sidebar row is a token list** whose empty tokens vanish, with separators a
  function of the *pair* (`src/ui/sidebar/tokens.rs:180-188`), and a width policy
  of **rightmost yields first, every survivor keeps one column**
  (`src/ui/sidebar.rs:106-275`). For artm that reads: dot, name, branch — branch
  truncates first, the name never vanishes. Take the policy; the implementation
  is licence-visible (§6).

  **Implemented** — *Lead a row with its state, and hold the state that is only
  silence*. The policy, written from the sentence above and not from their code:
  `crate::tree::Line` splits a row into a trunk that yields first, a mark that
  never yields, a name that yields last and never vanishes, and tail tokens that
  yield from the right. The order is the change count, the shells, the branch,
  the harness, the folder, applied per line because that is where width is
  spent. A survivor is drawn whole and right-aligned rather than squeezed — a
  `±` with its number cut off is a marker claiming something it no longer says.
  The two additions artm needed are that the **trunk yields before the glyph**
  (indentation is recoverable from the rows above; a state is not) and that the
  **confidence qualifier never yields at all**. The same commit took the
  collapsed-parent rule (`RowStatus::worst`, over artm's existing claim order),
  the unbroken nesting trunk, the two-line row, the seen-ness fold from §2.3,
  and the monotonic-minimum timer below.
- **A collapsed parent borrows the worst status of its children**
  (`src/client/shell/sidebar.rs:633-661`). A collapsed project hiding a blocked
  agent is the failure mode; max-by-priority is the fix. artm already has the
  claim order to reuse.
- **Nesting glyphs with an unbroken trunk** (`src/client/shell/sidebar.rs:705-735`):
  the first line of a child row carries `└─`/`├─`, continuation lines carry a bare
  `│`. The continuation detail is the one people get wrong.
- **Wake filtering by visibility** (`src/render_signal.rs`): a repaint request
  from a hidden pane coalesces — 50 hidden panes wake the loop once, asserted by
  their own test. For a harness where most agents are off-screen, this is the
  right shape, and the `generic` / `pty_sources` / `title_sources` split tells the
  compositor *what* changed.
- **Monotonic-minimum timer** (`src/client/timer.rs:12-19`): a deadline is the
  minimum of the current and the requested, and incoming events do **not** postpone
  it — `incoming_events_do_not_postpone_timer_deadline`. The fix for "the UI stops
  updating while input keeps arriving", which an agent streaming output is exactly.

  **Implemented** — *Lead a row with its state, and hold the state that is only
  silence*. `crate::attach::Timer`, carrying the damping deadline from §3.3,
  with their test name kept verbatim because it is the argument. The hazard is
  not hypothetical here: the damping holds a *quiet* transition, and the thing
  most likely to keep the loop busy while it is held is another run making
  noise.
- **Do not clear the screen on resize** (`src/protocol/render_ansi.rs:95`), split
  `encode` from `commit` so a failed write does not corrupt the diff baseline
  (`:72`, `:133-138`), and hide the cursor *before* writing any cell.
- **`src/render_prof.rs`**: 135 lines, no dependencies beyond `tracing`,
  `HERDR_RENDER_PROF=1`, and the four numbers that actually tell you whether a
  compositor diff works — scanned cells, changed cells, changed **runs**, bytes
  emitted. `timer()` returns `Option` so an instrumented call site is two lines
  and costs one atomic load when off.

  **Implemented** — *"Ask the terminal what colour it is, and say so when it
  will not"*. `crates/artm-term/src/render_prof.rs`, `ARTM_RENDER_PROF`, the
  same four numbers and the same `Option`-returning timer, because all of that
  was right. What this tree added is three requirements of its own. It reports
  through `tracing` and **never to `stdout`** — a rule rather than a preference
  in a crate that owns a terminal fd, and a source-level test fails the build if
  a write to either stream comes back. The metric names are pinned by a test,
  because a run profiled today is compared with one profiled next month by
  grepping for exactly those strings. And the figures are assertable rather than
  only loggable: `Compositor::encode_with_stats` hands back the three the diff
  owns and `AnsiBackend::last_frame_bytes` the one the backend owns, whether or
  not the profiler is on, since a number that can only be read out of a log is a
  number nobody can check. The counts are gathered unconditionally — none needs
  a per-cell counter, so a branch in the diff's inner loop would cost more than
  it saved and would put a conditional in the hot path being measured.
- **Selections store absolute screen-buffer rows, not viewport rows**
  (`src/selection.rs:12-13`, `:33-44`) — *"That keeps selection stable while the
  pane scrolls."* artm's copy mode reached the same four lines of arithmetic
  independently on 2026-12-13, which is a good sign the design is forced. Take
  also their phase machine (a click is not a selection), their two clipping
  representations with a **test asserting the two agree for every cell**
  (`:403-431`), and the OSC 52 details: prefer it under SSH/WSL, suppress a
  duplicate write, and emit **BEL**-terminated because some terminals still only
  honour that (`:357-361`).

### 3.12 Input decoding, where artm's rule needs sharpening

artm forwards an unrecognised sequence to the pane **untouched** and considers
that load-bearing. herdr does the opposite — `src/raw_input.rs:1075` logs
*"dropping unsupported escape sequence"* and discards it, and routing one to a
pane is a protocol error (`src/server/pane_input.rs:355`). herdr can only do that
because it **re-encodes everything**, and it re-encodes because N children
negotiated different keyboard protocols.

**artm has the same N-children problem and has not faced it.** One outer keyboard
feeds many panes, each of which may have negotiated different kitty flags or a
different modifyOtherKeys level. A sequence forwarded verbatim was encoded for
the *outer* terminal's protocol and can be wrong for the child receiving it. So
artm's rule should be sharper than either project's: **decode what you recognise
and re-encode it per the child's negotiated modes; forward the rest verbatim.**
That keeps the property artm cares about — a protocol artm has never heard of
still works — without pretending the re-encoding question does not exist. herdr's
model for the encoding half is right even though its dependency is not:
`encoder.set_from_terminal(terminal)` refreshed after every PTY write
(`src/pane/input.rs:97`, `src/pane/terminal.rs:1533`), with exception tables for
children that negotiated nothing (`src/pane/input.rs:109`, `:150` — which *drops*
Super chords rather than typing the bare key). Budget 600–900 lines with tests.

Four more to take, each small:

- **A stateful byte framer in front of a pure decoder** (`src/raw_input.rs:199`
  and `:1008`): the framer owns all timing policy and emits complete per-event
  byte vectors; `extract_one_event(&[u8]) -> Option<(Event, usize)>` is pure,
  fuzzable and corpus-tested against real terminal captures. Its contract is
  stated at `:16`: *"This applies no timing policy of its own: the reader decided
  where each event ends."*
- **A two-tier timeout for a lone `ESC`** (`src/raw_input.rs:42-54`, `:435`):
  bytes that could still be a key get a short window (10 ms), bytes already
  inside a sequence get a long one (500 ms), with a separate 50 ms CSI-introducer
  window *"without gluing legacy Alt+[ to the next key"*. Each of the five
  constants is pinned to a bug. artm needs this the moment it decodes at all.
- **Non-Latin Ctrl chords resolve to the base-layout key**
  (`src/input/parse.rs:52-77`): Ctrl+с on a Russian layout becomes Ctrl+C, but
  only when Ctrl is the sole modifier and the script is non-Latin, excluding
  `i`/`m` for fixterms reasons. And contradictory shifted alternates are
  normalised (`:81-87`) *"so they cannot dispatch an unshifted command"*. Both are
  bug reports somebody already filed.
- **One entry on the outer terminal's keyboard-enhancement stack, restored on
  exit** (`src/terminal_modes.rs`, restore at `src/client/state.rs:88`). This is
  what keeps a crashed multiplexer from leaving the user's shell with a broken
  keyboard, and artm claims a terminal too.

A fifth, conditional: **`src/input/lease.rs`** tracks press/release/repeat by
`(source, key identity)` to answer where a release goes when focus moved after the
press, and whether auto-repeats of a consumed press should re-run the binding.
~200 lines, needed only if artm ever requests `REPORT_EVENT_TYPES`. Without it the
failure mode is stuck modifiers and releases delivered to the wrong pane — which
users report as *"my terminal is possessed"*.

### 3.13 The lesson of the three shadow parsers

Because `libghostty-vt` does not surface everything herdr needs, herdr runs its
**own partial parsers over the raw PTY byte stream before feeding it to the
engine**, then splices the stream around them by byte offset
(`src/pane/terminal.rs:1588-1600`): an OSC 10/11/12 tracker
(`src/pane/osc.rs:41`) that must then **delete a reply the engine already
generated** (`src/pane/terminal.rs:3467`), a twelve-state DCS machine for raw-C1
XTGETTCAP the engine does not handle (`src/pane/xtgettcap.rs:7`), and the OSC 7501
agent-status tracker (`src/pane/osc.rs:505-543`).

artm owns its parser and pays none of this. The lesson is positive and applies
directly: **whatever `artm-term` does not expose today, expose it there rather
than scanning the byte stream twice.** The moment artm adds a second reader over
pty bytes it has started down this road.

### 3.14 Capabilities artm does not have, with the design to copy

- **Live PTY handoff across a version change** (`src/server/handoff.rs`): a
  token-authenticated 0600 socket named by the sender's pid, a manifest the
  successor may **refuse** on version grounds, master fds passed by `SCM_RIGHTS`
  in **batches of 64** (sized under the kernel's per-cmsg limit so pane count
  stays unbounded), and a two-phase commit — `validated` → `restored` → `ready` →
  `committed` → `owned` — where the old server keeps ownership until the new one
  confirms, with rollback at every step before commit. What does not survive is
  the emulator: at most **8 KiB** of replayed ANSI per pane
  (`handoff.rs:31`). **artm could do better than they can**, because its clients
  hold a composed screen and could re-seed a successor by resync; theirs are thin.
- **Persistence, the minimum worth building** (`src/persist/`): one JSON
  structural file (layout tree, per-pane cwd, per-pane agent resume argv),
  atomically written with manual symlink resolution up to 16 hops then
  temp-write/`sync_all`/rename/`sync_parent_directory` (`io.rs:19-67`); a version
  that **refuses a newer file** and migrates older ones in code (`io.rs:116-124`);
  and a **SHA-256 `layout_fingerprint`** binding any content file to the structure
  it belongs to, discarded silently on mismatch (`snapshot.rs:403-413`,
  `restore.rs:271-278`). That last one is the bug artm would otherwise ship the day
  it adds persistence: pane 7's scrollback replayed into pane 7 of a different
  layout. Take also the **placeholder pane**: a shell that cannot start stays in
  the layout carrying *"Could not start the saved shell: …"* (`restore.rs:443`),
  which is the difference between "my layout came back wrong" and "my layout came
  back and told me why". **Leave the scrollback file out** — herdr's own is
  experimental, off by default, and unbounded plaintext under `~/.config`; for an
  agent harness the pane content is the transcript, which artm already writes.
- **Remote, for free** (`src/remote/host.rs:6-38`): `ssh host herdr
  remote-client-bridge` pipes the remote server's local socket to stdio; locally a
  0600 socket in `$TMPDIR` bridges to the ssh child and the client connects to it
  **as if the server were local**. Same protocol byte for byte, zero crypto of
  artm's own, zero new auth decisions, one subcommand. Reject the ~6000-line
  remote-binary installer bolted to it, which exists only because their strict
  protocol version makes skew fatal.
- **One operation table** (`src/api/schema.rs:45-148`): ~100 methods declared once,
  generating the socket dispatch, the **method list advertised in the handshake**,
  the CLI's flags, and a published JSON Schema. artm maintains a CLI and an
  internal command set separately. Their cautionary note comes free: six verb
  groups bypass the projection and are hand-parsed, and that is where `--help` and
  the API drift.
- **The scriptable-harness triad** (`src/cli/agent/bindings.rs:245-272`):
  `agent wait` (block until a state), `agent prompt`, `agent explain --json`.
  Together they make herdr drivable from a shell script. The third has no artm
  equivalent and is the status-row analogue of `config dump --origin`: *why does
  it say what it says*.
- **A stable `SSH_AUTH_SOCK` across attach and detach**
  (`src/platform/ssh_agent.rs:169`): the daemon owns one stable path, every pane's
  env points at it, and it is atomically retargeted by `symlink`+`rename` to
  whichever agent socket is live; it records the published symlink's `(dev, ino)`
  and refuses to publish if the identity changed, and with no live agent it points
  at a deliberately **dangling** path so the variable fails fast instead of hanging.
- **A logind delay inhibitor** (`src/platform/linux/shutdown.rs:50-83`): take a
  `"delay"`-mode `Inhibit` fd, subscribe to `PrepareForShutdown`, hold it with
  `pending().await`, release by closing the fd. artm's daemon owns the grid and
  loses it on an unannounced shutdown. `zbus` is pure Rust.
- **Two bits in the cell artm has spare**: a `bg_color_palette`/`bg_color_rgb`
  content tag so a background-only cell needs no style-map entry
  (`page.zig:2143`, `:2206`), and **`semantic_content: u2`** carrying OSC 133
  prompt/input/output (`:2143`). The second is directly useful to a harness —
  jump-to-prompt, "copy the last command's output", feeding only output to a model
  — and artm's `g p`/`g n` currently refuse for want of exactly this.

---

## 4. Reject

Ordered by how much damage copying would do.

1. **`ghostty-vt`, categorically.** Not a fork and not Rust: 12.2k lines of
   bindgen FFI (`crates/ghostty-vt/src/bindings.rs`, 229 `extern "C"` functions)
   over **356,226 lines of vendored Zig** (`vendor/libghostty-vt/`), requiring a
   pinned **Zig 0.16.0** toolchain in the build (`build.rs:104`). The workspace
   carries **658 `unsafe` blocks**, ~480 of them in that one crate. This is
   precisely the dependency artm's rule names — one that needs `unsafe` to be
   useful — and it is not reducible, because the memory-safety argument lives in
   a language artm does not build. The maintenance bill is visible too: a
   274-line patch queue, one patch fixing an **upstream null-deref that kills the
   server**, still present on upstream main. *(Their patch-file discipline is
   worth copying for any vendoring artm does: every patch states its status, its
   reason, the exact local files, an explicit "remove when:" condition, and a
   verification command.)*
2. **The search path** (§3.7) — the precise inverse of artm's bounded-snapshot
   discipline.
3. **Remote detection manifests, unsigned, hot-reloaded, by default.** A
   30-minute timer fetches `https://herdr.dev/agent-detection/index.toml` and
   reloads live detection rules into the running server
   (`src/detect/manifest_update.rs:16`, `:168-197`). The bounds are careful — 256
   KiB cap, `deny_unknown_fields`, relative paths only, version-regression guard —
   but there is **no signature and no checksum**, where the binary update path
   *requires* a SHA-256. A remote server changing what the program believes about
   your screen is a different thing from a remote server shipping you a binary you
   chose to install.
4. **Product announcements** (`src/product_announcements.rs`): a vendor-authored
   message channel into the user's terminal, persisted and shown once per version,
   delivered over that same unsigned fetch. (No telemetry anywhere, though —
   credit where it is due.)
5. **The plugin system**, 14.5k lines: no sandbox, no integrity verification, no
   timeout, no memory cap, and plugins are handed `HERDR_SOCKET_PATH` — so any
   plugin can `plugin.link` another plugin with no prompt, whose startup commands
   run next boot (`src/app/api/plugins/mod.rs:68-88`). They are stricter with a
   `curl` (`--max-time 15`) than with a plugin (no timeout at all). Every
   capability it grants, a user already had; what it buys is packaging. **"No
   plugins" is a position, not a gap.** Two pieces are worth lifting and both are
   separable: the install preview printing the **literal argv** of every command
   with the prompt defaulting to no (`src/cli/plugin.rs:954-1020`, `:1305-1311`) —
   the right complement to artm's `--allow-exec`, which should likewise *print*
   the exec-bearing keys it strips — and the output/concurrency caps with an
   explicit `[herdr truncated plugin output after N bytes]` marker
   (`src/app/api/plugins/runtime.rs:11-13`, `:337-364`).
6. **Strict `PROTOCOL_VERSION` equality** (`src/protocol/wire.rs:1738-1766`):
   exactly one accepted value, no negotiation, no feature set. It forced a whole
   second protocol (the "stable endpoint contract", `src/protocol/endpoint.rs`), a
   remote-binary installer, and a `protocol_guard` module. artm's postcard +
   `Features` + major/minor is better than their outer protocol and roughly equal
   to their inner one at a third of the complexity. The one idea worth importing
   from the inner one is **named optional codecs** for payload *encodings*
   (`shell.surface.v1`, `endpoint.surface-delta.v1`), which lets a v2 encoder ship
   beside v1 and retire on its own schedule without spending a bit.
7. **The thread and lock topology**: multi-thread tokio *plus* roughly four OS
   threads per client *plus* a `Mutex`-wrapped VT grid shared between the PTY
   reader and the renderer *plus* a second `content_write_lock` to keep rows paired
   with metadata (`src/pane/terminal.rs:193-201`, `src/pane.rs:1571`). The
   existence of `src/thread_spawn.rs` — a wrapper because `std::thread::spawn`
   panics when the OS refuses a thread at a cgroup task limit — is the smell.
   artm's current-thread `LocalSet` with `&mut self` is what all that machinery is
   buying, and artm already has it.
8. **A panicking `Deref`** (`src/workspace.rs:209-222`): `impl Deref for Workspace
   → Tab` with `.expect("workspace must always have at least one active tab")`, on
   the daemon's central data structure, reachable from every call site, with the
   invariant maintained by convention. In artm that is a daemon crash taking every
   session with it, to save one `.active_tab()?`.
9. **`server.live_handoff { import_exe }`** (`src/api/schema/server.rs:10-15`): an
   API caller names a path and the daemon spawns it as its successor with every
   PTY. Same-user and 0600, so no privilege boundary is crossed — but anything that
   can write that socket inherits the session. Derive the successor from
   `current_exe()`, not from the request.
10. **`herdr update`'s trust model** (`src/update.rs:690-740`): shells out to
    `curl`, verifies a SHA-256 **that came from the same manifest** — so the hash
    defends against a corrupted transfer, not a compromised host — then renames
    over `current_exe` and asks the running daemon to hand it every PTY. No
    signature, no separate trust root.
11. **Kitty graphics, at their cost and posture.** ~5.5k lines plus permanent
    discipline. Their wire design is excellent and worth copying if artm ever does
    this — placements **already clipped and surface-relative** on the wire, assets
    **content-addressed by fingerprint** so a complete scene can be sent every
    frame while bytes travel once (`src/protocol/wire.rs:1148-1260`). But: unicode
    placeholders put image data *in cells*, so **every text consumer needs a
    filter** or U+10EEEE leaks into copied text — herdr needed three
    (`src/pane/terminal.rs:3307`, `:1199`, `src/terminal/history_read.rs:224`) and
    artm has a sidebar they do not. Images float above the text layer, so **every
    overlay must subtract itself**: 19 `cover()` call sites in one file
    (`src/client/shell/composition.rs:348-723`), and missing one is "the toast is
    invisible when a plot is on screen". Reattach is a **full teardown and
    re-upload** because their delivery cache is per connection — they can afford
    that because attach is rare; artm cannot. And there is **no capability probe
    and no fallback**: graphics default on, a terminal that answers XTWINOPS but
    has no graphics protocol gets APC blasted at it, and with graphics disabled raw
    U+10EEEE renders as tofu. artm is the harness; an agent that draws a plot into
    a terminal that cannot show it must get *something*.
12. **Smaller, still worth naming.** Hardcoding the test runner into production
    (`src/sound.rs:69` checks `NEXTEST`, so the production playback path never
    runs under test). Triplicating the schema — struct defaults, a 330-line
    commented TOML template, a reference JSON — reconciled by a regex parser of
    their own Rust (`scripts/config_reference_check.py`); *the check is good, the
    need for it is self-inflicted*. No minimum pane size in the layout
    (`src/layout.rs:700-719`), so a pane can be drawn 0 columns wide while its pty
    is told 4. Hue-named palette slots (`mauve` as the *role* "branch name").
    Double background painting per sidebar row. Base64'd bincode inside a JSON
    string on the render hot path. `std::env::set_var` for session selection. A
    709-line pure-delegation facade frozen mid-migration
    (`src/terminal/runtime.rs`, 82 `self.0.` forwards).

---

## 5. Where each project is ahead

**artm is ahead on exactly one thing, and it is the one that matters most to
it.** herdr publishes a state with **no confidence channel**: a known agent whose
screen matched nothing is reported `Idle` (`src/detect/manifest.rs:519-574`),
which renders as `Done` (`src/app/api_helpers.rs:101`), which fires the
"finished" toast and sound. *"I could not tell"* and *"it finished"* are
indistinguishable to every consumer of its API; the only way to learn the
difference is to call `agent.explain` afterwards. Not because regexes are
brittle — theirs are better engineered than that — but because **an observer
without a confidence channel is eventually forced to publish a shrug as a
fact.** `Confidence::{Certain, Medium, Low}` and `--derived` are the structural
fix, and their `visible_*` booleans are a partial, internal-only, unordered
substitute that never reaches the API.

To their credit, they document the limit where a consumer will read it
(`skills/herdr/SKILL.md`): *"`unknown` means an agent is present but Herdr
cannot classify it confidently; it does not prove completion."* **Take that
practice.** If artm ever publishes a derived state, the document saying what it
does *not* prove is part of the feature.

**And the premise this review corrected.** artm's root SPEC characterises herdr's
approach as recognising agents from the outside. It is more than that: herdr is a
**ranked arbiter** whose screen matcher is literally the field named
`fallback_state` (`src/terminal/state.rs:2576`). Above it sit an in-band
declaration (OSC 7501, which takes the pane over and switches screen detection
off entirely), a narrowly-privileged visible-blocker signal, and an out-of-band
hook over a Unix socket. Its two most-trusted "screen" rules are not screen
content at all — `osc_title` and `osc_progress` read dedicated OSC fields the
agent emitted on purpose (`src/detect/manifest.rs:1276-1284`), and they are the
top-priority rules in every shipped manifest. **herdr prefers exactly what artm
demands, and scrapes only when it cannot get it.** The difference is that artm
can *guarantee* the structured path because it owns the process.

**herdr is ahead on time** (§3.3), **on persistence and handoff** (§3.14, artm
has neither), **on remote** (one subcommand), **on being drivable from a script**
(`agent wait`/`prompt`/`explain`), and **on saying what a bad configuration did
about it** (§3.9).

---

## 6. Licence register

herdr is **Apache-2.0**; `vendor/libghostty-vt/` is **MIT** (Ghostty
contributors); artm is MIT OR Apache-2.0. All compatible **with attribution**.
Ideas, architecture and API shapes are free. These are the places where the value
is the *exact code*, listed so the question is visible here rather than in a later
diff:

| Item | Where | Why it is code, not an idea |
|---|---|---|
| Border glyph table | `src/ui/panes.rs:784-803` | 12 arms mapping four booleans to box-drawing. Idea is free; write the table from the Unicode block. |
| Sidebar width budget | `src/ui/sidebar.rs:106-275` | Two-pass drop-then-grow with pair-dependent separators. Take the policy, not the implementation. |
| `SCM_RIGHTS` batching | `src/server/handoff.rs:391-538` | cmsg construction, `CMSG_CTRUNC`, bounds arithmetic. Correct and subtle. Use `nix`/`sendfd`, or reimplement from §3.14. |
| Atomic write + symlink resolution | `src/persist/io.rs:19-67` | ~20 lines, fiddly, and artm will need exactly it. |
| Agent-detection manifests | `src/detect/manifests/*.toml` (~1,900 lines) | The value *is* the glyph ranges and footer strings, each earned from a named upstream regression. Do not copy; artm should not need them. |
| Resume argv table | `src/agent_resume.rs:199-316` | 19 vendors' resume flags — facts individually, a compilation collectively. |
| `validate_resume_argv` | `src/agent_resume.rs:57-86` | Short, and its value is the *reasoning* in the comments. Reimplement from that. |
| `plugin_config_path_component` | `src/plugin_paths.rs:96-124` | id → collision-free, Windows-reserved-safe, length-bounded path component. |
| `normalize_utf8_bom` | `src/config/io.rs:96-120` | Span-guided BOM removal. |
| Ghostty patch queue | `vendor/patches/libghostty-vt/` (70 KB) | Derivative works of MIT Zig, including novel engine behaviour. |

---

## 7. Decisions this review puts in front of the maintainer

1. **OSC 7501.** herdr defined an in-band "I am working / blocked / idle"
   escape sequence with a capability handshake
   (`src/pane/osc.rs:592`, `src/pane/terminal.rs:47`). If artm ever wants to
   receive a state declaration from an agent it did **not** launch, interoperating
   with that sequence rather than inventing a rival is the ecosystem-friendly
   move — and a wire format is the one thing better copied exactly than
   rederived. This should be decided deliberately, not by default.
2. **Persistence.** §3.14 names the minimum. The question is whether artm wants
   sessions that survive `artmd`, and the honest cost is that *processes* never
   survive — a restore is a fresh shell in the saved cwd, plus, for an agent, a
   resume command typed into it.
3. **Kitty graphics.** §4.11 names the cost concretely: ~5.5k lines, a filter in
   every text consumer, a `cover()` call per overlay forever, and a capability
   probe plus a fallback that herdr never built. An agent that plots is a real use
   case; this is a product decision, not a technical one.
4. **A second socket with a different authority.** herdr's API socket is 0600 and
   that is its entire authorisation model, with no partition between a human at a
   terminal and a process herdr spawned. If artm ever grows an agent-facing API,
   the two need different authority from the first commit.

---

## 8. How this was read

Five read-only reviewers over a `--depth 1` clone, each with one slice, each told
to report `path:line` with a verdict of take / adapt / reject in artm's terms, to
mark anything absent as NOT FOUND rather than infer it, and to flag anything whose
value is the exact code. Nothing in the clone was built or run; the Zig toolchain
its build requires was never installed. Their briefs were deliberately grounded in
artm's own rules — no heuristics, modal not prefix-bound, one `unsafe` block, a
glyph rather than a colour — so that "should artm take this" had a standard to be
answered against.

Two of the five briefs contained a factual error about herdr, and both reviewers
corrected it rather than working around it: there is no HTTP API (it is
line-delimited JSON over a second Unix socket), and herdr has no project-level
configuration at all, so there is nothing for a trust gate to gate — which makes
artm's trust gate a differentiator rather than a reinvention.
