# artm — code review: usability and user experience

**Date:** 2026-12-15T01:28Z · **Scope:** whole tree, read as a user-facing product
**Reviewer brief:** usability, clarity, discoverability, and UI features worth adding.
Correctness bugs are out of scope except where the bug *is* a usability failure.

---

## Summary

The deliberate UX work in this tree is unusually good and should be said first, because
most of what follows is about gaps rather than mistakes. Three things in particular are
better than almost anything in this product category:

- **`status::RowStatus::glyph` gives every one of the ten statuses a distinct glyph**, and
  `paint.rs:1615` is a test that asserts they stay distinct with colour stripped. The
  colour table in `RowStatus::colour` is then a *function of the terminal's background*,
  with bright yellow dropped to plain yellow on light terminals and the quiet states
  taking no colour at all. This is the right answer and almost nobody ships it.
- **Every refusal names the thing to do next.** `start_daemon` says `artmd --session <name>
  --log-stderr`; `resolve_session` lists the sessions that do exist; `render_worktrees`
  prints *every* refusal reason rather than one at a time; `trust::explain` names
  `artm trust <path>`.
- **The which-key panel reads the keymap rather than a written-down list** (`help.rs`), so
  a rebound leader moves the whole menu. That is the only design that does not drift.

What the review found is that the product's **attention path is complete on screen and
absent everywhere else**, that a cluster of configuration keys are **accepted and inert**,
and that **all client-side text layout counts characters rather than display columns**.
Those three, plus the trust gate's blind approval, are the findings worth acting on.

Severity key: **S1** a user hits this and is stuck or misled · **S2** a user hits this and
is annoyed or has to guess · **S3** polish.

---

## S1 — The notification subsystem is configuration with no implementation

**Where:** `crates/artm-config/src/schema.rs` (`NotifyConfig`), `docs/examples/config.toml:119`

`NotifyConfig` is fully specified and has considered defaults:

```rust
on: vec![AwaitingInput, Failed, Stalled],
command: vec!["notify-send", "-a", "artm", "${title}", "${body}"],
min_interval: Millis(10_000),
coalesce: true,
bell: Some(TaskState::AwaitingInput),
title: "artm: ${session}/${pane} ${state}",
body: "${label} (${duration})",
```

`grep` finds **no consumer anywhere in the workspace**. Nothing reads `notify.on`, nothing
runs `notify.command`, nothing honours `notify.bell`, and nothing substitutes `${title}`.
`docs/examples/config.toml` ships a `[notify]` block, so a user will configure it, see
`artm config dump` echo it back, and get silence for ever.

The pane bell is the same story one layer down: `mirror::Mirror::take_bell` exists and is
documented as existing so a caller "rings once per bell rather than per frame" — and has
no non-test caller. `attach.rs:1380` turns `DaemonMsg::PaneBell` into the status-row note
`"bell in pane 4"` and never rings anything.

**Why this is S1.** The README's own framing is that artm exists to tell you an agent is
waiting on you — `workbench.rs` calls `AwaitingInput` "the state the whole product exists
to surface". On screen it does that superbly. The moment the user looks at another window,
artm has no channel at all: no bell, no OSC, no `notify-send`. The one feature that makes
a long-running agent harness usable is the one feature that is configuration only.

**Recommended fix, in two layers:**

1. **In-terminal, zero dependencies.** On a transition into a state in `notify.on`, emit a
   `BEL` (when `notify.bell` matches) and an OSC notification from the *client*, so it
   reaches the terminal the user is actually in front of — the same argument that already
   won for OSC 52 in `artm-term/src/clipboard.rs`. Kitty documents OSC 99 as its native
   extensible notification code and also accepts the legacy iTerm2-style OSC 9; OSC 777
   (`ESC ] 777 ; notify ; title ; body`) is the sequence most widely reported for other
   terminals. Because nothing replies to any of them, use the same honesty `clipboard.rs`
   already uses: say what artm *sent*, not what the terminal did.
2. **Out-of-terminal.** Run `notify.command` from the **daemon**, which is where the state
   transition is known and which survives detachment — the whole point being a notification
   you get when no client is attached. `min_interval` and `coalesce` are already in the
   schema; honour both. The existing hook machinery in `artmd/src/hooks.rs` (blocking
   thread, argv, no D-Bus dependency) is the right shape to reuse rather than a new path.

**Until it is implemented**, add `notify.*` to an inert-key warning (see S1 below) so the
documentation and the behaviour stop disagreeing.

---

## S1 — Accepted-and-inert configuration keys, with no warning

**Where:** `crates/artm-config/src/schema.rs` (`UiConfig`), `crates/artm/src/attach.rs:4246`

`UiConfig` declares twelve keys. Four are honoured (`mouse`, `scrollback_lines`,
`scrollback_bytes_max`, `frame_interval`). **Eight are not read by anything:**

| Key | Status |
|---|---|
| `status_left`, `status_center`, `status_right`, `status_position`, `status_interval` | inert — `Attachment::status_line` is hardcoded |
| `pane_border`, `pane_title` | inert — `paint.rs` hardcodes the frame and title |
| `true_color` | inert — `TermCaps::from_env` reads `$COLORTERM` instead |

