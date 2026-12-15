# artm — implementation plan for the open UX findings

**Companion to:** `code-review-ui-aspect-2026-12-15T0128Z.md`
**Anchored at:** `bf8cf7f` (2026-12-15). Line numbers below were read at that commit and
will drift; every reference also names a symbol, which will not.

**Already closed, and omitted here:** *accepted-and-inert configuration keys*
(`983f49d`, `schema::INERT_KEYS`) and *configuration warnings never reach an attached
user* (`bf8cf7f`, `Attachment::seed_event_log` / `load_config_announcing`). The notify
finding's honesty clause went with them; its subsystem is item 1.

---

## Status: all eighteen implemented, 2026-12-15

Every item below landed, with the tests each one names. Measured with
`./scripts/test.sh` on 2026-12-15: **2056 tests pass** across sixteen crates
(`artm` 636, `artmd` 271, `artm-provider` 161, `artm-config` 147, `artm-term`
128, `artm-run` 105, `artm-proto` 89, `artm-grid` 82, `artm-session` 69,
`artm-worktree` 62, `artm-sandbox` 59, `artm-agent` 41, `artm-pty` 35,
`artm-core` 25, `artm-shell` 141, `artm-tests` 5). `cargo clippy --workspace
--all-targets` is clean, `cargo fmt --all --check` is clean, and
`check-deps`, `check-unsafe`, `check-docs`, `check-dup-lock` and
`check-licences` all pass. **The unsafe surface is unchanged** -- one crate, one
file -- which is the claim item 17 rests on.

Three things came out differently from the plan, and each is noted in the item:

- **Item 12 found a worse bug than the review did.** A timed-out `artm wait`
  did not exit 124 at all: the daemon answers `WaitResult { timed_out: true }`,
  `render_reply` printed it and returned `Ok`, so the process exited **0** --
  the substring match the review objected to was unreachable. `--timeout-ms`
  also did not move the client's own reply deadline, so a 60-second wait gave
  up after ten. Both fixed.
- **Item 1 landed in full, both halves**, so the whole of `[notify]` came off
  `INERT_KEYS`. What is left on that list is the five `ui.status_*` keys, the
  two `ui.pane_*` keys and `ui.true_color`.
- **Item 14 went further than the status glyphs**, which were the review's
  argument: `Arms::glyph` in the compositor is the single frame table, so one
  ASCII variant there covers every frame artm draws.

**Effort key.** `XS` under an hour · `S` a sitting (2–4 h) · `M` a day · `L` several days.
The figure in brackets is a rough diff footprint, production lines plus tests.

---

## 1. Make the attention channel real · S1 · `L` (~600 lines, two commits)

**Missing:** nothing rings, flashes or fires when a run enters `AwaitingInput`. The whole
`[notify]` block is schema-only; `Mirror::take_bell` has no non-test caller.

**Affected code**

- `crates/artmd/src/runs.rs:241` `RunTable::change_state` — the single choke point every
  transition passes through, and it already computes `urgency_of(to)` (`runs.rs:273`).
- `crates/artmd/src/daemon.rs:3158` `Daemon::change_state` — the wrapper that publishes.
- `crates/artmd/src/serve.rs:425` `run_hooks` + `crates/artmd/src/hooks.rs:79` `hooks::run`
  — the existing argv-on-a-blocking-thread pattern, to be reused rather than re-invented.
- `crates/artm-term/src/clipboard.rs` + `render.rs:134` `RenderBackend::set_clipboard` —
  the precedent for "emit an OSC, report what artm *sent*, not what the terminal did".
- `crates/artm/src/attach.rs:1453` (`PaneBell` → note) and `crates/artm/src/mirror.rs:390`
  `take_bell`.
- `crates/artm-config/src/schema.rs:698` `INERT_KEYS` — seven rows come out as this lands.

**Implementation, in two independent halves.**

*Half A — in-terminal, from the client (do this first; no protocol change).*

1. Add `fn notify(&mut self, title: &str, body: &str) -> Result<Notified>` to
   `RenderBackend` (`render.rs:98`), mirroring `set_clipboard` exactly: written outside a
   frame, flushed at once, returning what was sent. Two impls to touch —
   `AnsiBackend` (`ansi.rs:279`) and `NullBackend` (`render.rs:201`, which records into a
   `pub notifications: Vec<(String, String)>` so tests can assert without a terminal).
