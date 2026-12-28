# artm-agent — specification

**Status: built, and it has never called a model.** The chat, the composer, the
loop and the state reporting are implemented and tested; the live path — a
terminal, a forked shell in a sandbox, a request to a provider — is assembled
from pieces that are each tested elsewhere and has never been watched working.
See [README.md](README.md).

**The interface section below is implemented** as of 2026-12-15: it opens
before it can fail, it has its own commands, and it renders a kind rather than
a stream. What is drawn can be looked at without a terminal — `cargo run -p
artm-paint -- agent-asking -o /tmp/f.png` composes this crate's real `Ui` and
rasterises the frame — which is how the layout was checked, since `AGENT.md`
rule 5 forbids running this program from a session that matters.

## Scope

One agent: one model, one conversation, one thread of work, in a worktree and a
sandbox of its own, with a **chat** as its interface. It is a process you can
run in a bare terminal, and the thing a multiplexer spawns and herds.

It owns the turn loop, the credential, the sandbox and the worktree for its own
agent. It owns no sessions, no panes and no other agents; the multiplexer owns
those, and this process does not know whether one is watching.

## ADR-0038 — the harness is a process, and its interface is a chat

**Status: accepted.**

**Decision.** artm's own agent runs in its own process, started like any other
`[[harness]]`, and what it shows you is a transcript and a line to type in
rather than a shell.