`docs/examples/config.toml` documents `status_right = "{runs} {worktree}{dirty}
{time:%H:%M}"` as though it worked. A user sets it, `artm config dump` prints it back, and
the status row never changes. There is no error, no warning, and nothing in `--help`.

**This project already has the right mechanism and should extend it.**
`artm_config::UNREACHED_HOOK_POINTS` exists precisely so that a hook on a point nothing
reaches becomes a load-time warning, and `lib.rs:548` asserts the list is now empty. Add
the same for settings:

```rust
/// Keys the schema accepts and nothing yet honours. A warning, not a refusal:
/// a config written for a later artm must still load.
pub const INERT_KEYS: &[&str] = &[
    "ui.status_left", "ui.status_center", "ui.status_right",
    "ui.status_position", "ui.status_interval",
    "ui.pane_border", "ui.pane_title", "ui.true_color",
    "notify.on", "notify.command", "notify.bell",
    "notify.min_interval", "notify.coalesce", "notify.title", "notify.body",
];
```

…emitted as a `Loaded::warnings` entry when the *user* set the key (not when it is a
default), and asserted empty by a test the day each one lands. `deny_unknown_fields` already
catches a typo; this catches the subtler and more annoying case of a key that is spelled
right and does nothing.

---

## S1 — Configuration warnings never reach an attached user

**Where:** `crates/artm/src/main.rs` (`attach`), `crates/artm/src/cli.rs:1132`

`load_config()` returns `Loaded { config, keymap, warnings, .. }`. In the whole client,
`loaded.warnings` is read in **exactly one place**: `artm config dump`.

The `attach` path in `main.rs` calls `artm::cli::load_config()?`, hands `&loaded` to
`Attachment::new`, and drops the warnings on the floor. Which means:

- *"ignoring untrusted project config `/repo/.artm/config.toml`; run `artm trust /repo` to
  load it"* — the recovery sentence the trust gate was built around — is **never seen** by
  the user who typed `artm`. The daemon logs it to a file (or, by default, nowhere).
- *"project config changed since it was trusted; re-run `artm trust`"* — same.
- *`dangling_default_harness`* — the user's `defaults.harness = "codex"` names nothing, so
  the agent pane stays empty for ever, and the explanation is in a log file.

A user's entire project configuration can be silently ignored with nothing on screen
saying so. The gate's design is right; its feedback channel is missing.

**Fix:** carry `warnings` into `Attachment` and surface them. Two cheap options, best used
together: (a) seed `self.note` with the first warning and a count (`"project config ignored
— `<C-Space> ?` … (2 warnings)"`), and (b) make them the `EventLog` overlay's first rows,
since that overlay already exists and already means "things artm wants to tell you". For
the non-attach verbs, print them to **stderr** before the command's own output, which keeps
stdout a clean machine contract.

---

## S1 — `artm trust` approves a project config without showing it

**Where:** `crates/artm/src/cli.rs` (`Verb::Trust` arm), `crates/artm-config/src/trust.rs`

`trust.rs`'s own doc states the stakes exactly: a project layer that gets through "could
choose the **model**, point the **credential** at a command of its choosing, open a hole in
the **sandbox**, or name a **shell rc file** that is sourced as code."

The CLI that grants it does this:

```rust
let contents = std::fs::read(&file)?;
store.approve(&file, &contents, *allow_exec, now_ms());
store.save(&paths.trust_file())?;
out.line(&format!("trusted {}{}", file.display(), …))
```

Read the bytes, hash them, write the grant, print one line. **The user is never shown what
they approved, and is never asked.** `artm trust /some/cloned/repo --allow-exec` is a
single non-interactive command that hands a repository the credential command and the
sandbox profile, and the only output is `trusted …`.

This is a usability failure before it is a security one: the user cannot make the decision
the gate exists to ask them to make. Compare `direnv allow` (which at least tells you to
look), VS Code workspace trust (which shows the folder and what trust grants), and `mise
trust` (which prints the file).

**Fix:**

1. **Print what is being approved** before approving it — the file's contents, or at
   minimum the keys it sets that appear in `EXEC_KEYS`, which `trust.rs` already enumerates
   with a table of *what a repository would gain* from each. That table is excellent and the
   user should see the rows that apply to them.
2. **Ask, when stdin is a tty.** `y`/`N`, defaulting to no. `--yes` for scripts, and keep
   the current non-interactive behaviour behind it so CI does not break.
3. **On a re-trust, show a diff**, not just the fact that the digest moved. The digest
   changing is the interesting moment and the user currently gets the least information
   exactly then.

**Also missing, and needed for the same reason:** there is no way to see or undo trust.
`Verb::Trust` is the only trust verb. Add `artm trust --list` (path, exec-allowed, when
approved) and `artm trust --revoke <path>` / `artm untrust`. Right now the only way out of
a grant is to hand-edit the trust file, and nothing tells the user where it is.