2. New `crates/artm-term/src/notify.rs` beside `clipboard.rs`: build OSC 99
   (`ESC ] 99 ; ; <body> ESC \`), with OSC 777 (`ESC ] 777 ; notify ; <title> ; <body>`) as
   the broader-compatibility form. Emit one, not both — two notifications on kitty is worse
   than none. Strip `ESC`, `BEL` and `ST` from title and body before composing, the way
   `clipboard::osc52` enforces its own limit, so a model-chosen label cannot terminate the
   sequence early.
3. `Notified::describe()` in the same honest register as `Copied::describe()`: *"sent a
   notification (OSC 99; nothing replies, so artm cannot confirm it arrived)"*.
4. In `Attachment`, on a `RunEvent::StateChanged` whose `to` is in `notify.on`, call
   `backend.notify(...)` with `notify.title`/`notify.body` substituted, and emit `BEL` when
   `notify.bell` matches. Enforce `min_interval` and `coalesce` client-side with a
   `last_notified: Option<Instant>` beside `note`.
5. Ring the pane bell that already exists: `attach.rs:1453` sets a note and nothing more —
   write `\x07` as well, gated on `notify.bell`.

*Half B — out-of-terminal, from the daemon (survives detachment, which is the point).*

6. Give `Daemon::change_state` (`daemon.rs:3158`) a notify dispatch beside its `publish`,
   built as a `hooks::Dispatch`-shaped value and run through `spawn_blocking` exactly as
   `serve.rs:425` does. `${session}`/`${pane}`/`${state}`/`${label}`/`${duration}` all come
   from the event plus the `RunRecord`; `duration_in_prev_ms` is already on the event.
7. `min_interval`/`coalesce` live in the daemon as a per-run `last_fired_ms`. Honour both
   or the first `notify-send` loop a user writes will flood them.
8. Do **not** add `notify-rust`. `NotifyConfig`'s own comment already settled this.

**Tests.** `NullBackend.notifications` after a synthetic `StateChanged`; a sequence-bytes
test like `clipboard.rs:184`; an injection test (a label containing `ESC \` must not
terminate the OSC); `min_interval` suppressing a second transition inside the window.

**Note.** Half A alone closes the product's core promise for an attached user and is ~S on
its own. Half B is the larger half and the one that needs a daemon-side rate limiter.

---

## 2. `artm trust` shows what it approves, and can be undone · S1 · `M` (~250 lines)

**Missing:** `artm trust <path>` reads, hashes, writes and prints one line. The user never
sees the file, is never asked, and has no way to list or revoke a grant.

**Affected code**

- `crates/artm/src/cli.rs:113` `Verb::Trust` (the variant), `cli.rs:1182` (the arm),
  `cli.rs:1211` `trust_target`.
- `crates/artm-config/src/trust.rs:190` `approve`, `:197` `revoke` (**already exists and is
  unreachable from the CLI**), `:206` `strip_exec_keys`, `:119` `Verdict::explain`, and the
  `EXEC_KEYS` table with its what-a-repository-would-gain rows.
- `crates/artm/src/out.rs:151/174` — `line` for the contents, `warn` for the prompt, so the
  question never lands in a piped stdout.

**Implementation**

1. Restructure the verb as `Trust { path, allow_exec, yes, list, revoke }`, or better, a
   `TrustVerb` subcommand (`artm trust <path>` / `artm trust ls` / `artm trust rm <path>`)
   to match the shape `Agent`/`Worktree`/`Provider` already use. A subcommand is the more
   consistent choice; a flag is the smaller diff.
2. Before `approve`, print the file. Parse it as `toml::Value`, run `strip_exec_keys` on a
   clone to learn which `EXEC_KEYS` it actually sets, and print **those rows of the existing
   table** — the stakes sentence already written in `trust.rs`'s module doc — followed by
   the file's text.
3. Ask when `stdin` is a tty (`rustix::termios::isatty`, already a dependency through
   `tty.rs`): `y`/`N`, defaulting to no. `--yes` keeps today's behaviour for CI. Gate on the
   tty, not on `--yes`, so a script with no flag fails loudly rather than hanging.
4. `trust ls`: path, exec-allowed, approved-at, and whether the digest still matches — that
   last column is the one that answers "why is my config being ignored".
5. `trust rm <path>` wires up `TrustStore::revoke`, which is already written and tested.
6. On a re-trust where the digest moved, print a line-level diff of old vs new. There is no
   stored copy of the old contents — only its digest — so either store the approved bytes
   (simplest, and the file is small) or say plainly *"the file changed since it was
   approved; artm kept only its digest, so here is the current text in full"*. Prefer the
   second: storing project bytes in `~/.local/state` is a new place for secrets to live.

**Tests.** `Output::buffer_both` asserting the exec-key rows land on stdout and the question
on stderr; a non-tty run refusing without `--yes`; `trust ls` after an `approve`; a revoke
round-trip.

---

## 3. Draw something on a terminal below the minimum · S1 · `XS` (~40 lines)

**Missing:** `paint` sets `self.note` and returns at `attach.rs:4025`; `status_line()` is
called at `4038`, below the return. The note is written to a screen that is never drawn, so
the user gets a frozen, misaligned frame indistinguishable from a hang.

**Affected code**

- `crates/artm/src/attach.rs:4021` `Attachment::paint`, the `self.bench.rects(...).is_err()`
  arm.
- `crates/artm/src/workbench.rs:190/199` `MIN_COLS = 62`, `MIN_ROWS = 10`, and `:396`, which
  already composes the same sentence.
- `crates/artm-term/src/compositor.rs:68` `write_str`, which clips at the right edge and so
  is safe at any width.

**Implementation.** Replace the early `return Ok(())` with a minimal frame: clear the
compositor, `write_str(0, 0, &fit(&msg, cols), Cell::BLANK)` with the short form
`artm needs 62x10 (now 40x12)`, present, and keep setting `self.note` for when the terminal
grows back. The screen is at least 1×1 so there is no second failure mode. Use the same
sentence `workbench.rs:396` already builds rather than a second copy of it.

**Tests.** Paint into a `NullBackend` at 40×12 and assert the ops contain the dimensions;
assert the previous frame's content is gone rather than half-overwritten.

---

## 4. One `fit()` helper, used by every truncation · S1 · `M` (~400 lines)

**Missing:** 45 `chars().take(...)` / `chars().count()` sites in `crates/artm/src`, and
`Compositor::write_str` (`compositor.rs:68–76`) writes one `Cell` per `char` into
consecutive columns. `crates/artm/Cargo.toml` depends on neither `unicode-width` nor
`unicode-segmentation`, though both are workspace deps (`Cargo.toml:48–49`) and
`artm-grid` uses them.

**There is an exact precedent to copy, which makes this smaller than it looks.**
`artm_grid::Grid::print` (`grid.rs:361–398`) measures with `UnicodeWidthChar::width`, sets
`Attrs::WIDE` on the first cell and `CellText::SPACER` on the second, and
`AnsiBackend` already advances by 2 for a `WIDE` cell (`ansi.rs:274`). The renderer is
therefore **already correct**; only the client's own text is not.

**Affected code**

- New `fit` helper — put it in `crates/artm/src/paint.rs` next to `sanitize` (`:183`), since
  every caller already imports from there.
- Call sites: `paint.rs:414` (`draw_panel`), `help.rs:350` + the five `chars().count()`
  width computations at `:221–315`, `picker.rs:228`, `prompt.rs:237/245/355/408`,
  `status.rs:506`, `spaces.rs:427–432`, `tree.rs`.
- `crates/artm-term/src/compositor.rs:68` `write_str` — advance by cluster width and write a
  `CellText::SPACER` continuation, as `Grid::print` does.
- `crates/artm/src/paint.rs:183` `sanitize` — currently `!c.is_control()`, which passes bidi
  overrides through untouched.

**Implementation**

1. Add `unicode-width` and `unicode-segmentation` to `crates/artm/Cargo.toml` (workspace
   refs; no version decision to make).
2. ```rust
   /// Clip `s` to at most `cols` display columns, never splitting a grapheme
   /// cluster, and pad to exactly `cols`. Returns one column short rather than
   /// splitting a wide cluster that straddles the boundary.
   fn fit(s: &str, cols: usize) -> String
   ```
   over `UnicodeSegmentation::graphemes(true)` + `UnicodeWidthStr::width`, measuring per
   cluster. Pick `wcwidth` (non-CJK) semantics for ambiguous width and say so in the doc
   comment, because the two tables disagree and a silent choice is one nobody can audit.
3. Replace every `chars().take(w)` + manual pad pair with `fit`. Most are two lines
   collapsing to one, which is why the line count is mostly tests.
4. `write_str` gains width-aware advance plus the spacer. This is the only change outside
   `crates/artm` and is ~15 lines.
5. `sanitize` additionally drops `U+202A–U+202E` and `U+2066–U+2069`.

**Tests.** The companion to `status.rs:1980`
(`every_row_status_draws_a_glyph_no_other_status_draws`): *the sidebar survives a label with
a wide character in it* — assert every panel line is exactly `rect.w` **columns**, not chars,
which strengthens `picker.rs:271`, `help.rs:450`, `prompt.rs:391/534` and `views.rs:549`
where they already assert `chars().count()`. Plus the two known traps: VS15/VS16 (1 vs 2
columns) and a ZWJ family emoji surviving a clip intact. Plus a bidi-override label not
reversing its row.

**Order.** Land `fit` and its tests first, then convert call sites in one pass per file;
converting `write_str` before the callers would be invisible, and after them is wrong.

---

## 5. Label the attention channel, and point at the help · S2 · `S` (~150 lines)

**Missing:** the status row leads with `◐0 ●2` with no key anywhere in the product, and
nothing hints that `<C-Space> ?` exists. `paint.rs:581` names `<leader>` by a name only the
configuration uses.

**Affected code**

- `crates/artm/src/attach.rs:4329` `status_line` — do this inside item 6's rewrite, not
  before it.
- `crates/artm/src/status.rs:1235` `Roster::summary` (the glyph-and-count form).
- `crates/artm/src/help.rs:221` the panel builder, for the legend footer.
- `crates/artm/src/paint.rs:580` `NOTHING_SELECTED`, `:559` `unbound`, and
  `crates/artm/src/tree.rs:107` `View` — which carries `spaces`/`roster`/`panes`/`attached`/
  `active_window`/`appearance` and **no keymap**, so the leader has to be threaded in.
- `crates/artm-config/src/keymap.rs:629` `KeyMap::leader`.

**Implementation**

1. Thread the resolved leader into the places that name it. `View` gains `leader: Key`;
   `unbound` formats `NOTHING_SELECTED` rather than returning a `&'static str`. `help.rs`
   already proves reading the keymap is the only non-drifting way to name a key.