**Why a process.** [ADR-0030](../../SPEC.md#adr-0030--artm-is-the-harness-not-a-driver-of-harnesses)
made artm the harness, and the daemon grew the turn loop because that was where
the pty was. Three things come from moving it out, and the third is the one that
settles it:

1. **The isolation goes where the agent is.** A process that owns its worktree,
   its sandbox and its shell can be reasoned about on its own and killed on its
   own, and the thing that kills it does not have to know what a turn is.
2. **artm's own agent goes through the same door as everybody else's.** It is a
   configured harness that reports its state
   ([ADR-0036](../artm-proto/SPEC.md#adr-0036--a-harness-reports-its-own-state-artm-never-infers-one)),
   so the multiplexer has one way to herd agents instead of a special case and
   a general case — and it is the general case that rots when there is a
   special one.
3. **There is no turn protocol to design.** `artm-proto`'s
   [ADR-0023](../artm-proto/SPEC.md#adr-0023--reserve-the-turn-protocols-bits-without-designing-its-messages)
   reserved eight feature bits for answering a question, the turn stream and
   the shell lease, and deliberately specified none of it because nobody knew
   what the conversation between client and daemon looked like. With the
   conversation *inside* the harness there is no such conversation to specify:
   this process owns the transcript and the composer, and a multiplexer mirrors
   its pane like any other. The bits stay unspent, and that is a design
   simplification nobody has to maintain.

**Why a chat.** The thing a person does with an agent is talk to it: say what is
wanted, read what it did, answer what it asks. A shell is what the *agent* does
that with, and showing it instead was showing the tool rather than the work. The
transcript is also the one view that is the same for every harness, which is
what makes the multiplexer's job uniform.

**What it costs.** You cannot watch the agent's shell live from here, and
`artm-shell`'s framing means its output arrives a turn at a time rather than a
byte at a time. The multiplexer's view of a pane is where live bytes are, and a
`$SHELL` beside the chat is a split this interface does not have.

## The chat

- **Every line says who it came from**, in one column: the person, the model's
  prose, a command, a question, an end, artm's own voice. A transcript that
  needs parsing is a transcript read slowly, and it is read in a hurry.
- **Elision is counted and visible.** A command's output keeps a head and a
  longer tail — what was attempted is at the start, what went wrong at the end
  — with `… N lines elided` between them. Quietly showing the first eight lines
  of a test run is a lie about what happened.
- **Text from the agent's shell is sanitised on the way in.** It is arbitrary
  bytes from a program artm did not write; control characters are **stripped,
  not escaped**, because there is no legitimate reason for one to be in a
  transcript line, and what is left stays visible as the text it now is.
- **Nothing is drawn wider than the terminal**, at any width, and the composer
  scrolls under the cursor rather than wrapping: a composer that changed height
  as you typed would move the transcript under the reader's eye.
- **Colour agrees; it never carries.** This workspace's rule is that a
  distinction a reader must not miss is a different glyph and not a dimmer
  colour, because a user in a light terminal cannot see the colour. Colour was
  therefore restricted to one use for as long as there was no way to draw a row
  in more than one style; `artm_term::StyledLine` is that way, and the rule is
  now enforced rather than approximated:
  - every entry kind is a **different glyph** before it is a different hue, and
    a test asserts the glyphs are all distinct;
  - every assertion in this crate about what a transcript *says* is made
    against text with no colour in it, so the styling cannot start carrying
    meaning without a test noticing;
  - every glyph has an ASCII stand-in (`theme::Glyphs`), walked by a test,
    because the ASCII path is the one that rots silently.

  Two rules that used to stand here are **retired**, because a review of the
  interface against its peers found they were being applied far more strictly
  than the principle above states, and the stricter reading is what left the
  interface colourless. The review and what it changed are in
  [the visual identity](#the-visual-identity), which is now the normative section
  for how this interface looks.

## The visual identity

**Status: the review is done and the work it called for has landed.** This
section records a review of the interface against the agent CLIs it names as its
peers — Claude Code, Codex, Junie — and the gap it found between what artm's own
rules require and what the code actually draws. The findings are normative: they
are what this interface is *meant* to look like, and each item below is checked
off against the code that implements it. Where this section and an older bullet
elsewhere in this document disagree, this section wins and the older text is
retracted.

### What the review found

Written in the tense it was written in: this is the state of the interface
*before* the corrections below, kept because the reasoning is the part worth
keeping and an argument rewritten into the past loses the thing it was arguing
against. The peers that read as designed shared a pattern artm did not follow:

- **They use truecolour, not the 8 SGR indices.** Claude Code ships named
  themes built from full hex palettes; Codex renders in truecolour with no
  16-colour constraint. artm's own renderer already supports `Color::rgb` and
  already degrades it to the 256-colour cube when a terminal has no truecolour
  (`artm_term::ansi`), so the 8-colour ceiling in `theme.rs` is a decision, not
  a limitation.
- **Each spends one brand accent.** Claude Code fixes a single orange
  (`#d77757`) over its themes; artm spread its one accent across the wordmark,
  pane headings, the divider, menu names, the prompt, the "scrolled back" token
  and the status note — a hue used for everything identifies nothing. The menu's
  fourteen command names were the largest single thing wearing it, and are now
  the terminal's own foreground with the typed prefix bold inside each name,
  which was always the distinction that mattered there.
- **Their working state moves.** Claude Code's activity line shimmers; Codex
  shows a spinner and an explicit action-required message. artm's state row is
  a static glyph, a word and an elapsed time, and it sits still while the one
  thing the product exists to surface — "waiting on you" — needs to draw the
  eye.
- **Their footer is dense and current.** Codex shows run state, a thread title,
  the git branch, a `+12 -3` diffstat, context remaining and tokens — always
  visible. artm's status row showed model, sandbox, branch and a dollar figure as uniformly
  dim tokens, with the only coloured things being bad news.

Against that, artm's interface applies its own colour rule far more strictly
than the rule is written. The rule is that colour must *agree* with a glyph and
never *carry* a distinction. The code reads it as "colour is only ever a hint on
one glyph", and the result is:

- **Colour lives in ~2 columns of the transcript.** `Palette::entry_colour`
  colours only the marker glyph at column 0; the text span beside it is plain.
  A whole entry — what the person typed, what the agent answered — is the
  terminal's default foreground with one coloured speck in front of it.
- **Command output is the dominant thing on screen and it is fully dim** —
  both the rail and the body — so the resting face of the interface is a grey
  wall.
- **The `DIM` attribute is overloaded as the only quiet channel.** It is used
  for the pane divider on every row, every status token, menu summaries,
  placeholders and filler, so "quiet", "chrome" and "output" are the same
  attribute and none of them can be told apart at a glance.
- **The chrome has no edges.** The header is three spans on one row, the rule
  is used only between transcript and menu, and the status row is dot-separated
  tokens at column 0 — the four regions of the screen bleed together.

### The corrections, and where each one lives

None of these weakens the colour-never-carries rule, which stays in force above
and is still enforced by the tests that assert on `StyledLine::text`. Every one
of them had to leave the whole interface legible with the colour stripped, and
the test that walks every glyph's ASCII stand-in grew to cover what they added.

- [x] **Spend a truecolour brand accent.** One hue — a teal, where the accent
  already was in spirit — on the wordmark, the composer prompt, the session
  block, the branch the agent is writing to and the command the composer is
  being typed, with a dark value and a light one picked from the terminal's
  reported background. **Nowhere else**: the menu's fourteen command names, the
  pane's headings and artm's own status note each gave it up, because a hue
  spent on everything identifies nothing. `theme::Palette::new` takes an
  `artm_term::Appearance` and `TermCaps::truecolor`; the agent's loop feeds it
  an `AppearanceProbe`, which is the same probe the multiplexer reads and
  therefore the second caller rather than a second implementation. The probe
  also carries `DEC 2031`'s unasked reports, so a terminal that goes light at
  six in the evening is answered rather than argued with. A terminal that
  reports nothing, or cannot draw a triple, keeps SGR index 6 — the fallback
  is the whole of what the retired "no bright range, no grey" rules were ever
  about: the constraint was never the index set, it was readability against a
  background artm could not see, and
  `the_brand_accent_is_readable_on_the_background_it_was_chosen_for` checks it
  at WCAG 4.5:1 rather than by eye.
  **Every state keeps its index**, because a state maps onto a closed set the
  reader has already learned from the rest of their terminal, and the right hue
  for *green means done* is the one their theme picked.
- [x] **Make the working state move.** `Glyphs::spinner` is driven from the
  loop's existing 100 ms tick by `Ui::tick`, which marks the screen dirty *only*
  while a turn is in flight — so `a_frame_that_changed_nothing_writes_nothing`
  still holds for an interface waiting on a person, which a clock ticking ten
  times a second is the obvious way to break. The states that are not in motion
  keep their static glyph, which is the point: motion means the one thing. The
  same tick now drives the elapsed time beside it, which nothing outside the
  screenshot scenes had ever set.
- [x] **Colour the whole entry, not only its marker.** `Palette::entry_text`
  beside `entry_colour`: the two agree on every kind that has a hue, and differ
  on the two whose body must stay the terminal's own foreground — the model's
  prose, which is the bulk of a transcript and the thing the rest stands out
  against, and a note, which is artm's own aside and is therefore dim. Output
  stays dim behind its rail, so the contrast between a command and its output is
  what reads the output as attached.
- [x] **Tint the quiet chrome instead of dimming it.** `Palette::chrome` is the
  muted member of the accent's family and `Palette::chrome_span` is the one
  place it is combined with `Palette::chrome_attrs`, which carries the `DIM` it
  falls back to where there is no triple to spend. The pane divider, the pane's
  section headings, the output rail, the rules, the status separators and the
  status row's quiet figures all go through it, and `Span::dim` is now
  documented as reserved for text that is genuinely disposable. The headings
  kept their weight, which is what separates them from the rows beneath and the
  thing that survives a terminal with no colour at all.
- [x] **Give the footer codex's density.** The status row gained the workspace
  diffstat — summed by `Pane::diffstat` from the sample the pane already holds,
  so the footer and the file list cannot disagree about the same tree — and
  context *remaining*, from a new `Update::Context` carrying the last turn's
  prompt size and the model's window. Remaining rather than spent, because the
  question a footer is asked is how much room is left. The branch takes the
  accent, the quiet figures take the chrome tint, and the additions and
  deletions take green and red over text that already says `+24` and `-6`.
  artm's own note is dim: it is an aside, and it used to be the loudest thing on
  a row it is not the subject of.
- [x] **Open with a bordered session block.** `Ui::session_block` draws a
  `╭─` panel with the task, the model, the sandbox, the branch and the
  worktree's path (or `in <dir>  (no worktree)`), in the accent. The opening
  notes no longer repeat the worktree and the sandbox on rows of their own;
  warnings, such as a sandbox turned off or a worktree that could not be made,
  are still notes. It is **one-time by being part of the transcript** rather than a
  region of the chrome: `Chat::lines` places it immediately above the first
  entry, so the first screenful of conversation pushes it off the top and
  `PageUp` reads back to it, exactly as for the first thing anybody said. After
  `^L` or `/clear` the transcript is empty and the block is back, as it is on a
  fresh start. It is the **first** thing the interface gives up on a
  narrow terminal — before the pane, before any chrome — because it is the one
  part whose whole content is also on the status row.

The same retraction applied wherever the 8-colour constraint was stated as a
decision rather than a fallback, and those three places have been edited: the
multiplexer sidebar's colour table in [`artm`'s SPEC](../artm/SPEC.md),
`artm_term::Span`'s doc comment, and `artm-agent`'s own `theme.rs` module docs.
Each now reads as "a state takes an index, the brand takes a triple, and an
index is what the brand falls back to".

## The interface

The chat above says how a *line* is drawn. This says what the program is: an
agent CLI, of the kind a user already knows from Claude Code, Codex or Junie —
it opens, it tells you what it is, it has its own commands, and it says what it
cannot do rather than refusing to appear.
[ADR-0045](../../SPEC.md#adr-0045--artm-agent-opens-before-it-can-fail) is the
argument. These are the requirements.

### It opens before it can fail

**Exactly one condition keeps the interface closed: there is no terminal.** A
chat cannot be drawn into a pipe, that refusal stays in the shell, and it keeps
the sentence it has. Everything else opens the interface and is reported inside
it:

| Fact | Reported | What is still possible |
|---|---|---|
| no terminal | the shell, non-zero exit | nothing |
| configuration refused — untrusted, unparseable, a key that is not a key | the shell, non-zero exit | nothing: the configuration decides what the agent *is* |
| no credential | the chat's first lines, naming the variable and `artm provider check` | everything but a turn |
| provider unreachable | the chat, once, in the probe's own words | everything but a turn |
| `bwrap` missing | the shell, non-zero exit, naming bubblewrap and `--no-sandbox` | nothing: the sandbox is required, and running without it is the user's flag to pass |
| no worktree — branch in use, tree dirty | the chat, naming the branch | everything, in the session's own folder |

The line is **does it prevent the interface, or only a turn?** A credential
prevents a turn. A terminal prevents the interface. A configuration that cannot
be read prevents knowing what the interface is.

**The categories must be distinguishable in the error, not in its wording.**
What this program prints today is

```
artm-agent: invalid configuration: the provider credential is environment
variable $ANTHROPIC_API_KEY, which is not set in this process's environment
```

and that configuration is valid — it names an environment variable correctly,
and `artm config dump` prints it without complaint. The *environment* is what is
missing, which is the same class of fact as `bwrap` not being installed, and
the two classes fall on opposite sides of the line above.
`artm_run::resolve_credential` raises `Error::Config` because
`artm_core::Error` has no variant meaning "the environment did not hold what the
configuration pointed at". It needs one, and then:

> **Normative.** A caller routes on the error's variant and never on the text
> of its message. Rewording the sentence does not fix this, because what is
> wrong is the category and the category is what the routing reads.

**That variant exists**: `artm_core::Error::Missing`, with `Error::is_missing`
as the predicate callers route on. `resolve_credential` raises it whenever the
configuration was right and the machine was not, keeping `Error::Config` for
the one genuinely malformed file. The table above is implemented against it:
a missing credential, a worktree that could not be made and a missing `bwrap`
are all lines in the chat and tokens on the status row, and the composer stays
live through all three.

A fact in the second group is a **line in the chat and a state on the status
row**, not a dialog: the composer stays usable, `/help` works, and the first
thing a user does about a missing key is read how to set it.

### Its commands are its own, and discoverable

The composer takes commands beginning with `/`, which the agent answers itself
and never sends to a model. A text stream with no commands makes the user guess
what the program can do.

| Command | Does | Needs a model? |
|---|---|---|
| `/help` | every command, one line each, from the same table the parser uses | no |
| `/keys` | every editing key, one line each, from the same table the keys are answered against | no |
| `/model` | what it is, and a picker over what the vendor in force serves: a box of its own above the composer that has the keyboard while it is open — arrows (or `j`/`k`) move, Enter takes, Esc leaves, and nothing is typed; an id changes it, and either is written down; `list [vendor]` prints what the vendors serve | no |
| `/sandbox` | the profile in force, or that it was turned off with `--no-sandbox` | no |
| `/worktree` | the path, the branch, and what is uncommitted in it | no |
| `/diff` | the worktree's `git diff HEAD` as a note, staged and unstaged, cut at 300 lines with the command that shows the rest, and the untracked files it cannot show; run by the binary off the drawing path, pinned to the repository like the changes list | no |
| `/tokens` | the tokens this conversation has used — in, cached, out, and over how many turns — as the vendor reported them. Never money: vendors report usage, not prices | no |
| `/transcript` | where `conversation.jsonl` is, and how many turns are in it | no |
| `/clear` | start a new conversation in the same worktree: the model remembers nothing of the old one, the old transcript file is rotated aside rather than deleted, and the screen is cleared the way `<C-l>` clears it | no |
| `/vendor` | the same picker over the vendors artm can reach, artm's own and every `[[provider.vendors]]` entry, the ones with a key in reach first; taking one, or `/vendor <id>`, sends turns there and writes the choice down, so it is made once; a different vendor clears the model, and the model picker follows when the key is already there. `/vendor add <id> <url> [field=value ...]`, `/vendor set <id> field=value ...` and `/vendor remove <id>` change the catalogue itself | no |
| `/key` | type a credential; `/key save` also writes it, 0600 | no |
| `/retry` | rewind to just before the last turn and ask again; refused after `/clear` until the new conversation has had a turn, rather than rewinding into the one put aside | yes |
| `/continue [<turns>]` | a run its turn ceiling (`run.max_turns`) stopped gets that many more turns (20 if none, at most 1000) and carries on in place: same conversation, nothing replayed, the other ceilings still counting. For this run only -- the configuration is not written, and a resumed run reads its ceiling from it again. Refused, with why, for a run stopped any other way | yes |
| `/stop` | end this run: no further model call, the run is `Killed`, the pane and the loop stay so `/clear` can start again; `^C` pauses instead | no |
| `/quit` | end the agent, writing the transcript | no |

Requirements on the set, which matter more than the set:

- **`/help` is generated from the parser's own table**, so a command that exists
  is listed and a listed command exists. A hand-written help text is a second
  source of truth, and this tree has learned what those are worth.
- **An unknown command is answered, not sent.** `/moddel` is a typo, and sending
  it to a model spends money to be told so.
- **Typing `/` lists them, and each letter narrows the list.** The commands
  appear above the composer as they are filtered, because `<Tab>` is an answer
  you have to already know to ask for: a user who does not know the program has
  completion learns nothing from a key that does nothing visible. The list
  doubles as feedback on the prefix -- an empty list means the next `<Tab>`
  has nothing to complete -- and it takes its rows from the transcript's,
  never from the composer's, and never appears over the credential prompt.
- **Completion on `<Tab>`** over the same table, because a command nobody can
  find is a command nobody uses.
- **Configuring a vendor is one command, and it finishes the job.** `/vendor
  <id>` rebuilds the provider around the catalogue entry -- the wire, the
  endpoint, the credential variable -- and **clears what the previous choice
  implied**, because an explicit `base_url` beats a vendor and a leftover one
  would send the next turn to the old endpoint carrying the new vendor's key.
  If no key for the new vendor resolves, the credential prompt opens on the
  spot rather than leaving the user to find `/key`. `save` writes the choice to
  `provider.toml` *and* tells that prompt to write the key: a key saved for a
  vendor no configuration names is a secret on disk with no reader, because
  `resolve_provider_in` looks for a saved credential under the vendor the
  configuration names. A vendor the catalogue marks as needing no key -- a
  local server -- is not asked for one and is not reported as missing one.
- **The catalogue is the configuration's, not the binary's.** `[[provider.vendors]]`
  adds an endpoint -- an id, a `base_url`, a wire and the name of the variable
  its key is read from -- and an entry whose id matches a built-in replaces it.
  The interface is handed that catalogue at construction (`Ui::with_catalogue`),
  so the list `/vendor` draws and the list a switch resolves against are the
  same list by construction rather than by agreement. An entry artm's backend
  could not reach -- a `base_url` with a query string, a trailing slash, no
  scheme -- is refused when the catalogue is built, by the same function that
  holds artm's own table to that rule: a vendor the setup page offers and the
  backend cannot reach is the one thing that page must not contain, which is
  also why Azure is absent from the built-ins.
- **The catalogue can be edited from the line you type at.** `/vendor add
  <id> <url> [field=value ...]` adds an endpoint, `/vendor set <id>
  field=value ...` changes one -- a built-in included, which writes artm's
  entry down as the user's with the named fields changed -- and `/vendor remove
  <id>` takes one of the user's own away, or puts a replaced built-in back. The
  fields are the `[[provider.vendors]]` keys, with short spellings for the
  long ones (`url`, `key`, `key2`, `model`), and an empty value clears one.
  What they produce is a `[[provider.vendors]]` entry in `provider.toml`,
  written by `artm_config::record_vendor` and read back by the loader, so an
  endpoint added here and one written by hand are the same thing. Three rules
  keep that honest: a change is **checked before it is written**, against the
  loader's and the catalogue's own rules (`vendors::candidate`), so it is
  refused rather than discovered at the next start; it is **read back through
  every layer** afterwards, because arrays of tables merge by id and an entry
  in `config.toml` still contributes what this one leaves out -- a difference
  is said, and a read that fails puts the file back byte for byte; and **the
  vendor in use cannot be removed**, because the configuration would then name
  one that does not exist. Editing the vendor in use rebuilds the provider
  when the endpoint, the wire or the key changed, and only between runs. **An
  edit that would send the key somewhere this session has not confirmed is
  staged, not applied**: the file is put back as it was the moment the change
  has been read back, the configuration this process builds a provider from is
  left alone, and the endpoint question is asked. "Yes" writes it again and
  puts it in force; "no" has nothing left to undo. It used to be written and in
  force before the question, so "no" changed nothing -- and the next start,
  which trusts the vendor in force in `provider.toml`, would have taken the
  declined endpoint as confirmed. A confirmation is of the id, the URL, the
  wire *and* the key variables, so `/vendor set <id> key=OTHER_KEY` asks again;
  and `start` refuses a vendor in force that is not confirmed, whatever path
  led there, as the last gate before a key leaves. The
  ids `save`, `add`, `set` and `remove` are refused for any vendor, because
  `/vendor` takes them as words.
- **No model list is written down anywhere, in the binary or in a
  configuration.** `/model list` asks each vendor with a resolvable key what it
  serves, one `GET /models` apiece, and reports what came back with the endpoint
  it came from. A vendor with no key is reported as *unasked* rather than asked
  without one; a gateway with no models endpoint is reported as having none,
  which is not the same as a bad credential and must not be shown as one. An id
  that appears is one the vendor published, never a promise that this
  organisation may call it. Thirty ids per vendor, then a count and the command
  that lists that one whole -- an aggregator publishes hundreds, and a command
  that fills four screens has answered a different question.
- **A model id is never guessed for a new vendor.** The model may be given on
  the same line, and when it is not it is left exactly as it was with a note
  saying whose it is. A vendor's catalogue is the vendor's, and the one id
  compiled in is labelled an example.
- **A command that needs no model works without a credential.** That is the
  whole point of opening first: `/worktree` and `/sandbox` are exactly what a
  user wants when something is wrong.
- **Commands are not the keymap.** This program is not the multiplexer and has
  no modes; `<C-c>` interrupts, `<C-d>` on an empty composer quits, and both
  say so on the status row rather than being discovered.
- **The editing keys are a shell's, in both spellings.** `<C-w>` rubs out the
  word behind the cursor and so do `<C-BS>` and `<M-BS>`, because the hands
  arriving at this composer have come from a shell *and* from every other text
  field. The two are one gesture and not two bindings to learn. A terminal
  spells them `DEL`, `BS` and `ESC DEL`, which the decoder tells apart;
  `<C-h>` cannot be told from `<C-BS>` under legacy encoding and is the word
  key too, which is the same trade a shell makes.

  The whole set is the one every other single line of text on the machine
  answers, and it is a set rather than a handful because a composer that
  answers four of them and ignores the rest is worse than one that answers
  none: the user stops trusting the keys they do know.

  | Key | Does |
  |---|---|
  | `<C-a>` / `Home` | to the start of the line |
  | `<C-e>` / `End` | to the end of it |
  | `<C-b>` / `<C-f>` | back or forward one character, as the arrows do |
  | `<M-b>` / `<M-f>` / `<C-Left>` / `<C-Right>` | back or forward one word |
  | `<C-w>` / `<C-BS>` / `<M-BS>` | rub out the word behind the cursor |
  | `<C-k>` | delete to the end of the line |
  | `<C-u>` | throw the whole line away |
  | `Delete` / `<C-d>` on a line with something on it | delete the character under the cursor |
  | `<C-l>` | clear the screen, keeping the conversation |
  | `PageUp` / `PageDown` | read back through the transcript |

  Two of these carry a decision rather than a convention:

  - **`<C-d>` is answered by the line, not by a mode.** On an empty composer it
    ends the agent, as it has from the start; on a line with something on it it
    deletes forward. A key that quits out from under a half-typed message is the
    worse reading of an ambiguous key, and it is the reading a shell rejects
    too.
  - **`<C-l>` clears the screen and not the model's context.** What was drawn
    goes, scrollback included. It used to be folded above a screenful of blank
    rows, the way a terminal's `<C-l>` keeps scrollback, and that read as a
    clear that had not happened: the old conversation was one wheel-spin away.
    `/clear` is the one that also starts a new conversation, and the status row
    says so after `<C-l>`, because the two look the same on screen and differ
    in what the next message is answered with.
  - **`<S-Tab>` cycles the mode: auto, ask, plan.** See `src/mode.rs`. `auto`
    runs every command; `ask` shows each command above the composer and runs
    it on `y` or `Enter`, declines on `n`, `Esc` or `<C-c>`, and `a` is yes and
    back to auto -- **after one more question, and only if it is answered yes**:
    the mode in force is unchanged until then, so a no at that last question
    leaves the mode what it was. A question a tripwire raised takes only an
    explicit `y`, never `Enter` or `a`. Every question, the endpoint one
    included, **ignores keys for 300 ms after it appears and after every key it
    ignored**, so a burst of typing that ran into it answers nothing; and the
    masked credential prompt keeps the keyboard while it is open, so a `y` in a
    key is part of the key. A question's command or URL row and its keys row
    are never cut to make room: the rows come from the transcript. A declined command reaches the model as
    `TurnOutcome::Declined`, a person's decision and not a fault. `plan` sends
    each message with an instruction to investigate without changing anything
    and to reply with a plan. That instruction is a request and not something
    the sandbox enforces, so plan also asks before every command. The mode is
    the first token on the status row.
- **Every key but `<C-Space>` belongs to this program, and that is the
  multiplexer's promise rather than this one's.** artm is modal: its own keys
  live in normal mode and `<C-Space>` is the only door to it, so nothing in the
  default keymap is bound in insert mode and every other byte reaches the pane
  untouched. That is what makes the table above possible — `<C-l>` can mean
  something here only because the multiplexer does not want it — and it is
  tested from the other side, in `artm`'s `keys.rs`, by sweeping every control
  byte and asserting that exactly one of them is taken.

### The pane beside the transcript

A transcript is a record of events, and two of the things a person watching an
agent most wants are not events. *Which files has it changed* is spread across
every `$` entry that has scrolled past; *what is it running right now* is not in
a transcript at all, because a command is recorded when it is **over**. Both are
standing facts, and a standing fact belongs somewhere that does not scroll.

- **It lists files, never a diff.** One row per uncommitted path: a status
  marker in git's own vocabulary, the path, and `+added -removed` against
  `HEAD`. A pane wide enough for a hunk is a pane that has taken the
  transcript's columns, and the diff is one `git diff` away in the agent's own
  shell. An untracked file reads `new` rather than `+0 -0`, and a binary one
  says nothing: *nothing changed* and *not countable* are different facts.
- **Not sampled is not clean.** The list is unknown until the first sample
  lands and says so. This is the distinction `artm_worktree::worktree::Changes`
  has no `is_clean` for, kept for the same reason: a caller that reads "no
  answer" as "no changes" is the bug the type is shaped to prevent.
- **While a command runs, the second half is the command itself, not the name
  of a tool.** This agent has one tool that does any work -- `bash`; `ask_user`
  and `finish` end a turn rather than doing anything -- so *which tool* is not
  a question worth a column, and *what the command is* is. Under a
  `3 commands · running` row it is shown in full and **wrapped**, because a
  command clipped at the far end (`cargo test -p artm-agent --…`) keeps the
  least useful part of it; a command too long even for that is elided with a
  count, the same bargain the transcript strikes with output.
- **The command is reported, not guessed.** It comes from a decorator around
  the run's shell, which is the only place that knows a command is running
  rather than finished -- `Working` on the status row cannot tell thinking from
  running -- and it is the string artm dispatched, so the pane and the
  transcript cannot disagree about what ran. It is withdrawn when the command
  ends, whatever the command did, and when the loop ends: a pane that only
  stopped claiming to be running on success would claim it forever on failure.
- **Between commands the shell is one row**: `2 commands · last ✓ 0s`, the
  count and then the last command's verdict (`✓` or `✗`, in the success or
  failure colour) and how long it took, both read from its transcript entry's
  `[exit N after T]` line. It is not the command again: the transcript beside
  the pane already shows that in full, and repeating it cost four rows under a
  bare number nobody could tell was a count. The rows go to the file list.
  Before any command it reads `no commands yet`. How many have run is counted
  where they are seen to start, which is the one place that can neither miss
  one nor count it twice; a replayed transcript's commands are not counted and
  get no verdict, because this pane never watched them.
- **Nothing on the drawing path asks git anything.** The sample is two
  subprocesses in a task of its own on a fifteen-second interval, nudged by a
  command finishing, and reaches the interface as an `Update` like everything
  else. A sample that fails is not sent, which leaves the pane saying what it
  said before rather than claiming the tree went clean; three failures in a row
  and the watcher gives up, because a directory that is not a repository fails
  every time and an index that was locked mid-write fails once.
- **It is the first thing to go.** Below 96 columns there is no pane at all,
  before any of the chrome the header and rules yield. A transcript nobody can
  read is a worse trade than a file list nobody can see, and the pane is drawn
  beside the transcript only -- the header and the status row are about the
  whole agent, and the composer is the full width of what can be typed.

### Carrying on an interrupted run

`--resume [<run>]` reads a run back off disk; `--list-resumable` says what
there is, newest first. The conversation comes back, the shell does not, and
the rules are about being exact on that difference.

**`ARTM_RUN_DIR` is the daemon's way in.** A harness `artmd` starts is handed
the run directory to write in. Empty, it is where a fresh run begins; holding a
transcript, it is a run the daemon lost and was asked to carry on (`artm agent
restart <run>`), and it is resumed exactly as `--resume <that dir>` would — with
every rule below. Without the variable, a fresh run names its directory after
its pid, as it always has.

- **It never comes back as `Working`.** ADR-0040's honesty rule, and the whole
  difficulty of the recovering half: nothing is working on it yet. Which state
  it *does* come back as is read off the conversation's shape, because the
  shape is what says where the process died — `AwaitingInput` when it owes an
  answer to a call interrupted mid-flight, and `Starting` when the transcript
  ends between turns and everything the model needs is already there.
- **A question asked a moment before the crash survives.** The transcript's
  trailing assistant turn is kept and its `tool_use` ids come back with the
  run, so the person's next message becomes the tool results. The alternative
  — dropping that turn, which is safe because a prefix is not an edit — would
  have the person answer a question no longer in the conversation and the
  model read a reply to nothing.
- **The worktree is read from `run.json`, never from the flags.** A
  conversation about one tree replayed against another is worse than refusing
  to resume, and the default branch is derived from a pid that is no longer
  this process's. A transcript with no facts beside it is refused with the
  reason, and says that the transcript itself is intact.
- **…and is checked before it is mounted read-write.** `run.json` is out of
  the sandbox's reach now (the run directory is not mounted; only its `home/`
  and `shell/` are), but a run directory written before that, or tampered with
  any other way, is still read here. So `RunFacts::checked_worktree`
  canonicalises the path and refuses `/`, `$HOME`, anything above `$HOME` and
  anything inside a credential path under it; and for a tree artm says it made,
  it must be under the configured worktree root (when the path template puts
  worktrees there) and git's own worktree list — kept in the main repository,
  outside the run's reach — must name it as a *linked* worktree, never the main
  checkout. Review finding C3, 2026-12-26.
- **A task on the command line with `--resume` is refused.** The conversation
  already has an objective; a second one is ambiguous rather than additive.
- **The transcript is appended to, not begun.** A second header would make the
  file two transcripts in one and `read` takes the first.
- **What the person sees is the conversation replayed**, rendered by
  `chat::replay`: artm's own notes about the recovery, then the entries that
  made the run. It is a rendering of the record and not a replay of the run —
  nothing re-executes, and a command whose result never arrived says it was
  interrupted rather than showing an empty outcome, because an empty outcome
  reads as a command that printed nothing.

### The setup page is a list you choose from

Until a vendor, a model and a key are in place the transcript's rows hold the
vendor list. It is chosen from like any other list:

- **The arrows move a mark and Enter picks**, exactly as `/vendor <id>` would.
  The mark starts on the vendor in force, or on the first row, and the first
  rows are the vendors whose key is already in this shell. The arrows and
  Enter answer the list only while the composer is empty; a typed line is
  still a line, and `/vendor <id>` still works.
- **How to use it is one line**, `↑↓ choose · Enter picks it · then a key,
  unless it is ready`, where there were five sentences. Inline code is drawn in
  the accent colour without its backticks, which were markdown shown to
  somebody not reading markdown.
- **The header says `◐ waiting · needs a vendor`**, in the attention colour,
  rather than a spinner and `starting`: the agent is waiting on the person, not
  working, and `waiting` is the word artm's sidebar uses for it
  (`TaskState::phrase`) -- the sidebar is told the same thing, see
  [Reporting](#reporting). The tail names the first thing missing, `needs a
  model` or `needs a key` once there is a vendor, and it lasts until a turn
  could be taken, not only while the list is drawn: a task typed over the list
  puts the list away and leaves the agent waiting on the same choice.
- **The side pane stays away.** What an agent touched and is running mean
  nothing before there is an agent, and its columns were the list's.
- **A key pasted into the composer is treated as a key.** A line of 20 or more
  key characters with letters and digits and no leading `/` is drawn masked,
  like the `/key` prompt. With a vendor chosen, Enter uses it as that vendor's
  key for this session. With none it is dropped, never sent or drawn, and the
  mark moves to the vendor its prefix names where one does (`sk-ant-`,
  `sk-or-`, `gsk_`, `xai-`, `AIza`; a bare `sk-` names several and so none).

### Taking a credential, which is the one secret this program holds

The interface opens without a key and lists the vendors; `/key` is how one gets
in without leaving. The rules are all about where the secret is allowed to be.

- **It is typed at a masked prompt, never as an argument.** `/key sk-...` is
  refused and says why: a key on the command line is echoed, and it lands in
  the transcript the composer feeds. The prompt reuses the composer rather than
  growing a second buffer, so there is one place a typed line can be and one
  place it is cleared from; what changes is that it draws as dots and that
  submitting produces an `Action::Credential` instead of an entry.
- **The character count is shown and the characters are not.** A paste that
  silently truncated is otherwise invisible, and a length cannot be used to
  recover a secret — the same argument `Credential::describe` already makes for
  reporting a key as "108 characters".
- **The secret reaches exactly one function.** `accept_credential` in the
  binary takes it and returns a *description* of where it came from. It is
  never an `Entry`, never a note, never logged, and not left in the composer.
  A test asserts that no row of the screen contains it at any point.
- **`^C` cancels the prompt rather than interrupting a turn** while one is up,
  because the hand reaching for it is cancelling the thing in front of it.
- **`<Tab>` does not complete inside the prompt.** A key beginning with `/`
  must not be rewritten under the user's hands.
- **Saving is opt-in and says so while you type.** `/key` alone keeps the
  credential in the process; `/key save` writes it to
  `<config>/credentials/<vendor>` at 0600, in a directory at 0700, with the
  mode set in the `OpenOptions` rather than afterwards — a `chmod` after the
  write is a race, and the thing racing it is every other process on the
  machine. The composer says "will be saved" the whole time it is being typed,
  because writing a secret to disk is not a thing to discover afterwards.
- **The config file never holds the value.**
  [ADR-0021](../artm-config/SPEC.md#adr-0021--a-credential-is-a-reference-never-a-value)
  says a credential in a configuration is a reference, and `config.toml` is a
  thing people commit and paste into issues. A separate per-vendor file keeps
  that rule intact while giving the reference somewhere to point.
- **A saved key is reached last.** `resolve_provider_in` uses it only when the
  configuration named no source *and* the vendor's variable is unset, so it can
  shadow neither. That ordering is what makes the file a convenience rather
  than a surprise.

What is **not** solved: a secret in a `String` cannot be reliably zeroed in
safe Rust, so the value lives in this process's memory until it is dropped and
may persist in freed pages. For a key the user already has in their shell
history or their password manager this is not the weak link, but it is a real
limit and not a thing to leave implied.

### Replacing a conversation without replacing the run

`/clear` and `/retry` are the same mechanism — `Run::restart`, which swaps the
conversation and keeps the run — pointed at two different conversations. Four
things about it are decisions rather than details.

**A prefix is safe where an edit is not, which is the only reason `/retry`
exists.** `Conversation` is append-only by construction and deliberately has no
`truncate`: editing an earlier turn invalidates every signed thinking block
after it, and the API reports that as a 400 about a block bound to a different
conversation. Dropping a *suffix* is a different operation. Every surviving
message is untouched, so the signatures that remain are still bound to the
conversation they were issued for. `Conversation::restore` is the named
constructor that was already there for exactly this class of rebuild.

**The turn budget is not reset.** `turns` is what the per-run ceilings are
checked against, so clearing a conversation to refill it would make `/clear` a
way to spend past a limit the user set. It counts model calls this run has
made, which is what a budget should bound. **A new conversation is not a new
budget.**

**The transcript is rotated, not appended to and not deleted.** The file on
disk has to agree with the conversation in memory, or a restart recovers the
turn the user had just thrown away — which is worse than no recovery at all. So
the old file is renamed to `conversation.N.jsonl`, taking the first free
number, and a new one begins. A command named `clear` should clear the
*context*, not the evidence.

**`/clear` does not take the new objective as an argument.** A `Conversation`
needs a first user message and the person has not given one yet, so the loop
waits and **the next message typed is the new objective** — the same idiom the
agent starts with, which is why it needs no explaining the second time.

### It renders a kind, not a stream

Every kind of thing an agent does gets a rendering that says what kind it is,
and the set of kinds is closed because `artm-run`'s turn decision is:

| Kind | Drawn as |
|---|---|
| what the person said | `»` and the text, the one thing not elided |
| the model's prose | `·` and the text, wrapped to the terminal |
| a command it ran | `$` and the argv, then its output elided per the chat's rules, then its exit status |
| a question | a card above the composer while it is open (below); `?` and the question in the transcript once answered, with any options it offered numbered under it |
| an end | a card above the composer while it is the last thing that happened (below); `✓` or `✗` and the reason in the transcript after |
| artm's own voice | `~`, and never anything a model wrote |

- **An open question is a card pinned above the composer**, edged in the
  attention colour: `? the agent is asking · waiting 41s` on the top edge, the
  question wrapped inside, `answer below - Enter sends it` on the bottom edge.
  In the transcript it was one amber line among forty, in the weight of
  everything above it, so a glance could not tell the agent was waiting on
  you. It stays while the transcript scrolls and goes when an answer is sent.
  The age counts from when the question arrived in this process; a resumed
  run's question has none rather than a wrong one. While the card shows the
  whole question the transcript leaves that entry out, so it is not drawn
  twice; a question too tall for the card is cut there with `…` and kept in
  the transcript. A command waiting for approval, an endpoint to confirm, a
  list being chosen from and the `/` menu each outrank the card.
- **An end is a card too**, the question card's twin: green for a finish and
  red for a stop, titled with the header's own word for the state
  (`TaskState::phrase`: `✓ done`, `✗ failed`, `✗ killed`) so the two never
  disagree, `· 4m00s ago` on the top edge, the summary or reason inside, and on the bottom edge only the moves
  that work from here. A finish takes a follow-up: `type to carry on · /clear
  starts afresh · /quit ends`. A stop does not take one. A stop at
  `run.max_turns` offers `/continue 20 grants more turns · /diff shows the
  changes`: more turns in place, and the worktree's changes to look at before
  deciding, rather than leaving to edit the configuration and losing the
  transcript. A stop at `run.max_tokens` or `run.max_wall` says `the limit is
  the agent's · /quit, then raise <key>`, because `/clear` keeps the budget. Any
  other stop offers `/clear starts afresh · /quit ends`. Once the agent's loop
  has gone, it is `the agent has stopped - ^D leaves`. artm's own stops are
  found by their `artm stopped:` note. Anything said after the end takes the
  card down. The composer's placeholder agrees with the card.
- **A question that offered answers lists them in the card**, numbered, one
  row each, the first marked with `▸`. While the composer is empty, Up and
  Down move the mark (wrapping) and Enter sends the marked option's text as
  the answer, straight out rather than through command parsing, so an option
  that starts with `/` is still an answer. The bottom edge then reads
  `↑↓ choose · Enter sends · or type`. Typing anything makes the typed line the
  answer: the mark goes, the edge goes back to `answer below - Enter sends it`,
  and the arrows scroll the transcript again. When the card is short of rows
  the question's tail is cut before the options are. Options survive a
  restart: they are read back from the stored `ask_user` call.
- **The status row always says the model, the worktree and the sandbox**, and
  during a turn what the turn is doing and for how long. A user who cannot see
  which model is answering cannot audit the bill. A new agent with no task
  ends it with `type what this agent is for`, **but not before a vendor is
  chosen**: under the vendor list a typed line is a vendor id or a pasted key,
  never a task, so asking for one there asked for what could not be given.
- **A wide terminal gets a pane beside the transcript**, with the two standing
  facts a transcript carries badly: *what has this agent touched* and *what is
  it running this second*. The rules on it are in the next section. Below 140
  columns it waits until it has something in it -- a changed file, a command
  running or run -- rather than spending a third of the width on "not sampled
  yet"; on the setup page it is not drawn at all.
- **What you typed sits on a band**, the shared brand's band colour across the
  transcript's width, in the terminal's own foreground with the `»` marker.
  Blue text read as a link. Where the terminal gives no background artm is
  sure of, the band is not drawn and the text keeps its blue.
- **Streaming is visible**: prose appears as it arrives, because an agent that
  shows nothing for forty seconds is indistinguishable from one that has hung.
  A command's *output* is not streamed — it is elided when it finishes, and the
  spinner says a command is running.
- **Nothing a model wrote is drawn in artm's own voice**, ever. `~` is artm;
  everything a model produced is `·`, `$` or `?`. A tool that lets a model write
  in the harness's voice has handed it the harness's authority.

### What it is not

Not a multiplexer: no panes, no sessions, no second agent, no keymap. Not a
pager: the transcript scrolls, it is not a document. And **not a dashboard** —
it shows one agent, because it *is* one agent, and the thing that shows many is
`artm`.

## The loop

- The run, the provider and the shell live in a **task**; the interface owns the
  transcript and the composer; between them are two channels. A turn is an
  `await` that can last minutes and borrows all three mutably, so an interface
  that called into it could not read a keystroke until the model answered.
- **A question spends nothing.** The loop blocks on the control channel while a
  person is being waited for, which is the one place in artm where waiting is
  free.
- **A message typed while the agent is working is refused out loud.** A
  keystroke that disappears cannot be told from one artm never received. It is
  dropped, with its text, rather than held: held, it became the answer to
  whatever question that turn ended on, which the person had not yet read.
  (A message typed after a `/clear` in the same batch is the new objective,
  which is what `/clear` asked for.)
- **A state is announced once per change**, not once per turn: a report is a
  transition, and a harness that reconnected to the daemon every turn would be
  a connection storm.
- **A control is honoured between turns, and all of them at once.** Everything
  queued while a turn was in flight is read before the next model call, a stop
  first -- it used to be one control per turn, so a `/stop` behind a typed
  message waited a whole paid turn. **`^C` pauses**: when the turn in flight
  ends no further model call is made, the run waits as it waits on a question
  (announced `awaiting_input`), and what the person types next is added to the
  conversation and carries it on; `/stop` ends it instead. The idle shell is not
  sent a `SIGINT` -- that used to interrupt nothing and take the next turn
  anyway. The thing that stops a runaway *command* is
  the turn deadline and the interrupt ladder inside `artm-shell`, which owns the
  pty; sharing the shell with the interface to do better would mean two owners
  of one pty, which is the failure `artm-shell`'s lease exists to prevent.
- **artm being wrong ends the loop.** A credential that cannot be read or a
  malformed conversation will not fix itself on turn two, and retrying would
  spend a user's money on artm's mistake.

## Starting

- **A worktree of its own by default.** An agent editing the tree you are
  working in is the failure this product exists to avoid. `--no-worktree` is
  how a user says they meant it; a repository that cannot provide one is a
  refusal naming the cause and that flag.
- **Exactly one thing makes that worktree.** Started by hand, this process
  does, because nobody else will. Started by the multiplexer, the multiplexer
  does — it is the thing that knows which repository a project is and can
  refuse before anything is spawned — and the configured command then carries
  `--no-worktree`, which is why the shipped `[[harness]]` entry has it beside
  `worktree = true`. Both making one is two worktrees for one agent, and the
  second would be branched off the first.
- **Everything fallible happens before the terminal is claimed**: the
  configuration, the credential, the worktree, the sandbox plan. A harness that
  cannot start says so on an ordinary terminal, rather than flashing an
  alternate screen and dying in it.
- **One process is one agent.** The control FIFO is an `OwnedFd` that is taken
  when the agent starts, so a second start is a refusal by construction rather
  than by comment.
- **A terminal is not optional** and the refusal says so, because "inappropriate
  ioctl for device" is true and useless.
- **The first message is the task** when the command line gave none: a run needs
  an objective, and this is how a chat that opens empty acquires one.
- **`--task <text>` is the command line giving one**, as a single argument —
  the form a `[[harness]]`'s `task_args` hands over (`["--task", "{task}"]` is
  this program's default there), so a task that begins with `-` is still the
  task. It starts the run exactly as a first message typed would. The older
  form, the task as trailing words, still works, and the two cannot both be
  given.
- **A task from the command line waits for setup rather than being lost.**
  An agent spawned into the background with a task may open on the vendor list
  — no vendor chosen, no model, no key — and a turn cannot be taken until the
  person settles that. The task is held, shown as the objective, and started
  the moment a turn can be taken, through the same endpoint gate a typed first
  message goes through. It is started once.
- **`--vendor`, `--model` and `--effort` choose the provider for one run.**
  The multiplexer passes per-run options to every harness as flags, and these
  are this one's. Each beats one key of `[provider]` — `vendor`, `model`,
  `effort` — and nothing is written to `provider.toml`. Precedence is **flag >
  configuration > built-in default**, per key, applied before the provider is
  resolved (`artm_agent::flags::apply`). A `--vendor` the catalogue (artm's
  table plus `[[provider.vendors]]`) does not list is the command line being
  wrong about what this agent is, so it exits in the shell naming the known
  ids, on the configuration side of
  [ADR-0045](../../SPEC.md#adr-0045--artm-agent-opens-before-it-can-fail)'s
  line. A `--vendor` other than the configured one is applied as `/vendor`
  applies one: the wire follows it, and the configuration's `base_url` and
  `credential` are cleared, because each beats a vendor and was written for the
  other one. The vendor the configuration already names changes nothing. The
  model id is open
  ([ADR-0048](../../SPEC.md#adr-0048--a-model-id-is-open-and-a-vendor-is-a-base-url)).
  `--effort` maps to the same request field `provider.effort` does.
- **A flag is a choice.** `--vendor` marks the vendor chosen, so the vendor
  list does not open; `--model` marks the model chosen. A model `provider.toml`
  wrote for a vendor other than `--vendor`'s is not a choice for this one. With
  both settled and a credential on the machine, a `--task` starts at once —
  still through the endpoint gate a typed first message goes through. A vendor
  with no credential opens on the key, as the missing-credential path always
  does.
- **The conversation is written down before the first turn.** This process
  creates `conversation.jsonl` in the run directory and hands it to the `Run`,
  which appends every message as it is pushed
  ([ADR-0040](../../SPEC.md#adr-0040--a-run-is-recoverable-and-the-transcript-is-what-makes-it-so)).
  It is this process's job because the pairing needs both halves at once — the
  run directory and the conversation the run starts with — and this is the only
  place that holds both. The header names the model the provider will actually
  call, not the one the configuration named, so a transcript cannot claim a
  model that was overridden.
- **A transcript that cannot be written is a sentence, not a refusal.** The run
  works; what it loses is the ability to come back after a restart. So the
  failure is said in the chat once — at creation, or on the turn an append
  first failed — and the task somebody just typed is not refused over it. The
  rule it must not break is the honesty one: a run that stopped being
  recoverable may not present as one that will come back.

### The isolation sequence, which is ordered and not negotiable

**Status: specified, not yet implemented.** This process applies the isolation
that [layered enforcement](../artm-sandbox/SPEC.md#layered-enforcement)
specifies, because it is the only process that **can**: `seccomp(2)` and
`landlock_restrict_self(2)` act on the calling thread and its future children,
so no daemon can impose either on an agent from outside. That is rule 1 of
[ADR-0039](../../SPEC.md#adr-0039--how-a-run-is-isolated-and-who-applies-what), and it is
mechanical rather than architectural taste.

The order is load-bearing in both directions — too early refuses this process its
own inputs, too late means a command has already run unconstrained:

1. **Load the configuration.** Needs the config directories readable.
2. **Open the daemon socket**, if there is a daemon. Needs the runtime directory.
3. **Resolve the credential and hold it.** See below; this is the step with a
   consequence.
4. **Be placed in a cgroup leaf** by the daemon, if there is one
   ([the run's cgroup](../artmd/SPEC.md#the-runs-cgroup-and-the-host-probe)).
   Membership is inherited, so it must precede any spawn; a bound written after
   the descendants exist is the failure that looks like it worked.
5. **Restrict self with Landlock** — read-only on the toolchain store,
   read-write on the worktree and the run directory, TCP connect limited to the
   provider endpoint, signalling scoped to this domain.
6. **Build the seccomp filters** and keep their descriptors for
   `--add-seccomp-fd`.
7. **Spawn `bwrap`**, and from there the framed bash.

**Step 3 becomes a requirement rather than a preference.** Landlock is evaluated
at `open` time and already-open descriptors keep working, so after step 5 this
process cannot re-read a credential from disk. The credential is therefore
resolved **once** and held for the run's life. That agrees with
[ADR-0021](../artm-config/SPEC.md#adr-0021--a-credential-is-a-reference-never-a-value)
rather than straining it — a credential is a reference, the reference is resolved
here, and what is kept is the value with a redacted `Debug` — but it closes a
door: a long run cannot pick up a rotated key without restarting. Worth stating
because the alternative is discovering it as a bug six months after a key
rotation policy arrives.

**This also restricts this process, and that is intended.** The domain in step 5
binds the agent itself, not only its children. An agent holds one model, one
conversation, one worktree and one sandbox and has no business touching anything
else — so a domain that would be too tight for the agent is a domain that is
wrong for its commands too, which makes the restriction a check on the profile
rather than a cost of it.

**It is already true that everything fallible happens before the terminal is
claimed**, and this sequence belongs on that side of the line: a Landlock floor
the host cannot meet, or a `bwrap` that will not accept a filter descriptor, is
a refusal on an ordinary terminal with a named cause — not an alternate screen
that dies in itself.

### The hook points this process owns

`run.pre_start`, `run.post_finish`, and `worktree.post_create` when this process
made the worktree. The rules, in the order they matter:

- **`run.*` runs inside the run's own sandbox**, through the profile this
  process's bash gets. That is `artm-config`'s requirement and it is the
  interesting half of the contract: a hook that could reach further than the
  commands it precedes would be a hole in the sandbox shaped like a
  configuration key.
- **`worktree.post_create` runs on the host**, because its purpose is to touch
  the worktree that was just made — `direnv allow`, `npm ci`, a symlink into a
  shared cache — and a sandbox whose job is to hide the host would hide exactly
  what the hook is for. That is why those points are gated on exec trust rather
  than merely sandboxed.
- **This process does not ask the trust store.** `artm-config` strips
  `[[hook]]` from a project layer that was not trusted with exec, so an entry
  that survived into the loaded configuration came from the user's own
  configuration or from a project they granted exec to. Asking again would be
  asking a question already answered, and answering it conservatively would
  silently drop a hook the user had just permitted.
- **`${branch}` is empty when this agent did not choose a branch**, rather than
  whatever `HEAD` happened to be. A hook receiving a plausible wrong answer is
  worse than one receiving an obviously absent one.
- **`run.post_finish` runs after the terminal is given back**, and its
  `${state}` is the last state the loop *saw* — `Unknown` for a chat that was
  never given an objective, `Failed` when artm itself failed. Not a verdict
  computed here: this crate reports what it was told, which is the whole of
  [ADR-0036](../artm-proto/SPEC.md#adr-0036--a-harness-reports-its-own-state-artm-never-infers-one).
- **A failing hook does not rewrite the run's outcome.** The terminal is
  restored first, then this process's own result decides its exit, then the
  hook's. `on_failure = "fail"` is still honoured — it is the user asking to
  hear about it — but a `post_finish` hook cannot turn a finished run into a
  failed one.

## Reporting

- Outside artm every report is a **no-op**: a harness you cannot run in a bare
  terminal is a harness you cannot debug.
- A report is a **connection, not a session** — connect, handshake, one message,
  hang up — and the reply is read, because a report that got no answer cannot be
  told from one that was dropped.
- It negotiates `AGENT_STATE` and `AGENT_TOKENS` and nothing else, so a reader
  of the handshake can tell a harness from a client.
- **It carries what the agent has spent.** After every model call the driver
  notes the ledger's totals -- input with the cached part counted in, cached,
  output -- on the reporter, and each state report sends them first, as a
  `ReportAgentTokens` on the same connection. First, so the count is recorded
  before the state change a client re-asks on; with the state, never alone,
  because a connection per model call is the storm a once-per-change report
  exists to avoid. Totals, not increments, so a lost one costs nothing the next
  does not repair. Only to a daemon that agreed to `AGENT_TOKENS`, and a count
  the daemon refuses -- the first report from a pane, before its run exists --
  does not stop the state behind it. Tokens and never money: a price is a
  per-model table that changes, and nothing downstream should have to keep it.
- **Waiting on setup is waiting.** Before any run has started, while a vendor,
  model or key is missing, it reports `AwaitingInput` with the note `needs a
  vendor` (or `needs a model`, `needs a key`), and `Starting` again once nothing
  is. Without it the daemon went on counting a pane showing the vendor list as
  `starting` -- busy, in the sidebar, the dashboard and the `◐ N waiting` chip --
  so someone running six agents would not notice it until they looked. It
  follows the facts rather than whether the list is drawn, which is the same
  test the header uses, so the two cannot disagree. Once a run starts the
  driver reports, on the same reporter and so in order after it.
- It always reports `Confidence::Certain`, which is the whole difference between
  this harness and a shim: this one is *told* what it is doing by the model it
  drives.
- **A failed report never stops the agent.** It is said once in the transcript
  and the run carries on.
- **A report never blocks the interface.** It is handed to a worker thread of
  the reporter's own, sent in order, and every step is bounded by a two-second
  timeout -- the connect included, which `UnixStream::connect` has no timeout
  for, so it is made non-blocking and polled. A wedged daemon used to freeze
  the chat, because the loop shares a thread with the keyboard.

## Open decisions

- **Scrollback has no search.** The keyboard motions are page up and page
  down and the wheel scrolls three lines a notch, and a chat whose history you
  cannot search is a chat you re-read; the shape of that answer is `artm`'s
  own copy mode. What does exist is select-to-copy, in the units every text
  field has: a drag marks characters, a double click a word (a path or a flag
  is one word), a triple click the line, and the release puts the text on the
  clipboard with no second gesture. A single click marks and copies nothing.
  Three properties are the point --
  **the text is taken at the transcript's own edge**, so none of the padding and
  none of the pane beside it comes along; **the gutter the line was drawn with
  comes off**, the two-column marker or the four-column rail, and nothing else
  does, because a log whose leading spaces were trimmed no longer lines up; and
  **a click on blank space copies nothing**, because a terminal that honoured
  one would erase what the user copied a minute ago. The clipboard is reached by
  `OSC 52` **and** by a local clipboard command when this machine has one and
  the session is not remote (`wl-copy`, `xclip`, `pbcopy`, or whatever
  `ui.clipboard_command` names). Both, because they fail in opposite
  situations: the sequence crosses ssh and is switched off in several terminals,
  and a helper always works and only on the machine it runs on. Neither failure
  is visible from here, so what the interface reports is what artm did on each
  rather than what became of the clipboard. Claiming the mouse is what takes
  the host terminal's own selection away, so it is asked for by configuration:
  `ui.mouse` at `off` or `passthrough` leaves the drag to the terminal, and the
  guard's leave sequences give the mouse back however the process ends.
- **One line of input.** `Enter` submits, so a multi-line message needs a key
  this does not bind yet. The composer deliberately does not grow history
  browsing: `Up` belongs to the transcript.
- **No per-turn streaming.** `artm-provider` assembles a whole response before
  returning it, so prose appears a turn at a time rather than a word at a time.
  Changing that is a provider decision, not an interface one.
- **A held credential cannot be rotated mid-run**, which the isolation sequence
  above makes structural rather than incidental. For a run measured in minutes
  this is nothing; for the long runs artm is built to make possible it is a
  question with no answer here. The shapes available: re-exec the agent on a
  rotation signal, keep an already-open descriptor to the credential source
  across the Landlock boundary, or declare rotation out of scope for a run's
  lifetime. The third is honest and is probably right, but it should be written
  down rather than defaulted into.
- **Where the host facts come from when there is no daemon.** Steps 4 and 5 of
  the isolation sequence assume a published capability set and a delegated
  cgroup leaf. Run in a bare terminal — which this crate insists must work —
  there is neither. See
  [artmd's open decisions](../artmd/SPEC.md#open-decisions); the answer decides
  whether a daemonless agent is as isolated as a herded one, and if not, whether
  it says so.