---

## S1 — A terminal below the minimum size freezes with no explanation

**Where:** `crates/artm/src/attach.rs:3938` (`paint`)

```rust
if self.bench.rects(self.screen).is_err() {
    self.needs_paint = false;
    self.note = format!("the layout needs at least {}x{}; this terminal is {}x{}", …);
    return Ok(());
}
```

The comment above it says "the previous frame stays, and the note says what happened." The
note **cannot** say what happened: `self.note` is only rendered by `status_line()`, which is
called further down this same function, after the early return. So on a terminal narrower
than 62 columns or shorter than 10 rows, artm sets a message nobody will ever see and stops
drawing. What the user gets is a frozen, now-misaligned screen and no indication that artm
is alive, is aware, or wants anything.

This is reachable by dragging a window edge, splitting in the outer multiplexer, or opening
artm in a side panel — all common.

**Fix:** draw *something*. The screen is at least 1×1, so write a single clipped line —
`artm needs 62x10 (now 40x12)` — straight to the backend and clear the rest. If even that
is refused, clear the screen rather than leaving a corrupted frame; the current behaviour
is indistinguishable from a hang. Keep the note as well, for when the terminal grows back.

---

## S1 — All client-side layout counts characters, not display columns

**Where:** `paint.rs:414`, `help.rs:350`, `picker.rs:228`, `prompt.rs:355,408`,
`status.rs:512`, `tree.rs:289,315`

Every truncation and every pad in the client is `s.chars().take(width)` and
`" ".repeat(width - chars().count())`, and `draw_panel` writes **one `Cell` per `char`**
into consecutive columns. `unicode-width` and `unicode-segmentation` are both already
workspace dependencies — `artm-grid` uses them for cell content — and nothing in the client
does.

Consequences, all reachable from text artm does not control:

- **A wide character shifts the rest of the row one column right and overflows the rect.**
  A pane title (set by the program in the pane via OSC 0), an agent label (typed by the user
  into `run.set_label`, or passed as `--label`), a branch name, or a worktree path
  containing CJK or an emoji will push the sidebar's row past its frame and over the view
  pane, or push the frame's right border off the edge. `paint.rs:414` takes `rect.w` *chars*
  into a `rect.w`-*column* rect, so the overflow is by construction.
- **Combining marks under-fill.** `é` as `e` + U+0301 counts as two characters and zero
  extra columns, so the row comes up one column short and the highlight in `picker.rs`
  stops before the row ends.
- **Emoji ZWJ sequences get cut in half.** `chars().take(n)` will happily split a flag or a
  family emoji between its scalars, which renders as garbage or as a different emoji.
- **`sanitize` strips control characters but not bidi controls.** A label containing U+202E
  (RIGHT-TO-LEFT OVERRIDE) reverses the rest of the row, and labels are user- and
  model-supplied.

**Fix:** one helper, used everywhere:

```rust
/// Clip `s` to at most `cols` display columns, never splitting a grapheme,
/// and pad to exactly `cols`. Returns short rather than splitting a wide
/// cluster that straddles the boundary.
fn fit(s: &str, cols: usize) -> String
```

built on `UnicodeSegmentation::graphemes(true)` + `UnicodeWidthStr::width`, measuring **per
grapheme cluster, not per codepoint**. Then make `draw_panel` and `cells_of` advance by the
cluster's width and write a continuation blank for the second column of a wide cluster,
which is what `artm-grid` already does for pane content. Add U+202A–U+202E and
U+2066–U+2069 to `sanitize`'s filter.

Two known traps worth encoding as tests: variation selectors (VS15 → 1 column, VS16 → 2)
are mishandled by width tables, and ambiguous-width characters (U+2460 and friends) differ
between `wcwidth` and CJK modes — pick `wcwidth` and say so.

The project has a test asserting the glyph vocabulary survives colour being stripped. The
natural companion — *the sidebar survives a label with a wide character in it* — does not
exist yet, and should.

---

## S2 — The attention channel is on screen only, and unlabelled

**Where:** `crates/artm/src/attach.rs:4246` (`status_line`), `status.rs` (`Roster::summary`)

The status row leads with `INSERT ◐0 ●2 · work · …`. For a user who has not read
`status.rs`, `◐0 ●2` is two glyphs and two numbers with no key. There is no legend
anywhere in the product, and no hint that `<C-Space> ?` would explain the keyboard.