2. `Roster::summary` gains a width argument (or a second method) returning
   `2 waiting · 3 working` when it fits and `◐2 ●3` when it does not. Right-size it with the
   budget from item 6 rather than a second guess at the width.
3. Append `· <leader> ? keys` to the status row, with the *resolved* leader, and drop it
   once the which-key panel has been opened in this attachment — a `help_seen: bool` beside
   `note`. Onboarding, not furniture.
4. Legend: generate it from `RowStatus::ALL` (`status.rs:89`) — the set is closed, so a
   generated legend cannot go stale. Either the which-key footer or a second page.

**Tests.** The legend lists exactly `RowStatus::ALL.len()` rows; the status hint disappears
after the panel is opened; `unbound` names the rebound leader, not `<leader>` (extends the
existing assertion at `paint.rs:1109`).

---

## 6. Build the status row from prioritised segments · S2 · `S` (~200 lines)

**Missing:** `status_line` (`attach.rs:4329–4375`) is flat `push_str` concatenation and
`write_str` clips at the right edge, so the *last* segments appended are the first lost —
and those are `lagged`, `pending` and `note`, the client's only channel for what just
happened. Verified order: `mode · roster · session · tabs · turn · focus:lease · scrolled ·
lagged · pending · note`.

**Affected code**

- `crates/artm/src/attach.rs:4329` `status_line` (returns `String`).
- `crates/artm/src/status.rs:1235` `Roster::summary`, `crates/artm/src/status.rs` `tabs`,
  `attach.rs:4389` `turn_summary`, `bench.lease_of(...).describe()`.
- `crates/artm-term/src/compositor.rs:390` — where the row is written.

**Implementation.** Return `Vec<Segment { text, priority }>` instead of a `String`, assemble
with a width budget, and drop whole segments lowest-priority-first with a trailing `…` to
mark what went. Priority, highest first: `note` → `pending` → `lagged` → `mode` → `roster` →
`scrolled` → `focus:lease` → `tabs` → `session` → `turn`. If the note alone exceeds the
width, give it the whole row. Depends on item 4's `fit` for the measurement; do this after it.

The comment at `attach.rs:4338–4344` defending the current order has to go with the change —
it argues the volatile segments are the ones worth losing, and the note is the one segment
that has no second copy anywhere on screen.

**Tests.** At 60, 80 and 200 columns, assert which segments survive; assert a long note gets
the whole row; assert the dropped marker appears exactly when something was dropped.

---

## 7. Give a note a lifetime · S2 · `XS` (~60 lines)

**Missing:** `note: String` (`attach.rs:772`), cleared on some paths, overwritten on others,
expired by nothing. `"bell in pane 4"` from ten minutes ago reads exactly like a message from
the last keystroke.

**Affected code.** `attach.rs:772` and its ~40 assignment sites (`self.note = ...`,
`self.note.clear()`), which a type change will find for you.

**Implementation.** `note: Option<(String, Instant)>`, with a `fn note(&mut self, impl
Into<String>)` setter so the sites stay one line each. Expire at ~5 s; the existing 100 ms
tick already provides the repaint, so the only extra work is marking `needs_paint` when the
note crosses its expiry. Expiry beats rendering an age: it also frees item 6's width budget
most of the time.