Zellij's most-cited advantage over tmux is exactly this: a status bar that names the keys
available in the current mode, where tmux's is purely informational. artm has built the
better *panel* (`help.rs` reads the live keymap, which Zellij's preset-based bar does not)
and then given the user no pointer to it.

**Fix, cheapest first:**

1. Append `· <C-Space> ? keys` to the status row, rendering the **resolved** leader from
   `keymap.leader` rather than the literal string — `help.rs` already proves that is the
   only non-drifting way to name a key. Drop the hint once the panel has been opened in
   this attachment, so it is onboarding rather than furniture.
2. Label the counts when the width allows: `2 waiting · 3 working`, falling back to
   `◐2 ●3` when it does not. Right-size this with the same width budget as item 4 below.
3. Add a legend to the which-key panel's footer, or a `<leader> ?` second page listing the
   ten status glyphs with their words. The vocabulary is a closed set (`RowStatus::ALL`),
   so the legend can be generated from it and cannot go stale.

Related: `paint.rs`'s empty-view copy says *"select an agent on the left — `<leader> n`
jumps to one that is waiting"*, with `<leader>` as a literal. That is the first sentence a
new user reads, and it names a key by a name only the configuration uses. Interpolate the
resolved leader here too.

---

## S2 — The status row silently truncates the segments that matter most

**Where:** `attach.rs:4246`, `artm-term/src/compositor.rs:390`

`status_line` builds one flat `String` and the compositor writes it with `write_str(0, row,
text, style)`, which stops at the right edge. Segments are appended in this order:

`mode · roster · session · tabs · turn · focus:lease · scrolled · lagged · pending · note`

So the **last** things appended are the first things lost at narrow widths — and they are
`"events were dropped"`, the half-typed chord, and `self.note`, which is the client's only
channel for *what just happened*. On an 80-column terminal with a session name, a tab list
and a lease description, the note is frequently off the end. Every refusal message in the
attach loop (`"{chord} is bound to nothing here"`, `"the agents pane takes no typing;
press l to focus the view"`, `"this is the session's only tab …"`) goes through `note`.

The comment defends the ordering on the grounds that the volatile segments are "the ones
worth losing to a clip". That has it backwards: the tab list is re-derivable by looking at
the screen; the note is the only copy of a sentence the user needs *now*.

**Fix:** build the row from prioritised segments with a width budget, not by concatenation.
Priority, highest first: `note` → `pending` → `lagged` → `mode` → `roster` → `scrolled` →
`focus:lease` → `tabs` → `session` → `turn`. Drop whole segments, lowest priority first,
until it fits; mark what was dropped with a trailing `…` rather than cutting mid-word. If
the note alone exceeds the width, give it the whole row — a user who just pressed a key
cares about nothing else that frame.

---

## S2 — A note has no lifetime, so stale feedback reads as current

**Where:** `attach.rs:753` (`note: String`)

`self.note` is a plain `String`, cleared on some paths and overwritten on others. Nothing
expires it. `"bell in pane 4"` from ten minutes ago sits on the status row looking exactly
like a message from the keystroke just pressed, and the user has no way to tell the two
apart. This is the single most common complaint about status-line messaging in TUIs.

**Fix:** make it `Option<(String, Instant)>` and either expire it after ~5 s (requiring a
repaint on expiry, which the 100 ms tick already provides) or render its age when it is
older than a couple of seconds. Expiry is the better default; it also frees the width
budget in the finding above most of the time.

---

## S2 — The which-key panel shows action identifiers, not prose

**Where:** `crates/artm-config/src/keymap.rs:663` (`DEFAULT_BINDINGS` resolution),
`crates/artm/src/help.rs` (`describe`)

`help.rs::describe` uses a binding's `desc` when it has one and otherwise de-punctuates the
action name. All **160** built-in bindings are inserted with `desc: None`:

```rust
for (mode, keys, action, when) in DEFAULT_BINDINGS {
    map.bindings.insert((m, chord), Binding { action: …, desc: None, … });
}
```

So the panel that exists to teach the keyboard reads:

```
n     agent focus next awaiting
s     pane split rows
S     pane split rows agent
=     pane equalize
```

The module doc rejects "a table of prose per action" because it "would be stale the first
time somebody adds an action without remembering it exists". That argument is right about a
*separate* table and wrong about the fix: put the description in `DEFAULT_BINDINGS` itself,
as a fifth tuple element. Then it cannot drift (it is the same row), a new binding cannot be
added without filling it in (the tuple will not compile), and a user's `desc` still wins.
`"jump to the next agent waiting on you"` is worth a great deal more than
`"agent focus next awaiting"` to the person reading the panel for the first time.

`artm keys list` gets the same benefit for free, and should gain a `desc` column.

---

## S2 — `Q` kills a session with no confirmation; `d` asks about the same thing

**Where:** `keymap.rs` `DEFAULT_BINDINGS` (`("normal", "Q", "session.kill", …)`),
`attach.rs:2343`, `attach.rs:3536` (`close_selected`)

`d` on a project row in the sidebar opens a `Confirm` — *"kill project web — 3 agents, 2
shells?"* — and the reasoning behind it (`attach.rs:3532`) is exactly right.

`Q` in normal mode does the same thing with one keystroke and no question:

```rust
"session.kill" => match self.session {
    Some(session) => {
        self.client.request(&ClientMsg::KillSession { session })?;
        self.exit = Some(Exit::SessionKilled);
    }
```

The tree has already reasoned itself to the right rule once — the commit that took `d` off
the detach says "two keys a letter apart, one of them destructive, is a trap whichever way
round you learn them." `Q` is worse than that was: `q` is bound to *leave this mode* in five
different modes (`copy`, `visual`, `visual-line`, `visual-block`, `pane-resize`), so the
muscle memory being trained is "press q to get out", and the shifted neighbour of that key
destroys every agent in the project.

**Fix:** route `session.kill` through the same `Confirm` and the same `describe_project`
that `d` uses. The case for a confirmation does not depend on which key asked, and
`close_selected` already makes a dead project close without a question, so a user with
nothing running pays nothing.

While there: `x` (`pane.close`) kills a pane's child with no question either, where `d` on
the same pane asks via `describe_pane`. Same inconsistency, lower stakes — but `close_others`
(`o`, one key from `x`) already spares panes with runs in them, which shows the policy is
understood; it just is not applied uniformly.

---

## S2 — A confirmation's question is truncated mid-sentence

**Where:** `crates/artm/src/prompt.rs:355` (`Confirm::panel`), `attach.rs:3580`

```rust
let width = usize::from(area.w).saturating_sub(4).clamp(1, FIELD_COLS); // FIELD_COLS = 60
let mut line: String = self.question.chars().take(width).collect();
```

with the comment "the caller composes the text short enough to read". The caller does not.
`close_selected`'s escalation question is:

```
pane pane:7 is my-service's only pane, so closing it ends the project. Kill my-service?
```

88 characters, clipped to 60, so what the user is asked to confirm is:

```
pane pane:7 is my-service's only pane, so closing it ends th
```

The sentence loses the verb, the consequence and the question mark. This is the one dialog
in the product where the text is load-bearing, and the longest question is the one most
likely to be cut — it is long precisely *because* the consequence is larger than the row the
user pressed `d` on.

**Fix:** wrap rather than clip. `Panel::boxed` already takes a `&[String]`, so a two- or
three-line body costs nothing structural; wrap on word boundaries at the panel width and let
the box grow. Keep the clip as the floor for a screen too small to wrap into.

Two smaller things in the same code path:

- `describe_agent` formats the state with `{state:?}` — Rust's `Debug` — so the dialog says
  `kill agent fix-parser — AwaitingInput?` while every other surface in the product says
  `awaiting_input` (`TaskState::as_str`) or `awaiting_input (derived)`
  (`StateGlyph::describe`). This is the "two tables for one closed set" failure the
  `status.rs` module doc warns about, in prose instead of glyphs. Use `StateGlyph::describe`.
- `Confirm`'s hint is `"y confirms · <CR>/<Esc> cancels"`. Making `<CR>` a *cancel* is a
  defensible choice for a destructive dialog and it is at least stated — but it is the
  opposite of what `Prompt` does three lines away (`"<CR> accepts · <Esc> abandons"`), and a
  user who has just learned the prompt will press `<CR>` to confirm. Consider
  `y`/`n` only, with `<CR>` doing nothing and the hint saying so, so there is no key whose
  meaning flips between the two boxes.

---

## S2 — No shell completions

**Where:** `crates/artm/src/cli.rs`, `crates/artm/Cargo.toml`

artm has 13 verbs, 6 of them with subcommands, and arguments that are *names the user cannot
be expected to remember*: session names, `[[harness]]` entry names, worktree ids in a
`wt:3` format, and nine run-state words for `--state`. There are no completions for any
shell, and no `clap_complete` dependency.

This is the single highest ratio of usability gained to work done in the whole report.
`clap_complete` is a derive-compatible drop-in for a `clap` CLI, and recent releases support
**dynamic** completion through `CompleteEnv::with_factory(...).complete()`, called at
startup — which matters here because the valuable completions are the live ones: the
sessions this daemon actually has, the harnesses this config actually defines, the worktree
ids `artm worktree ls` would actually print. Note that the dynamic module sits behind the
`unstable-dynamic` feature, so pin the version.

Static completions for verbs and flags are worth shipping even without that: generate them
at build time into the release tarball and the Nix derivation, which already install two
binaries and could install three completion files for nothing.

**While there:** `clap-mangen` generates a man page from the same `Parser`, and the tarball
currently ships no `artm.1`. For a daemon-plus-client pair that people will run under
systemd, a man page is the documentation users look for first.

---

## S2 — Nothing machine-readable, and one exit code decided by a string match

**Where:** `cli.rs::render_sessions`, `render_agents`, `render_worktrees`,
`render_provider`; `crates/artm/src/main.rs`

`artm ls` is tab-separated with a header, with a comment explaining — correctly — that the
thing a user does with it is pipe it at `awk`. But the format is inconsistent across the
verbs that are *more* likely to be scripted:

| Verb | Separator | Header |
|---|---|---|
| `artm ls` | tab | yes |
| `artm agent ls` | space | no |
| `artm worktree ls` | space | no |
| `artm provider check` | tab, two columns | n/a |

Space-separated and header-less means `artm agent ls \| awk '{print $3}'` breaks the moment
a label contains a space — and labels are free text (`--label`, `run.set_label`). The
`STATES` column in `artm ls` is glyphs (`◐2 ●1`), which no script can usefully match and no
`TERM=linux` console can render.

Current CLI guidance is consistent on the shape of the fix: keep stdout for primary output
and send messages and warnings to stderr; detect whether stdout is a terminal; and offer
`--plain` (stable, line-based) and/or `--json` when the pretty form would break parsing,
with `--json` treated as the stable contract while human output stays free to evolve.

**Recommended:**

- `--json` on `ls`, `agent ls`, `worktree ls`, `provider check`, `wait`, and `keys list`.
  `serde_json` is already a dependency and `artm-proto`'s summary types already derive
  `Serialize` — this is mostly plumbing, and `Output::buffer` means every one of them stays
  unit-testable.
- Give `agent ls` and `worktree ls` a header and tab separators, so the three listings agree.
- An ASCII fallback for the `STATES` column (see S3 on glyphs), or `--plain` spelling the
  state words out.
- Honour **`NO_COLOR`** (and `--color=auto|always|never`). Nothing in the tree reads it. The
  convention is near-universal now, and this codebase has already done the harder half of
  the work: `RowStatus` is legible with colour stripped, by test. Disabling colour is three
  lines on top of that, and `--json` should force it off.

**The exit code is the sharp edge here.** `main.rs` decides on 124 like this:

```rust
if matches!(cli.verb(), Verb::Wait(_)) && e.to_string().contains("timed out") {
    return ExitCode::from(124);
}
```

`artm wait` is *the* scripting verb — its whole purpose is to be waited on by a shell — and
its contract with that shell is a substring match against a human-readable error message.
Any rewording of any error that reaches this path silently turns a timeout into exit 1, and
a script that was polling correctly starts reporting failures. Carry the timeout as a
variant or a flag on the `WaitResult` path instead, and add a test that asserts the code
rather than the sentence.

---

## S2 — `artm version` does not exist, though the code says it does

**Where:** `crates/artm/src/cli.rs:6`

The module doc opens with: *"`artm config dump --origin`, `artm keys check`, `artm trust`
and `artm version` are complete and work today."* There is no `Version` variant in `Verb`.
`artm version` gets `error: unrecognized subcommand 'version'`.

`git`, `cargo`, `docker`, `kubectl` and `tmux` all accept the bare word. Add
`Verb::Version` (printing the same string as `--version`, plus the protocol major/minor,
which is the fact a user actually needs when a client and daemon disagree) and fix the doc.

---

## S3 — Unicode glyphs with no ASCII fallback

**Where:** `crates/artm-term/src/render.rs:18` (`TermCaps`), `status.rs`, `help.rs`

`TermCaps` detects truecolor, synchronized output, the kitty keyboard protocol, mouse and
scroll regions. It has no notion of whether the terminal can render the glyphs artm uses —
`◐ ◆ ● ○ ✓ ✗ ◦` plus box drawing — and there is no ASCII mode. On a Linux VT (`TERM=linux`),
in a non-UTF-8 locale, or in a terminal whose font lacks the geometric shapes block, the
central signal of the product degrades to replacement boxes, and the frame drawing to
garbage.

The project's own standard makes this an obvious gap rather than a nitpick: there is a test
asserting every status is distinguishable *with colour stripped*. The same argument applies
one layer down — the sidebar should be legible with *Unicode* stripped.

**Fix:** add `unicode: bool` to `TermCaps`, inferred from `$TERM` and from `$LC_ALL` /
`$LC_CTYPE` / `$LANG` containing UTF-8, overridable by `ui.glyphs = "unicode" | "ascii"`.
Give `RowStatus` an `ascii_glyph()` whose ten values are distinct (`! * > + . ~ v x k ?`
with the two attention states first), keep the existing distinctness test running over both
tables, and fall back to `- | +` for frames.

---

## S3 — The picker cannot be filtered

**Where:** `crates/artm/src/picker.rs`

The picker is good — a choice is an id rather than an index, paging has no second copy of
"where are we", `<CR>` on an empty list closes it, and the footer says `3 of 47 · page 1 of
10`. What it has no answer for is 47 rows: `j` forty times, or page through ten boxes.

Typeahead filtering is the expected affordance for a list picker now (fzf, telescope,
Zellij's session manager). The pieces are already in this crate: `Prompt` is a working line
editor with its own capture discipline, and `Picker::rows` is a `Vec<Row>` with text labels.
A `filter: String` on the picker, narrowing `rows` by a case-insensitive substring (plain
substring, not fuzzy — subsequence matching is a second ranking system to explain), with the
filter shown in the caption and the footer counting `3 of 47 (12 shown)`, is a small amount
of code for the thing that turns the picker from workable into fast.

---

## S3 — `artmd --log-stderr` is ignored when a log file is configured

**Where:** `crates/artmd/src/main.rs` (`init_logging`)

The flag's help says *"Log to stderr **as well as** to the configured log file."* The code
does one or the other:

```rust
if let Some(path) = … {
    … .try_init();
    return;          // ← stderr never reached
}
if stderr { … }
```

This bites on the exact recovery path the client sends users down. `start_daemon` fails with:

> started `artmd` and it did not bind … Run it in a terminal to see why: `artmd --session
> work --log-stderr`.

A user with `daemon.log_file` set in their config follows that instruction and sees nothing
at all. **Fix:** compose two layers (`tracing_subscriber`'s `Layer` stack, or two writers via
`with_writer(file.and(std::io::stderr))`) so the flag means what it says. Also make
`--log-stderr` imply "even if a file is configured" in the help text.

Two neighbouring silent failures in the same function, both in the client's copy too:

- If the log file cannot be opened, `init_logging` returns with no logging and **no
  message**. A user who passed `--log-file /var/log/artm.log` without permission gets
  silence, and then an empty file is the thing they debug. Report it on stderr and exit
  non-zero for an explicit `--log-file` (it was asked for), warn for a configured one.
- An unrecognised `daemon.log_level` silently becomes `info`. The comment says "a typo
  should cost the default rather than silence" — but there is no warning either, so it costs
  silence too. Emit a `Loaded::warnings` entry.

---

## S3 — `SIGWINCH` is listed as impossible, and is not

**Where:** `README.md` ("What is missing", item 2), `crates/artm/src/attach.rs`

The README says a resize is noticed by re-measuring on a 100 ms tick "because `rustix`'s
`sigaction` is `unsafe` and this tree forbids `unsafe` outside `artm-pty`".

The constraint is real; the conclusion is not. `signal_hook::flag::register(SIGWINCH,
flag)` is a **safe** function — the unsafety lives in the lower `signal_hook_registry`
layer, which the `flag` and `iterator` APIs encapsulate; callers use them with no `unsafe`
block, and the returned guard unregisters on drop. The handler only sets an
`AtomicBool`, which is what makes it sound.

The user-visible cost today is up to 100 ms of wrong-sized, wrapped, misaligned screen on
every resize — most visible when dragging a window edge, where it is continuous. Registering
a flag and checking it in the existing poll loop would make resize immediate while leaving
the tick as the backstop, and would cost one dependency and no `unsafe` in this tree.

Worth noting too: `MouseMode`, `Appearance` and the capability probes all suggest this
client is willing to ask the terminal things. A resize is the one it currently guesses at.

---

## S3 — Smaller things, grouped

- **`artm new` does not say how to use what it made.** It prints `created work` and stops.
  One more clause — `created work (artm attach work)` — closes the loop for the first-run
  user, who has just been handed a name and no verb.
- **No way to generate a starting configuration.** `docs/examples/config.toml` is good and
  is in the repository, not in the user's hands. `artm config init` (write a commented
  default to `~/.config/artm/config.toml`, refusing to clobber) or `artm config dump
  --defaults` would mean the documentation ships with the binary. Zellij's `setup
  --dump-config` is the pattern.
- **`human_bytes` floors to a whole unit**, so `artm ls --mem` reports `1023KiB` for
  1 048 575 bytes and `0B`… no, `999B` — the floor is right, but the precision is coarse
  enough that a session growing from 1.0 MiB to 1.9 MiB reads as `1MiB` throughout. One
  decimal place below 10 units (`1.9MiB`) is the usual fix and keeps the column narrow.
- **`artm keys check` says "no problems (no pane attached, so no reserve list was
  checked)"** — honest and good. It would be better still if it could take a `--mode` or
  dump the reserve list it *would* check, since the thing users want to know is whether
  their editor will get its keys.
- **The event log and dashboard overlays carry no timestamps** (`views.rs`, `dash.rs`).
  `artm dash` is explicitly described as "cheap enough to leave open", and a stream a user
  leaves open for hours with no clock on it cannot answer "when did that happen". Prefix
  each line with `HH:MM:SS`, and use ISO-8601 UTC in any `--json` form.
- **`Exit::describe` for `Detached` is excellent** (`"detached; the runs keep going (`artm
  ls` to see them)"`). `SessionKilled` and `DaemonStopped` are bare. Give them the same
  treatment: what was ended, and what survived.