**Tests.** A note set at `t` is absent from `status_line` at `t + 6 s`; a repaint is
requested on the frame it expires, not only on the next keystroke.

---

## 8. Descriptions in `DEFAULT_BINDINGS` · S2 · `S` (~200 lines, mostly prose)

**Missing:** `DEFAULT_BINDINGS` is a 4-tuple (`keymap.rs:906`) and all **160** rows (counted)
are inserted with `desc: None` (`keymap.rs:672`), so `help::describe` (`help.rs:125`) falls
back to de-punctuating the action name. The which-key panel reads `agent focus next awaiting`
where it should read `jump to the next agent waiting on you`.

**Affected code**

- `crates/artm-config/src/keymap.rs:906` `DEFAULT_BINDINGS`, `:663` the resolution loop,
  `:1760` the clash test (same tuple shape, so it changes too), `:542` `Binding::desc`
  (already `Option<String>`, so no type change).
- `crates/artm/src/help.rs:125` `describe` — unchanged; a user's own `desc` still wins.
- `crates/artm/src/cli.rs:1161` `KeysVerb::List` — gains a `desc` column for free.

**Implementation.** Widen the tuple to `(&str, &str, &str, When, &str)` and fill all 160.
The compiler refuses a new binding without one, which is the argument the module doc's
objection to "a table of prose per action" actually wants: the description is the same row,
so it cannot drift. Mechanical but not quick — 160 sentences is the real cost, and they
should be written in the second person about the effect, not the mechanism.

**Tests.** Every row's description is non-empty and does not merely restate the action with
spaces (`desc != action.replace(['.','_'], " ")`), which is what stops the field being filled
in lazily.

---

## 9. Route `session.kill` through the confirmation · S2 · `XS` (~50 lines)

**Missing:** `Q` (`keymap.rs:990`) reaches `attach.rs:2426` and sends `KillSession`
immediately, while `d` on the same project opens a `Confirm` via `describe_project`
(`attach.rs:3810`). `q` means *leave this mode* in five modes, so the trained muscle memory
is "press q to get out" and its shifted neighbour destroys the project.

**Affected code.** `attach.rs:2426` (`"session.kill"` arm), `attach.rs:3695` `open_confirm`,
`attach.rs:635` `Doom::Project`, `attach.rs:3810` `describe_project`, `attach.rs:3617`
`close_selected`.

**Implementation.** Replace the arm's body with
`self.open_confirm(Confirm::new(self.describe_project(session)?), Doom::Project(session))`,
falling through to the immediate kill when `describe_project` returns `None` — which it
already does for a dead project, so a user with nothing running pays nothing. The plumbing
exists in full; this is a redirect.

Same shape for `x` (`pane.close`), which kills a pane's child unasked where `d` on the same
pane asks via `describe_pane` (`attach.rs:3868`). `close_others` (`o`) already spares panes
with runs in them, so the policy is understood and merely unevenly applied.

**Tests.** `Q` opens an overlay and sends nothing; answering `y` sends exactly one
`KillSession`; `Q` on a project with no live runs still kills at once.

---

## 10. Wrap the confirmation, and say the state in words · S2 · `S` (~120 lines)

**Missing:** three things in one dialog.

- `prompt.rs:355` clips the question to `FIELD_COLS = 60` chars. The escalation question at
  `attach.rs:3669` — *"pane {pane} is {project}'s only pane, so closing it ends the project.
  Kill {project}?"* — is 88 characters at its shortest and loses its verb, its consequence
  and its question mark. It is long precisely *because* the consequence is larger than the
  row the user pressed `d` on.
- `attach.rs:3863` `describe_agent` formats with `{state:?}`, so the dialog says
  `AwaitingInput` where every other surface says `awaiting_input` or
  `awaiting_input (derived)`.
- `prompt.rs:315` makes `<CR>` a **cancel** while `prompt.rs:95` makes it **accept**, three
  lines apart.

**Affected code.** `crates/artm/src/prompt.rs:350` `Confirm::panel`, `:315` the hint,
`crates/artm/src/help.rs:299` `Panel::boxed` (already takes `&[String]`, so a multi-line body
costs nothing structural), `crates/artm/src/attach.rs:3856` `describe_agent`,
`crates/artm/src/status.rs:349` `StateGlyph::describe`.

**Implementation**

1. Word-wrap the question at the panel width into a `Vec<String>` and let the box grow. Keep
   the clip as the floor for a screen too small to wrap into. With item 4 landed, wrap on
   grapheme clusters and measure in columns.
2. `describe_agent` calls `StateGlyph::describe(state, confidence)` instead of `{state:?}`.
   One line, and it removes the last place in the product where a closed set has two
   spellings.
3. Make the confirm `y`/`n` only, with `<CR>` doing nothing and the hint saying so, so no key
   flips meaning between the two boxes.

**Tests.** The 88-character question survives intact across two lines at 80 columns; the
agent dialog contains `awaiting_input`, not `AwaitingInput`; `<CR>` in a `Confirm` neither
confirms nor cancels.

---

## 11. Shell completions and a man page · S2 · `S` (~80 lines + packaging)

**Missing:** no `clap_complete`, no `clap-mangen`, no `artm.1`. 13 verbs, 6 with
subcommands, and arguments that are names a user cannot be expected to remember: session
names, `[[harness]]` entries, `wt:3` worktree ids, nine `--state` words
(`cli.rs:415` `parse_state`).

**Affected code.** `crates/artm/Cargo.toml`, `crates/artm/src/cli.rs` (the `Parser`),
`crates/artm/src/main.rs` (the startup call), plus the release tarball and the Nix
derivation, which already install two binaries.

**Implementation.** Static completions and the man page first: both are generated from the
existing `Parser` and need no new code paths. Then `CompleteEnv::with_factory(...).complete()`
at startup for the dynamic half, which is where the value is — the sessions this daemon
actually has, the harnesses this config actually defines. Pin the version: the dynamic module
sits behind `unstable-dynamic`. The highest usability-per-hour item in the report.

**Tests.** A completion snapshot per shell; a smoke test that the dynamic factory does not
require a running daemon (a completion that hangs when `artmd` is down is worse than none).

---

## 12. Machine-readable output, and an exit code off the string match · S2 · `M` (~350 lines)

**Missing:** four listings with three different formats, no `--json`, no `NO_COLOR`, and
`artm wait`'s contract with the shell is a substring match.

| Verb | Separator | Header | Reference |
|---|---|---|---|
| `artm ls` | tab | yes | `cli.rs:522` `render_sessions` |
| `artm agent ls` | space | no | `cli.rs:717` `render_agents` |
| `artm worktree ls` | space | no | `cli.rs` `render_worktrees` |
| `artm provider check` | tab, 2 col | n/a | `cli.rs` `render_provider` |

`render_agents:727` prints `a.label` — free text from `--label` and `run.set_label` — into a
space-separated row with no header, so `artm agent ls | awk '{print $3}'` breaks on the first
label with a space in it.

**Affected code.** `crates/artm/src/cli.rs:522/717` and the other two renderers,
`crates/artm/src/out.rs:30` `Output` (which already splits stdout from stderr and has
`warn`), `crates/artm/src/main.rs:70` (the 124), `crates/artm-proto` summary types (already
`Serialize`), `crates/artm/Cargo.toml` (needs `serde_json` — a workspace dep at
`Cargo.toml:42` but **not** currently a dependency of this crate).

**Implementation**

1. **Fix the exit code first; it is the sharp edge and it is ten lines.** `main.rs:70` does
   `e.to_string().contains("timed out")`. Any rewording of any error on that path silently
   turns a timeout into exit 1 and a correctly-polling script into a failing one. Carry the
   timeout as an `Error` variant or a flag on the `WaitResult` path, and assert the *code*
   rather than the sentence.
2. `--json` on `ls`, `agent ls`, `worktree ls`, `provider check`, `wait` and `keys list`.
   Mostly plumbing: the summary types already derive `Serialize`, and `Output::buffer` keeps
   every one unit-testable. Treat `--json` as the stable contract and leave the human form
   free to evolve.
3. Give `agent ls` and `worktree ls` a header and tab separators, so the three listings
   agree with `ls`.
4. An ASCII or spelled-out fallback for the `STATES` column, which is currently glyphs
   (`render_sessions:532`) that no script can match — see item 14.
5. `NO_COLOR` and `--color=auto|always|never`. Nothing in the tree reads either. This
   codebase has already done the hard half: `RowStatus` is legible with colour stripped, by
   test. `--json` forces colour off.

**Tests.** A `--json` round-trip per verb via `Output::buffer`; a label containing a space
surviving `agent ls --json`; `NO_COLOR=1` producing no SGR bytes; exit 124 asserted on the
code with the error message reworded in the same test.

---

## 13. `artm version` · S2 · `XS` (~30 lines)

**Missing:** `cli.rs:6` claims *"`artm config dump --origin`, `artm keys check`, `artm trust`
and `artm version` are complete and work today"*. There is no `Version` variant in `Verb`;
the bare word is an `unrecognized subcommand` error. `git`, `cargo`, `docker`, `kubectl` and
`tmux` all accept it.