---

## Libraries and features worth adopting

Ranked by value per unit of work. None of these ask the project to give up its hand-rolled
terminal layer — the recommendations are deliberately scoped to places where a dependency
replaces *missing* behaviour rather than working behaviour.

| What | Crate / mechanism | Buys | Cost |
|---|---|---|---|
| Shell completions | `clap_complete`, `CompleteEnv` (dynamic; `unstable-dynamic`) | completion of verbs, flags, **live** session / harness / worktree names | one build-dep; pin the version |
| Man page | `clap-mangen` | `man artm` from the existing `Parser`; a release artefact users expect | one build-dep |
| Column-correct layout | `unicode-width` + `unicode-segmentation` | fixes every truncation and pad in the client | **already workspace deps** |
| Immediate resize | `signal-hook` (`flag::register`) | removes the 100 ms resize lag, with no `unsafe` in this tree | one dep; README item 2 closes |
| Desktop notification | OSC 99 (kitty, native) / OSC 9 (iTerm2-style, also accepted by kitty) / OSC 777 (`ESC ] 777 ; notify ; title ; body`) + `notify.command` | the product's core promise when the window is not focused | **none** — bytes on the wire, exactly as OSC 52 already works |
| Machine output | `serde_json` + `--json` | scriptability; a stable contract separate from human output | already a dep |
| `NO_COLOR` / `--color` | none | the de-facto standard; trivial on top of the existing `Appearance` work | none |

Two deliberate non-recommendations, since they are the obvious ones:

- **Not `ratatui`.** The compositor, the two-stage diff and the grid are the product, are
  property-tested, and solve a problem (`compose` over mirrored remote grids plus locally
  composed panes) that a general widget library does not have. Replacing them would be a
  rewrite that bought nothing a user can see. The specific thing worth *borrowing* from that
  ecosystem is its text-measurement discipline, which is the finding above.
- **Not a D-Bus notification crate.** `NotifyConfig`'s comment already made this call — an
  argv template "works under any notification daemon or none" — and it is the right one.
  Implement the argv; do not add `notify-rust`.

---

## Suggested order of work

1. **Make the attention channel real** — bell + OSC notification from the client, `notify.*`
   honoured by the daemon. This is the product's reason to exist and it is currently
   unimplemented. *(S1)*
2. **Stop lying about configuration** — warn on inert keys (`INERT_KEYS` beside
   `UNREACHED_HOOK_POINTS`), and surface `Loaded::warnings` on the attach path and on
   stderr. Two small changes that between them close three S1s. *(S1)*
3. **`artm trust` shows and asks**, and gains `--list` / `--revoke`. *(S1)*
4. **Draw something on a too-small terminal.** Three lines, removes an apparent hang. *(S1)*
5. **One `fit()` helper, used by every truncation**, plus a wide-character layout test and
   bidi stripping. *(S1)*