**Affected code.** `crates/artm/src/cli.rs:113` (the enum), `:437`/`:499` (the
local-vs-daemon classifiers, which both need an arm), `:1311` `verb_name`, and the module doc
at `:6`.

**Implementation.** Add `Verb::Version`, printing the `--version` string plus the protocol
major/minor — the fact a user actually needs when a client and daemon disagree about the
wire. Fix the doc comment in the same commit.

---

## 14. ASCII fallback for the glyph vocabulary · S3 · `S` (~150 lines)

**Missing:** `TermCaps` (`render.rs:18`) detects truecolor, synchronized output, kitty
keyboard, mouse and scroll regions — and has no notion of whether the terminal can draw
`◐ ◆ ● ○ ✓ ✗ ⊘ ◌ ◍` or box characters. On a Linux VT, a non-UTF-8 locale, or a font without
the geometric shapes block, the product's central signal is replacement boxes.

**Affected code**

- `crates/artm-term/src/render.rs:18` `TermCaps`, `:32` `minimal`, `:48` `from_env` (which
  reads only `COLORTERM` and `TERM`).
- `crates/artm-core/src/task.rs:89` `TaskState::glyph` — **the vocabulary's owner**.
- `crates/artm/src/status.rs:143` `RowStatus::glyph`, which defers to it for all nine real
  states and adds only `Unseen => '◆'`.
- `crates/artm/src/status.rs:1980` the distinctness test.
- `crates/artm-config/src/schema.rs` `UiConfig` for a new `ui.glyphs` key.

**Implementation.** `TaskState::ascii_glyph()` in `artm-core` beside `glyph`, with
`RowStatus::ascii_glyph` deferring to it exactly as `glyph` does — putting it anywhere else
recreates the two-tables-for-one-closed-set failure that `status.rs:143`'s own doc comment
was written about. Ten distinct values with the two attention states first
(`! * > + . ~ v x k ?`). Add `unicode: bool` to `TermCaps`, inferred from `$TERM` plus
`$LC_ALL`/`$LC_CTYPE`/`$LANG` containing UTF-8, overridable by
`ui.glyphs = "unicode" | "ascii"` — and note that a new `UiConfig` key starts life in
`INERT_KEYS` unless it is honoured in the same commit. Frames fall back to `- | +`.

**Tests.** Run the existing distinctness property over **both** tables; a `TERM=linux`
`from_env` reports `unicode: false`.

---

## 15. Typeahead filtering in the picker · S3 · `S` (~150 lines)