6. **Confirm `Q`** through the same path as `d`, and **wrap the confirmation's question**.
   *(S2)*
7. **Prioritise the status row's segments**, and **expire the note**. *(S2)*
8. **Descriptions in `DEFAULT_BINDINGS`**, so the which-key panel speaks English. *(S2)*
9. **`clap_complete` + `clap-mangen` + `--json` + `NO_COLOR`**, and get `artm wait`'s exit
   code off a substring match. *(S2)*
10. Everything under S3, as it comes up.

---

## Sources

- [clap_complete — dynamic completion example](https://docs.rs/crate/clap_complete/4.6.5/source/examples/dynamic.rs) · [`CompleteEnv` / env mode](https://docs.rs/crate/clap_complete/4.5.18/source/src/env/mod.rs) · [`CompleteCommand`](https://docs.rs/crate/clap_complete/4.5.23/source/src/command/mod.rs)
- [kitty — desktop notifications (OSC 99, and legacy OSC 9)](https://sw.kovidgoyal.net/kitty/desktop-notifications/) · [terminal-wg: desktop notification](https://gitlab.freedesktop.org/terminal-wg/specifications/-/issues/13) · [terminal notification protocol comparison](https://cdn.jsdelivr.net/npm/pi-chime@1.2.1/docs/protocols.md) · [ghostty: OSC 99 discussion](https://github.com/ghostty-org/ghostty/discussions/10998)
- [Command Line Interface Guidelines](https://clig.dev/) · [condensed CLI guidelines (stdout/stderr, `--plain`, `--json`, `NO_COLOR`)](https://cdn.jsdelivr.net/npm/@hacxy/skills@0.1.0/skills/create-cli/references/cli-guidelines.md) · [CLI output conventions (`--json` as the stable contract, ISO-8601)](https://tessl.io/registry/testland/cli-output-conventions/files/references/conventions-5-8.md) · [Heroku CLI style guide](https://devcenter.heroku.com/articles/cli-style-guide)
- [unicode-width](https://redirect.github.com/unicode-rs/unicode-width) · [helix: variation selectors and width](https://github.com/helix-editor/helix/issues/6012) · [grapheme-cluster vs per-codepoint measurement (Thai combining marks)](https://github.com/anomalyco/opencode/issues/21712) · [truncation that refuses to split a wide cluster](https://docs.rs/crate/gilt/1.4.0/source/tests/unicode_edge_cases.rs) · [CJK help-text misalignment from `len()`](https://github.com/rust-lang/getopts/issues/7)
- [signal-hook](https://docs.rs/crate/signal-hook/0.3.4/source/README.md) · [`flag::register` for SIGWINCH, no `unsafe` at the call site](https://docs.rs/crate/rusty-pv/0.1.0/source/src/signals.rs) · [`Signals` iterator for SIGWINCH](https://docs.rs/crate/rmux-client/0.1.0/source/src/attach/resize/macos.rs)
- [Zellij FAQ — on-screen shortcuts, `--keybinding-preset unlock-first`](https://zellij.dev/faq/) · [Zellij vs tmux: status bar and session picker](https://jonathansblog.co.uk/tmux-vs-zellij-which-terminal-multiplexer-to-use) · [Zellij: context-aware status bar](https://dev.to/y4shcodes/zellij-a-modern-terminal-multiplexer-built-for-developers-2fhf)