**Missing:** `Picker` (`picker.rs:71`) is `{ caption, rows, cursor }` with no filter. 47 rows
means `j` forty times or ten pages. Typeahead is the expected affordance now (fzf, telescope,
Zellij's session manager).

**Affected code.** `crates/artm/src/picker.rs:71` the struct, `:125` `key`, `:174` `panel`,
`:108` `rows`; `crates/artm/src/prompt.rs` for the line-editor precedent and its capture
discipline.

**Implementation.** Add `filter: String`; narrow `rows` by case-insensitive **substring**,
not subsequence — fuzzy matching is a second ranking system to explain and the rows here are
short. Show the filter in the caption and count `3 of 47 (12 shown)` in the footer. The
cursor must follow the filtered list, not the underlying index, or the selection jumps as the
user types — `Choice` already being an id rather than an index is what makes that easy.

**Tests.** Typing narrows and the selection stays on the same `Choice` while it remains
visible; backspacing restores the full list; `<CR>` on an empty filtered list closes without
choosing, as it already does for an empty picker.

---

## 16. Make `--log-stderr` mean what its help says · S3 · `XS` (~60 lines)

**Missing:** the flag's help reads *"Log to stderr as well as to the configured log file"*
(`artmd/src/main.rs:35`) and `init_logging` (`:188–213`) does one **or** the other: the
`if let Some(path)` branch returns at `:207` and the `if stderr` branch at `:209` is never
reached. This bites on the exact recovery path the client sends users down —
`start_daemon`'s refusal (`main.rs:293`) names `artmd --session work --log-stderr`, and a user with
`daemon.log_file` set follows it and sees nothing at all.

**Affected code.** `crates/artmd/src/main.rs:188` `init_logging` and `:35` the help text;
the client has its own copy of the same function.

**Implementation.** Compose two layers — `tracing_subscriber`'s `Layer` stack, or two writers
via `with_writer(file.and(std::io::stderr))`. Make the help say "even if a file is
configured". Two neighbouring silent failures in the same function, both worth the same
commit:

- `:199` — if the log file cannot be opened, the function returns with no logging and **no
  message**. A user who passed `--log-file /var/log/artm.log` without permission gets
  silence, and then debugs an empty file. Report on stderr and exit non-zero for an explicit
  `--log-file` (it was asked for); warn for a configured one.
- `:194–196` — an unrecognised `daemon.log_level` becomes `info` silently. The comment says
  *"a typo should cost the default rather than silence"*, but there is no warning, so it
  costs silence too. Emit a `Loaded::warnings` entry; `bf8cf7f` means that now reaches the
  user.

**Tests.** With both a file and the flag, a log line lands in both sinks; an unwritable
explicit `--log-file` exits non-zero and says why; a bad `log_level` produces a warning.

---

## 17. Immediate resize, and correct the README · S3 · `XS` (~50 lines)

**Missing:** resize is noticed by re-measuring on a 100 ms tick. `README.md:299–306` says
`SIGWINCH` is impossible *"because `rustix`'s `sigaction` is `unsafe` and this tree forbids
`unsafe` outside `artm-pty`"*. The constraint is real; the conclusion is not —
`signal_hook::flag::register` is a **safe** function, the unsafety being encapsulated in the
lower `signal_hook_registry` layer, and the handler only sets an `AtomicBool`, which is what
makes it sound. The returned guard unregisters on drop.

**Affected code.** `README.md:299`, `crates/artm/src/attach.rs` (the poll loop),
`Cargo.toml` (one new dependency — the workspace has no `signal-hook` today; `tokio`'s
`signal` feature at `Cargo.toml:57` is the daemon's, not the client's).

**Implementation.** Register a flag for `SIGWINCH`, check it in the existing poll loop, and
keep the tick as the backstop. Cost: one dependency, no `unsafe` in this tree, and README
item 2's claim can be rewritten rather than deleted — the honest version is *"resize is on a
tick; a flag would make it immediate and nothing prevents it"*.

**Tests.** Hard to test without raising the signal; assert instead that a set flag is
consumed by the loop and triggers exactly one re-measure.

---

## 18. Smaller things · S3 · `XS` each

| What | Where | Fix |
|---|---|---|
| `artm new` prints `created work` and no verb | `cli.rs:578` | `created work (artm attach work)` — closes the loop for the first-run user |
| No way to generate a starting config | `cli.rs:388` `ConfigVerb` has only `Dump` | Add `config init` (write a commented default, refusing to clobber) or `config dump --defaults`, so `docs/examples/config.toml` ships with the binary rather than only in the repo |
| `human_bytes` is coarse | `cli.rs:558` | One decimal below 10 units, so 1.0→1.9 MiB does not read as `1MiB` throughout. The existing test (`:2358`) pins `1023B` and `1GiB`, so it changes with the code |
| `keys check` cannot check a mode | `cli.rs:1154` | Honest already — *"no problems (no pane attached, so no reserve list was checked)"*. Add `--mode`, or dump the reserve list it *would* check: whether their editor gets its keys is the actual question |
| Overlays carry no timestamps | `views.rs:118` `absorb`, `dash.rs:164/184` | **`Event.ts_ms` already exists** (`artm-proto/src/event.rs:361`) and both paths discard it. Prefix `HH:MM:SS`; ISO-8601 UTC in any `--json`. Note the workspace has no date crate, so UTC is ~10 hand-rolled lines (`dash.rs:310` `human_ms` is the precedent) and local time would need a dependency |
| `Exit::describe` is bare for two variants | `attach.rs:239–240` | `Detached`'s line is the model — *"detached; the runs keep going (`artm ls` to see them)"*. `SessionKilled` and `DaemonStopped` get the same treatment: what ended, and what survived |

---

## Suggested order

Within each band, top-down.

1. **Cheap and user-visible now** — item 3 (too-small terminal, removes an apparent hang),
   item 13 (`artm version`), item 7 (note lifetime), item 9 (`Q` confirmation), item 16
   (`--log-stderr`), item 12's step 1 (`artm wait`'s exit code), item 18's one-liners.
2. **The foundation** — item 4 (`fit`). Items 6 and 10 want it, so it comes before them.
3. **The product's reason to exist** — item 1, Half A (client bell + OSC) before Half B.
4. **The status row** — item 6, then item 5 on top of its width budget.
5. **Teaching the keyboard** — item 8 (160 descriptions), item 10 (wrap and words).
6. **The gate** — item 2 (`trust` shows, asks, lists, revokes).
7. **Scriptability and packaging** — item 11, the rest of item 12.
8. **Polish** — items 14, 15, 17.

Item 1 Half B is the only `L` and the only piece needing a daemon-side rate limiter; nothing
else here blocks on it.
