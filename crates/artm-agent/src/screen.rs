//! The interface: a header, the transcript, the line you type into, a status
//! row — and, when there is no credential yet, the vendor list instead.
//!
//! ## What this is trying to be
//!
//! An agent CLI of the kind a user already knows: it opens, it says what it is,
//! it has its own commands, and it says what it cannot do rather than refusing
//! to appear. That last clause is [ADR-0045] and it is the reason this file has
//! a [`setup`](Ui::setup_lines) view at all — a missing key prevents a *turn*,
//! not an interface, so it is drawn rather than thrown.
//!
//! There is no pane layout here and there is not going to be one. This is
//! **one** agent; the thing that shows you six of them is the multiplexer,
//! which mirrors this process's pane like any other. A harness that grew its
//! own split screen would be a second multiplexer with a worse model of panes.
//!
//! ## The visual identity, and what each part of it is for
//!
//! - **A spine down the first column.** Every entry's marker sits in column
//!   zero in the entry's own colour, and a command's output hangs behind a dim
//!   rail. A transcript is read by scanning that column, so it is the one thing
//!   drawn at full strength on every row.
//! - **A header that says what this agent is**, and a status row that says what
//!   it is made of. Between them they answer the four questions somebody has
//!   when they look at an agent they left running: what was it asked, what is
//!   it doing, which model is answering, and where is it writing.
//! - **Chrome yields before content.** At eighty columns the status row carries
//!   the model, the sandbox, the branch and the tokens used; at forty it carries the
//!   model. The rules and the header go before the transcript loses a row. See
//!   [`Ui::rows`], where the yielding order is written down as a list because
//!   that is what it is.
//! - **Colour agrees, never carries.** Every distinction is a glyph first. See
//!   [`crate::theme`], which is mostly an argument about why that rule exists.
//!
//! ## Why it is composed rather than printed
//!
//! Everything goes through [`artm_term::Compositor`], which diffs the frame it
//! composed against the one on screen and writes only what changed. A chat
//! redraws on every keystroke, and a program that reprinted a screenful per
//! character typed would be unusable over ssh.
//!
//! [ADR-0045]: ../../../SPEC.md

use artm_config::{Key, KeyCode, Mods};
use artm_core::{Pos, Result, Size, TaskState};
use artm_grid::{Attrs, CursorShape};
use artm_term::{Compositor, RenderBackend, RenderOp, Span, StyledLine, TermCaps};

use crate::chat::{Chat, Entry};
use crate::command::{Command, Parsed};
use crate::composer::Composer;
use crate::driver::{Control, Update};
use crate::facts::{Credential, Facts};
use crate::pane::{self, Pane};
use crate::theme::{Glyphs, Palette};

/// The narrowest terminal this interface is honest at.
///
/// Below this the transcript wraps into nonsense — a marker, a space and
/// nothing to read — and saying so beats drawing it.
pub const MIN_COLS: u16 = 32;
/// The shortest: the composer, the status row, and two lines of transcript.
pub const MIN_ROWS: u16 = 4;

/// Below this many rows the header and the rules are dropped, in that order.
const ROWS_FOR_HEADER: u16 = 6;
/// Below this many rows there is no room for a rule to earn its line.
const ROWS_FOR_RULES: u16 = 12;

/// How many rows the transcript keeps for itself when the command menu is up.
const MIN_TRANSCRIPT_ROWS: usize = 2;

/// The narrowest transcript that gets an opening session block.
///
/// Below this the border has taken four of the columns the facts needed and the
/// values wrap inside a box that is mostly box. The block is the **first** thing
/// this interface gives up, before the pane and before any chrome, because it is
/// the one part whose whole content is also on the status row — see
/// [`Ui::session_block`].
const COLS_FOR_SESSION_BLOCK: u16 = 48;

/// The editing keys `/help` prints, in the order it prints them.
///
/// A table rather than prose, for the same reason the command summaries are one
/// per row: this is a list a reader scans for the one key they wanted, and a
/// paragraph makes them read all of it to find out it is not there.
///
/// Each of these is answered in [`Ui::key_inner`], and the pairing is checked:
/// `every_key_help_row_is_a_key_that_does_something` presses every row.
const KEY_HELP: &[(&str, &str)] = &[
    ("^A / Home", "go to the start of the line"),
    ("^E / End", "go to the end of the line"),
    ("^B / ^F", "back or forward one character, as the arrows do"),
    ("Alt+B / Alt+F", "back or forward one word, as Ctrl+arrow does"),
    ("^W / Ctrl+Backspace", "rub out the word behind the cursor"),
    ("^K", "delete to the end of the line"),
    ("^U", "throw the whole line away"),
    ("Delete", "delete the character under the cursor"),
    ("^L", "clear the screen; the agent keeps its context"),
    ("Shift+Tab", "cycle the mode: auto, ask, plan"),
    ("PageUp / PageDown", "read back through the transcript"),
];

/// The keys a command waiting for approval answers to, which `/keys` prints
/// after [`KEY_HELP`].
///
/// A table of its own because these are not editing keys: while a command is
/// waiting, *only* these do anything, and every other key is held back so a
/// half-typed message cannot answer the question. The prompt's own keys row
/// says the same in fewer words; this is where a person who wants to know
/// before the question arrives can read it. Pressed by
/// `every_approval_key_answers_a_waiting_command`.
const APPROVAL_HELP: &[(&str, &str)] = &[
    ("y / Enter", "run it (only y when a tripwire is why it asks)"),
    ("n / Esc / ^C", "do not run it; the agent is told you said no"),
    ("a", "run it, and stop asking - after one more question"),
];

/// How long a question ignores keys for after it appears, and after every key
/// it ignored.
///
/// A person typing a message when a question arrives would otherwise answer
/// it with whatever their next letter was -- `Enter`, `y` and `a` all approve
/// -- so a question only listens once the typing has paused for this long. A
/// burst that started before the question keeps it deaf until the burst ends,
/// which is the case that matters: the hands that were writing "yes, and also
/// ..." in the composer were not answering a question they had not seen.
pub const ANSWER_GUARD: std::time::Duration = std::time::Duration::from_millis(300);

/// Where the interface reads the time for [`ANSWER_GUARD`]. Injectable, so a
/// test can say how long has passed rather than sleeping for it.
#[derive(Clone)]
pub struct Clock(std::sync::Arc<dyn Fn() -> std::time::Instant + Send + Sync>);

impl Clock {
    /// The system's monotonic clock.
    #[must_use]
    pub fn system() -> Self {
        Self(std::sync::Arc::new(std::time::Instant::now))
    }

    /// A clock that reads whatever `now` says.
    pub fn new(now: impl Fn() -> std::time::Instant + Send + Sync + 'static) -> Self {
        Self(std::sync::Arc::new(now))
    }

    fn now(&self) -> std::time::Instant {
        (self.0)()
    }
}

impl std::fmt::Debug for Clock {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Clock")
    }
}

/// How wide the name-and-usage column is in `/help` and in the command menu.
///
/// Fixed rather than measured, and shared by both so they line up. The
/// argument strings are not the same length -- `/vendor [save] <vendor>
/// [model-id]` is 34 columns against `/quit`'s 5 -- and the transcript is
/// sixty-six columns wide once the pane has taken its thirty-two, so a measured
/// column pushes every summary out by the width of the longest usage line there
/// happens to be. One entry overflowing its column costs one wrapped row;
/// measuring costs twelve.
const HELP_NAME_COL: usize = 22;

/// How many transcript lines one notch of the wheel moves.
const WHEEL_LINES: isize = 3;

/// How close together two presses on one cell must be to count as a double
/// click. Half a second, which is what most desktops default to.
const MULTI_CLICK: std::time::Duration = std::time::Duration::from_millis(500);

/// How far `PageUp` and `PageDown` move a picker's mark.
const PICKER_PAGE: usize = 10;

/// What a keystroke meant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// Tell the loop something.
    Send(Control),
    /// Use this model for the next agent this process starts.
    ///
    /// Carried out rather than applied here for the same reason as
    /// [`Self::Credential`]: which model is asked is a property of the
    /// provider the binary builds, and this type draws a screen. It also means
    /// the binary is the one place that knows whether a run is already in
    /// flight -- and a model cannot be changed under one.
    SetModel(artm_provider::Model),
    /// Send this agent's turns to this vendor, and whether to write the
    /// choice down.
    ///
    /// Carried out by the binary for the same reason as [`Self::SetModel`]: a
    /// vendor is an endpoint, a wire and a credential, and all three are
    /// properties of the provider the binary builds. What this type knows is
    /// that the person named a vendor artm has in its catalogue; what happens
    /// next -- whether a key for it is already in the environment, whether one
    /// artm saved is on disk, whether the choice can be written to a
    /// configuration file -- is answerable only where the paths and the
    /// assembly are.
    ///
    /// Always written down: a vendor is chosen once, and the model is chosen
    /// after it, from what the vendor serves -- see [`Self::PickModel`].
    SetVendor { vendor: artm_provider::Vendor },
    /// A bare `/model`: ask the vendor in force what it serves, and open the
    /// picker on the answer.
    ///
    /// Carried out by the binary for [`Self::ListModels`]'s reason; what comes
    /// back is an [`Update::Models`], which opens the picker, or a note saying
    /// why there is nothing to pick from.
    PickModel { vendor: String },
    /// `/vendor add`, `/vendor set` and `/vendor remove`: change the
    /// catalogue, in artm's `provider.toml`.
    ///
    /// Carried out by the binary for the reason every other change to the
    /// configuration is: the paths and the configuration in force are there.
    /// What this type has done is read the line into the entry it describes,
    /// starting a `set` from the entry as it is listed, so the binary is handed
    /// a whole entry and never a list of edits it would have to reinterpret.
    EditVendors(crate::vendors::Change),
    /// Put this text on the clipboard.
    ///
    /// Carried out by the binary because the clipboard is the terminal's, and
    /// this type does not own one: what reaches it is an `OSC 52`, written by
    /// the backend, which is also the only thing that can report whether the
    /// write was refused for being too large. Never empty — a selection with no
    /// text in it is not a copy, because a terminal that honoured one would
    /// erase whatever the user copied before it.
    Copy(String),
    /// `/diff`: show what the worktree has changed.
    ///
    /// Carried out by the binary because it is a `git` subprocess, and nothing
    /// on the drawing path may wait on one; the answer arrives as a note.
    Diff,
    /// `/model list`: ask the vendors what they serve.
    ///
    /// Carried out by the binary because answering it is a request per vendor
    /// over a network, and this type draws a screen — the same division
    /// [`Self::SetVendor`] is on. What comes back arrives as ordinary notes, in
    /// the transcript, where every other answer to a command lands.
    ///
    /// `vendor` is `Some` when the line named one, which is how a catalogue too
    /// long to read whole is read one vendor at a time.
    ListModels { vendor: Option<String> },
    /// A credential the person typed, and whether to write it down.
    ///
    /// Carried out to the binary rather than handled here because applying one
    /// means building a provider, and this type draws a screen. **The secret
    /// is in this value and nowhere else**: it is never an `Entry`, never a
    /// note, never in the composer once it has been taken, and never logged.
    Credential { secret: String, save: bool },
    /// The person's answer to an [`Update::Approve`]: run the command or
    /// do not. Carried out by the binary, which holds the gate's sender.
    Approve(bool),
    /// The person's answer to [`Ui::ask_endpoint`]: whether this session may
    /// send a credential to an endpoint they added themselves. Carried out by
    /// the binary, which holds the session's list of confirmed endpoints and
    /// the switch that was waiting on the answer.
    ConfirmEndpoint { vendor: artm_provider::Vendor, yes: bool },
    /// Leave.
    Quit,
    /// The interface handled it; redraw.
    Handled,
    /// Nothing happened, so nothing needs drawing.
    Ignored,
}

/// What a picker's rows are, which decides what taking one does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Picking {
    /// A vendor's model ids: taking one is [`Action::SetModel`].
    Model,
    /// The vendor catalogue: taking one is [`Action::SetVendor`].
    Vendor,
}

/// A list to choose one row from, drawn in a box of its own above the
/// composer.
///
/// **Modal, and nothing is typed while it is open.** It used to read the
/// composer as a filter, which put a list and a text field under the same keys:
/// a letter meant "narrow" to one and "type" to the other, and the line a
/// person was writing became a search they had not asked for. Now the arrows
/// move, `Enter` takes, `Esc` leaves, and every other key does nothing until it
/// closes -- the composer is left exactly as it was.
#[derive(Debug, Clone)]
struct Picker {
    what: Picking,
    /// The box's heading: what is being chosen, and from whom.
    title: String,
    /// What taking a row sends: a model id or a vendor id.
    ids: Vec<String>,
    /// A dim note after each id, the same length as `ids`; empty for none.
    notes: Vec<String>,
    /// The id in force, marked in the list.
    current: Option<String>,
    selected: usize,
}

/// The characters `from..to` of a line, drawn as marked.
///
/// Reverse video rather than a colour, and that is the project's rule rather
/// than a preference: a distinction a reader must not miss is carried by
/// something other than a hue, and a selection highlight drawn as a background
/// colour is invisible in a terminal whose theme happens to use that colour.
/// The spans keep their own colours and attributes, so a marked command still
/// reads as a command.
///
/// Spans are split where the range cuts them; a range that runs past the
/// line's text is padded with marked blanks so a selection that ends on an
/// empty column still shows where it ends.
fn reversed_range(line: &StyledLine, from: usize, to: usize) -> StyledLine {
    let mut out: Vec<Span> = Vec::new();
    let mut at = 0usize;
    for span in line.spans() {
        let chars: Vec<char> = span.text.chars().collect();
        let (start, end) = (at, at + chars.len());
        at = end;
        let cut_from = from.clamp(start, end) - start;
        let cut_to = to.clamp(start, end) - start;
        let piece = |a: usize, b: usize| Span {
            text: chars[a..b].iter().collect::<String>(),
            fg: span.fg,
            attrs: span.attrs,
        };
        if cut_from > 0 {
            out.push(piece(0, cut_from));
        }
        if cut_to > cut_from {
            out.push(piece(cut_from, cut_to).with(Attrs::REVERSE));
        }
        if chars.len() > cut_to.max(cut_from) {
            out.push(piece(cut_to.max(cut_from), chars.len()));
        }
    }
    if to > at {
        out.push(Span::plain(" ".repeat(to - at.max(from))).with(Attrs::REVERSE));
    }
    StyledLine::new(out)
}

/// Where the transcript sits on the screen.
///
/// Rows from the top of the terminal, and how many columns of each one belong
/// to the transcript rather than to the pane beside it. Both halves matter to a
/// pointer: the first says which transcript row was clicked, the second says
/// where the text stops and the padding starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Layout {
    /// The first screen row the transcript occupies.
    pub top: u16,
    /// How many rows it occupies.
    pub rows: u16,
    /// How many columns of each row are the transcript's.
    pub cols: u16,
}

impl Layout {
    /// Which transcript row a screen row is, if it is one at all.
    #[must_use]
    pub const fn row_at(self, screen_row: u16) -> Option<u16> {
        if self.rows == 0 || screen_row < self.top || screen_row >= self.top + self.rows {
            return None;
        }
        Some(screen_row - self.top)
    }

    /// The same, clamped into the transcript.
    ///
    /// The difference between the two is the difference between a press and a
    /// drag: a drag that leaves the transcript means "keep going to the edge",
    /// which is what every terminal does and what somebody who overshot
    /// expects, while a press outside it is not a selection in it and clamping
    /// one invents a gesture nobody made. The same division `artm`'s own
    /// selection draws, for the same reason.
    #[must_use]
    pub const fn clamped_row(self, screen_row: u16) -> Option<u16> {
        if self.rows == 0 {
            return None;
        }
        if screen_row < self.top {
            return Some(0);
        }
        if screen_row >= self.top + self.rows {
            return Some(self.rows - 1);
        }
        Some(screen_row - self.top)
    }
}

/// The whole interface.
#[derive(Debug)]
pub struct Ui {
    chat: Chat,
    composer: Composer,
    state: TaskState,
    /// The tokens this conversation has used, as the vendor reported them.
    /// `None` until a turn has come back.
    tokens: Option<crate::driver::Tokens>,
    /// What the agent was asked to do, for the header.
    task: String,
    /// How long the current turn has been running.
    elapsed: Option<std::time::Duration>,
    /// How many 100 ms ticks this interface has seen, for the spinner.
    ///
    /// A counter rather than a stored frame, so the animation is a pure
    /// function of it and the drawing path has nothing to keep in step. It is
    /// only advanced while there is something to animate — see [`Self::tick`] —
    /// so an idle interface still composes an identical frame and still writes
    /// nothing.
    tick: u64,
    /// How many lines up from the bottom the transcript is scrolled.
    scroll: usize,
    /// What the last turn's prompt took, and the model's window, for the
    /// footer's context token. `None` until a turn reports usage — a figure
    /// artm would have to invent is a figure it does not draw.
    context: Option<(u64, u32)>,
    /// artm's last word to the user, on the status row.
    note: String,
    /// What this agent is made of, and what it is missing.
    facts: Facts,
    palette: Palette,
    /// Whether this terminal can draw a triple at all, kept so the palette can
    /// be re-picked when the terminal says — or changes — which kind it is.
    truecolor: bool,
    glyphs: Glyphs,
    /// Whether the vendor list is showing instead of the transcript.
    setup: bool,
    /// The row of the setup page's vendor list the mark is on, once a key has
    /// moved it. `None` until then: the mark starts on the vendor in force,
    /// or on the first row, which is the first one ready in this shell.
    setup_cursor: Option<usize>,
    /// The vendors this agent can be pointed at: artm's own, plus whatever
    /// `[[provider.vendors]]` added.
    ///
    /// Held rather than looked up globally because the catalogue is built from
    /// the configuration in force — see `artm_provider::vendor` — so the list
    /// `/vendor` draws and the list `resolve_provider_in` resolves against are
    /// the same list by construction.
    catalogue: artm_provider::Catalogue,
    /// A credential is being typed. `Some(save)` while the composer is masked.
    ///
    /// The composer is reused rather than given a second buffer, so there is
    /// one place a typed line can be and one place it is cleared from. What
    /// changes is that the line is drawn as dots and, on submit, leaves as an
    /// [`Action::Credential`] instead of becoming an entry.
    secret: Option<bool>,
    /// Which row of the command menu `<Tab>` and `Enter` would take.
    ///
    /// An index into the candidates [`Command::completions`] returns for what
    /// is typed, and therefore only meaningful while that list is non-empty.
    /// It is clamped rather than kept in step, because the list is recomputed
    /// from the composer on every frame and a stored copy of it would be a
    /// second source of truth for what is on the screen.
    selected: usize,
    /// The model picker, while it is open: what the vendor said it serves.
    ///
    /// Drawn where the command menu is, and answered by the same keys -- the
    /// arrows move, `Enter` takes, `Esc` leaves -- with the composer as its
    /// filter, because an aggregator serves hundreds and typing narrows them
    /// faster than scrolling does. A line that starts with `/` is a command
    /// again, so the picker never stands between a person and `/help`.
    picker: Option<Picker>,
    /// What the pointer has marked in the transcript, if anything.
    ///
    /// Dropped whenever what is on the screen moves under it — a new entry, a
    /// scroll, a resize — because a highlight over rows that have shifted is a
    /// highlight over text the user did not mark, and the copy taken from it
    /// would be of whatever moved into its place.
    marked: Option<crate::select::Selection>,
    /// The last press: when, where, and how many quick presses on that cell
    /// came before it -- which is what makes a double click a word.
    clicks: Option<(std::time::Instant, crate::select::Point, u8)>,
    /// How much the agent may do unasked; `Shift+Tab` cycles it. Shared with
    /// the loop, which reads it as each command is about to run -- see
    /// [`crate::mode`].
    mode: crate::mode::Shared,
    /// A command waiting for a yes or a no, while there is one.
    ///
    /// Modal while it lasts: `y` or `Enter` runs it, `n`, `Esc` or `^C` does
    /// not, `a` runs it and switches to auto. Everything else is ignored, so a
    /// person half-way through typing a message does not approve a command by
    /// typing a `y` into it -- and for [`ANSWER_GUARD`] after it appears, so
    /// does every key, those included.
    pending: Option<String>,
    /// Whether a tripwire is why [`Self::pending`] asks. Such a question takes
    /// only an explicit `y`: `Enter` is the key a person presses without
    /// reading, and `a` would turn the asking off.
    tripped: bool,
    /// Until when a question ignores keys. See [`ANSWER_GUARD`].
    deaf_until: Option<std::time::Instant>,
    /// What [`Self::deaf_until`] is measured with.
    clock: Clock,
    /// When the question now open was put, by [`Self::clock`]: the card's
    /// "waiting 41s". `None` when no question has arrived in this process,
    /// which a resumed run's question has not.
    asked_at: Option<std::time::Instant>,
    /// When the run's end arrived, by [`Self::clock`]: the end card's "4m
    /// ago". `None` for an end this process did not see happen.
    ended_at: Option<std::time::Instant>,
    /// The agent's loop has gone ([`Update::Ended`]): nothing typed reaches it
    /// any more, so the end card offers only leaving.
    loop_gone: bool,
    /// Which of the open question's options the card has marked: what
    /// `Enter` on an empty composer sends. Back to the first with every new
    /// question.
    choice: usize,
    /// The card's age as last drawn, so a tick repaints only when it moves.
    /// See [`Self::tick`].
    card_age: String,
    /// Whether the person has been told, for the question in [`Self::pending`],
    /// that the line is not listening. Once per question: a burst of typing
    /// costs one note, not one per key.
    nudged: bool,
    /// `a` was pressed and its one more question has not arrived yet.
    auto_pending_confirmation: bool,
    /// Whether the question in [`Self::pending`] is the one more that `a`
    /// asked for, which the prompt says.
    last_question: bool,
    /// A vendor entry from the user's own configuration that a credential is
    /// about to be sent to for the first time this session, waiting on a yes
    /// or a no. Modal in the same way as [`Self::pending`], and for a sharper
    /// reason: the entry may have been pasted from somewhere, and its URL is
    /// the only thing standing between the key and whoever wrote it.
    endpoint_question: Option<artm_provider::Vendor>,
    /// The standing facts drawn down the right-hand side. See [`crate::pane`].
    pane: Pane,
    compositor: Compositor,
    size: Size,
    dirty: bool,
}

impl Ui {
    #[must_use]
    pub fn new(size: Size, caps: TermCaps) -> Self {
        Self::with_facts(size, caps, Facts::default())
    }

    #[must_use]
    pub fn with_facts(size: Size, caps: TermCaps, facts: Facts) -> Self {
        Self::with_catalogue(size, caps, facts, artm_provider::Catalogue::builtin())
    }

    /// The whole interface, told which vendors exist.
    ///
    /// What the binary calls, because the binary is where the configuration is
    /// read. [`Self::with_facts`] keeps the built-in catalogue, which is what a
    /// test wants and what an interface opened without a configuration shows.
    #[must_use]
    pub fn with_catalogue(
        size: Size,
        caps: TermCaps,
        facts: Facts,
        catalogue: artm_provider::Catalogue,
    ) -> Self {
        // The setup view opens by itself exactly when a turn could not be
        // taken. Not a dialog and not a modal: the composer stays usable, the
        // commands all work, and typing a message dismisses it.
        let setup = !facts.can_take_a_turn();
        Self {
            chat: Chat::new(),
            composer: Composer::new(),
            state: TaskState::Starting,
            tokens: None,
            task: String::new(),
            elapsed: None,
            tick: 0,
            scroll: 0,
            context: None,
            note: String::new(),
            facts,
            // The honest palette for a terminal that has not answered yet. The
            // queries go out with the enter sequences and the replies arrive
            // with everything else the keyboard sends, so the first frame or
            // two are drawn in the terminal's own cyan and then the brand hue
            // lands. Picking a hue before the answer and correcting it after
            // would be the same two frames with a guess in the first one.
            palette: Palette::default(),
            truecolor: caps.truecolor,
            glyphs: Glyphs::new(caps.unicode),
            setup,
            setup_cursor: None,
            catalogue,
            secret: None,
            selected: 0,
            picker: None,
            marked: None,
            clicks: None,
            mode: crate::mode::Shared::default(),
            pending: None,
            tripped: false,
            deaf_until: None,
            clock: Clock::system(),
            asked_at: None,
            choice: 0,
            ended_at: None,
            loop_gone: false,
            card_age: String::new(),
            nudged: false,
            auto_pending_confirmation: false,
            last_question: false,
            endpoint_question: None,
            pane: Pane::new(),
            compositor: Compositor::new(size, caps),
            size,
            dirty: true,
        }
    }

    #[must_use]
    pub const fn chat(&self) -> &Chat {
        &self.chat
    }

    /// The vendors this agent can be pointed at.
    ///
    /// Read by the binary, which is what carries out an
    /// [`Action::ListModels`]: the list it asks is the list this screen drew.
    #[must_use]
    pub const fn catalogue(&self) -> &artm_provider::Catalogue {
        &self.catalogue
    }

    /// Replace the vendors this agent can be pointed at, after `/vendor add`,
    /// `set` or `remove` changed them.
    ///
    /// The vendor in force is looked up again so the status row describes the
    /// entry as it now is, but its *endpoint* is left alone: that is what turns
    /// are actually sent to, and only [`Self::vendor_changed`] -- called when
    /// the binary has rebuilt the provider -- may say it moved.
    pub fn set_catalogue(&mut self, catalogue: artm_provider::Catalogue) {
        if let Some(current) = &self.facts.vendor
            && let Some(listed) = catalogue.find(&current.id)
        {
            self.facts.vendor = Some(listed.clone());
        }
        self.catalogue = catalogue;
        self.dirty = true;
    }

    #[must_use]
    pub const fn state(&self) -> TaskState {
        self.state
    }

    #[must_use]
    pub const fn composer(&self) -> &Composer {
        &self.composer
    }

    #[must_use]
    pub const fn facts(&self) -> &Facts {
        &self.facts
    }

    /// Whether the vendor list is showing.
    #[must_use]
    pub const fn in_setup(&self) -> bool {
        self.setup
    }

    /// What this agent is waiting on the person to set up before it can do
    /// anything, or `None` when it is not.
    ///
    /// `Some` only before any run has started (the state is still
    /// `Starting`) and while a turn could not be taken: then the agent is not
    /// starting at all, it is waiting on a choice. The header says so, and the
    /// binary reports `AwaitingInput` with this as its note, so the
    /// multiplexer's sidebar, `n` and waiting count agree with this screen
    /// rather than counting the pane as busy. Not tied to the vendor list
    /// being drawn: a task typed over the list puts the list away, and the
    /// agent is still waiting on the same choice.
    #[must_use]
    pub const fn waiting_on_setup(&self) -> Option<&'static str> {
        if matches!(self.state, TaskState::Starting) { self.facts.missing() } else { None }
    }

    /// Whether a credential is being typed, and the composer is masked.
    #[must_use]
    pub const fn in_secret(&self) -> bool {
        self.secret.is_some()
    }

    /// Whether a frame would show anything new.
    #[must_use]
    pub const fn needs_draw(&self) -> bool {
        self.dirty
    }

    pub fn note(&mut self, text: impl Into<String>) {
        self.note = text.into();
        self.dirty = true;
    }

    /// Ask for the task, on the status row: what a new agent with no task
    /// says first.
    ///
    /// Held back while no vendor is chosen. Under the vendor list a line
    /// typed is a vendor id or a pasted key, never a task, so the invitation
    /// there asked for the one thing that could not yet be given. It shows
    /// once a vendor is, unless something else has been said since.
    pub fn invite_task(&mut self) {
        self.note(TASK_INVITATION);
    }

    /// The status row's aside, as drawn: [`Self::note`], less an invitation
    /// to type a task that cannot be taken yet. See [`Self::invite_task`].
    fn shown_note(&self) -> &str {
        if self.note == TASK_INVITATION && !self.facts.chosen.vendor { "" } else { &self.note }
    }

    /// What this agent was asked to do, for the header.
    pub fn set_task(&mut self, task: impl Into<String>) {
        self.task = task.into();
        self.dirty = true;
    }

    /// Which kind of terminal this is, as it has now reported itself.
    ///
    /// Drives [`Palette::new`], which is the whole of what the answer is for:
    /// the brand accent is picked against the background it will land on. Also
    /// the path a *theme change* arrives by — `DEC 2031` pushes an unasked
    /// report when a user switches their terminal to light at six in the
    /// evening, and an interface that only asked once would spend the rest of
    /// the evening unreadable.
    pub fn set_appearance(&mut self, appearance: artm_term::Appearance) {
        let palette = Palette::new(appearance, self.truecolor);
        if palette != self.palette {
            self.palette = palette;
            self.dirty = true;
        }
    }

    /// The colours this interface is drawing in, for a test.
    #[must_use]
    pub const fn palette(&self) -> Palette {
        self.palette
    }

    /// One frame of the clock, from the loop's existing 100 ms tick.
    ///
    /// **Only marks the screen dirty when something on it moves**, which is the
    /// property that keeps `a_frame_that_changed_nothing_writes_nothing` true:
    /// an interface waiting on a person is a frame identical to the last one,
    /// and ten diffs a second over a frame that did not change is what a
    /// compositor exists to make free. A turn in flight is the one state with an
    /// animation in it, so it is the one state that redraws on a tick.
    pub fn tick(&mut self) {
        self.tick = self.tick.wrapping_add(1);
        if matches!(self.state, TaskState::Working | TaskState::Starting) {
            self.dirty = true;
        }
        // A question's card counts how long it has waited, so it repaints when
        // the count it would draw differs from the one on the screen -- once a
        // second at most, and never on a frozen clock.
        let age = self.card_age();
        if age != self.card_age {
            self.card_age = age;
            self.dirty = true;
        }
    }

    /// Which frame of the spinner is showing, for a test.
    #[must_use]
    pub const fn frame(&self) -> u64 {
        self.tick
    }

    /// What the last turn put in front of the model, and the window it had.
    ///
    /// `None` until a turn has reported usage. Shown as context *remaining*
    /// rather than tokens spent, because the question a person asks a footer is
    /// how much room is left before a conversation has to be cut, not how many
    /// tokens went past.
    pub fn set_context(&mut self, used: u64, window: u32) {
        self.context = Some((used, window));
        self.dirty = true;
    }

    /// How long the turn in flight has been running.
    pub fn set_elapsed(&mut self, elapsed: Option<std::time::Duration>) {
        if self.elapsed != elapsed {
            self.elapsed = elapsed;
            self.dirty = true;
        }
    }

    /// Which model the next agent will ask, once the binary has accepted it.
    ///
    /// Separate from [`Action::SetModel`] on purpose: the interface shows what
    /// is true, and this is only true after the binary has agreed to it.
    pub fn model_changed(&mut self, model: artm_provider::Model) {
        self.facts.model = model;
        self.facts.chosen.model = true;
        // The choice that completed the set closes the page that asked for it.
        if self.facts.can_take_a_turn() {
            self.setup = false;
        }
        self.answer(format!("the next turn will ask {}", model.id()));
    }

    /// Record that a credential arrived after the interface opened.
    pub fn credential_resolved(&mut self, source: impl Into<String>) {
        self.facts.credential = Credential::Ready { source: source.into() };
        self.setup = false;
        self.dirty = true;
    }

    /// Open the credential prompt: the composer masks, and the next line
    /// submitted leaves as an [`Action::Credential`].
    ///
    /// Shared by `/key` and by a `/vendor` switch that landed on a vendor with
    /// no resolvable key, which is the common case of both -- somebody picking
    /// a vendor in this interface is somebody who has its key in a browser tab.
    /// One method rather than two so that there is one place the composer is
    /// put into its masked state and one sentence describing where the key
    /// goes.
    pub fn ask_for_credential(&mut self, save: bool) {
        self.picker = None;
        self.secret = Some(save);
        self.composer.clear();
        let where_to = if save {
            "it will be used now and written to artm's config directory, 0600"
        } else {
            "it will be used for this session only; `/key save` also writes it down"
        };
        self.note(format!("paste the key and press Enter - {where_to}"));
    }

    /// Record that this agent's turns now go somewhere else.
    ///
    /// Takes the resolved endpoint rather than reading `vendor.base_url`,
    /// because they can differ: an explicit `provider.base_url` in a
    /// configuration layer beats the vendor's own, and the endpoint a user
    /// debugging a 404 needs to see is the one turns are actually sent to.
    pub fn vendor_changed(
        &mut self,
        vendor: artm_provider::Vendor,
        endpoint: String,
        credential: Credential,
    ) {
        // A model id is its vendor's, so a different vendor leaves none chosen
        // -- the binary has removed it from `provider.toml` for the same reason
        // -- and a list of the old vendor's ids is no longer a list to pick
        // from.
        if self.facts.vendor.as_ref().is_none_or(|was| was.id != vendor.id) {
            self.facts.chosen.model = false;
        }
        self.picker = None;
        self.facts.vendor = Some(vendor);
        self.facts.endpoint = endpoint;
        self.facts.credential = credential;
        self.facts.chosen.vendor = true;
        if self.facts.can_take_a_turn() {
            self.setup = false;
        }
        self.dirty = true;
    }

    pub fn push(&mut self, entry: Entry) {
        // What was marked was marked over the rows as they were. An entry
        // arriving moves them, so the mark goes rather than sliding onto text
        // nobody pointed at.
        self.marked = None;
        // The pane's shell row says how the last command ended, and this is
        // the one place that is told: the shell only says it has stopped.
        if let Entry::Ran { outcome, failed, .. } = &entry {
            let (status, _) = crate::chat::exit_line(outcome);
            let failed = *failed || status.as_ref().is_some_and(|(exit, _)| *exit != 0);
            self.pane.set_ended(failed, status.as_ref().map_or("", |(_, wall)| wall.as_str()));
        }
        if matches!(entry, Entry::Asked { .. }) {
            self.asked_at = Some(self.clock.now());
            self.choice = 0;
        }
        if matches!(entry, Entry::Done { .. } | Entry::Stopped { .. })
            || matches!(&entry, Entry::Note { text } if text.starts_with(STOPPED_NOTE))
        {
            self.ended_at = Some(self.clock.now());
        }
        self.chat.push(entry);
        // An arriving entry means there is something to read, so the vendor
        // list stops being the most useful thing on the screen.
        if !matches!(self.chat.last(), Some(Entry::Note { .. })) {
            self.setup = false;
        }
        self.dirty = true;
    }

    /// Put an answer in the transcript, where it will be read.
    ///
    /// The difference from [`Self::push`] is the setup page. A note that
    /// answers something the person has just typed lands in the transcript,
    /// and the vendor list is drawn *over* the transcript — so `/help`,
    /// `/tokens`, `/worktree` and `/sandbox` under a missing key each wrote a
    /// perfectly good answer onto a screen nobody could see, which is
    /// indistinguishable from a command that does nothing. Every command
    /// answers through here for that reason, and `/vendor` is the one that
    /// puts the page back.
    pub fn answer(&mut self, text: impl Into<String>) {
        self.setup = false;
        self.scroll = 0;
        self.push(Entry::Note { text: text.into() });
    }

    /// Fold one message from the loop.
    pub fn apply(&mut self, update: Update) {
        self.dirty = true;
        match update {
            Update::Entry(entry) => {
                // After `/clear` the first thing typed is the new conversation's
                // objective, which is what the header names.
                if let Entry::You { text } = &entry
                    && self.task.is_empty()
                {
                    self.task.clone_from(text);
                }
                self.push(entry);
            }
            Update::State(state) => self.state = state,
            Update::Tokens(t) => self.tokens = Some(t),
            Update::Context { used, window } => self.set_context(used, window),
            Update::Failed(reason) => {
                // The run is over, so the header says so rather than going on
                // reading `working` under a note that it stopped.
                self.state = TaskState::Failed;
                self.elapsed = None;
                self.push(Entry::Note { text: format!("{STOPPED_NOTE}{reason}") });
            }
            Update::Running(command) => self.pane.set_running(command),
            // The conversation this screen was drawing has been put aside, so
            // what is drawn of it goes too, along with the header's task and
            // the context figure -- both described the old conversation, and a
            // new one has neither until its first message.
            Update::Cleared => {
                self.chat.clear_view();
                self.marked = None;
                self.scroll = 0;
                self.setup = false;
                self.task.clear();
                self.context = None;
            }
            Update::Approve { command, tripped } => {
                self.pending = Some(command);
                self.tripped = tripped;
                self.deafen();
                self.nudged = false;
                // `a` put the mode to auto and owes one question; this is it
                // when the gate has just spent it -- auto with nothing owed,
                // and yet a question.
                self.last_question = !self.mode.owes_one_more()
                    && std::mem::take(&mut self.auto_pending_confirmation);
                self.scroll = 0;
            }
            Update::Changes(changes) => self.pane.set_changes(changes),
            Update::Models { vendor, ids } => self.open_picker(vendor, ids),
            Update::Ended => {
                self.loop_gone = true;
                self.pending = None;
                // Whatever it was running, it is not running it now.
                self.pane.set_running(None);
                self.note("the agent has stopped - ^D to leave");
            }
        }
    }

    /// What a keypress does.
    ///
    /// The bindings are a shell's rather than an editor's, because that is what
    /// the hands of somebody at a prompt expect: `^C` pauses the agent once the
    /// turn in flight ends (see [`crate::driver`]), `^D` on an empty line leaves, `^U` and `^W` throw away what you
    /// typed. There is no modal layer — this is one text field, and a mode
    /// would be a keymap to learn for a program with eight keys.
    pub fn key(&mut self, key: Key) -> Action {
        let ctrl = key.mods.contains(Mods::CTRL);
        // The menu's selection belongs to the list that is on the screen, and
        // the list comes from what is typed: editing the line makes a new list,
        // so the selection goes back to its head. Done once, here, rather than
        // in each of the eight branches that can change the line -- one of
        // which would eventually forget.
        // A masked credential prompt keeps the keyboard while it is open: a
        // key is a secret's character, and a `y` in it answering a question
        // that arrived meanwhile would be both a leak and an approval nobody
        // gave. The question waits, and starts listening only once the prompt
        // has closed and the typing has paused.
        let typing_a_secret = self.secret.is_some();
        if !typing_a_secret && (self.endpoint_question.is_some() || self.pending.is_some()) {
            if self.size.cols < MIN_COLS || self.size.rows < MIN_ROWS {
                // The question is not on the screen -- the placeholder is --
                // and an answer to a question nobody can see is not one.
                return Action::Ignored;
            }
            if self.still_deaf() {
                // Not counted against `nudged`: the question's own nudge is
                // still owed once it is listening.
                self.note("a question has just appeared - read it, then answer");
                self.dirty = true;
                return Action::Ignored;
            }
            let action = if self.endpoint_question.is_some() {
                self.endpoint_key(key, ctrl)
            } else {
                self.approval_key(key, ctrl)
            };
            if !matches!(action, Action::Ignored) {
                self.dirty = true;
            }
            return action;
        }
        // `Shift+Tab` changes the mode wherever the keyboard is, the picker
        // included: it is a property of the agent, not of what is on screen.
        if key.code == KeyCode::Tab && key.mods.contains(Mods::SHIFT) {
            let mode = self.mode.get().next();
            self.mode.set(mode);
            // A mode chosen here is chosen deliberately: nothing `a` owed
            // survives it.
            self.auto_pending_confirmation = false;
            self.note(mode.summary());
            self.dirty = true;
            return Action::Handled;
        }
        let before = self.composer.text().to_owned();
        let action = if self.picker.is_some() {
            self.picker_key(key, ctrl)
        } else {
            self.key_inner(key, ctrl)
        };
        if self.composer.text() != before {
            self.selected = 0;
        }
        if typing_a_secret
            && self.secret.is_none()
            && (self.endpoint_question.is_some() || self.pending.is_some())
        {
            // The `Enter` that closed the prompt must not be followed straight
            // into the question by a held key.
            self.deafen();
        }
        if !matches!(action, Action::Ignored) {
            self.dirty = true;
        }
        action
    }

    /// Start a question's [`ANSWER_GUARD`].
    fn deafen(&mut self) {
        self.deaf_until = Some(self.clock.now() + ANSWER_GUARD);
    }

    /// Whether a question is still ignoring keys. A key that arrives while it
    /// is pushes the guard out again, so a burst of typing that ran into the
    /// question is ignored to its end rather than for its first 300 ms.
    fn still_deaf(&mut self) -> bool {
        let now = self.clock.now();
        match self.deaf_until {
            Some(until) if now < until => {
                self.deaf_until = Some(now + ANSWER_GUARD);
                true
            }
            _ => {
                self.deaf_until = None;
                false
            }
        }
    }

    /// Read the time for [`ANSWER_GUARD`] from `clock` rather than the system.
    pub fn set_clock(&mut self, clock: Clock) {
        self.clock = clock;
    }

    /// A key while a command is waiting to be approved.
    fn approval_key(&mut self, key: Key, ctrl: bool) -> Action {
        let yes = match (key.code, ctrl) {
            (KeyCode::Char('y' | 'Y'), false) => true,
            (KeyCode::Enter, _) if !self.tripped => true,
            (KeyCode::Char('n' | 'N'), false) | (KeyCode::Esc, _) | (KeyCode::Char('c'), true) => {
                false
            }
            // A tripwire's question is answered on purpose or not at all.
            _ if self.tripped => {
                if !self.nudged {
                    self.nudged = true;
                    self.note("this one reaches outside the run - y to run it, n not to");
                    self.dirty = true;
                }
                return Action::Ignored;
            }
            // **`a` is a session-wide decision on one letter**, so it is
            // confirmed by one more question rather than taken outright. On
            // the last question itself it is just a yes.
            (KeyCode::Char('a' | 'A'), false) if !self.last_question => {
                self.mode.auto_after_one_more();
                self.auto_pending_confirmation = true;
                self.note(
                    "ran it - the next command asks once more to be sure, and a yes to it \
                     turns auto on. Shift+Tab changes the mode any time",
                );
                true
            }
            (KeyCode::Char('a' | 'A'), false) => true,
            // Held back, so a half-typed message cannot answer the question --
            // and said once, so the person typing knows the line is not
            // listening rather than finding their keystrokes gone.
            _ => {
                if !self.nudged {
                    self.nudged = true;
                    self.note("answer the question first - y, n or a");
                    self.dirty = true;
                }
                return Action::Ignored;
            }
        };
        // The last question decides the mode: a yes is what `a` asked to be
        // confirmed, and a no leaves the mode as it was before `a`.
        if std::mem::take(&mut self.last_question) {
            if yes {
                self.mode.set(crate::mode::Mode::Auto);
                self.note("auto from here on - Shift+Tab changes it");
            } else {
                self.note(format!("not switched to auto - still {}", self.mode.get().name()));
            }
        }
        // Otherwise no note either way: the command's own entry, when the turn
        // comes back, says whether it ran.
        self.pending = None;
        self.tripped = false;
        Action::Approve(yes)
    }

    /// A key while an endpoint is waiting to be confirmed. There is no `a`:
    /// the answer is about one endpoint, and the next one asks again.
    fn endpoint_key(&mut self, key: Key, ctrl: bool) -> Action {
        let yes = match (key.code, ctrl) {
            (KeyCode::Char('y' | 'Y'), false) | (KeyCode::Enter, _) => true,
            (KeyCode::Char('n' | 'N'), false) | (KeyCode::Esc, _) | (KeyCode::Char('c'), true) => {
                false
            }
            _ => return Action::Ignored,
        };
        let Some(vendor) = self.endpoint_question.take() else {
            return Action::Ignored;
        };
        Action::ConfirmEndpoint { vendor, yes }
    }

    /// Ask whether this session may send a credential to `vendor`, an entry
    /// from the user's own configuration, before the first request that would.
    ///
    /// The built-in vendors never ask: their URLs are artm's own table, and a
    /// question on every switch to Anthropic is the friction that teaches a
    /// person to press `y` without reading. The answer comes back as
    /// [`Action::ConfirmEndpoint`].
    pub fn ask_endpoint(&mut self, vendor: artm_provider::Vendor) {
        self.endpoint_question = Some(vendor);
        self.nudged = false;
        self.deafen();
        self.scroll = 0;
        self.dirty = true;
    }

    /// The endpoint waiting on an answer, if one is.
    #[must_use]
    pub fn endpoint_question(&self) -> Option<&artm_provider::Vendor> {
        self.endpoint_question.as_ref()
    }

    /// The mode in force.
    #[must_use]
    pub fn mode(&self) -> crate::mode::Mode {
        self.mode.get()
    }

    /// The mode, as the loop reads it: hand this to the [`crate::driver::Gate`].
    #[must_use]
    pub fn mode_handle(&self) -> crate::mode::Shared {
        self.mode.clone()
    }

    /// The command waiting on an answer, if one is.
    #[must_use]
    pub fn pending(&self) -> Option<&str> {
        self.pending.as_deref()
    }

    /// Open the model picker on what a vendor said it serves.
    ///
    /// The model in force is marked first, when the vendor lists it, so
    /// `Enter` straight away changes nothing.
    fn open_picker(&mut self, vendor: String, ids: Vec<String>) {
        if ids.is_empty() {
            return;
        }
        let current = self.facts.chosen.model.then(|| self.facts.model.id().to_owned());
        let notes = vec![String::new(); ids.len()];
        self.open(Picker {
            what: Picking::Model,
            title: format!("model - {vendor}, {} served", ids.len()),
            ids,
            notes,
            current,
            selected: 0,
        });
    }

    /// Open the vendor picker on the catalogue: the ones with a key in reach
    /// first, as the setup page orders them, each with its name and whether
    /// it is ready.
    /// Every vendor, in the order both lists draw them: the ones whose key is
    /// already in this shell first, then the rest in catalogue order.
    fn vendor_order(&self) -> Vec<&artm_provider::Vendor> {
        let mut vendors: Vec<&artm_provider::Vendor> = self.catalogue.ready();
        vendors.extend(self.catalogue.iter().filter(|v| !(v.is_ready() && v.needs_key)));
        vendors
    }

    /// The setup page's marked row: where a key put it, or the vendor in
    /// force, or the first row.
    fn setup_choice(&self) -> usize {
        let order = self.vendor_order();
        let current = self.facts.vendor.as_ref().filter(|_| self.facts.chosen.vendor);
        self.setup_cursor
            .or_else(|| current.and_then(|c| order.iter().position(|v| v.id == c.id)))
            .unwrap_or(0)
            .min(order.len().saturating_sub(1))
    }

    /// Whether the arrows and `Enter` choose from the setup page's list:
    /// it is showing, nothing is typed, and nothing else has the keyboard.
    fn on_setup_list(&self) -> bool {
        self.setup
            && self.composer.is_empty()
            && self.secret.is_none()
            && self.picker.is_none()
            && self.pending.is_none()
            && self.endpoint_question.is_none()
            && !self.vendor_order().is_empty()
    }

    /// Whether what is typed on the setup page is a key rather than a line:
    /// drawn masked, and never sent as a message.
    fn key_shaped(&self) -> bool {
        self.setup && self.secret.is_none() && looks_like_key(self.composer.text())
    }

    /// `Enter` on a key typed into the setup page's composer.
    ///
    /// With a vendor chosen it is that vendor's key, for this session, exactly
    /// as `/key` would have taken it. With none there is nothing to give it
    /// to, so it is dropped -- it was never drawn and is not kept -- and the
    /// mark goes to the vendor its shape names, where the shape names one.
    fn take_typed_key(&mut self) -> Action {
        let Some(secret) = self.composer.take() else { return Action::Ignored };
        let secret = secret.trim().to_owned();
        if self.facts.chosen.vendor {
            self.note("that looked like a key, so it was used as one - for this session only");
            return Action::Credential { secret, save: false };
        }
        let guess =
            key_vendor(&secret).and_then(|id| self.vendor_order().iter().position(|v| v.id == id));
        match guess {
            Some(at) => {
                self.setup_cursor = Some(at);
                let id = self.vendor_order()[at].id.clone();
                self.note(format!(
                    "that looks like a {id} key - it was not kept. Enter picks {id}, then \
                     paste it again"
                ));
            }
            None => self.note(
                "that looks like a key - it was not kept. Choose its vendor first, then paste \
                 it again",
            ),
        }
        Action::Handled
    }

    fn open_vendor_picker(&mut self) {
        let vendors = self.vendor_order();
        if vendors.is_empty() {
            self.answer("this agent knows no vendors: add one with `/vendor add <id> <url>`");
            return;
        }
        let ids = vendors.iter().map(|v| v.id.clone()).collect();
        let notes = vendors
            .iter()
            .map(|v| {
                let reach = if !v.needs_key {
                    "no key needed".to_owned()
                } else if v.is_ready() {
                    "key ready".to_owned()
                } else {
                    v.env_vars
                        .first()
                        .map_or_else(|| "needs a key".to_owned(), |var| format!("needs ${var}"))
                };
                format!("{} - {reach}", v.label)
            })
            .collect();
        let current =
            self.facts.vendor.as_ref().filter(|_| self.facts.chosen.vendor).map(|v| v.id.clone());
        self.open(Picker {
            what: Picking::Vendor,
            title: "vendor".to_owned(),
            ids,
            notes,
            current,
            selected: 0,
        });
    }

    /// Put a picker on the screen, its mark on the row in force.
    fn open(&mut self, mut picker: Picker) {
        picker.selected = picker
            .current
            .as_ref()
            .and_then(|c| picker.ids.iter().position(|id| id == c))
            .unwrap_or(0);
        self.setup = false;
        self.secret = None;
        self.picker = Some(picker);
        self.dirty = true;
    }

    /// A key while a picker is open. It has the keyboard: what it does not
    /// answer is dropped rather than typed.
    fn picker_key(&mut self, key: Key, ctrl: bool) -> Action {
        let Some(picker) = &mut self.picker else { return Action::Ignored };
        let len = picker.ids.len();
        let at = picker.selected.min(len.saturating_sub(1));
        let page = PICKER_PAGE.min(len.max(1));
        let to = match (key.code, ctrl) {
            (KeyCode::Up | KeyCode::Char('k'), false) | (KeyCode::Char('p'), true) => {
                (at + len - 1) % len
            }
            (KeyCode::Down | KeyCode::Char('j'), false) | (KeyCode::Char('n'), true) => {
                (at + 1) % len
            }
            (KeyCode::PageUp, _) => at.saturating_sub(page),
            (KeyCode::PageDown, _) => (at + page).min(len - 1),
            (KeyCode::Home | KeyCode::Char('g'), false) => 0,
            (KeyCode::End | KeyCode::Char('G'), false) => len - 1,
            (KeyCode::Enter, _) => return self.take_pick(),
            (KeyCode::Esc | KeyCode::Char('q'), false) | (KeyCode::Char('c'), true) => {
                let what = picker.what;
                self.picker = None;
                self.note(match what {
                    Picking::Model => "the model was not changed",
                    Picking::Vendor => "the vendor was not changed",
                });
                return Action::Handled;
            }
            _ => return Action::Ignored,
        };
        picker.selected = to;
        Action::Handled
    }

    /// `Enter` in a picker: the marked row, as a model or a vendor to use and
    /// keep.
    fn take_pick(&mut self) -> Action {
        let Some(picker) = self.picker.take() else { return Action::Ignored };
        let Some(id) = picker.ids.get(picker.selected) else { return Action::Handled };
        match picker.what {
            Picking::Model => match artm_provider::Model::new(id) {
                Ok(model) => Action::SetModel(model),
                Err(e) => {
                    self.answer(e.to_string());
                    Action::Handled
                }
            },
            Picking::Vendor => match self.catalogue.find(id).cloned() {
                Some(vendor) => Action::SetVendor { vendor },
                None => {
                    self.answer(format!("there is no vendor {id:?} any more"));
                    Action::Handled
                }
            },
        }
    }

    /// The commands the menu is offering, and `None` when it is closed.
    ///
    /// One function so that what `<Tab>` completes, what `Enter` runs and what
    /// is drawn cannot disagree: a menu that highlighted one row and completed
    /// another would be worse than no menu.
    fn menu(&self) -> Vec<Command> {
        if self.secret.is_some() {
            return Vec::new();
        }
        Command::completions(self.composer.text())
    }

    /// The command a `<Tab>` or an `Enter` would take, if the menu is open.
    fn menu_pick(&self) -> Option<Command> {
        let candidates = self.menu();
        candidates.get(self.selected.min(candidates.len().saturating_sub(1))).copied()
    }

    /// Move the selection, wrapping, as a menu with a cursor in it should.
    fn move_selection(&mut self, down: bool) -> Action {
        let len = self.menu().len();
        if len == 0 {
            return Action::Ignored;
        }
        let at = self.selected.min(len - 1);
        self.selected = if down { (at + 1) % len } else { (at + len - 1) % len };
        Action::Handled
    }

    /// Move the card's mark one option, wrapping at either end like the
    /// command menu.
    fn move_choice(&mut self, down: bool) -> Action {
        let len = self.open_options().len();
        if len == 0 {
            return Action::Ignored;
        }
        let at = self.choice.min(len - 1);
        self.choice = if down { (at + 1) % len } else { (at + len - 1) % len };
        Action::Handled
    }

    /// Put the picked command in the composer, ready to run.
    fn take_selection(&mut self) -> Option<Command> {
        let picked = self.menu_pick()?;
        self.composer.set(format!("/{} ", picked.name()));
        self.selected = 0;
        Some(picked)
    }

    fn key_inner(&mut self, key: Key, ctrl: bool) -> Action {
        match (key.code, ctrl) {
            // The setup page's list is a list: the arrows move its mark and
            // Enter picks the marked vendor, as `/vendor <id>` would.
            (KeyCode::Enter, _) if self.on_setup_list() => {
                let id = self.vendor_order()[self.setup_choice()].id.clone();
                self.vendor(&id)
            }
            (KeyCode::Up | KeyCode::Down, _) if self.on_setup_list() => {
                let len = self.vendor_order().len();
                let at = self.setup_choice();
                let down = key.code == KeyCode::Down;
                self.setup_cursor = Some(if down { (at + 1) % len } else { (at + len - 1) % len });
                Action::Handled
            }
            // A key pasted where a key is the obvious thing to paste. It was
            // drawn masked while it sat there; it is never sent as a message.
            (KeyCode::Enter, _) if self.key_shaped() => self.take_typed_key(),
            // An empty composer under a question that offered answers sends
            // the marked one. Straight out as an answer, never through
            // `submit`: an option is the model's text, and one that happened
            // to start with `/` is still an answer, not a command.
            (KeyCode::Enter, _) if self.choosing() => {
                let picked =
                    self.open_options()[self.choice.min(self.open_options().len() - 1)].clone();
                self.scroll = 0;
                self.picker = None;
                Action::Send(Control::Answer(picked))
            }
            // The arrows choose while there is nothing typed; once there is,
            // the answer is the typed one and the arrows go back to the
            // transcript. PageUp and PageDown scroll either way.
            (KeyCode::Up, _) if self.choosing() => self.move_choice(false),
            (KeyCode::Down, _) if self.choosing() => self.move_choice(true),
            // A menu row is what `Enter` takes, the same row `<Tab>` would:
            // typing `/he` and pressing Enter means `/help`, not "there is no
            // /he". A name typed in full is left exactly as typed, so `Enter`
            // always runs the command the line spells.
            (KeyCode::Enter, _) if self.secret.is_none() && !self.spells_a_command() => {
                self.take_selection();
                match self.composer.take() {
                    Some(text) => {
                        self.scroll = 0;
                        self.submit(text)
                    }
                    None => Action::Ignored,
                }
            }
            (KeyCode::Enter, _) => match self.composer.take() {
                Some(text) => {
                    self.scroll = 0;
                    match self.secret.take() {
                        // Straight out, without passing through `submit`: a
                        // credential must not be parsed as a command, must not
                        // become an entry, and must not be looked at here at
                        // all.
                        Some(save) => Action::Credential { secret: text, save },
                        None => self.submit(text),
                    }
                }
                // An empty line cancels the prompt rather than submitting an
                // empty credential, which is a 401 that blames the key.
                None if self.secret.is_some() => {
                    self.secret = None;
                    self.note("no credential typed");
                    Action::Handled
                }
                None => Action::Ignored,
            },
            (KeyCode::Tab, _) if self.secret.is_none() => self.complete(),
            // While the menu is open the arrows belong to it, and the
            // transcript keeps PageUp and PageDown. A menu nobody can move
            // through is a list, not a menu.
            (KeyCode::Up, _) if !self.menu().is_empty() => self.move_selection(false),
            (KeyCode::Down, _) if !self.menu().is_empty() => self.move_selection(true),
            (KeyCode::Esc, _) if self.secret.is_some() => {
                self.secret = None;
                self.composer.clear();
                self.note("cancelled");
                Action::Handled
            }
            // `^C` abandons a half-typed credential rather than interrupting a
            // turn, because the hand that reaches for it is cancelling the
            // prompt in front of it.
            (KeyCode::Char('c'), true) if self.secret.is_some() => {
                self.secret = None;
                self.composer.clear();
                self.note("cancelled");
                Action::Handled
            }
            (KeyCode::Char('c'), true) => Action::Send(Control::Interrupt),
            // `^D` is two keys in one, and the line decides which: a shell ends
            // on it only at an empty prompt, and deletes forward otherwise.
            // Quitting out from under a half-typed message would be the worse
            // reading of an ambiguous key.
            (KeyCode::Char('d'), true) => {
                if self.composer.is_empty() {
                    Action::Quit
                } else if self.composer.delete() {
                    Action::Handled
                } else {
                    Action::Ignored
                }
            }
            (KeyCode::Char('u'), true) => {
                self.composer.clear();
                Action::Handled
            }
            (KeyCode::Char('w'), true) => {
                self.composer.delete_word();
                Action::Handled
            }
            // ---- the keys every single line of text already answers ----
            //
            // `^A`/`^E` and `^B`/`^F` are emacs' and readline's, which is to
            // say they are the terminal's: a composer that answered `^A` by
            // doing nothing would not be minimal, it would be the one text
            // field on the machine that is broken. `Home`/`End` and the arrows
            // below are the same four motions for a hand that reaches for those
            // instead, and neither spelling is the canonical one.
            (KeyCode::Char('a'), true) => {
                self.composer.home();
                Action::Handled
            }
            (KeyCode::Char('e'), true) => {
                self.composer.end();
                Action::Handled
            }
            (KeyCode::Char('b'), true) => {
                self.composer.left();
                Action::Handled
            }
            (KeyCode::Char('f'), true) => {
                self.composer.right();
                Action::Handled
            }
            (KeyCode::Char('k'), true) => {
                if self.composer.kill_to_end() {
                    Action::Handled
                } else {
                    Action::Ignored
                }
            }
            // `^L` clears the screen: what is drawn goes, scrollback and all.
            // The model's context does not -- that is `/clear`, which starts a
            // new conversation -- and the status row says so, because the two
            // look the same on the screen and differ in what the next message
            // is answered with.
            (KeyCode::Char('l'), true) => {
                self.chat.clear_view();
                self.marked = None;
                self.scroll = 0;
                self.note("screen cleared - the agent still remembers; /clear starts afresh");
                Action::Handled
            }
            // Word motions, in both spellings a terminal sends: `Esc b` arrives
            // as Alt+B, and a terminal that encodes the chord sends
            // Ctrl/Alt+Left. `^W` already deletes a word, so these are the
            // motions that make its boundary useful.
            (KeyCode::Char('b' | 'B'), false) if key.mods.contains(Mods::ALT) => {
                self.composer.word_left();
                Action::Handled
            }
            (KeyCode::Char('f' | 'F'), false) if key.mods.contains(Mods::ALT) => {
                self.composer.word_right();
                Action::Handled
            }
            (KeyCode::Left, _) if ctrl || key.mods.contains(Mods::ALT) => {
                self.composer.word_left();
                Action::Handled
            }
            (KeyCode::Right, _) if ctrl || key.mods.contains(Mods::ALT) => {
                self.composer.word_right();
                Action::Handled
            }
            // The key the composer never answered at all: `Backspace` had a
            // branch and `Delete` fell through to `Action::Ignored`, so the
            // only way to remove a character ahead of the cursor was to walk
            // past it and come back.
            (KeyCode::Delete, _) => {
                if self.composer.delete() {
                    Action::Handled
                } else {
                    Action::Ignored
                }
            }
            // Not Alt+letter, which is a chord and not typing. Until the two
            // word motions above existed nothing cared, and this arm typed the
            // letter out of a modified key -- so Alt+F moved the cursor and
            // Alt+G quietly inserted a `g`. SHIFT is deliberately still
            // allowed through: a capital arrives as `Char('X')`, and a
            // terminal that also reports the modifier must not thereby stop
            // being able to type one.
            (KeyCode::Char(c), false) if !key.mods.contains(Mods::ALT) => {
                self.composer.insert(c);
                Action::Handled
            }
            (KeyCode::Space, false) => {
                self.composer.insert(' ');
                Action::Handled
            }
            // Ctrl+Backspace rubs out the word behind the cursor, which is
            // what a hand that has used any other text field expects; `^W` is
            // the same key for a hand that has used a shell. Alt+Backspace is
            // readline's spelling of it, and costs nothing to accept.
            (KeyCode::Backspace, _) if ctrl || key.mods.contains(Mods::ALT) => {
                if self.composer.cursor_col() == 0 {
                    Action::Ignored
                } else {
                    self.composer.delete_word();
                    Action::Handled
                }
            }
            (KeyCode::Backspace, _) => {
                if self.composer.backspace() {
                    Action::Handled
                } else {
                    Action::Ignored
                }
            }
            (KeyCode::Left, _) => {
                self.composer.left();
                Action::Handled
            }
            (KeyCode::Right, _) => {
                self.composer.right();
                Action::Handled
            }
            (KeyCode::Home, _) => {
                self.composer.home();
                Action::Handled
            }
            (KeyCode::End, _) => {
                self.composer.end();
                Action::Handled
            }
            (KeyCode::PageUp, _) | (KeyCode::Up, _) => {
                self.scroll_by(isize::try_from(self.page()).unwrap_or(isize::MAX));
                Action::Handled
            }
            (KeyCode::PageDown, _) | (KeyCode::Down, _) => {
                self.scroll_by(-isize::try_from(self.page()).unwrap_or(isize::MAX));
                Action::Handled
            }
            _ => Action::Ignored,
        }
    }

    /// A composed line, once `Enter` has been pressed.
    ///
    /// A command is answered here and never reaches the model: `/moddel` is a
    /// typo, and sending it costs money to be told so.
    fn submit(&mut self, text: String) -> Action {
        // Whatever was submitted, it was not a pick, so the list goes.
        self.picker = None;
        match Command::parse(&text) {
            Parsed::Message(message) => {
                self.setup = false;
                Action::Send(Control::Answer(message))
            }
            Parsed::Unknown(name) => {
                self.answer(format!("there is no /{name}. `/help` lists what there is."));
                Action::Handled
            }
            Parsed::Command { command, argument } => self.run_command(command, &argument),
        }
    }

    /// Whether what is typed already names a command exactly.
    fn spells_a_command(&self) -> bool {
        matches!(Command::parse(self.composer.text()), Parsed::Command { .. })
    }

    /// `<Tab>`: take the command the menu has marked.
    ///
    /// The marked one rather than the longest shared prefix, which is what
    /// this used to do: a prefix completion and a menu with a cursor in it are
    /// two different answers to the same keypress, and the one the user can see
    /// wins. `<Tab>` on `/c` now puts `/tokens ` in the line, because `/tokens` is
    /// the row with the mark against it — and `Down` is how you say you meant
    /// the other one.
    fn complete(&mut self) -> Action {
        match self.take_selection() {
            Some(_) => Action::Handled,
            None => Action::Ignored,
        }
    }

    /// Answer one command.
    fn run_command(&mut self, command: Command, argument: &str) -> Action {
        if command.needs_a_model()
            && let Some(why) = self.facts.why_no_turn()
        {
            self.answer(format!("/{} needs a model, and {why}.", command.name()));
            return Action::Handled;
        }
        match command {
            Command::Help => {
                let mut text = String::from("commands, all answered here and never sent:\n");
                // Padded to a fixed column rather than to the longest usage
                // line there happens to be -- see `HELP_NAME_COL`, which the
                // command menu caps itself at for the same reason.
                for c in Command::ALL {
                    let name = match c.argument() {
                        Some(arg) => format!("/{} {arg}", c.name()),
                        None => format!("/{}", c.name()),
                    };
                    text.push_str(&format!(
                        "  {name:<width$} {}\n",
                        c.summary(),
                        width = HELP_NAME_COL
                    ));
                }
                text.push_str(
                    "\n  `/` opens this list as you type; letters narrow it, the arrows \
                     move\n  the mark, <Tab> or Enter takes it. `/keys` lists the editing \
                     keys.\n  ^C pauses after this turn, ^D on an empty line leaves.",
                );
                self.answer(text);
            }
            Command::Keys => {
                // A command of its own rather than a paragraph in `/help`,
                // because `/help` has to fit on a screen: twelve commands and
                // ten keys is two screens, and the half that scrolled off was
                // whichever one the reader was not looking for.
                let mut text =
                    String::from("keys, answered by the line you type into and never sent:\n");
                for (keys, what) in KEY_HELP {
                    text.push_str(&format!("  {keys:<width$} {what}\n", width = HELP_NAME_COL));
                }
                text.push_str("\n  while a command waits for a yes, only these keys answer:\n");
                for (keys, what) in APPROVAL_HELP {
                    text.push_str(&format!("  {keys:<width$} {what}\n", width = HELP_NAME_COL));
                }
                text.push_str(
                    "\n  ^C pauses the agent when the turn in flight ends: no further model\n  call until you \
                     type, and what you type carries it on (/stop ends it).\n  ^D on an empty line \
                     leaves.\n  \
                     artm's own panes and tabs are <C-Space> and nothing else,\n  so every \
                     other key reaches this agent.",
                );
                self.answer(text);
            }
            Command::Model => {
                // `list` is a word rather than a flag because this interface
                // has no flags, and it is checked before the id is parsed:
                // `list` is also a perfectly legal model id at some vendor, and
                // the one a user who typed it meant is the command.
                let (word, rest) =
                    argument.split_once(char::is_whitespace).unwrap_or((argument, ""));
                if word.eq_ignore_ascii_case("list") {
                    return self.model_list(rest.trim());
                }
                if argument.is_empty() {
                    return self.model_current();
                } else {
                    // Parsed here, applied by the binary. Nothing is said about
                    // what will happen until something has: this used to set
                    // `facts.model` and announce that the next turn would ask
                    // for it, while the provider went on being built from the
                    // configuration -- a command that reported a change it had
                    // not made.
                    match artm_provider::Model::new(argument) {
                        Ok(model) => return Action::SetModel(model),
                        Err(e) => self.answer(e.to_string()),
                    }
                }
            }
            Command::Vendor => return self.vendor(argument),
            Command::Key => {
                let save = argument.eq_ignore_ascii_case("save");
                if !argument.is_empty() && !save {
                    self.answer(format!(
                        "/key takes `save` or nothing, not {argument:?}. The key itself is \
                         typed at the prompt, not on this line - a key on the command line \
                         would be echoed and would land in the transcript."
                    ));
                    return Action::Handled;
                }
                self.ask_for_credential(save);
            }
            Command::Sandbox => {
                let s = &self.facts.sandbox;
                // `none` used to be answered "this agent's commands are
                // confined", which is the one thing it is not.
                let text = if s.is_off() {
                    "none: turned off with --no-sandbox, so nothing is confined".to_owned()
                } else {
                    format!("{}: this agent's commands are confined", s.name)
                };
                self.answer(text);
            }
            Command::Worktree => {
                let w = &self.facts.workspace;
                let kind = if w.is_worktree { "worktree" } else { "working directly in" };
                let branch =
                    if w.branch.is_empty() { String::new() } else { format!(" on {}", w.branch) };
                self.answer(format!("{kind} {}{branch}", w.path.display()));
            }
            Command::Diff => return Action::Diff,
            Command::Tokens => {
                let text = match self.tokens {
                    Some(t) => {
                        let cached = if t.cached > 0 {
                            format!(" ({} cached)", grouped(t.cached))
                        } else {
                            String::new()
                        };
                        format!(
                            "{} tokens in{cached}, {} out, over {} turn{}",
                            grouped(t.input),
                            grouped(t.output),
                            t.turns,
                            if t.turns == 1 { "" } else { "s" }
                        )
                    }
                    None => "no tokens yet - nothing has been sent".to_owned(),
                };
                self.answer(text);
            }
            Command::Transcript
            | Command::Clear
            | Command::Retry
            | Command::Continue
            | Command::Stop => {
                // These five act on the run, which this type does not own. The
                // loop does, so they are forwarded rather than answered, and
                // the composer's own `/` namespace stays the single place a
                // user looks.
                return Action::Send(Control::Command(command, argument.to_owned()));
            }
            Command::Quit => return Action::Quit,
        }
        Action::Handled
    }

    /// `/model` with nothing after it: what answers now, and the vendor's
    /// list to pick another from.
    ///
    /// The person who types a bare `/model` is almost always about to pick
    /// one, so the answer is a picker rather than an id they would have to
    /// type back. It is the chosen vendor's list and only that: a vendor is
    /// chosen first, with `/vendor`, and a model id is that vendor's. An
    /// unchosen model is said to be unchosen, not named -- the default in the
    /// configuration is not anybody's choice.
    fn model_current(&mut self) -> Action {
        let current = if self.facts.chosen.model {
            format!("{} at {}{}", self.facts.model.id(), self.facts.endpoint, "")
        } else {
            "no model is chosen yet".to_owned()
        };
        let Some((id, label)) = self
            .facts
            .vendor
            .as_ref()
            .filter(|_| self.facts.chosen.vendor)
            .map(|v| (v.id.clone(), v.label.clone()))
        else {
            self.answer(format!(
                "{current}, and no vendor is either: `/vendor <id>` picks one, and then \
                 `/model` lists what it serves"
            ));
            return Action::Handled;
        };
        self.answer(format!("{current}. Asking {label} what it serves..."));
        Action::PickModel { vendor: id }
    }

    /// `/model list`: which vendor, or all of them.
    ///
    /// Nothing is listed here, because nothing here can ask: the ids come from
    /// the endpoints themselves, one request each, which is the whole argument
    /// of [`artm_provider::models`] — a model list that is written down is a
    /// model list that is wrong within a month, and wrong silently. What this
    /// does is check that a named vendor is one this agent has, so a typo is
    /// answered on the spot instead of after ten seconds of network.
    fn model_list(&mut self, named: &str) -> Action {
        if named.is_empty() {
            self.answer(
                "asking every vendor with a key what it serves - the ids are the vendor's own, \
                 not artm's, so this is what they publish today",
            );
            return Action::ListModels { vendor: None };
        }
        let mut words = named.split_whitespace();
        let id = words.next().unwrap_or_default();
        if let Some(extra) = words.next() {
            self.answer(format!(
                "/model list takes one vendor or nothing, so {extra:?} is one word too many: \
                 `/model list {id}`."
            ));
            return Action::Handled;
        }
        let Some((vendor_id, label)) =
            self.catalogue.find(id).map(|v| (v.id.clone(), v.label.clone()))
        else {
            self.answer(format!(
                "there is no vendor {id:?}: this agent knows {}. `/model list` with nothing \
                 after it asks all of them.",
                self.catalogue.ids().join(", ")
            ));
            return Action::Handled;
        };
        self.answer(format!("asking {label} what it serves"));
        Action::ListModels { vendor: Some(vendor_id) }
    }

    /// `/vendor`: the catalogue, or a vendor to use.
    ///
    /// Two forms, besides the catalogue edits:
    ///
    /// - **`/vendor`** opens a picker over what artm can reach, the ones with a
    ///   key in reach first, in a box that has the keyboard until a row is
    ///   taken or `Esc` leaves. The setup page the interface opens with when a
    ///   turn cannot be taken lists the same vendors.
    /// - **`/vendor <id>`** sends this agent's turns there, and writes the
    ///   choice to artm's `provider.toml`, so a vendor is chosen once rather
    ///   than every session. If a key for it is not resolvable the key prompt
    ///   opens on the spot; if one is, the model picker follows.
    ///
    /// It takes a vendor and nothing else. The model is chosen after, from
    /// what the vendor says it serves, which is a list this line could only
    /// guess at. `save` in front is still accepted, as the word that used to
    /// be needed for what now always happens.
    fn vendor(&mut self, argument: &str) -> Action {
        let mut words = argument.split_whitespace();
        let first = words.next();
        let id = match first {
            // No argument: the catalogue, to pick from.
            None => {
                self.open_vendor_picker();
                return Action::Handled;
            }
            Some(word) if word.eq_ignore_ascii_case("save") => words.next(),
            Some(word) if word.eq_ignore_ascii_case("add") => return self.vendor_add(argument),
            Some(word) if word.eq_ignore_ascii_case("set") => return self.vendor_set(argument),
            Some(word) if word.eq_ignore_ascii_case("remove") => {
                return self.vendor_remove(argument);
            }
            Some(word) => Some(word),
        };
        let Some(id) = id else {
            self.answer("`/vendor <id>` picks a vendor: `/vendor groq`. `/vendor` lists them.");
            return Action::Handled;
        };
        let Some(vendor) = self.catalogue.find(id).cloned() else {
            // Named back, with the alternatives, in the same words
            // `resolve_provider_in` uses for the same mistake in a
            // configuration file -- one error for one error.
            self.answer(format!(
                "there is no vendor {id:?}: this agent knows {}. Any other endpoint is one \
                 [[provider.vendors]] entry in artm's config away - an id, a base_url and the \
                 name of the variable its key is in.",
                self.catalogue.ids().join(", ")
            ));
            return Action::Handled;
        };
        if let Some(extra) = words.next() {
            self.answer(format!(
                "/vendor takes a vendor and nothing else, so {extra:?} was not used: \
                 `/vendor {}` picks it, and `/model` then lists what it serves.",
                vendor.id
            ));
            return Action::Handled;
        }
        Action::SetVendor { vendor }
    }

    /// The words after `/vendor <verb>`, or `None` having said what was wrong.
    fn vendor_words(&mut self, argument: &str) -> Option<Vec<String>> {
        match crate::vendors::words(argument) {
            Ok(mut words) => {
                words.remove(0);
                Some(words)
            }
            Err(e) => {
                self.answer(e);
                None
            }
        }
    }

    /// `/vendor add <id> <url> [field=value ...]`: a new endpoint.
    ///
    /// The id and the URL are positional because an entry is nothing without
    /// them; everything else is `field=value`, in the configuration's own
    /// vocabulary. An id already in the catalogue is refused and pointed at
    /// `set`, because `add` that silently replaced `openai` would be the
    /// one way to lose a built-in without having said so.
    fn vendor_add(&mut self, argument: &str) -> Action {
        let Some(words) = self.vendor_words(argument) else { return Action::Handled };
        let (Some(id), Some(url)) = (words.first(), words.get(1)) else {
            self.answer(format!(
                "`/vendor add <id> <url> [field=value ...]`, for example `/vendor add lumo \
                 https://api.lumo.example/v1 key=LUMO_API_KEY`. The fields are {}; wire is \
                 openai unless you say anthropic, and an endpoint with no key named is sent \
                 none.",
                crate::vendors::Field::spellings()
            ));
            return Action::Handled;
        };
        if let Some(existing) = self.catalogue.find(id) {
            self.answer(format!(
                "there is already a vendor {:?} ({}). `/vendor set {} field=value` changes it.",
                existing.id, existing.base_url, existing.id
            ));
            return Action::Handled;
        }
        let mut entry = artm_config::VendorEntry {
            id: id.clone(),
            base_url: url.clone(),
            ..artm_config::VendorEntry::default()
        };
        if let Err(e) = crate::vendors::apply(&mut entry, &words[2..]) {
            self.answer(format!("nothing was added: {e}"));
            return Action::Handled;
        }
        Action::EditVendors(crate::vendors::Change::Define(entry))
    }

    /// `/vendor set <id> field=value ...`: change an entry, the user's or
    /// artm's.
    ///
    /// Starts from the entry as it is listed and changes only the fields
    /// named. On a built-in that writes the whole of artm's entry down as the
    /// user's, which is what replacing one means; `/vendor remove` puts the
    /// built-in back.
    fn vendor_set(&mut self, argument: &str) -> Action {
        let Some(words) = self.vendor_words(argument) else { return Action::Handled };
        let Some(id) = words.first() else {
            self.answer(format!(
                "`/vendor set <id> field=value ...`, for example `/vendor set lumo \
                 key=LUMO_KEY`. The fields are {}; an empty value clears one.",
                crate::vendors::Field::spellings()
            ));
            return Action::Handled;
        };
        let Some(vendor) = self.catalogue.find(id) else {
            self.answer(format!(
                "there is no vendor {id:?} to change: this agent knows {}. `/vendor add` makes \
                 a new one.",
                self.catalogue.ids().join(", ")
            ));
            return Action::Handled;
        };
        if words.len() == 1 {
            self.answer(format!(
                "{} - `/vendor set {} field=value` changes it. The fields are {}.",
                crate::vendors::entry_of(vendor).describe(),
                vendor.id,
                crate::vendors::Field::spellings()
            ));
            return Action::Handled;
        }
        let mut entry = crate::vendors::entry_of(vendor);
        if let Err(e) = crate::vendors::apply(&mut entry, &words[1..]) {
            self.answer(format!("{} was not changed: {e}", vendor.id));
            return Action::Handled;
        }
        if entry == crate::vendors::entry_of(vendor) {
            self.answer(format!("{} already says that; nothing was written", vendor.id));
            return Action::Handled;
        }
        Action::EditVendors(crate::vendors::Change::Define(entry))
    }

    /// `/vendor remove <id>`: take one of the user's entries away.
    ///
    /// A built-in is answered here rather than carried out: there is no entry
    /// to remove, and the binary would only discover that after reading the
    /// disk.
    fn vendor_remove(&mut self, argument: &str) -> Action {
        let Some(words) = self.vendor_words(argument) else { return Action::Handled };
        let [id] = words.as_slice() else {
            self.answer("`/vendor remove <id>` takes one of your own vendors and nothing else");
            return Action::Handled;
        };
        match self.catalogue.find(id) {
            None => {
                self.answer(format!("there is no vendor {id:?} to remove"));
                Action::Handled
            }
            Some(v) if !v.source.is_config() => {
                self.answer(format!(
                    "{} is built into artm and cannot be removed. `/vendor set {} \
                     field=value` replaces it with your own entry, which can be.",
                    v.id, v.id
                ));
                Action::Handled
            }
            Some(v) => Action::EditVendors(crate::vendors::Change::Forget(v.id.clone())),
        }
    }

    /// One mouse report: press to mark a line, drag to mark more, release to
    /// copy.
    ///
    /// **Copy on select, which is the request.** There is no second gesture and
    /// no key to press afterwards: the line somebody dragged over is on the
    /// clipboard by the time they have let go. A wheel notch is not a gesture
    /// here — scrolling is `PageUp` and `PageDown`, and acting on a wheel as
    /// though it were a click is what makes a scroll replace a selection.
    ///
    /// The transcript is the only surface this marks. The header, the composer,
    /// the status row and the pane are artm's own furniture: a selection of a
    /// status row is a different feature with no demand behind it, and a
    /// selection of the pane would be a selection of a file list whose text is
    /// already in `git status`.
    pub fn mouse(&mut self, m: artm_term::MouseEvent) -> Action {
        self.mouse_at(m, std::time::Instant::now())
    }

    /// [`Self::mouse`], with the clock passed in so a test can make a double
    /// click without sleeping.
    pub fn mouse_at(&mut self, m: artm_term::MouseEvent, now: std::time::Instant) -> Action {
        if let Some(wheel) = m.wheel {
            return match wheel {
                artm_term::Wheel::Up => {
                    self.scroll_by(WHEEL_LINES);
                    Action::Handled
                }
                artm_term::Wheel::Down => {
                    self.scroll_by(-WHEEL_LINES);
                    Action::Handled
                }
                artm_term::Wheel::Left | artm_term::Wheel::Right => Action::Ignored,
            };
        }
        let placed = self.layout();
        let col = m.col.min(placed.cols.saturating_sub(1));
        if m.is_press() {
            // A press replaces whatever was marked, and a press outside the
            // transcript -- above it, below it, or in the pane beside it --
            // marks nothing rather than marking its nearest cell.
            let Some(row) = placed.row_at(m.row).filter(|_| m.col < placed.cols) else {
                self.marked = None;
                self.clicks = None;
                self.dirty = true;
                return Action::Handled;
            };
            let at = crate::select::Point::new(row, m.col);
            // Quick presses on one cell count up: one, a word, a line.
            let count = match self.clicks {
                Some((then, prev, n))
                    if prev == at && now.saturating_duration_since(then) <= MULTI_CLICK =>
                {
                    n.saturating_add(1)
                }
                _ => 1,
            };
            self.clicks = Some((now, at, count));
            self.marked =
                Some(crate::select::Selection::begin(at, crate::select::Unit::for_clicks(count)));
            self.dirty = true;
            return Action::Handled;
        }
        if m.is_drag() {
            let Some(row) = placed.clamped_row(m.row) else { return Action::Ignored };
            let Some(marked) = self.marked.as_mut() else { return Action::Ignored };
            marked.extend(crate::select::Point::new(row, col));
            self.dirty = true;
            return Action::Handled;
        }
        if !m.is_release() {
            return Action::Ignored;
        }
        let Some(row) = placed.clamped_row(m.row) else { return Action::Ignored };
        let Some(marked) = self.marked.as_mut() else { return Action::Ignored };
        if marked.is_settled() {
            return Action::Ignored;
        }
        // A release without a drag is where the press was, whatever the
        // report says: some terminals report the release a cell over.
        if marked.unit() != crate::select::Unit::Char || marked.anchor().row != row {
            marked.extend(crate::select::Point::new(row, col));
        }
        marked.settle();
        self.dirty = true;
        let text = self.selected_text();
        if text.is_empty() {
            // A plain click, or a drag over blank space. Not a copy: see
            // `crate::select`. The mark is dropped, because a highlight over
            // nothing is a highlight that says something was taken.
            self.marked = None;
            return Action::Handled;
        }
        Action::Copy(text)
    }

    /// The text under the mark, taken at the transcript's own edge.
    ///
    /// The rows are re-rendered rather than read back out of the compositor,
    /// because the compositor holds the *screen* — the transcript, the padding
    /// and the pane in one row of cells — and the padding is exactly what must
    /// not be copied. Narrowing to `layout().cols` here is the other half of
    /// what `crate::select` does with the gutter.
    #[must_use]
    pub fn selected_text(&self) -> String {
        let Some(marked) = self.marked else { return String::new() };
        let placed = self.layout();
        let all = self.rows();
        let rows: Vec<String> = (0..placed.rows)
            .map(|row| {
                all.get(usize::from(placed.top) + usize::from(row))
                    .map(|line| {
                        line.text().chars().take(usize::from(placed.cols)).collect::<String>()
                    })
                    .unwrap_or_default()
            })
            .collect();
        marked.text(&rows, self.glyphs.rail())
    }

    /// What is marked, for a test and for the renderer.
    #[must_use]
    pub const fn marked(&self) -> Option<crate::select::Selection> {
        self.marked
    }

    /// Paste arrives as text rather than as keys, so it never submits.
    pub fn paste(&mut self, text: &str) {
        self.composer.insert_str(text);
        self.dirty = true;
    }

    pub fn resize(&mut self, size: Size) {
        // The transcript is re-wrapped at the new width, so the rows a mark
        // named are not the rows it was made of.
        self.marked = None;
        self.size = size;
        self.compositor.resize(size);
        self.dirty = true;
    }

    /// Compose one frame and write what changed.
    pub fn draw<B: RenderBackend>(&mut self, backend: &mut B) -> Result<Vec<RenderOp>> {
        if !self.dirty {
            return Ok(Vec::new());
        }
        self.dirty = false;
        // Too small to be honest at, which is a frame to draw and not an error
        // to return: the loop propagates what `draw` returns, and a pane split
        // narrow used to end the run that was in flight in it. A placeholder
        // naming the minimum instead, and everything else carries on -- the
        // next resize back above it draws the chat again.
        if self.size.cols < MIN_COLS || self.size.rows < MIN_ROWS {
            self.compositor.compose(&[], &artm_term::Chrome::default());
            if self.size.rows > 0 {
                let text = format!(
                    "too small: {}x{}, needs {MIN_COLS}x{MIN_ROWS}",
                    self.size.cols, self.size.rows
                );
                self.compositor.draw_line(0, 0, &StyledLine::new(vec![Span::plain(text)]));
            }
            self.compositor.set_cursor(Pos::new(0, 0), CursorShape::Bar, false);
            let ops = self.compositor.diff();
            if !ops.is_empty() {
                backend.begin_frame()?;
                backend.present(&ops)?;
                backend.end_frame()?;
            }
            return Ok(ops);
        }

        let rows = self.rows();
        self.compositor.compose(&[], &artm_term::Chrome::default());
        for (i, line) in rows.iter().enumerate() {
            let row = u16::try_from(i).unwrap_or(u16::MAX);
            if row >= self.size.rows {
                break;
            }
            self.compositor.draw_line(0, row, line);
        }
        // The band under what the person typed, across the transcript's
        // columns and not the pane's: after the lines, because drawing a line
        // writes whole cells and would undo it, and before the diff, which is
        // `Compositor::restyle`'s contract.
        if let Some(bg) = self.palette.band {
            let cols = self.layout().cols;
            let band = artm_term::Restyle { bg: Some(bg), ..artm_term::Restyle::default() };
            for (i, line) in rows.iter().enumerate() {
                let Ok(row) = u16::try_from(i) else { break };
                if row >= self.size.rows {
                    break;
                }
                if line.is_banded() {
                    self.compositor.restyle(artm_core::Rect::new(0, row, cols, 1), band);
                }
            }
        }

        // The cursor's column inside the *window* the composer drew, not its
        // index in the text: a long line scrolls under the cursor.
        let (col, row) = self.composer_cursor();
        // Hidden while a picker has the keyboard: a cursor in the composer
        // would say the next key is typed there, and it is not.
        self.compositor.set_cursor(
            Pos::new(col.min(self.size.cols.saturating_sub(1)), row),
            CursorShape::Bar,
            self.picker.is_none(),
        );

        let ops = self.compositor.diff();
        if ops.is_empty() {
            return Ok(ops);
        }
        backend.begin_frame()?;
        backend.present(&ops)?;
        backend.end_frame()?;
        Ok(ops)
    }

    /// What the transcript region shows before it is windowed: the vendor
    /// list in setup, the conversation otherwise.
    ///
    /// The opening block goes in the *transcript* rather than into the chrome,
    /// which is what makes it one-time without anything having to remember
    /// that it has been shown: the transcript is bottom-anchored, so the block
    /// is pushed off the top by the first screenful of conversation and
    /// scrolling reads back to it, exactly as it does for the first thing
    /// anybody said.
    fn body(&self, placed: Layout) -> Vec<StyledLine> {
        if self.setup {
            self.setup_lines(placed.cols)
        } else {
            let opening = self.session_block(placed.cols);
            // Left out of the transcript only when the card holds all of it: a
            // question cut short in the card must still be readable somewhere.
            let pinned = self
                .open_question()
                .filter(|(_, q)| self.card_shown() && self.card_holds(q))
                .map(|(at, _)| at)
                .or_else(|| {
                    self.ending()
                        .filter(|(_, _, text)| self.end_shown() && self.end_holds(text))
                        .map(|(at, _, _)| at)
                });
            self.chat.lines_without(placed.cols, self.palette, self.glyphs, &opening, pinned)
        }
    }

    /// How far up the transcript can be scrolled before its first row is at
    /// the top of the region.
    ///
    /// Scrolling is clamped to this as it happens, not only when drawn: a
    /// wheel spun past the top would otherwise bank the excess, and the same
    /// number of notches back down would appear to do nothing.
    fn max_scroll(&self) -> usize {
        let placed = self.layout();
        self.body(placed).len().saturating_sub(usize::from(placed.rows))
    }

    /// Move the transcript by `lines`, up for positive, clamped at both ends.
    fn scroll_by(&mut self, lines: isize) {
        let max = self.max_scroll();
        let at = self.scroll.min(max);
        self.scroll = at.saturating_add_signed(lines).min(max);
        // What was marked has moved under the pointer; see `marked`.
        self.marked = None;
        self.dirty = true;
    }

    /// Where the transcript is on the screen, in rows and columns.
    ///
    /// One function, read by [`Self::rows`] when it draws and by
    /// [`Self::mouse`] when it interprets a pointer, because the alternative is
    /// the same arithmetic written twice and a highlight that lands one row off
    /// the text it is highlighting the first time the header yields.
    fn layout(&self) -> Layout {
        let (header, rules) = self.chrome();
        let top = u16::from(header) + u16::from(header && rules);
        let height = usize::from(self.size.rows);
        let used = usize::from(top) + self.bottom_rows();
        let room = height.saturating_sub(used);
        // The menu stands between the transcript and the composer and takes its
        // rows from the transcript's, so it is part of this arithmetic and not
        // a correction applied afterwards.
        let menu = self.menu_lines(self.size.cols, self.menu_cap(room)).len();
        Layout {
            top,
            rows: u16::try_from(room.saturating_sub(menu)).unwrap_or(u16::MAX),
            cols: self.size.cols.saturating_sub(self.pane_width()),
        }
    }

    /// Which rows of chrome this terminal is tall enough for.
    ///
    /// The yielding order, written down because it is a decision rather than an
    /// accident: **the rules go first, then the header, and the transcript
    /// never goes below two rows.** A rule is pure separation and costs a whole
    /// line; a header carries four facts; the transcript is the content. So
    /// they yield in order of what is lost.
    const fn chrome(&self) -> (bool, bool) {
        let header = self.size.rows >= ROWS_FOR_HEADER;
        let rules = self.size.rows >= ROWS_FOR_RULES;
        (header, rules)
    }

    /// The composer's first row: above the status row, and inside the box
    /// when there is one.
    const fn composer_row(&self) -> u16 {
        if self.composer_boxed() {
            let text = if self.size.rows >= ROWS_FOR_TALL_COMPOSER { 2 } else { 1 };
            self.size.rows.saturating_sub(2 + text)
        } else {
            self.size.rows.saturating_sub(2)
        }
    }

    /// Where the cursor goes: just past what was typed, in whichever of the
    /// composer's rows that is on.
    fn composer_cursor(&self) -> (u16, u16) {
        let lead = self.composer_lead_cols();
        let room = self.composer_width().saturating_sub(lead).max(1);
        let cursor = self.composer.cursor_col();
        let (col, row) = if self.composer_boxed() && self.secret.is_none() {
            let (first, at) = composer_window(cursor, room, self.composer_text_rows());
            (cursor % room, at - first)
        } else {
            (cursor.min(room.saturating_sub(1)), 0)
        };
        let col = u16::try_from(self.composer_inset() + lead + col).unwrap_or(u16::MAX);
        let row = self.composer_row() + u16::try_from(row).unwrap_or(0);
        (col, row)
    }

    /// Whether the composer is drawn in a box.
    ///
    /// Exactly when the rules are: the box's top edge *is* the rule above the
    /// composer, and its bottom edge is the one row the box adds. A terminal
    /// too short for a rule is too short for that row, and gets the bare line.
    const fn composer_boxed(&self) -> bool {
        self.chrome().1
    }

    /// The columns of edge and padding on each side of the composer's text:
    /// `│ ` on the left, ` │` on the right.
    const fn composer_inset(&self) -> usize {
        if self.composer_boxed() { 2 } else { 0 }
    }

    /// How many columns the composer's line has, lead-in included.
    fn composer_width(&self) -> usize {
        usize::from(self.size.cols).saturating_sub(2 * self.composer_inset())
    }

    /// The rows below the transcript that are not the menu: the composer, the
    /// status row, and the box's two edges or the one rule.
    const fn bottom_rows(&self) -> usize {
        let (_, rules) = self.chrome();
        if rules { self.composer_text_rows() + 3 } else { 2 }
    }

    /// How many rows of text the composer's box holds: two where the terminal
    /// is tall enough to spare one, and one where it is not.
    const fn composer_text_rows(&self) -> usize {
        if self.size.rows >= ROWS_FOR_TALL_COMPOSER { 2 } else { 1 }
    }

    /// The composer's rows inside the box: the text wrapped to the box, and
    /// the window of [`Self::composer_text_rows`] that has the cursor in it.
    ///
    /// The box is a fixed height, which is what makes wrapping safe here: the
    /// reason the bare composer scrolls sideways instead is that a composer
    /// which grew as you typed would move the transcript under the reader's
    /// eye. Wrapping *inside* rows that are always there moves nothing.
    fn composer_rows(&self) -> Vec<StyledLine> {
        let height = self.composer_text_rows();
        let mut rows = Vec::with_capacity(height);
        let text: Vec<char> = self.composer.text().chars().collect();
        if self.secret.is_some() || self.key_shaped() || text.is_empty() {
            rows.push(self.composer_line());
        } else {
            let lead = self.composer_lead();
            let lead_cols = self.composer_lead_cols();
            let room = self.composer_width().saturating_sub(lead_cols).max(1);
            let (first, _) =
                composer_window(self.composer.cursor_col().min(text.len()), room, height);
            let whole: String = text.iter().collect();
            let is_command = !matches!(Command::parse(&whole), Parsed::Message(_));
            for r in first..first + height {
                let start = r * room;
                if start > text.len() || (start == text.len() && r > first) {
                    break;
                }
                let part: String = text[start..(start + room).min(text.len())].iter().collect();
                let mut line = StyledLine::default();
                line.push(if r == 0 {
                    Span::colour(lead, self.palette.accent).with(Attrs::BOLD)
                } else {
                    Span::plain(" ".repeat(lead_cols))
                });
                line.push(if is_command {
                    Span::colour(part, self.palette.accent)
                } else {
                    Span::plain(part)
                });
                rows.push(line);
            }
        }
        while rows.len() < height {
            rows.push(StyledLine::default());
        }
        rows
    }

    /// The composer's box: its top edge, the composer inside it, and a bottom
    /// edge that carries where this agent is working.
    ///
    /// **The directory and the branch are on the box**, in the shape a shell
    /// prompt gives them -- `~/src/artm git:(main)` -- because the box is where
    /// the eye is when somebody is about to type, and "where will this run" is
    /// the question they are about to need answered. A status row that yields
    /// from the right had dropped the branch on every narrow terminal.
    fn composer_box(&self) -> Vec<StyledLine> {
        let b = self.glyphs.box_parts();
        let p = self.palette;
        let width = usize::from(self.size.cols);
        let inner = width.saturating_sub(2);

        let top = StyledLine::new(vec![p.chrome_span(format!(
            "{}{}{}",
            b.top_left,
            b.horizontal.repeat(inner),
            b.top_right
        ))]);

        let mut out = vec![top];
        for content in self.composer_rows() {
            let mut middle = StyledLine::new(vec![p.chrome_span(b.vertical), Span::plain(" ")]);
            let fill = self.composer_width().saturating_sub(content.len());
            for span in content.spans() {
                middle.push(span.clone());
            }
            middle.push(Span::plain(" ".repeat(fill + 1)));
            middle.push(p.chrome_span(b.vertical));
            out.push(middle);
        }

        // `╰─ ~/src/artm git:(main) ─────╯`, the oh-my-zsh spelling: plain
        // ASCII, so no font is missing a glyph for it, and the shape most
        // people have already read a thousand times. The branch yields first, then the
        // directory is clipped from the left, keeping the end of the path --
        // the part that differs between two checkouts.
        let mut bottom =
            StyledLine::new(vec![p.chrome_span(format!("{}{} ", b.bottom_left, b.horizontal))]);
        let room = inner.saturating_sub(4);
        let ws = &self.facts.workspace;
        let branch = ws.branch.clone();
        let tail = if ws.is_worktree { ") worktree" } else { ")" };
        let joiner = " git:(";
        let branch_cost =
            if branch.is_empty() { 0 } else { joiner.len() + branch.chars().count() + tail.len() };
        let show_branch = !branch.is_empty() && room >= branch_cost + 12;
        let dir_room = room.saturating_sub(if show_branch { branch_cost } else { 0 });
        let dir = short_path(&ws.path, dir_room, self.glyphs);
        bottom.push(Span::plain(dir).with(Attrs::BOLD));
        if show_branch {
            bottom.push(p.chrome_span(joiner));
            bottom.push(Span::colour(branch, p.accent).with(Attrs::BOLD));
            bottom.push(p.chrome_span(tail));
        }
        bottom.push(Span::plain(" "));
        let rest = width.saturating_sub(bottom.len() + 1);
        bottom.push(p.chrome_span(format!("{}{}", b.horizontal.repeat(rest), b.bottom_right)));

        out.push(bottom);
        out
    }

    /// Every row of the screen, as styled lines.
    ///
    /// Exactly `size.rows` of them, always: a caller that got fewer would leave
    /// whatever was underneath on the screen.
    #[must_use]
    pub fn rows(&self) -> Vec<StyledLine> {
        let height = usize::from(self.size.rows);
        let width = self.size.cols;
        let (header, rules) = self.chrome();
        let mut rows: Vec<StyledLine> = Vec::with_capacity(height);

        if header {
            rows.push(self.header_line());
            if rules {
                rows.push(rule(width, self.glyphs, self.palette));
            }
        }

        // What is left after the chrome above and the composer and status row
        // below, and after the command menu — which stands between the
        // transcript and the composer and takes its rows from the transcript's:
        // the transcript keeps two, whatever the menu would like, because a
        // menu that pushed the transcript off the screen would answer a
        // question nobody asked by hiding the answer to the one they did.
        //
        // The same arithmetic a pointer is resolved through, so the highlight
        // and the text cannot be a row apart. See `Self::layout`.
        let used = rows.len() + self.bottom_rows();
        let menu = self.menu_lines(width, self.menu_cap(height.saturating_sub(used)));
        let placed = self.layout();
        let room = usize::from(placed.rows);

        // The pane takes a fixed column off the right of the transcript, and
        // of nothing else: the header and the status row are about the whole
        // agent, the composer is the full width of what you can type, and a
        // divider through any of them would be dividing one thing from itself.
        let pane_width = self.pane_width();
        let body_width = placed.cols;

        let body = self.body(placed);

        // The transcript region, assembled before anything is pushed, because
        // the pane is merged into it row by row and that needs the rows in
        // hand.
        let mut middle: Vec<StyledLine> = Vec::with_capacity(room);

        // A transcript is anchored to the **bottom**, because the newest entry
        // is the one you want; a page is anchored to the **top**, because it
        // is read from the beginning. Getting this wrong pushed the vendor
        // list down the screen behind a column of blank rows, which read as a
        // rendering fault rather than as a list.
        let scroll = self.scroll.min(body.len().saturating_sub(room));
        let shown: &[StyledLine] = if self.setup {
            let start = scroll;
            &body[start..(start + room).min(body.len())]
        } else {
            let end = body.len().saturating_sub(scroll).max(room.min(body.len()));
            let start = end.saturating_sub(room);
            // The transcript is short: pad above it, so entries grow down from
            // the composer rather than floating in the middle.
            for _ in 0..room.saturating_sub(end.saturating_sub(start)) {
                middle.push(StyledLine::default());
            }
            &body[start.min(body.len())..end.min(body.len())]
        };
        for line in shown {
            middle.push(line.clone());
        }
        // Whatever the anchoring, the transcript occupies exactly `room` rows,
        // so the composer and the status row stay welded to the bottom of the
        // terminal. A top-anchored page that was shorter than the room it had
        // left the composer floating in the middle of the screen with blank
        // rows under it, which is the one thing a composer must never do.
        while middle.len() < room {
            middle.push(StyledLine::default());
        }
        middle.truncate(room);

        // The highlight goes on *before* the pane is merged in, so what is
        // marked is the transcript and never the standing facts beside it — the
        // same boundary the copied text is taken at. See `crate::select`.
        if let Some(marked) = self.marked {
            let texts: Vec<String> = middle.iter().map(StyledLine::text).collect();
            for row in marked.rows() {
                let Some((from, to)) = marked.span(row, &texts, self.glyphs.rail()) else {
                    continue;
                };
                if let Some(line) = middle.get_mut(usize::from(row)) {
                    *line = reversed_range(line, from, to);
                }
            }
        }

        let pane = if pane_width > 0 {
            self.pane.lines(pane_width, middle.len(), self.palette, self.glyphs)
        } else {
            Vec::new()
        };
        for (i, line) in middle.into_iter().enumerate() {
            rows.push(match pane.get(i) {
                Some(right) => beside(line, body_width, right),
                None => line,
            });
        }

        for line in menu {
            rows.push(line);
        }
        if self.composer_boxed() {
            rows.extend(self.composer_box());
        } else {
            rows.push(self.composer_line());
        }
        rows.push(self.status_line());
        rows.truncate(height);
        while rows.len() < height {
            rows.push(StyledLine::default());
        }
        rows
    }

    /// The opening block: a bordered panel saying what this session is.
    ///
    /// **A session should read as a page, not as a header row.** Three spans on
    /// one row have no edges, and a screen whose four regions have no edges
    /// between them bleeds together — which is the last of the four things the
    /// review in `SPEC.md` found. A box is the one gesture that says *this is
    /// the top of something* without spending a word on it, and the peers that
    /// read as designed all open with one.
    ///
    /// It is drawn in the accent, because this is artm introducing itself and
    /// the accent is artm's own hue; it is drawn **once**, by being the first
    /// thing in the transcript rather than a region of the chrome, so it
    /// scrolls away with everything else that was said at the start. See
    /// [`Self::rows`].
    ///
    /// Four facts, one per row, and none of them repeated from the status row's
    /// job of saying what is true *now*: this is what the session was started
    /// as. A terminal with no room for the block gets no block — it is the
    /// first thing to go, before any chrome, because it is the one part of the
    /// interface whose whole content is also somewhere else.
    fn session_block(&self, width: u16) -> Vec<StyledLine> {
        if width < COLS_FOR_SESSION_BLOCK {
            return Vec::new();
        }
        // One column short of the transcript, so the block's right edge does
        // not sit flush against the pane's divider -- two vertical rules in
        // adjacent columns read as one thick rule, which is a shape neither of
        // them means.
        let inner = usize::from(width).saturating_sub(5);
        let b = self.glyphs.box_parts();
        let p = self.palette;

        let mut facts: Vec<(&str, String)> = Vec::new();
        if !self.task.is_empty() {
            facts.push(("task", self.task.clone()));
        }
        facts.push((
            "model",
            if self.facts.chosen.model {
                self.facts.model.id().to_owned()
            } else {
                "none chosen".to_owned()
            },
        ));
        facts.push((
            "sandbox",
            if self.facts.sandbox.is_off() {
                "none - turned off".to_owned()
            } else {
                self.facts.sandbox.name.clone()
            },
        ));
        if !self.facts.workspace.branch.is_empty() {
            facts.push(("branch", self.facts.workspace.branch.clone()));
        }
        // Where the work is, which the opening notes used to say again on
        // rows of their own under the block that already said the rest.
        let path = &self.facts.workspace.path;
        if !path.as_os_str().is_empty() {
            let shown = short_path(path, inner.saturating_sub(12), self.glyphs);
            if self.facts.workspace.is_worktree {
                facts.push(("worktree", shown));
            } else {
                facts.push(("in", format!("{shown}  (no worktree)")));
            }
        }

        // The widest label plus a gap, so the values line up in a column. Over
        // four labels this is cheap to measure and the alternative -- a fixed
        // width -- would be a constant to keep in step with the labels above.
        let label_col = facts.iter().map(|(l, _)| l.len()).max().unwrap_or(0) + 2;

        let mut out = Vec::new();
        let edge = |left: &str, right: &str| {
            StyledLine::new(vec![Span::colour(
                format!("{left}{}{right}", b.horizontal.repeat(inner + 2)),
                p.accent,
            )])
        };
        out.push(edge(b.top_left, b.top_right));

        // The wordmark inside the box, which is where it does the most work:
        // what this program is, said once, at the top of the page.
        out.push(
            self.boxed(
                StyledLine::new(vec![Span::colour("artm", p.accent).with(Attrs::BOLD)]),
                inner,
            ),
        );
        for (label, value) in &facts {
            // Two rows a fact, at most. A task is the one value here with no
            // length anybody controls, and a block that grew with it would take
            // the transcript's rows to say something the header already says
            // across the top -- so the fifth row of a paragraph is elided, the
            // way a command's output is.
            let room = inner.saturating_sub(label_col);
            let mut parts = wrap(value, room);
            if parts.len() > 2 {
                // The second row carries as much of the remainder as fits, and
                // `clip` puts the marker on it -- which is why the rest is
                // rejoined rather than dropped: a value cut at a wrap boundary
                // and a value cut because it was too long look the same, and
                // only one of them has told the reader so.
                let rest = parts[1..].join(" ");
                parts.truncate(1);
                parts.push(clip(&rest, room, self.glyphs));
            }
            for (i, part) in parts.into_iter().enumerate() {
                let mut row = StyledLine::default();
                row.push(if i == 0 {
                    p.chrome_span(pad(label, label_col))
                } else {
                    Span::plain(" ".repeat(label_col))
                });
                row.push(Span::plain(part));
                out.push(self.boxed(row, inner));
            }
        }
        out.push(edge(b.bottom_left, b.bottom_right));
        // A blank row under it, so the first entry does not sit against the
        // border. The transcript puts one between entries for the same reason.
        out.push(StyledLine::default());
        out
    }

    /// One row of the session block: a vertical edge, the content, padding, and
    /// the other edge.
    ///
    /// Padded to `inner` rather than left ragged, because a box with a right
    /// edge only on the rows that happened to be long enough is not a box.
    fn boxed(&self, content: StyledLine, inner: usize) -> StyledLine {
        let b = self.glyphs.box_parts();
        let p = self.palette;
        let mut row = StyledLine::default();
        row.push(Span::colour(format!("{} ", b.vertical), p.accent));
        let mut used = 0usize;
        for span in content.spans() {
            // Clipped span by span, so a long value cannot push the right edge
            // past the width the caller was given -- the invariant
            // `no_row_is_wider_than_the_terminal_at_any_width` holds this file
            // to at every width down to 32.
            let room = inner.saturating_sub(used);
            if room == 0 {
                break;
            }
            let text = clip(&span.text, room, self.glyphs);
            used += text.chars().count();
            let mut copy = span.clone();
            copy.text = text;
            row.push(copy);
        }
        row.push(Span::plain(" ".repeat(inner.saturating_sub(used))));
        row.push(Span::colour(format!(" {}", b.vertical), p.accent));
        row
    }

    /// The header: who this is, what it was asked, and what it is doing.
    fn header_line(&self) -> StyledLine {
        let width = usize::from(self.size.cols);
        let mut line = StyledLine::default();
        // The wordmark. A solid bar rather than a letterform, because it has to
        // read at one column and survive a terminal with no Unicode.
        line.push(Span::colour(self.glyphs.mark(), self.palette.accent).with(Attrs::BOLD));
        line.push(Span::colour("artm", self.palette.accent).with(Attrs::BOLD));

        // The right-hand side is built first, because it is what the task
        // yields to.
        let right = self.state_text();
        let right_len = right.len();

        let used = line.len();
        let room = width.saturating_sub(used + right_len + 3);
        if room > 4 && !self.task.is_empty() {
            line.push(Span::plain("  "));
            line.push(Span::plain(clip(&self.task, room, self.glyphs)));
        }
        let pad = width.saturating_sub(line.len() + right_len);
        line.push(Span::plain(" ".repeat(pad)));
        for span in right.spans() {
            line.push(span.clone());
        }
        line
    }

    /// The state glyph, its name, and how long it has been that way.
    ///
    /// **While a turn is in flight the glyph is a spinner**, driven from the
    /// same 100 ms tick the rest of the loop already runs on. This is the one
    /// line the product exists for, and a static glyph beside the word
    /// `working` is indistinguishable from an interface that has stopped
    /// updating — the state a user most needs to tell apart from "still
    /// thinking". The states that are *not* in motion keep their static glyph,
    /// which is the whole point: motion means the one thing, so the one thing
    /// is findable without reading.
    ///
    /// The word stays beside it. The spinner is reinforcement, exactly as a
    /// colour is, and a reader on a terminal that drew the frames as boxes
    /// loses nothing but the animation.
    fn state_text(&self) -> StyledLine {
        let mut line = StyledLine::default();
        // Nothing is starting while setup waits for a choice: the agent is
        // waiting on the person, and says so in the words artm's sidebar uses
        // for the same pane -- which is told the same thing, see
        // `Self::waiting_on_setup`.
        if let Some(need) = self.waiting_on_setup() {
            let waiting = TaskState::AwaitingInput;
            let glyph = if self.glyphs.unicode() { waiting.glyph() } else { waiting.ascii_glyph() };
            let colour = self.palette.state_colour(waiting);
            line.push(Span::colour(format!("{glyph} "), colour).with(Attrs::BOLD));
            line.push(Span::colour(
                format!("{}{}{need}", waiting.phrase(), self.glyphs.separator()),
                colour,
            ));
            return line;
        }
        let colour = self.palette.state_colour(self.state);
        let spinning = matches!(self.state, TaskState::Working | TaskState::Starting);
        let glyph = if spinning {
            self.glyphs.spinner_frame(self.tick).to_owned()
        } else if self.glyphs.unicode() {
            self.state.glyph().to_string()
        } else {
            self.state.ascii_glyph().to_string()
        };
        line.push(Span::colour(format!("{glyph} "), colour).with(Attrs::BOLD));
        // The words artm's sidebar uses for the same run, not the wire's
        // `awaiting_input`.
        line.push(Span::colour(self.state.phrase(), colour));
        if let Some(elapsed) = self.elapsed {
            line.push(self.palette.chrome_span(format!("  {}", duration(elapsed))));
        }
        line
    }

    /// The open picker, as a box above the composer: its title on the top
    /// edge, a row per id with the marked one carrying the menu's mark, and
    /// the keys it answers on the bottom edge.
    ///
    /// A box of its own rather than rows under the composer's, because it has
    /// the keyboard and the composer does not: the edge is what says which of
    /// the two a key goes to. The window follows the mark, and a list that
    /// does not fit says how much is above and below it.
    fn picker_lines(&self, width: u16, cap: usize) -> Vec<StyledLine> {
        let Some(picker) = &self.picker else { return Vec::new() };
        let b = self.glyphs.box_parts();
        let p = self.palette;
        let width = usize::from(width);
        let inner = width.saturating_sub(2);
        let edge = |left: &str, text: &str, right: &str| {
            let text = clip(text, inner.saturating_sub(3), self.glyphs);
            let fill = inner.saturating_sub(text.chars().count() + 3);
            StyledLine::new(vec![
                p.chrome_span(format!("{left}{} ", b.horizontal)),
                Span::plain(text).with(Attrs::BOLD),
                p.chrome_span(format!(" {}{right}", b.horizontal.repeat(fill))),
            ])
        };
        let len = picker.ids.len();
        let rows = cap.saturating_sub(2).min(len);
        let selected = picker.selected.min(len.saturating_sub(1));
        let first = if selected < rows { 0 } else { selected + 1 - rows };
        let above = first;
        let below = len - (first + rows).min(len);

        let title = if above > 0 {
            format!("{} - {above} more above", picker.title)
        } else {
            picker.title.clone()
        };
        let mut lines = vec![edge(b.top_left, &title, b.top_right)];
        let id_col = picker.ids.iter().map(|id| id.chars().count()).max().unwrap_or(0);
        for i in first..first + rows {
            let id = &picker.ids[i];
            let is_selected = i == selected;
            let mut row = StyledLine::new(vec![p.chrome_span(b.vertical), Span::plain(" ")]);
            row.push(if is_selected {
                Span::colour(self.glyphs.select(), p.accent).with(Attrs::BOLD)
            } else {
                Span::plain("  ")
            });
            let in_force = picker.current.as_deref() == Some(id.as_str());
            let mut text = format!("{id:<id_col$}");
            let note = picker.notes.get(i).map_or("", String::as_str);
            let mut tail = String::new();
            if in_force {
                tail.push_str("  (in use)");
            }
            if !note.is_empty() {
                tail.push_str("  ");
                tail.push_str(note);
            }
            let room = inner.saturating_sub(row.len());
            text = clip(&text, room, self.glyphs);
            let tail = clip(&tail, room.saturating_sub(text.chars().count()), self.glyphs);
            let id_span = Span::plain(text.clone());
            row.push(if is_selected { id_span.with(Attrs::BOLD) } else { id_span });
            row.push(Span::plain(tail.clone()).with(Attrs::DIM));
            let fill = (inner + 1).saturating_sub(row.len());
            row.push(Span::plain(" ".repeat(fill)));
            row.push(p.chrome_span(b.vertical));
            lines.push(row);
        }
        let sep = self.glyphs.separator();
        let keys = format!("Up/Down move{sep}Enter takes{sep}Esc leaves");
        let foot = if below > 0 { format!("{below} more below{sep}{keys}") } else { keys };
        lines.push(edge(b.bottom_left, &foot, b.bottom_right));
        lines
    }

    /// The question an endpoint confirmation asks, where the command menu
    /// would be: the URL the key would go to, why it is asked, and the keys.
    fn endpoint_lines(
        &self,
        vendor: &artm_provider::Vendor,
        width: u16,
        cap: usize,
    ) -> Vec<StyledLine> {
        let p = self.palette;
        let body = usize::from(width).saturating_sub(4).max(1);
        let key =
            vendor.env_vars.first().map_or_else(|| "its saved key".to_owned(), |v| format!("${v}"));
        let head = StyledLine::new(vec![
            Span::colour("? ", p.attention).with(Attrs::BOLD),
            Span::colour(format!("send {key} to this endpoint?"), p.attention).with(Attrs::BOLD),
        ]);
        let url: Vec<StyledLine> = wrap(&vendor.base_url, body)
            .into_iter()
            .map(|line| StyledLine::new(vec![Span::plain("  "), Span::colour(line, p.command)]))
            .collect();
        let why = format!(
            "{} is a vendor entry you added, not one of artm's own; its requests carry the key. \
             Asked once this session.",
            vendor.id
        );
        let why: Vec<StyledLine> = wrap(&why, body)
            .into_iter()
            .map(|line| StyledLine::new(vec![Span::plain("  "), p.chrome_span(&line)]))
            .collect();
        let keys = StyledLine::new(vec![
            Span::plain("  "),
            Span::plain("y").with(Attrs::BOLD),
            p.chrome_span(" yes  "),
            Span::plain("n").with(Attrs::BOLD),
            p.chrome_span(" no"),
        ]);
        fit_question(head, url, why, keys, cap)
    }

    /// The question a waiting command asks, where the command menu would be.
    ///
    /// The command itself, whole, in the command colour, then the keys. Drawn
    /// above the composer rather than in the transcript because it is a
    /// question for now, and the transcript is a record: once it is answered
    /// the transcript gets the command's own entry, or a note that it was
    /// declined.
    fn approval_lines(&self, command: &str, width: u16, cap: usize) -> Vec<StyledLine> {
        let p = self.palette;
        let body = usize::from(width).saturating_sub(4).max(1);
        let mut head = vec![
            Span::colour("? ", p.attention).with(Attrs::BOLD),
            Span::colour("run this command?", p.attention).with(Attrs::BOLD),
        ];
        if self.last_question {
            head.push(p.chrome_span("  the last question - yes turns auto on"));
        }
        let lines: Vec<StyledLine> = command
            .lines()
            .flat_map(|l| wrap(l, body))
            .map(|line| {
                StyledLine::new(vec![
                    Span::plain("  "),
                    Span::colour("$ ", p.command).with(Attrs::BOLD),
                    Span::colour(line, p.command),
                ])
            })
            .collect();
        let mut keys = vec![
            Span::plain("  "),
            Span::plain("y").with(Attrs::BOLD),
            p.chrome_span(" yes  "),
            Span::plain("n").with(Attrs::BOLD),
        ];
        if self.tripped {
            // No `Enter` and no `a` for a tripwire's question; the row says
            // only the two keys that answer it.
            keys.push(p.chrome_span(" no  - it reaches outside the run"));
        } else {
            keys.push(p.chrome_span(" no  "));
            keys.push(Span::plain("a").with(Attrs::BOLD));
            keys.push(p.chrome_span(" yes, and stop asking"));
        }
        fit_question(StyledLine::new(head), lines, Vec::new(), StyledLine::new(keys), cap)
    }

    /// Whether a question has the keyboard: a command waiting for approval or
    /// an endpoint waiting to be confirmed.
    const fn asking(&self) -> bool {
        self.endpoint_question.is_some() || self.pending.is_some()
    }

    /// How many rows the menu may take out of the transcript's `room`.
    ///
    /// A menu leaves the transcript [`MIN_TRANSCRIPT_ROWS`]. A question takes
    /// all of it if it needs to: a question whose URL or command was cut to
    /// keep two rows of transcript asks the person to approve something they
    /// cannot see.
    fn menu_cap(&self, room: usize) -> usize {
        if self.asking() || self.card_shown() {
            room
        } else {
            room.saturating_sub(MIN_TRANSCRIPT_ROWS)
        }
    }

    /// The question the run is waiting on, and where it is in the transcript.
    ///
    /// Open while the run is in `AwaitingInput` and nothing but artm's own
    /// notes has been said since the model asked it: an answer is an
    /// [`Entry::You`], and from then on the question is history.
    fn open_question(&self) -> Option<(usize, &str)> {
        if self.state != TaskState::AwaitingInput || self.setup {
            return None;
        }
        let entries = self.chat.entries();
        for (at, entry) in entries.iter().enumerate().rev() {
            match entry {
                Entry::Note { .. } => {}
                Entry::Asked { question, .. } => return Some((at, question.as_str())),
                _ => return None,
            }
        }
        None
    }

    /// The answers the open question offered; empty when it offered none or
    /// there is no open question.
    fn open_options(&self) -> &[String] {
        match self.open_question().map(|(at, _)| &self.chat.entries()[at]) {
            Some(Entry::Asked { options, .. }) => options,
            _ => &[],
        }
    }

    /// Whether the keys choose among the card's options: the card is up, it
    /// has options, and nothing has been typed that would be the answer
    /// instead.
    fn choosing(&self) -> bool {
        self.composer.is_empty() && !self.open_options().is_empty() && self.card_shown()
    }

    /// Whether the question card is on the screen: a question is open and
    /// nothing with a stronger claim on the rows above the composer is.
    ///
    /// A command waiting for approval, an endpoint to confirm and a list being
    /// chosen from each take the keyboard, so they outrank the card; so does
    /// the command menu, because a `/` typed while answering is somebody
    /// asking what they can say, and the card is one keystroke away again.
    fn card_shown(&self) -> bool {
        self.open_question().is_some()
            && !self.asking()
            && self.picker.is_none()
            && self.menu().is_empty()
            && self.secret.is_none()
    }

    /// Whether the card has the rows to show all of `question`.
    ///
    /// The same arithmetic as [`Self::layout`]: the card takes its rows from
    /// the transcript's, all of them if it must, like any question.
    fn card_holds(&self, question: &str) -> bool {
        let (header, rules) = self.chrome();
        let top = usize::from(header) + usize::from(header && rules);
        let room = usize::from(self.size.rows).saturating_sub(top + self.bottom_rows());
        let text_w = usize::from(self.size.cols).saturating_sub(4).max(1);
        let lines: usize = question.lines().map(|l| wrap(l, text_w).len()).sum();
        lines + self.open_options().len() + 2 <= room
    }

    /// How long the open question has waited, as the card says it.
    fn card_age(&self) -> String {
        let at = match (self.open_question(), self.ending()) {
            (Some(_), _) => self.asked_at,
            (None, Some(_)) => self.ended_at,
            (None, None) => None,
        };
        at.map(|at| duration(self.clock.now().saturating_duration_since(at))).unwrap_or_default()
    }

    /// How the run ended, and where the end is in the transcript, while the
    /// end is the last thing that happened.
    ///
    /// A finish is the model's [`Entry::Done`] under `Finished`; a stop is an
    /// [`Entry::Stopped`], or artm's own `artm stopped:` note, under `Failed`
    /// or `Killed`. Anything said after it -- a follow-up typed to a finished
    /// run -- makes it history.
    fn ending(&self) -> Option<(usize, bool, &str)> {
        let finished = match self.state {
            TaskState::Finished => true,
            TaskState::Failed | TaskState::Killed => false,
            _ => return None,
        };
        if self.setup {
            return None;
        }
        for (at, entry) in self.chat.entries().iter().enumerate().rev() {
            match entry {
                Entry::Done { summary } if finished => return Some((at, true, summary)),
                Entry::Stopped { reason } if !finished => return Some((at, false, reason)),
                Entry::Note { text } if !finished => {
                    if let Some(reason) = text.strip_prefix(STOPPED_NOTE) {
                        return Some((at, false, reason));
                    }
                }
                Entry::Note { .. } => {}
                _ => return None,
            }
        }
        None
    }

    /// Whether the end card is up: the run has ended and nothing with a
    /// stronger claim on the rows is.
    fn end_shown(&self) -> bool {
        self.ending().is_some()
            && !self.asking()
            && self.picker.is_none()
            && self.menu().is_empty()
            && self.secret.is_none()
    }

    /// What can be done next, as the end card's bottom edge says it. Only
    /// what works: a finished run takes a follow-up, a stopped one does not,
    /// and a limit is the agent's, so clearing does not lift it.
    ///
    /// A run out of turns is offered more of them in place, and `/diff` beside
    /// it: the worktree has changes worth seeing before deciding. It used to
    /// say `/quit, then raise run.max_turns` -- leave, edit the configuration
    /// and start again, losing the transcript on the way.
    fn end_keys(&self, finished: bool, reason: &str) -> String {
        let sep = self.glyphs.separator();
        if self.loop_gone {
            return "the agent has stopped - ^D leaves".to_owned();
        }
        if finished {
            return format!("type to carry on{sep}/clear starts afresh{sep}/quit ends");
        }
        if reason.contains("run.max_turns") {
            return format!(
                "/continue {} grants more turns{sep}/diff shows the changes",
                crate::driver::CONTINUE_TURNS
            );
        }
        let limit = ["run.max_tokens", "run.max_wall"].into_iter().find(|key| reason.contains(key));
        match limit {
            Some(key) => format!("the limit is the agent's{sep}/quit, then raise {key}"),
            None => format!("/clear starts afresh{sep}/quit ends"),
        }
    }

    /// The top and bottom edges of a card above the composer, in `colour`.
    fn card_edges(
        &self,
        colour: artm_grid::Color,
        title: &str,
        footer: &str,
        inner: usize,
    ) -> (StyledLine, StyledLine) {
        let p = self.palette;
        let b = self.glyphs.box_parts();
        let edge = |s: String| Span::colour(s, colour);
        let title = clip(title, inner.saturating_sub(4), self.glyphs);
        let used = 3 + title.chars().count();
        let top = StyledLine::new(vec![
            edge(format!("{}{} ", b.top_left, b.horizontal)),
            Span::colour(title, colour).with(Attrs::BOLD),
            edge(format!(" {}{}", b.horizontal.repeat(inner.saturating_sub(used)), b.top_right)),
        ]);
        let footer = clip(footer, inner.saturating_sub(4), self.glyphs);
        let used = 3 + footer.chars().count();
        let bottom = StyledLine::new(vec![
            edge(format!("{}{} ", b.bottom_left, b.horizontal)),
            p.chrome_span(footer),
            edge(format!(" {}{}", b.horizontal.repeat(inner.saturating_sub(used)), b.bottom_right)),
        ]);
        (top, bottom)
    }

    /// Whether the end card has the rows to show all of `text`.
    fn end_holds(&self, text: &str) -> bool {
        let (header, rules) = self.chrome();
        let top = usize::from(header) + usize::from(header && rules);
        let room = usize::from(self.size.rows).saturating_sub(top + self.bottom_rows());
        let text_w = usize::from(self.size.cols).saturating_sub(4).max(1);
        let lines: usize = text.lines().map(|l| wrap(l, text_w).len()).sum();
        lines + 2 <= room.saturating_sub(MIN_TRANSCRIPT_ROWS)
    }

    /// How the run ended, pinned above the composer with what can be done
    /// next.
    ///
    /// The end used to be the transcript's last line -- accurate, and a dead
    /// end: the composer under it went on saying "say something", which for a
    /// stopped run does nothing. The card is the question card's twin, green
    /// for a finish and red for a stop, and its bottom edge names the moves
    /// that actually work from here. It goes when anything is said after it.
    fn end_card(&self, finished: bool, text: &str, width: u16, cap: usize) -> Vec<StyledLine> {
        let p = self.palette;
        let b = self.glyphs.box_parts();
        let width = usize::from(width);
        let inner = width.saturating_sub(2);
        let colour = if finished { p.success } else { p.failure };
        if cap < 3 {
            return Vec::new();
        }
        let mark = if finished {
            self.glyphs.marker(&Entry::Done { summary: String::new() })
        } else {
            self.glyphs.marker(&Entry::Stopped { reason: String::new() })
        };
        // The header's word for the same state, so the two never disagree:
        // the header said `failed` over a card that said `stopped`. The end
        // card is only up under these three states; see `ending`.
        let mut title = format!("{mark} {}", self.state.phrase());
        let age = self.card_age();
        if !age.is_empty() {
            title.push_str(&format!("{}{age} ago", self.glyphs.separator()));
        }
        let (top, bottom) = self.card_edges(colour, &title, &self.end_keys(finished, text), inner);
        let text_w = inner.saturating_sub(2).max(1);
        let mut body: Vec<String> = text.lines().flat_map(|l| wrap(l, text_w)).collect();
        if body.len() + 2 > cap {
            body.truncate(cap - 2);
            if let Some(last) = body.last_mut() {
                if last.chars().count() >= text_w {
                    last.pop();
                }
                last.push('\u{2026}');
            }
        }
        let mut out = vec![top];
        for line in body {
            let fill = text_w.saturating_sub(line.chars().count());
            out.push(StyledLine::new(vec![
                Span::colour(b.vertical.to_owned(), colour),
                Span::plain(" "),
                Span::plain(line).with(Attrs::BOLD),
                Span::plain(" ".repeat(fill + 1)),
                Span::colour(b.vertical.to_owned(), colour),
            ]));
        }
        out.push(bottom);
        out
    }

    /// The question, pinned above the composer until it is answered.
    ///
    /// **The state the product exists for, drawn as the one thing on the
    /// screen with an edge in the attention colour.** As a transcript entry it
    /// was one amber line at the bottom of a scrolling log, in the weight of
    /// everything above it, and in a narrow pane one line among forty; a
    /// person who glanced at the agent could not tell it was waiting on them
    /// without reading. The card stays while the transcript scrolls — reading
    /// back with PageUp to see what led to the question does not take the
    /// question away — and goes the moment an answer is sent.
    ///
    /// The bottom edge says what to do, because the composer below is where
    /// the answer goes and nothing else on the screen says that it is.
    fn question_card(&self, question: &str, width: u16, cap: usize) -> Vec<StyledLine> {
        let p = self.palette;
        let b = self.glyphs.box_parts();
        let width = usize::from(width);
        let inner = width.saturating_sub(2);
        let edge = |s: String| Span::colour(s, p.attention);

        let age = self.card_age();
        // The waiting glyph, which is what the header beside it and artm's
        // sidebar draw for this state. The transcript's `?` marker meant
        // "state unknown" in artm's legend.
        let glyph = if self.glyphs.unicode() {
            TaskState::AwaitingInput.glyph()
        } else {
            TaskState::AwaitingInput.ascii_glyph()
        };
        let mut title = format!("{glyph} the agent is asking");
        if !age.is_empty() {
            title.push_str(&format!("{}waiting {age}", self.glyphs.separator()));
        }
        let options = self.open_options();
        let sep = self.glyphs.separator();
        let keys = if self.choosing() {
            let arrows = if self.glyphs.unicode() { "\u{2191}\u{2193}" } else { "Up/Down" };
            format!("{arrows} choose{sep}Enter sends{sep}or type")
        } else {
            "answer below - Enter sends it".to_owned()
        };
        let (top, bottom) = self.card_edges(p.attention, &title, &keys, inner);

        let text_w = inner.saturating_sub(2).max(1);
        let mut body: Vec<String> = question.lines().flat_map(|l| wrap(l, text_w)).collect();
        // The edges and at least one line of the question, or the question on
        // a line of its own: a box with no room for what it boxes is chrome.
        if cap < 3 {
            if cap == 0 {
                return Vec::new();
            }
            let line = format!("? {}", question.split_whitespace().collect::<Vec<_>>().join(" "));
            return vec![StyledLine::new(vec![
                Span::colour(clip(&line, width, self.glyphs), p.attention).with(Attrs::BOLD),
            ])];
        }
        // The options before the question's tail: cut short, a question
        // still reads as one, and the answers are what the keys act on. At
        // least one line of the question stays.
        let shown = options.len().min(cap - 3);
        if body.len() + shown + 2 > cap {
            body.truncate(cap - 2 - shown);
            // The last line shown says there is more; PageUp does not help
            // here, so the reader is told rather than left to guess.
            if let Some(last) = body.last_mut() {
                if last.chars().count() >= text_w {
                    last.pop();
                }
                last.push('…');
            }
        }
        let mut out = vec![top];
        for line in body {
            let fill = text_w.saturating_sub(line.chars().count());
            out.push(StyledLine::new(vec![
                edge(b.vertical.to_owned()),
                Span::plain(" "),
                Span::plain(line).with(Attrs::BOLD),
                Span::plain(" ".repeat(fill + 1)),
                edge(b.vertical.to_owned()),
            ]));
        }
        // Numbered as the transcript numbers them, one row each. The mark is
        // drawn only while the arrows choose: with an answer typed, the marked
        // option is not what Enter would send, and a mark would say it was.
        let marking = self.choosing();
        let choice = self.choice.min(options.len().saturating_sub(1));
        for (n, option) in options.iter().take(shown).enumerate() {
            let marked = marking && n == choice;
            let lead = format!("{}. ", n + 1);
            let room = text_w.saturating_sub(2 + lead.chars().count());
            let text =
                clip(&option.split_whitespace().collect::<Vec<_>>().join(" "), room, self.glyphs);
            let fill = room.saturating_sub(text.chars().count());
            let (mark, weight) = if marked {
                (Span::colour(self.glyphs.select(), p.attention).with(Attrs::BOLD), Attrs::BOLD)
            } else {
                (Span::plain("  "), Attrs::empty())
            };
            out.push(StyledLine::new(vec![
                edge(b.vertical.to_owned()),
                Span::plain(" "),
                mark,
                Span::colour(lead, p.attention),
                Span::plain(text).with(weight),
                Span::plain(" ".repeat(fill + 1)),
                edge(b.vertical.to_owned()),
            ]));
        }
        out.push(bottom);
        out
    }

    /// The commands that match what is being typed, as rows above the
    /// composer.
    ///
    /// A slash is a question — *what can I say here?* — and `<Tab>` was the
    /// only thing that answered it, which is an answer you have to already know
    /// to ask for. Typing `/` now lists every command, and each further letter
    /// narrows the list, so the menu doubles as feedback that the prefix still
    /// matches something: an empty list means the next `<Tab>` has nothing to
    /// complete.
    ///
    /// Two things are marked, and marked differently because they are
    /// different facts. **What you have typed** is bold inside each name, so
    /// `/co` shows you where it matched and against what; **the row that
    /// `<Tab>` and `Enter` would take** carries a mark in the margin and keeps
    /// its summary at full weight while the others are pushed back. Neither
    /// distinction rests on hue alone.
    ///
    /// `cap` is how many rows the transcript can spare; an empty return means
    /// no menu, and costs the transcript nothing.
    fn menu_lines(&self, width: u16, cap: usize) -> Vec<StyledLine> {
        // Never over a credential prompt: the text there is not a command, and
        // a menu drawn against it invites a <Tab> into a secret. It *is* drawn
        // over the setup page, which is a page and not a modal — the commands
        // work there, so the list of them has to be reachable there.
        if cap == 0 {
            return Vec::new();
        }
        if let Some(vendor) = &self.endpoint_question {
            return self.endpoint_lines(vendor, width, cap);
        }
        if let Some(command) = &self.pending {
            return self.approval_lines(command, width, cap);
        }
        if self.picker.is_some() {
            return self.picker_lines(width, cap);
        }
        let candidates = self.menu();
        if candidates.is_empty() {
            return match (self.open_question(), self.ending()) {
                (Some((_, question)), _) => self.question_card(question, width, cap),
                (None, Some((_, finished, text))) if self.end_shown() => {
                    self.end_card(finished, text, width, cap)
                }
                _ => Vec::new(),
            };
        }
        let selected = self.selected.min(candidates.len() - 1);

        // How much of each name the user has typed. Every candidate matched
        // the same prefix, so this is one length rather than one per row.
        let typed = self
            .composer
            .text()
            .trim_start()
            .strip_prefix('/')
            .map_or(0, |name| name.chars().count());

        // The window scrolls with the selection, so a selected row is never
        // one of the ones elided: a mark you cannot see marks nothing. One row
        // goes to "+n more" when the list does not fit, so a truncated menu
        // never pretends to be the whole list.
        let fits = candidates.len() <= cap;
        let shown = if fits { candidates.len() } else { cap.saturating_sub(1) };
        let first = if fits || selected < shown { 0 } else { selected + 1 - shown };
        let window = &candidates[first..first + shown];

        // Measured over the window, then capped. `/vendor`'s usage line is 26
        // columns and it is a candidate the moment a `/` is typed, so an
        // uncapped column spends 33 of them on name-and-padding in *every* row:
        // at 80 columns that truncates twelve summaries to pay for one usage
        // line, and further down it leaves no room for a summary at all. The
        // cap is `/help`'s own column, for `/help`'s own reason -- one long
        // entry overflowing its column costs one row, measuring costs twelve.
        let name_col = window
            .iter()
            .map(|c| c.name().len() + c.argument().map_or(0, |a| a.len() + 1))
            .max()
            .unwrap_or(0)
            .min(HELP_NAME_COL);

        let mut lines: Vec<StyledLine> = Vec::with_capacity(shown + usize::from(!fits));
        for (i, c) in window.iter().enumerate() {
            let is_selected = first + i == selected;
            let mut line = StyledLine::default();
            if is_selected {
                line.push(
                    Span::colour(self.glyphs.select(), self.palette.accent).with(Attrs::BOLD),
                );
            } else {
                line.push(Span::plain("  "));
            }
            // The slash, then the matched part of the name in bold, then the
            // rest of it. Split on characters because the name is what was
            // compared, and a count of bytes here would put the boundary
            // inside one.
            //
            // The name is the terminal's own foreground rather than the accent.
            // The accent is one hue spent on the brand, and a menu of fourteen
            // command names in it was the largest single thing wearing artm's
            // colour — which is how a hue used for everything comes to identify
            // nothing. What the user typed is still bold inside the name, which
            // was always the distinction that mattered here.
            let name: Vec<char> = c.name().chars().collect();
            let at = typed.min(name.len());
            line.push(self.palette.chrome_span("/"));
            line.push(Span::bold(name[..at].iter().collect::<String>()));
            line.push(Span::plain(name[at..].iter().collect::<String>()));
            // The argument is clipped, the padding after it is not. Both are
            // bounded by what the row has left, which the column does not know
            // about: this menu is drawn at every width down to 32, so a row
            // that trusted the column would be wider than the terminal -- the
            // one thing `no_row_is_wider_than_the_terminal_at_any_width` exists
            // to forbid. They are bounded *separately* because `clip` appends
            // an ellipsis to say "there is more", and padding has no more: a
            // whitespace tail put through it came back as a stray marker
            // floating where the summary should have been.
            let room = usize::from(width).saturating_sub(line.len());
            let mut tail = match c.argument() {
                Some(arg) => clip(&format!(" {arg}"), room, self.glyphs),
                None => String::new(),
            };
            let written = c.name().len() + tail.chars().count();
            // At least one space, so a usage line that overflowed the column
            // does not run into its own summary.
            let pad = (name_col + 2)
                .saturating_sub(written)
                .max(1)
                .min(room.saturating_sub(tail.chars().count()));
            tail.push_str(&" ".repeat(pad));
            line.push(Span::plain(tail).with(Attrs::DIM));
            let summary = Span::plain(clip(
                c.summary(),
                usize::from(width).saturating_sub(line.len()),
                self.glyphs,
            ));
            line.push(if is_selected { summary } else { summary.with(Attrs::DIM) });
            lines.push(line);
        }
        if !fits {
            let rest = candidates.len() - shown;
            let mut line = StyledLine::default();
            line.push(Span::plain(format!("  +{rest} more")).with(Attrs::DIM));
            lines.push(line);
        }
        lines
    }

    /// How wide the right pane is, or zero when this terminal has no room for
    /// one.
    ///
    /// The pane is the first thing to go, before any of the chrome
    /// [`Self::chrome`] yields: a narrow terminal needs its columns for the
    /// transcript, and a file list is the one part of this interface whose
    /// absence costs a reader nothing they cannot get another way.
    ///
    /// None on the setup page: the pane's two facts are what an agent has
    /// touched and is running, and before a vendor there is no agent to have
    /// done either. "not sampled yet" and "no commands yet" beside a
    /// vendor list took the columns the list's notes were cut to fit.
    ///
    /// Below [`pane::ROOMY_COLS`] it also waits until it has something to
    /// say: an empty rail there cost the transcript a third of its width to
    /// say "not sampled yet" and "no commands yet".
    fn pane_width(&self) -> u16 {
        let wanted = self.size.cols >= pane::ROOMY_COLS || !self.pane.is_empty();
        if self.size.cols >= pane::MIN_COLS && !self.setup && wanted { pane::WIDTH } else { 0 }
    }

    /// The composer's lead-in, which is also where the cursor starts.
    fn composer_lead(&self) -> &'static str {
        self.glyphs.prompt()
    }

    /// How wide the lead-in is, in columns.
    ///
    /// Counted in characters and never in bytes, because the cursor's column
    /// is measured from it: the Unicode prompt is one three-byte character and
    /// a space, so a byte count put the cursor two columns to the right of the
    /// character it was pointing at.
    fn composer_lead_cols(&self) -> usize {
        self.composer_lead().chars().count()
    }

    /// The composer's line, windowed so the cursor is always on the screen.
    ///
    /// A line longer than the terminal scrolls under the cursor rather than
    /// wrapping: a composer that wrapped would change height as you type, which
    /// moves the transcript under the reader's eye, and one that clipped from
    /// the left would hide what you are typing — the one thing it exists to
    /// show.
    fn composer_line(&self) -> StyledLine {
        let lead = self.composer_lead();
        let room = self.composer_width().saturating_sub(self.composer_lead_cols());
        let text: Vec<char> = self.composer.text().chars().collect();
        let cursor = self.composer.cursor_col().min(text.len());
        let start = cursor.saturating_sub(room.saturating_sub(1));
        let shown: String = text[start..(start + room).min(text.len())].iter().collect();

        let mut line = StyledLine::default();
        line.push(Span::colour(lead, self.palette.accent).with(Attrs::BOLD));
        let masked = self.secret.or_else(|| self.key_shaped().then_some(false));
        if let Some(save) = masked {
            // One dot per character, and the count is deliberate: a paste that
            // silently truncated is otherwise invisible, and the length is the
            // one property of a secret that can be shown without revealing it.
            let dot = if self.glyphs.unicode() { '\u{2022}' } else { '*' };
            let typed = self.composer.text().chars().count();
            let room = room.saturating_sub(12);
            line.push(Span::colour(
                dot.to_string().repeat(typed.min(room)),
                self.palette.attention,
            ));
            if typed > room {
                line.push(Span::colour(format!("+{}", typed - room), self.palette.attention));
            }
            let label = if self.secret.is_none() && !self.facts.chosen.vendor {
                "  (a key - hidden; choose its vendor first)"
            } else if self.secret.is_none() {
                "  (a key - hidden; Enter uses it this session)"
            } else if save {
                "  (will be saved)"
            } else {
                "  (this session)"
            };
            line.push(Span::plain(label).with(Attrs::DIM));
            return line;
        }
        if shown.is_empty() {
            // A placeholder rather than a bare prompt: an empty composer with
            // no hint is the state in which a new user does not know a slash
            // means anything.
            // The placeholder is the one line that tells a new reader what to
            // do, so it has to be true of the state actually on the screen. It
            // used to say "say what this agent is for" to a resumed run that
            // was waiting on an answer to a question already above it.
            let hint = if !self.facts.chosen.vendor {
                "Enter picks the marked vendor - or paste a key, or /vendor <id>"
            } else if !self.facts.chosen.model {
                "choose a model to start - /model <id>, or /model list"
            } else if !self.facts.can_take_a_turn() {
                "set a key to start a turn - /vendor lists them, /help for the rest"
            } else if self.loop_gone {
                "the agent has stopped - ^D leaves"
            } else if self.state.is_terminal()
                && self.ending().is_some_and(|(_, _, why)| why.contains("run.max_turns"))
            {
                "out of turns - /continue grants more, /quit ends this agent"
            } else if self.state.is_terminal() {
                "this run is over - /quit ends this agent"
            } else if self.state == TaskState::Finished {
                "carry on, or /help"
            } else if self.state == TaskState::AwaitingInput {
                "answer, or /help"
            } else if self.chat.is_empty() {
                "say what this agent is for, or /help"
            } else {
                "say something, or /help"
            };
            line.push(Span::plain(clip(hint, room, self.glyphs)).with(Attrs::DIM));
        } else {
            // A command is coloured as it is typed, which is the cheapest
            // possible confirmation that artm will answer it rather than
            // sending it to a model.
            let is_command = !matches!(Command::parse(&shown), Parsed::Message(_));
            line.push(if is_command {
                Span::colour(shown, self.palette.accent)
            } else {
                Span::plain(shown)
            });
        }
        line
    }

    /// The status row: what this agent is made of, what it has changed, and the
    /// last thing artm had to say.
    ///
    /// **The tokens yield from the right**, which is the policy the
    /// multiplexer's sidebar arrived at and the reason it is repeated here: the
    /// leftmost token is the one a user is most likely to need, and a row that
    /// squeezed everything equally would make all of it unreadable at once
    /// rather than some of it readable.
    ///
    /// ## Why there are more of them than there were
    ///
    /// The row used to be the model, the sandbox, the branch and a dollar figure, all
    /// of them uniformly dim, with the only coloured things on it being bad
    /// news. The review in `SPEC.md` measures that against the peers' footers —
    /// which carry run state, branch, a diffstat, context remaining and tokens,
    /// always visible — and finds artm's answering fewer questions than it
    /// already knows the answers to. So the **diffstat** is here, from the
    /// sample the pane already holds, and so is **context remaining**, when a
    /// turn has reported usage.
    ///
    /// They are *tokens* rather than one dim sentence, which is what the colour
    /// is for: the branch in the accent, the counts in their own green and red,
    /// the separators in chrome. None of it carries anything — every token says
    /// in words what it is — and a reader with no colour at all reads the same
    /// row.
    fn status_line(&self) -> StyledLine {
        let width = usize::from(self.size.cols);
        let p = self.palette;
        let mut tokens: Vec<StyledLine> = Vec::new();

        // The mode, first, because it is the one on this row a person changes
        // with a key and needs to see change. `auto` is the quiet one; a mode
        // that will stop and ask is drawn so it is noticed.
        let mode = self.mode.get();
        tokens.push(StyledLine::new(vec![match mode {
            crate::mode::Mode::Auto => p.chrome_span(mode.name()),
            crate::mode::Mode::Ask => Span::colour(mode.name(), p.attention).with(Attrs::BOLD),
            crate::mode::Mode::Plan => Span::colour(mode.name(), p.accent).with(Attrs::BOLD),
        }]));

        // The model, always. A user who cannot see which model is answering
        // cannot audit the bill.
        // An unchosen vendor or model is said as such, in the colour of
        // something to act on, and never as the default's name: a row reading
        // `opus-5-5` on a machine where nobody picked Opus is a claim.
        let mut model = StyledLine::default();
        if !self.facts.chosen.vendor {
            model.push(Span::colour("no vendor", p.attention).with(Attrs::BOLD));
        } else if !self.facts.chosen.model {
            model.push(Span::colour("no model", p.attention).with(Attrs::BOLD));
        } else {
            model.push(Span::plain(self.facts.short_model()));
        }
        tokens.push(model);

        // The credential, but only when it is missing — a working key is not
        // news, and a row that always said so would spend a token on nothing.
        //
        // It names whose key: with one vendor ready in this shell and another
        // in use, a bare "no key" reads as being about the ready one.
        if self.facts.chosen.vendor && !self.facts.credential.is_ready() {
            let mut cred = StyledLine::default();
            let text = self
                .facts
                .vendor
                .as_ref()
                .map_or_else(|| "no key".to_owned(), |v| format!("no key for {}", v.id));
            cred.push(Span::colour(text, p.attention).with(Attrs::BOLD));
            tokens.push(cred);
        }

        let mut sandbox = StyledLine::default();
        sandbox.push(if self.facts.sandbox.is_off() {
            Span::colour(self.facts.sandbox.name.clone(), p.attention)
        } else {
            p.chrome_span(self.facts.sandbox.name.clone())
        });
        tokens.push(sandbox);

        // The branch takes the accent. It is where this agent is *writing*,
        // which is the fact on this row a person checks before they trust
        // anything else on it, and artm's own hue is what the review asks be
        // spent on the thing a reader goes looking for.
        if !self.facts.workspace.branch.is_empty() && !self.composer_boxed() {
            let mut branch = StyledLine::default();
            branch.push(Span::colour(self.facts.workspace.branch.clone(), p.accent));
            tokens.push(branch);
        }

        // What this agent has done to the tree, from the pane's own sample, so
        // the footer and the file list cannot disagree. Additions green and
        // deletions red *at the text level* — `+12` and `-3` already say which
        // is which, so the colour agrees and carries nothing.
        if let Some((added, removed)) = self.pane.diffstat()
            && (added > 0 || removed > 0)
        {
            let mut diff = StyledLine::default();
            diff.push(Span::colour(format!("+{added}"), p.success));
            diff.push(Span::plain(" "));
            diff.push(Span::colour(format!("-{removed}"), p.failure));
            tokens.push(diff);
        }

        if let Some(used) = self.tokens {
            let mut count = StyledLine::default();
            count.push(p.chrome_span(format!(
                "{} in {} out",
                compact(used.input),
                compact(used.output)
            )));
            tokens.push(count);
        }

        // Context *remaining*, and only once a turn has said what it used. The
        // figure turns attention-coloured as it runs out, which is the one
        // place on this row where a number becomes something to act on.
        if let Some(left) = self.context_left() {
            let mut ctx = StyledLine::default();
            let text = format!("{left}% ctx");
            ctx.push(if left <= 15 {
                Span::colour(text, p.attention).with(Attrs::BOLD)
            } else {
                p.chrome_span(text)
            });
            tokens.push(ctx);
        }

        if self.scroll > 0 {
            let mut scrolled = StyledLine::default();
            scrolled.push(Span::colour(format!("scrolled back {}", self.scroll), p.attention));
            tokens.push(scrolled);
        }

        // Yield from the right until it fits. The separator is counted with
        // the token it precedes, so dropping a token drops its separator too.
        let sep = self.glyphs.separator();
        let note = self.shown_note();
        let note_len = if note.is_empty() { 0 } else { note.chars().count() + 3 };
        while tokens.len() > 1 {
            let used: usize =
                tokens.iter().map(StyledLine::len).sum::<usize>() + sep.len() * (tokens.len() - 1);
            if used + note_len <= width {
                break;
            }
            tokens.pop();
        }

        let mut line = StyledLine::default();
        for (i, token) in tokens.iter().enumerate() {
            if i > 0 {
                line.push(p.chrome_span(sep));
            }
            for span in token.spans() {
                line.push(span.clone());
            }
        }
        if !note.is_empty() {
            let room = width.saturating_sub(line.len() + 3);
            if room > 3 {
                line.push(p.chrome_span(sep));
                // artm's last word is an aside, and an aside is the definition
                // of disposable text. It used to wear the accent, which made the
                // brand hue the loudest thing on a row it is not the subject of.
                line.push(Span::dim(clip(note, room, self.glyphs)));
            }
        }
        line
    }

    /// How much of the model's context window the last turn left, as a whole
    /// percentage.
    ///
    /// `None` when no turn has reported usage, which is the honest answer and
    /// not a hundred: a conversation nobody has sent yet has not *used* nothing
    /// so much as not been measured. Saturates at zero rather than going
    /// negative, because a prompt larger than the window artm believes in is a
    /// stale window and not a negative amount of room.
    fn context_left(&self) -> Option<u64> {
        let (used, window) = self.context?;
        let window = u64::from(window);
        if window == 0 {
            return None;
        }
        Some(100 - (used.min(window) * 100 / window))
    }

    /// The vendor list, which is what the interface shows before it has a key.
    ///
    /// Not a dialog and not a wizard. It is a *page*, drawn where the transcript
    /// goes, with the composer still live underneath — so a user can read it,
    /// type `/help`, run `/worktree`, or simply start typing a task and have it
    /// go away. ADR-0045's rule is that a missing credential prevents a turn and
    /// not an interface, and a modal would quietly break that.
    #[must_use]
    pub fn setup_lines(&self, width: u16) -> Vec<StyledLine> {
        let mut out = Vec::new();
        let p = self.palette;
        let w = usize::from(width);
        let heading = |what: &str, colour, rest: &str| {
            let mut line = StyledLine::new(vec![Span::colour(what, colour).with(Attrs::BOLD)]);
            if !rest.is_empty() {
                line.push(Span::plain("  "));
                for span in self.prose(rest) {
                    line.push(span);
                }
            }
            line
        };

        let chosen = self.facts.chosen;
        if !chosen.vendor {
            out.push(heading("no vendor chosen", p.attention, "artm does not assume one"));
        } else if !chosen.model {
            // The sentence `Facts::why_no_turn` says, so the two surfaces
            // cannot describe two different commands.
            out.push(heading(
                "no model chosen",
                p.attention,
                "`/model` picks from what the vendor serves, or `/model <id>` names one",
            ));
        } else if let Credential::Missing { source, why } = &self.facts.credential {
            // A hyphen rather than an em dash: this is prose artm composes and
            // an em dash is one more glyph a Linux VT cannot draw.
            out.push(heading("no credential", p.attention, &format!("{source} - {why}")));
        } else {
            out.push(heading("vendors", p.accent, "artm can send a turn to any of these"));
        }
        // One line of how, where there were five sentences of it: the list
        // answers the arrows now, so the keys are most of what needs saying.
        let sep = self.glyphs.separator();
        let arrows = if self.glyphs.unicode() { "\u{2191}\u{2193}" } else { "Up/Down" };
        let how = if !chosen.vendor {
            format!("{arrows} choose{sep}Enter picks it{sep}then a key, unless it is ready")
        } else if chosen.model && matches!(self.facts.credential, Credential::Missing { .. }) {
            format!(
                "paste the key below{sep}`/key save` keeps it{sep}{arrows} Enter switches vendor"
            )
        } else {
            format!("{arrows} choose{sep}Enter switches vendor")
        };
        out.push(StyledLine::new(self.prose(&clip(&how, w, self.glyphs))));
        out.push(StyledLine::default());

        // The ones whose key is already in this environment come first and are
        // marked. Somebody with OPENAI_API_KEY already exported should be told
        // that, not asked to go and find a key they have.
        let ready = self.catalogue.ready().len();
        let marked = self.setup_choice();
        let shown = self.composer.is_empty() && self.secret.is_none();
        for (i, v) in self.vendor_order().into_iter().enumerate() {
            if i == 0 && ready > 0 {
                out.push(StyledLine::new(vec![
                    Span::colour("ready in this shell", p.success).with(Attrs::BOLD),
                ]));
            }
            if i == ready && ready > 0 {
                out.push(StyledLine::default());
                out.push(StyledLine::new(vec![Span::plain("the rest").with(Attrs::DIM)]));
            }
            out.push(self.vendor_line(v, width, i < ready, shown && i == marked));
        }
        out.push(StyledLine::default());
        let mut tail = vec![
            Span::plain(clip("any other OpenAI-shaped endpoint works too: set ", w, self.glyphs))
                .with(Attrs::DIM),
        ];
        tail.extend(self.prose("`provider.base_url`"));
        out.push(StyledLine::new(tail));
        out
    }

    /// A sentence with `inline code` in it, as spans: the code in the accent
    /// colour and the backticks gone, the rest dim.
    ///
    /// The setup page used to print the backticks, which is markdown shown to
    /// somebody who is not reading markdown.
    fn prose(&self, text: &str) -> Vec<Span> {
        text.split('`')
            .enumerate()
            .filter(|(_, part)| !part.is_empty())
            .map(|(i, part)| {
                if i % 2 == 1 {
                    Span::colour(part, self.palette.accent)
                } else {
                    Span::plain(part).with(Attrs::DIM)
                }
            })
            .collect()
    }

    /// One vendor: the mark, the id, the variable, then the name and note.
    ///
    /// The id leads because it is what `/vendor` takes. The label used to lead,
    /// and "Kimi Coding" is not something `/vendor` answers to -- `kimi-coding`
    /// is, and nothing on the page said so.
    fn vendor_line(
        &self,
        v: &artm_provider::Vendor,
        width: u16,
        ready: bool,
        marked: bool,
    ) -> StyledLine {
        let p = self.palette;
        let mut line = StyledLine::default();
        // The mark is a glyph before it is a colour, which is the rule.
        let (ready_mark, local_mark, waiting_mark) = self.glyphs.vendor_marks();
        let (glyph, colour) = if ready {
            (ready_mark, p.success)
        } else if !v.needs_key {
            (local_mark, p.accent)
        } else {
            (waiting_mark, artm_grid::Color::DEFAULT)
        };
        // The menu's mark where the list's mark is, in the margin the row
        // already leaves, so marking a row moves nothing on it.
        line.push(if marked {
            Span::colour(self.glyphs.select(), p.accent).with(Attrs::BOLD)
        } else {
            Span::plain("  ")
        });
        line.push(Span::colour(format!("{glyph} "), colour));
        // Padded *and* clipped. Padding alone is not a column: three of these
        // labels are longer than the field, and one of them is long enough to
        // push the variable off the right-hand edge — which is what the first
        // rendering of this list did.
        const ID: usize = 14;
        const VARIABLE: usize = 22;
        let id = pad(&clip(&v.id, ID - 1, self.glyphs), ID);
        line.push(if marked {
            Span::colour(id, p.accent).with(Attrs::BOLD)
        } else {
            Span::plain(id).with(Attrs::BOLD)
        });

        let variable = match v.env_vars.first() {
            Some(var) => var.as_str(),
            None if v.needs_key => "a saved key",
            None => "no key needed",
        };
        line.push(if colour.is_default() {
            Span::plain(pad(&clip(variable, VARIABLE, self.glyphs), VARIABLE))
        } else {
            Span::colour(pad(&clip(variable, VARIABLE, self.glyphs), VARIABLE), p.accent)
        });

        let room = usize::from(width).saturating_sub(line.len() + 2);
        if room > 8 {
            let about = if v.note.is_empty() {
                v.label.clone()
            } else {
                format!("{} - {}", v.label, v.note)
            };
            line.push(Span::plain(clip(&about, room, self.glyphs)).with(Attrs::DIM));
        }
        line
    }

    /// What one row of the composed screen reads as, for a test that asserts on
    /// the screen a user would see rather than on an op list.
    #[must_use]
    pub fn row_text(&self, row: u16) -> String {
        let screen = self.compositor.front_buffer();
        (0..screen.size().cols)
            .map(|col| screen.get(col, row).and_then(|c| c.text.as_char()).unwrap_or(' '))
            .collect::<String>()
            .trim_end()
            .to_owned()
    }

    /// The frame this interface last composed.
    ///
    /// The cells, with their styling, rather than [`Self::row_text`]'s glyphs.
    /// Exposed for `artm-paint`, which renders a composed screen to a picture so
    /// that somebody changing this interface can look at it: `AGENT.md` rule 5
    /// forbids running a program that claims a tty from a session that matters,
    /// so the people most likely to be editing this file are the ones who
    /// cannot run it.
    #[must_use]
    pub const fn screen(&self) -> &artm_term::compositor::Screen {
        self.compositor.front_buffer()
    }

    /// The status row as text, for a test.
    #[must_use]
    pub fn status(&self) -> String {
        self.status_line().text()
    }

    /// How far a page key moves: a screenful of transcript, less a line of
    /// overlap so the eye has something to join the two views by.
    fn page(&self) -> usize {
        usize::from(self.size.rows).saturating_sub(3).max(1)
    }
}

/// A question's rows, fitted to `cap`.
///
/// What survives, in order: **the keys**, because a question with no way to
/// answer it is a hang; **the first row of what is asked about** -- the command
/// or the URL -- because a question whose subject was cut is a yes to something
/// unseen; then the heading, then the rest of the subject, then the
/// explanation. At one row the subject and the keys share it.
fn fit_question(
    head: StyledLine,
    subject: Vec<StyledLine>,
    extra: Vec<StyledLine>,
    keys: StyledLine,
    cap: usize,
) -> Vec<StyledLine> {
    if 2 + subject.len() + extra.len() <= cap {
        let mut out = vec![head];
        out.extend(subject);
        out.extend(extra);
        out.push(keys);
        return out;
    }
    match cap {
        0 => Vec::new(),
        1 => {
            let mut line = StyledLine::default();
            for span in subject.first().unwrap_or(&head).spans() {
                line.push(span.clone());
            }
            for span in keys.spans() {
                line.push(span.clone());
            }
            vec![line]
        }
        _ => {
            let mut budget = cap - 1;
            let mut subject = subject.into_iter();
            let first = subject.next();
            budget = budget.saturating_sub(usize::from(first.is_some()));
            let with_head = budget > 0;
            budget = budget.saturating_sub(usize::from(with_head));
            let mut out = Vec::with_capacity(cap);
            if with_head {
                out.push(head);
            }
            out.extend(first);
            let rest: Vec<StyledLine> = subject.take(budget).collect();
            budget -= rest.len();
            out.extend(rest);
            out.extend(extra.into_iter().take(budget));
            out.push(keys);
            out
        }
    }
}

/// Put a pane row to the right of a transcript row.
///
/// The transcript row is padded out to `at` rather than the pane row being
/// placed at a column, because a `StyledLine` is a sequence of spans and not a
/// grid: the padding *is* the positioning, and a row that was already wider
/// than `at` would otherwise have its text run under the divider. It cannot
/// be, because everything on the left was wrapped to `at` -- and if that ever
/// stops being true, this clips rather than overflowing the terminal.
fn beside(line: StyledLine, at: u16, right: &StyledLine) -> StyledLine {
    let at = usize::from(at);
    let mut out = StyledLine::default().banded(line.is_banded());
    for span in line.spans() {
        out.push(span.clone());
    }
    if out.len() > at {
        return out;
    }
    out.push(Span::plain(" ".repeat(at - out.len())));
    for span in right.spans() {
        out.push(span.clone());
    }
    out
}

/// A full-width horizontal rule: an **edge**, in the chrome colour.
///
/// Not dim. A rule is pure structure — it is the only thing on its row and it
/// separates two regions of the screen — and structure is the job the chrome
/// colour exists for. Drawn with `DIM` it shared an attribute with command
/// output, menu summaries, placeholders and filler, which is how four regions
/// of a screen come to bleed into one another.
fn rule(width: u16, glyphs: Glyphs, palette: Palette) -> StyledLine {
    StyledLine::new(vec![palette.chrome_span(glyphs.rule().repeat(usize::from(width)))])
}

/// Below this many rows the composer's box holds one row of text, not two:
/// the second is the transcript's, and on a short terminal the transcript is
/// where an answer to `/help` has to fit.
const ROWS_FOR_TALL_COMPOSER: u16 = 36;

/// Which wrapped rows of the composer are shown, as (first shown, cursor's),
/// for a cursor at `cursor` in text wrapped every `room` characters into a box
/// `rows` tall. The window follows the cursor and otherwise stays at the top.
const fn composer_window(cursor: usize, room: usize, rows: usize) -> (usize, usize) {
    let at = cursor / if room == 0 { 1 } else { room };
    (at.saturating_sub(rows.saturating_sub(1)), at)
}

/// A directory for the composer's box: under `$HOME` it is spelled `~/...`,
/// and a path longer than `width` keeps its end, which is the part that tells
/// two checkouts apart.
fn short_path(path: &std::path::Path, width: usize, glyphs: Glyphs) -> String {
    let shown = path.display().to_string();
    let shown = match std::env::var("HOME") {
        Ok(home) if !home.is_empty() && home != "/" => match shown.strip_prefix(&home) {
            Some("") => "~".to_owned(),
            Some(rest) if rest.starts_with('/') => format!("~{rest}"),
            _ => shown,
        },
        _ => shown,
    };
    let len = shown.chars().count();
    if len <= width {
        return shown;
    }
    let mark = glyphs.ellipsis();
    let keep = width.saturating_sub(mark.chars().count());
    let tail: String = shown.chars().skip(len - keep).collect();
    format!("{mark}{tail}")
}

/// Pad to a column count. Never truncates: clipping is [`clip`]'s job, and a
/// function that did both would silently do the wrong one.
fn pad(text: &str, width: usize) -> String {
    let len = text.chars().count();
    let mut out = text.to_owned();
    for _ in len..width {
        out.push(' ');
    }
    out
}

/// Wrap a paragraph to `width`, breaking on spaces.
///
/// The transcript has its own wrapper in [`crate::chat`] because it also has to
/// handle indents, elision and an unbreakable word; this one is for artm's own
/// prose, which has none of those and is known not to contain a word longer
/// than a line.
fn wrap(text: &str, width: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut line = String::new();
    for word in text.split_whitespace() {
        let wlen = word.chars().count();
        let len = line.chars().count();
        if len > 0 && len + 1 + wlen > width {
            out.push(std::mem::take(&mut line));
        }
        if !line.is_empty() {
            line.push(' ');
        }
        line.push_str(word);
    }
    if !line.is_empty() {
        out.push(line);
    }
    out
}

/// `2m14s`, `41s`, `1h02m`.
/// Whether a line typed on the setup page is a key rather than words.
///
/// One unbroken run of 20 or more key characters with letters and digits in
/// it, not starting with `/`: every vendor key artm knows has that shape, and
/// nothing a person types to an agent on a page with no agent yet does.
fn looks_like_key(text: &str) -> bool {
    let text = text.trim();
    text.len() >= 20
        && !text.starts_with('/')
        && text.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        && text.chars().any(|c| c.is_ascii_digit())
        && text.chars().any(|c| c.is_ascii_alphabetic())
}

/// The vendor a key's prefix names, where it names exactly one. A bare
/// `sk-` is several vendors' and names none.
fn key_vendor(key: &str) -> Option<&'static str> {
    [
        ("sk-ant-", "anthropic"),
        ("sk-or-", "openrouter"),
        ("gsk_", "groq"),
        ("xai-", "xai"),
        ("AIza", "google"),
    ]
    .into_iter()
    .find(|(prefix, _)| key.starts_with(prefix))
    .map(|(_, id)| id)
}

/// How artm's own stop note begins, so the end card can find it.
const STOPPED_NOTE: &str = "artm stopped: ";

/// What a new agent with no task says on its status row. See
/// [`Ui::invite_task`].
const TASK_INVITATION: &str = "type what this agent is for";

fn duration(d: std::time::Duration) -> String {
    let secs = d.as_secs();
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m{:02}s", secs / 60, secs % 60)
    } else {
        format!("{}h{:02}m", secs / 3600, (secs % 3600) / 60)
    }
}

/// Clip to a column count without splitting a character.
///
/// The marker takes its own width out of the budget rather than assuming one
/// column, because the ASCII stand-in for an ellipsis is three characters and a
/// version of this that assumed one overflowed every row it clipped on a
/// terminal with no Unicode.
/// A count with thousands separated, the way `/tokens` writes it: `48,210`.
fn grouped(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// A count short enough for the status row: `950`, `48k`, `1.2M`.
fn compact(n: u64) -> String {
    match n {
        0..1_000 => n.to_string(),
        1_000..10_000 => format!("{:.1}k", n as f64 / 1e3),
        10_000..1_000_000 => format!("{}k", n / 1_000),
        _ => format!("{:.1}M", n as f64 / 1e6),
    }
}

fn clip(text: &str, width: usize, glyphs: Glyphs) -> String {
    if text.chars().count() <= width {
        return text.to_owned();
    }
    let marker = glyphs.ellipsis();
    let marker_width = marker.chars().count();
    if width <= marker_width {
        // No room to say "there is more" and show any of it. Showing the
        // marker alone is the more honest of the two, because a prefix with
        // nothing to mark it reads as the whole value.
        return marker.chars().take(width).collect();
    }
    let mut out: String = text.chars().take(width - marker_width).collect();
    out.push_str(marker);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::driver::Tokens;
    use crate::theme::Glyphs;
    use artm_term::NullBackend;

    const SIZE: Size = Size { cols: 100, rows: 30 };

    fn caps() -> TermCaps {
        TermCaps { unicode: true, ..TermCaps::minimal() }
    }

    fn ready_facts() -> Facts {
        Facts {
            credential: Credential::Ready {
                source: "environment variable $ANTHROPIC_API_KEY".into(),
            },
            sandbox: crate::facts::Sandbox { name: "bubblewrap".into() },
            workspace: crate::facts::Workspace {
                path: "/tmp/wt".into(),
                branch: "artm/fix".into(),
                is_worktree: true,
                repo: None,
            },
            ..Facts::default()
        }
    }

    fn ui() -> Ui {
        let mut ui = Ui::with_facts(SIZE, caps(), ready_facts());
        ui.set_clock(racing());
        ui
    }

    /// A clock a second further on at every reading, so no key a test presses
    /// lands inside [`ANSWER_GUARD`] unless the test means it to -- for which
    /// see [`held`].
    fn racing() -> Clock {
        let start = std::time::Instant::now();
        let ticks = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        Clock::new(move || {
            let n = ticks.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            start + std::time::Duration::from_secs(n)
        })
    }

    /// A clock that reads whatever the returned handle was last set to.
    fn held() -> (Clock, std::sync::Arc<std::sync::Mutex<std::time::Instant>>) {
        let now = std::sync::Arc::new(std::sync::Mutex::new(std::time::Instant::now()));
        let read = now.clone();
        (Clock::new(move || *read.lock().expect("the clock")), now)
    }

    fn typed(ui: &mut Ui, text: &str) {
        for c in text.chars() {
            assert_eq!(ui.key(Key::plain(KeyCode::Char(c))), Action::Handled);
        }
    }

    fn texts(ui: &Ui) -> Vec<String> {
        ui.rows().iter().map(StyledLine::text).collect()
    }

    /// Every row above the composer's box and the status row: the header, the
    /// transcript and the menu. For a test about what the *transcript* shows,
    /// which the box's corners and its working directory would otherwise answer.
    fn above_composer(ui: &Ui) -> String {
        let rows = texts(ui);
        let end = rows.len().saturating_sub(ui.bottom_rows());
        rows[..end].join("\n")
    }

    /// The composer's row as text, without the box's edge in front of it.
    fn composer_text(ui: &Ui) -> String {
        let row = texts(ui)[usize::from(ui.composer_row())].clone();
        let b = Glyphs::default().box_parts();
        row.strip_prefix(b.vertical).map_or(row.clone(), |r| r.trim_start().to_owned())
    }

    /// A run that artm stopped is over, and the header says so: it used to
    /// go on reading `working` under a note that said it had stopped.
    #[test]
    fn a_failure_takes_the_header_out_of_working() {
        let mut ui = Ui::new(SIZE, caps());
        ui.apply(Update::State(TaskState::Working));
        ui.set_elapsed(Some(std::time::Duration::from_secs(3)));
        ui.apply(Update::Failed("refused: the shell is not at a prompt".into()));
        assert_eq!(ui.state, TaskState::Failed);
        assert_eq!(ui.elapsed, None, "no clock beside a run that is not running");
    }

    /// A sandbox the user turned off is not described as confining anything.
    #[test]
    fn the_sandbox_turned_off_is_not_called_confined() {
        let mut facts = ready_facts();
        facts.sandbox = crate::facts::Sandbox { name: "none".into() };
        let mut off = Ui::with_facts(SIZE, caps(), facts);
        off.key_for("/sandbox");
        let said = last_note(&off);
        assert!(!said.contains("are confined"), "{said}");
        assert!(said.contains("--no-sandbox"), "{said}");

        let mut on = ui();
        on.key_for("/sandbox");
        assert!(last_note(&on).contains("confined"), "{}", last_note(&on));
    }

    /// A vendor entry the user added is asked about before its key is sent:
    /// the URL is drawn, the question is modal, and a stray letter does not
    /// answer it.
    #[test]
    fn an_endpoint_question_shows_the_url_and_takes_only_an_answer() {
        let mut ui = ui();
        typed(&mut ui, "half a message");
        let vendor = artm_provider::Vendor::config(
            "mine",
            "http://203.0.113.9/v1",
            artm_provider::Wire::OpenAi,
        )
        .with_env(["MY_KEY".to_owned()]);
        ui.ask_endpoint(vendor.clone());
        let drawn = texts(&ui).join("\n");
        assert!(drawn.contains("send $MY_KEY to this endpoint?"), "{drawn}");
        assert!(drawn.contains("http://203.0.113.9/v1"), "the URL is the point: {drawn}");
        assert_eq!(ui.key(Key::plain(KeyCode::Char('x'))), Action::Ignored);
        assert_eq!(
            ui.key(Key::plain(KeyCode::Char('a'))),
            Action::Ignored,
            "no 'and stop asking' here"
        );
        assert_eq!(
            ui.key(Key::plain(KeyCode::Char('n'))),
            Action::ConfirmEndpoint { vendor: vendor.clone(), yes: false }
        );
        assert!(ui.endpoint_question().is_none(), "answered once");
        assert_eq!(ui.composer.text(), "half a message", "the composer was not typed into");

        ui.ask_endpoint(vendor.clone());
        assert_eq!(
            ui.key(Key::plain(KeyCode::Char('y'))),
            Action::ConfirmEndpoint { vendor, yes: true }
        );
    }

    /// The last thing artm said in the transcript.
    fn last_note(ui: &Ui) -> String {
        match ui.chat().last() {
            Some(Entry::Note { text }) => text.clone(),
            other => panic!("the last entry is not a note: {other:#?}"),
        }
    }

    fn at(row: u16, col: u16, pressed: bool, motion: bool) -> artm_term::MouseEvent {
        artm_term::MouseEvent {
            button: 0,
            col,
            row,
            pressed,
            motion,
            wheel: None,
            mods: Mods::empty(),
        }
    }

    /// A press at the start of a row, where a drag across whole lines starts.
    fn press(row: u16) -> artm_term::MouseEvent {
        at(row, 0, true, false)
    }

    /// A drag to the far end of a row.
    fn drag(row: u16) -> artm_term::MouseEvent {
        at(row, 50, true, true)
    }

    fn release(row: u16) -> artm_term::MouseEvent {
        at(row, 50, false, false)
    }

    /// `n` quick clicks on one cell, the last one's release included.
    fn clicks(ui: &mut Ui, row: u16, col: u16, n: u8) -> Action {
        let t = std::time::Instant::now();
        let mut last = Action::Ignored;
        for i in 0..n {
            let when = t + std::time::Duration::from_millis(u64::from(i) * 100);
            ui.mouse_at(at(row, col, true, false), when);
            last = ui.mouse_at(at(row, col, false, false), when);
        }
        last
    }

    /// Where the transcript's first row is on screen, for a test that wants to
    /// click on a particular entry rather than on a particular row.
    fn first_transcript_row(ui: &Ui) -> u16 {
        let placed = ui.layout();
        placed.top + placed.rows - 1
    }

    /// A click is not a selection: it copies nothing and leaves no mark,
    /// which is what lets a drag start anywhere on a line.
    #[test]
    fn a_single_click_on_a_line_copies_nothing() {
        let mut ui = ui();
        ui.push(Entry::You { text: "fix the build".to_owned() });
        let row = first_transcript_row(&ui);
        assert_eq!(clicks(&mut ui, row, 4, 1), Action::Handled);
        assert!(ui.marked().is_none());
    }

    /// Part of a line, by dragging across it.
    #[test]
    fn a_drag_across_part_of_a_line_copies_only_that_part() {
        let mut ui = ui();
        ui.push(Entry::You { text: "fix the build".to_owned() });
        let row = first_transcript_row(&ui);
        // "» fix the build": columns 6..=8 are "the".
        ui.mouse(at(row, 6, true, false));
        ui.mouse(at(row, 8, true, true));
        assert_eq!(ui.mouse(at(row, 8, false, false)), Action::Copy("the".to_owned()));
    }

    /// Two quick clicks take a word, three take the line.
    #[test]
    fn a_double_click_copies_a_word_and_a_triple_click_the_line() {
        let mut ui = ui();
        ui.push(Entry::You { text: "fix the build".to_owned() });
        let row = first_transcript_row(&ui);
        assert_eq!(clicks(&mut ui, row, 11, 2), Action::Copy("build".to_owned()));
        assert_eq!(clicks(&mut ui, row, 11, 3), Action::Copy("fix the build".to_owned()));
        // Slow clicks are two single clicks, not a double one.
        let t = std::time::Instant::now();
        ui.mouse_at(at(row, 11, true, false), t);
        ui.mouse_at(at(row, 11, false, false), t);
        let later = t + std::time::Duration::from_secs(2);
        ui.mouse_at(at(row, 11, true, false), later);
        assert_eq!(ui.mouse_at(at(row, 11, false, false), later), Action::Handled);
    }

    /// **The bug, at the layer it was reported from.** The transcript is drawn
    /// beside a pane of standing facts and padded to the terminal's width, and
    /// what comes back must be neither the padding nor the pane.
    #[test]
    fn what_is_copied_carries_none_of_the_padding_the_row_was_drawn_with() {
        let mut ui = ui();
        ui.apply(Update::Running(Some("cargo test -p artm-agent".to_owned())));
        ui.push(Entry::Said { text: "looking at the failure".to_owned() });
        // Drawn, because the row this test reads back is the row the terminal
        // was given — which is the one with the padding in it.
        ui.draw(&mut NullBackend::new(SIZE)).expect("a frame");
        let row = first_transcript_row(&ui);
        let Action::Copy(text) = clicks(&mut ui, row, 4, 3) else { panic!("nothing was copied") };
        assert_eq!(text, "looking at the failure");
        // The row as the *screen* holds it is the thing that must not be
        // copied, and this is what it looks like: the prose, then padding, then
        // the pane's divider and whatever it says.
        let drawn = ui.row_text(row);
        assert!(drawn.len() > text.len(), "the drawn row is padded: {drawn:?}");
        assert!(
            drawn.contains("cargo test"),
            "the pane really is on this row, so the copy avoided it: {drawn:?}"
        );
    }

    /// A drag marks every row it crosses, and the text comes back in reading
    /// order whichever way the pointer went.
    #[test]
    fn a_drag_upwards_copies_the_same_lines_as_a_drag_downwards() {
        let mut down = ui();
        down.push(Entry::You { text: "one".to_owned() });
        down.push(Entry::Said { text: "two".to_owned() });
        let last = first_transcript_row(&down);
        let first = last - 2;
        down.mouse(press(first));
        down.mouse(drag(last));
        let Action::Copy(forwards) = down.mouse(release(last)) else { panic!("no copy") };

        let mut up = ui();
        up.push(Entry::You { text: "one".to_owned() });
        up.push(Entry::Said { text: "two".to_owned() });
        // The mirror image: from the end of the last row to the start of the
        // first.
        up.mouse(at(last, 50, true, false));
        up.mouse(at(first, 0, true, true));
        let Action::Copy(backwards) = up.mouse(at(first, 0, false, false)) else {
            panic!("no copy")
        };

        assert_eq!(forwards, backwards);
        assert_eq!(forwards, "one\n\ntwo", "the gap between two entries is kept");
    }

    /// A click on the blank space below a short transcript is not a copy. A
    /// terminal that honoured one would erase what the user copied a minute
    /// ago, for a click they made to put the pointer somewhere.
    #[test]
    fn a_click_on_nothing_copies_nothing_and_leaves_no_highlight() {
        let mut ui = ui();
        ui.push(Entry::You { text: "one".to_owned() });
        let blank = ui.layout().top;
        assert_eq!(ui.mouse(press(blank)), Action::Handled);
        assert_eq!(ui.mouse(release(blank)), Action::Handled, "handled, and not a copy");
        assert!(ui.marked().is_none(), "nothing stays marked over nothing");
    }

    /// The composer, the header and the status row are artm's own furniture,
    /// and a press on one marks nothing rather than marking the nearest line.
    #[test]
    fn a_press_outside_the_transcript_marks_nothing() {
        let mut ui = ui();
        ui.push(Entry::You { text: "one".to_owned() });
        for row in [0, SIZE.rows - 2, SIZE.rows - 1] {
            ui.mouse(press(row));
            assert!(ui.marked().is_none(), "row {row} is not the transcript");
        }
    }

    /// The wheel scrolls the transcript, three lines a notch, and drops the
    /// mark rather than letting it slide onto other text. It stops at the top
    /// instead of banking notches nobody can see.
    #[test]
    fn the_wheel_scrolls_the_transcript_and_stops_at_its_ends() {
        let mut ui = ui();
        for n in 0..40 {
            ui.push(Entry::Said { text: format!("line {n}") });
        }
        let row = first_transcript_row(&ui);
        clicks(&mut ui, row, 4, 2);
        assert!(ui.marked().is_some());
        let wheel = |w| artm_term::MouseEvent { wheel: Some(w), ..at(row, 4, true, false) };
        assert_eq!(ui.mouse(wheel(artm_term::Wheel::Up)), Action::Handled);
        assert_eq!(ui.scroll, 3);
        assert!(ui.marked().is_none(), "the mark went with the rows under it");
        for _ in 0..1000 {
            ui.mouse(wheel(artm_term::Wheel::Up));
        }
        let top = ui.scroll;
        assert!(texts(&ui).iter().any(|r| r.contains("line 0")), "{:#?}", texts(&ui));
        ui.mouse(wheel(artm_term::Wheel::Down));
        assert_eq!(ui.scroll, top - 3, "one notch down moves at once, however far up it went");
        for _ in 0..1000 {
            ui.mouse(wheel(artm_term::Wheel::Down));
        }
        assert_eq!(ui.scroll, 0);
    }

    /// What was marked was marked over the rows as they were. Anything that
    /// moves them drops it, rather than letting it slide onto text nobody
    /// pointed at.
    #[test]
    fn an_arriving_entry_or_a_resize_drops_what_was_marked() {
        let mut ui = ui();
        ui.push(Entry::You { text: "one".to_owned() });
        let row = first_transcript_row(&ui);

        ui.mouse(press(row));
        ui.push(Entry::Said { text: "two".to_owned() });
        assert!(ui.marked().is_none(), "the transcript moved under it");

        ui.mouse(press(first_transcript_row(&ui)));
        assert!(ui.marked().is_some());
        ui.resize(Size { cols: 120, rows: 40 });
        assert!(ui.marked().is_none(), "the transcript was re-wrapped under it");
    }

    /// **`/clear` leaves nothing of the old conversation on the screen**, the
    /// answers to commands included. That was the bug: the conversation was put
    /// aside and `/tokens`, `/worktree` and the rest went on sitting under a note
    /// that said a new one had started.
    #[test]
    fn clearing_folds_every_answer_away_with_the_conversation_it_belonged_to() {
        let mut ui = ui();
        ui.push(Entry::You { text: "fix the build".to_owned() });
        assert_eq!(ui.key_for("/worktree"), Action::Handled);
        let answered = last_note(&ui);
        assert!(answered.contains("/tmp/wt"), "the answer landed: {answered:?}");
        assert!(texts(&ui).iter().any(|r| r.contains("/tmp/wt")), "and is on the screen");

        // What the loop sends when it has put the conversation aside.
        ui.apply(Update::Cleared);
        assert!(ui.chat().is_empty(), "everything drawn of it went");
        // The path itself stays, on the run card's worktree row; the answer
        // that named it goes.
        assert!(
            !above_composer(&ui).contains(&answered),
            "the answer went with it: {:#?}",
            texts(&ui)
        );
        assert!(
            !texts(&ui).iter().any(|r| r.contains("fix the build")),
            "and so did what was said"
        );

        // Not even by scrolling: a clear that is one wheel-spin from undone
        // read as no clear at all.
        ui.key(Key::plain(KeyCode::PageUp));
        assert!(!texts(&ui).iter().any(|r| r.contains("fix the build")), "{:#?}", texts(&ui));

        // The next thing typed is the new conversation's objective, and the
        // header names it.
        ui.apply(Update::Entry(Entry::You { text: "write the docs".to_owned() }));
        assert!(texts(&ui)[0].contains("write the docs"), "{:#?}", texts(&ui));
    }

    /// `/model list` asks rather than answers, because nothing in the interface
    /// can know what a vendor serves without asking it.
    #[test]
    fn model_list_asks_the_vendors_and_names_the_one_it_was_given() {
        let mut all = ui();
        assert_eq!(all.key_for("/model list"), Action::ListModels { vendor: None });
        assert!(last_note(&all).contains("every vendor"), "{}", last_note(&all));

        let mut one = ui();
        assert_eq!(
            one.key_for("/model list groq"),
            Action::ListModels { vendor: Some("groq".to_owned()) }
        );

        // A vendor that is not in the catalogue is answered on the spot, rather
        // than after ten seconds of network.
        let mut nope = ui();
        assert_eq!(nope.key_for("/model list nope"), Action::Handled);
        assert!(last_note(&nope).contains("no vendor"), "{}", last_note(&nope));

        // And an id is still an id: `list` is checked first because it is also
        // a legal model id somewhere, and the one a user who typed it meant is
        // the command.
        let mut id = ui();
        assert!(matches!(id.key_for("/model gpt-5"), Action::SetModel(_)));
    }

    /// A vendor the user declared is a vendor this interface can be pointed at,
    /// listed beside artm's own and switched to by the same command. The point
    /// of the whole catalogue change.
    #[test]
    fn a_configured_vendor_is_listed_and_can_be_switched_to_like_any_other() {
        let lumo = artm_provider::Vendor::config(
            "lumo",
            "https://api.lumo.example/v1",
            artm_provider::Wire::OpenAi,
        )
        .with_env(["LUMO_API_KEY".to_owned()]);
        let catalogue = artm_provider::Catalogue::with_config([lumo]).expect("a good entry");
        let mut ui = Ui::with_catalogue(SIZE, caps(), ready_facts(), catalogue);

        match ui.key_for("/vendor lumo") {
            Action::SetVendor { vendor } => {
                assert_eq!(vendor.id, "lumo");
                assert_eq!(vendor.base_url, "https://api.lumo.example/v1");
            }
            other => panic!("a declared vendor must be switchable: {other:?}"),
        }

        // And it is in the picker `/vendor` opens, with the variable its key
        // comes from, because that is the question a vendor without one raises.
        assert_eq!(ui.key_for("/vendor"), Action::Handled);
        let drawn = texts(&ui).join("\n");
        assert!(drawn.contains("lumo"), "the entry is not in the picker: {drawn}");
        assert!(drawn.contains("LUMO_API_KEY"), "nor the variable it reads: {drawn}");
    }

    /// An unknown vendor names the alternatives, and the alternatives are the
    /// ones *this* agent has rather than the ones artm shipped.
    #[test]
    fn an_unknown_vendor_names_the_catalogue_this_agent_actually_has() {
        let mine = artm_provider::Vendor::config(
            "work-gw",
            "http://10.0.0.4:8080",
            artm_provider::Wire::OpenAi,
        );
        let catalogue = artm_provider::Catalogue::with_config([mine]).expect("a good entry");
        let mut ui = Ui::with_catalogue(SIZE, caps(), ready_facts(), catalogue);
        assert_eq!(ui.key_for("/vendor nope"), Action::Handled);
        let note = last_note(&ui);
        assert!(note.contains("work-gw"), "the user's own entry is an alternative: {note}");
        assert!(note.contains("provider.vendors"), "and the way to add another: {note}");
    }

    /// The gesture the whole program is for.
    #[test]
    fn typing_a_line_and_pressing_enter_sends_it() {
        let mut ui = ui();
        typed(&mut ui, "fix the build");
        assert_eq!(
            ui.key(Key::plain(KeyCode::Enter)),
            Action::Send(Control::Answer("fix the build".to_owned()))
        );
        assert!(ui.composer().is_empty(), "and the line is cleared");
    }

    #[test]
    fn enter_on_an_empty_line_sends_nothing() {
        let mut ui = ui();
        assert_eq!(ui.key(Key::plain(KeyCode::Enter)), Action::Ignored);
    }

    #[test]
    fn the_control_keys_are_a_shells_and_not_an_editors() {
        let mut ui = ui();
        assert_eq!(ui.key(Key::ctrl('c')), Action::Send(Control::Interrupt));
        assert_eq!(ui.key(Key::ctrl('d')), Action::Quit);
        typed(&mut ui, "wait");
        assert_eq!(ui.key(Key::ctrl('d')), Action::Ignored, "not with a line half typed");
        assert_eq!(ui.key(Key::ctrl('u')), Action::Handled);
        assert!(ui.composer().is_empty());
    }

    // ---- ADR-0045: it opens before it can fail ----

    /// The whole point. No credential, and there is still an interface.
    #[test]
    fn with_no_credential_the_interface_opens_and_says_what_is_missing() {
        let mut ui = Ui::new(SIZE, caps());
        let mut backend = NullBackend::new(SIZE);
        ui.draw(&mut backend).expect("a frame must be drawn without a credential");

        assert!(ui.in_setup(), "the vendor list is what is useful here");
        let screen = texts(&ui);
        let all = screen.join("\n");
        assert!(all.contains("no credential"), "{all}");
        assert!(all.contains("ANTHROPIC_API_KEY"), "it must name the variable: {all}");
        assert!(all.contains("OPENAI_API_KEY"), "and list the alternatives: {all}");
        assert!(ui.status().contains("no key"), "{}", ui.status());
    }

    /// A machine with nothing configured is not an Anthropic machine with a
    /// key missing. The page, the status row and the composer say nothing is
    /// chosen, and choosing a vendor then a model is what opens the turn.
    #[test]
    fn nothing_chosen_names_no_vendor_and_no_model_until_both_are_picked() {
        let facts = Facts {
            credential: Credential::Ready { source: "x".to_owned() },
            chosen: crate::facts::Chosen::NEITHER,
            ..ready_facts()
        };
        let mut ui = Ui::with_facts(SIZE, caps(), facts);
        assert!(ui.in_setup(), "the vendor list is what to show");
        let page = above_composer(&ui);
        assert!(page.contains("no vendor chosen"), "{page}");
        assert!(!page.contains("no credential"), "{page}");
        assert!(ui.status().contains("no vendor"), "{}", ui.status());
        assert!(!ui.status().contains("opus"), "the default is not named: {}", ui.status());
        assert!(composer_text(&ui).contains("picks the marked vendor"), "{}", composer_text(&ui));

        let kimi = ui.catalogue.find("kimi-coding").cloned().expect("kimi");
        ui.vendor_changed(kimi, "https://x".to_owned(), Credential::Ready { source: "x".into() });
        assert!(ui.status().contains("no model"), "{}", ui.status());
        assert!(!ui.facts().can_take_a_turn());
        assert!(ui.facts().why_no_turn().is_some_and(|w| w.contains("kimi-for-coding")));

        ui.model_changed(artm_provider::Model::new("kimi-for-coding").expect("a model"));
        assert!(ui.facts().can_take_a_turn(), "both chosen and a key: a turn");
        assert!(!ui.in_setup(), "the page that asked is gone");
    }

    /// The list shows what `/vendor` takes, not only what a human calls it,
    /// says in one line how to choose, and prints no markdown.
    #[test]
    fn the_vendor_list_shows_the_id_to_type_and_how_to_switch() {
        let ui = Ui::new(SIZE, caps());
        let all: Vec<String> = ui.setup_lines(SIZE.cols).iter().map(StyledLine::text).collect();
        let all = all.join("\n");
        assert!(all.contains("Enter switches vendor"), "{all}");
        assert!(!all.contains('`'), "code is coloured, not backticked: {all}");
        let kimi = all.lines().find(|l| l.contains("kimi-coding")).expect("listed by id");
        assert!(kimi.contains("KIMI_API_KEY"), "{kimi}");
        assert!(ui.status().contains("no key for anthropic"), "{}", ui.status());
    }

    fn fresh() -> Ui {
        let mut ui = Ui::new(SIZE, caps());
        ui.facts.chosen = crate::facts::Chosen::NEITHER;
        ui.setup = true;
        ui
    }

    /// The list is a list: the mark starts on the first row, the arrows move
    /// it and wrap, and Enter picks the marked vendor as `/vendor <id>` would.
    #[test]
    fn the_setup_list_is_chosen_from_with_the_arrows_and_enter() {
        let mut ui = fresh();
        assert!(ui.in_setup());
        let order: Vec<String> = ui.vendor_order().iter().map(|v| v.id.clone()).collect();
        let marked = |ui: &Ui| {
            let lines: Vec<String> =
                ui.setup_lines(SIZE.cols).iter().map(StyledLine::text).collect();
            lines.into_iter().filter(|l| l.starts_with('\u{25b8}')).collect::<Vec<_>>()
        };
        assert_eq!(marked(&ui).len(), 1, "one mark");
        assert!(marked(&ui)[0].contains(&order[0]), "on the first row: {:?}", marked(&ui));
        assert_eq!(ui.key(Key::plain(KeyCode::Down)), Action::Handled);
        assert!(marked(&ui)[0].contains(&order[1]), "{:?}", marked(&ui));
        assert_eq!(ui.key(Key::plain(KeyCode::Up)), Action::Handled);
        assert_eq!(ui.key(Key::plain(KeyCode::Up)), Action::Handled);
        assert!(marked(&ui)[0].contains(order.last().expect("a row")), "wraps");
        match ui.key(Key::plain(KeyCode::Enter)) {
            Action::SetVendor { vendor } => assert_eq!(&vendor.id, order.last().expect("row")),
            other => panic!("{other:?}"),
        }
    }

    /// A key pasted before any vendor is chosen is never drawn and never
    /// sent: it is dropped, and the mark goes to the vendor its prefix names.
    #[test]
    fn a_key_pasted_with_no_vendor_is_hidden_and_points_at_its_vendor() {
        let mut ui = fresh();
        ui.paste("sk-ant-api03-abcdefghijklmnop1234");
        let screen = texts(&ui).join("\n");
        assert!(!screen.contains("abcdefgh"), "masked: {screen}");
        assert!(screen.contains("choose its vendor first"), "{screen}");
        assert_eq!(ui.key(Key::plain(KeyCode::Enter)), Action::Handled);
        assert!(ui.composer.is_empty(), "not kept");
        let at = ui.setup_choice();
        assert_eq!(ui.vendor_order()[at].id, "anthropic");
        assert!(texts(&ui).join("\n").contains("anthropic key"), "said why");
    }

    /// With a vendor chosen, a key pasted into the page is that vendor's key
    /// for this session, as `/key` would have taken it.
    #[test]
    fn a_key_pasted_with_a_vendor_chosen_is_used_as_the_key() {
        let mut ui = Ui::new(SIZE, caps());
        assert!(ui.in_setup(), "a vendor and model, but no key");
        ui.paste("sk-ant-api03-abcdefghijklmnop1234");
        assert!(!texts(&ui).join("\n").contains("abcdefgh"));
        assert_eq!(
            ui.key(Key::plain(KeyCode::Enter)),
            Action::Credential {
                secret: "sk-ant-api03-abcdefghijklmnop1234".to_owned(),
                save: false
            }
        );
    }

    /// Words are words: an ordinary line on the setup page is not mistaken
    /// for a key.
    #[test]
    fn only_key_shaped_text_is_a_key() {
        assert!(looks_like_key("sk-proj-Ab12Cd34Ef56Gh78Ij90"));
        assert!(!looks_like_key("fix the build please"));
        assert!(!looks_like_key("/vendor anthropic"));
        assert!(!looks_like_key("abcdefghijklmnopqrstuvwxyz"), "no digit");
        assert!(!looks_like_key("sk-12"), "too short");
        assert_eq!(key_vendor("gsk_abc"), Some("groq"));
        assert_eq!(key_vendor("sk-proj-abc"), None, "sk- alone names nobody");
    }

    /// Under the vendor list a line typed is a vendor or a key, never a task,
    /// so the status row does not ask for one until a vendor is chosen.
    #[test]
    fn the_task_is_not_asked_for_until_there_is_a_vendor() {
        let mut ui = fresh();
        ui.invite_task();
        let rows = texts(&ui);
        let status = rows.last().expect("a status row");
        assert!(status.contains("no vendor"), "{status:?}");
        assert!(!rows.join("\n").contains("what this agent is for"), "{rows:#?}");

        ui.facts.chosen = crate::facts::Chosen::BOTH;
        ui.dirty = true;
        let rows = texts(&ui);
        assert!(
            rows.last().is_some_and(|s| s.contains("type what this agent is for")),
            "{rows:#?}"
        );
    }

    /// The header says the agent is waiting on a choice, in the sidebar's
    /// word for it, not spinning, and the empty side pane gives its columns
    /// to the list.
    #[test]
    fn the_setup_page_says_waiting_on_a_vendor_and_has_no_side_pane() {
        let mut ui = fresh();
        ui.resize(Size { cols: 140, rows: 40 });
        let rows = texts(&ui);
        assert!(rows[0].contains("\u{25d0} waiting \u{b7} needs a vendor"), "{:?}", rows[0]);
        assert!(!rows[0].contains("starting"), "{:?}", rows[0]);
        assert!(!rows.join("\n").contains("no commands yet"), "{rows:?}");
        assert_eq!(ui.waiting_on_setup(), Some("needs a vendor"));
    }

    /// What the multiplexer is told follows the facts, not whether the list is
    /// drawn: a task typed over the list puts it away and the agent is still
    /// waiting on the same choice. Once a turn could be taken, or a run has
    /// said where it is, it is waiting on nothing.
    #[test]
    fn waiting_on_setup_lasts_until_a_turn_could_be_taken() {
        let mut ui = fresh();
        typed(&mut ui, "fix the build");
        let _ = ui.key(Key::plain(KeyCode::Enter));
        assert!(!ui.in_setup());
        assert_eq!(ui.waiting_on_setup(), Some("needs a vendor"));
        assert!(texts(&ui)[0].contains("needs a vendor"), "{:?}", texts(&ui)[0]);

        ui.facts.chosen = crate::facts::Chosen::BOTH;
        assert_eq!(ui.waiting_on_setup(), Some("needs a key"));
        ui.facts.credential = crate::facts::Credential::Ready { source: "test".to_owned() };
        assert_eq!(ui.waiting_on_setup(), None);
        assert!(texts(&ui)[0].contains("starting"), "{:?}", texts(&ui)[0]);

        let mut ui = fresh();
        ui.apply(Update::State(TaskState::Failed));
        assert_eq!(ui.waiting_on_setup(), None, "a run that has said its state owns the header");
    }

    /// And the composer still works, which is what makes it a page rather than
    /// a dialog.
    #[test]
    fn the_composer_is_live_while_the_vendor_list_is_showing() {
        let mut ui = Ui::new(SIZE, caps());
        assert!(ui.in_setup());
        typed(&mut ui, "fix the build");
        assert_eq!(
            ui.key(Key::plain(KeyCode::Enter)),
            Action::Send(Control::Answer("fix the build".to_owned())),
            "a task typed over the vendor list is still a task"
        );
        assert!(!ui.in_setup(), "and typing one puts it away");
    }

    /// Every command that does not need a model works without one.
    #[test]
    fn the_commands_that_need_no_model_work_with_no_credential() {
        for command in Command::ALL.into_iter().filter(|c| !c.needs_a_model()) {
            if matches!(command, Command::Quit) {
                continue;
            }
            let mut ui = Ui::new(SIZE, caps());
            let before = ui.chat().len();
            let action = ui.key_for(&format!("/{}", command.name()));
            assert_ne!(action, Action::Ignored, "/{} did nothing", command.name());
            // Either it answered in the transcript, switched view, or was
            // forwarded to the loop. What it must not do is refuse.
            let answered = ui.chat().len() > before
                || ui.in_setup()
                || ui.picker.is_some()
                || matches!(action, Action::Send(Control::Command(..)));
            assert!(answered, "/{} was not answered", command.name());
        }
    }

    /// And the one that does needs one, with a sentence rather than silence.
    #[test]
    fn a_command_that_needs_a_model_says_so_when_there_is_none() {
        let mut ui = Ui::new(SIZE, caps());
        ui.key_for("/retry");
        let last = ui.chat().last().expect("an answer");
        let text = format!("{last:?}");
        assert!(text.contains("no credential"), "{text}");
        assert!(text.contains("/vendor"), "it must say where to look: {text}");
    }

    /// The property the whole prompt exists for: a typed credential reaches
    /// exactly one place, and that place is the `Action` handed to the binary.
    #[test]
    fn a_typed_credential_is_never_drawn_and_never_becomes_an_entry() {
        const SECRET: &str = "sk-ant-do-not-draw-me-anywhere";
        let mut ui = Ui::new(SIZE, caps());
        ui.key_for("/key");
        assert!(ui.in_secret(), "the prompt is up");

        typed(&mut ui, SECRET);
        // Nothing on the screen, at any row, may contain it.
        let drawn = texts(&ui).join("\n");
        assert!(!drawn.contains(SECRET), "the secret was drawn: {drawn}");
        assert!(!drawn.contains("sk-ant"), "nor any prefix of it: {drawn}");
        assert!(drawn.contains('\u{2022}'), "it is drawn as dots instead: {drawn}");
        assert!(!ui.status().contains("sk-ant"), "{}", ui.status());

        // And on submit it leaves as an Action and as nothing else.
        let action = ui.key(Key::plain(KeyCode::Enter));
        assert_eq!(
            action,
            Action::Credential { secret: SECRET.to_owned(), save: false },
            "the secret goes out through the Action"
        );
        assert!(!ui.in_secret(), "and the prompt is down");
        assert!(ui.composer().is_empty(), "the composer does not keep it");

        let transcript = ui.chat().entries().iter().map(|e| format!("{e:?}")).collect::<String>();
        assert!(!transcript.contains("sk-ant"), "it must not be an entry: {transcript}");
        let after = texts(&ui).join("\n");
        assert!(!after.contains("sk-ant"), "nor on the screen afterwards: {after}");
    }

    /// `/key save` says so while it is being typed, because writing a secret
    /// to disk is not a thing to discover afterwards.
    #[test]
    fn the_prompt_says_whether_the_key_will_be_written_down() {
        let mut ui = Ui::new(SIZE, caps());
        ui.key_for("/key save");
        typed(&mut ui, "sk-whatever");
        let drawn = texts(&ui).join("\n");
        assert!(drawn.contains("will be saved"), "{drawn}");
        assert_eq!(
            ui.key(Key::plain(KeyCode::Enter)),
            Action::Credential { secret: "sk-whatever".to_owned(), save: true }
        );

        let mut session = Ui::new(SIZE, caps());
        session.key_for("/key");
        typed(&mut session, "x");
        assert!(texts(&session).join("\n").contains("this session"));
    }

    /// A key on the command line would be echoed and would land in the
    /// transcript, so the command refuses one rather than taking it.
    #[test]
    fn a_key_given_as_an_argument_is_refused_rather_than_echoed() {
        let mut ui = Ui::new(SIZE, caps());
        ui.key_for("/key sk-ant-pasted-on-the-command-line");
        assert!(!ui.in_secret(), "no prompt was opened");
        let text = format!("{:?}", ui.chat().last().expect("an answer"));
        assert!(text.contains("echoed"), "it must say why: {text}");
        // The argument is named back, which is the one place a prefix could
        // leak -- so the refusal must not quote the whole thing anywhere it
        // would be mistaken for a key. It is the user's own typed line, on
        // screen already, and naming it is how they see what was parsed.
        assert!(ui.in_setup() || !ui.in_secret());
    }

    /// Escape and `^C` abandon a half-typed credential. `^C` is rebound here
    /// on purpose: the hand that reaches for it is cancelling the prompt in
    /// front of it, not interrupting a turn.
    #[test]
    fn a_half_typed_credential_can_be_abandoned() {
        for cancel in [Key::plain(KeyCode::Esc), Key::ctrl('c')] {
            let mut ui = Ui::new(SIZE, caps());
            ui.key_for("/key");
            typed(&mut ui, "sk-half");
            assert_eq!(ui.key(cancel), Action::Handled, "it must not reach the loop");
            assert!(!ui.in_secret());
            assert!(ui.composer().is_empty(), "and nothing is left in the composer");
            assert!(!texts(&ui).join("\n").contains("sk-half"));
        }
    }

    /// An empty line cancels rather than submitting an empty credential, which
    /// would be a 401 that blames the key.
    #[test]
    fn an_empty_credential_is_not_submitted() {
        let mut ui = Ui::new(SIZE, caps());
        ui.key_for("/key");
        assert_eq!(ui.key(Key::plain(KeyCode::Enter)), Action::Handled);
        assert!(!ui.in_secret());
    }

    /// `<Tab>` completes commands, and a credential is not a command: a key
    /// beginning with `/` must not be rewritten under the user's hands.
    #[test]
    fn tab_does_not_complete_inside_a_credential() {
        let mut ui = Ui::new(SIZE, caps());
        ui.key_for("/key");
        typed(&mut ui, "/c");
        assert_eq!(ui.key(Key::plain(KeyCode::Tab)), Action::Ignored);
        assert_eq!(ui.composer().text(), "/c", "untouched");
    }

    /// A credential arriving later puts the vendor list away.
    #[test]
    fn a_credential_resolved_later_clears_the_setup_view() {
        let mut ui = Ui::new(SIZE, caps());
        assert!(ui.in_setup());
        ui.credential_resolved("environment variable $GROQ_API_KEY");
        assert!(!ui.in_setup());
        assert!(ui.facts().can_take_a_turn());
        assert!(!ui.status().contains("no key"), "{}", ui.status());
    }

    // ---- /vendor: the catalogue, and choosing from it ----

    /// No argument: a picker over the catalogue, which chooses nothing until
    /// a row is taken.
    #[test]
    fn vendor_with_no_argument_opens_a_picker_and_chooses_nothing() {
        let mut ui = ui();
        assert_eq!(ui.key_for("/vendor"), Action::Handled);
        assert!(ui.picker.is_some(), "the list is what `/vendor` alone is for");
        let all = texts(&ui).join("\n");
        assert!(all.contains("Groq"), "{all}");
        assert!(all.contains("(in use)"), "the vendor in force is marked: {all}");
        assert_eq!(ui.key(Key::plain(KeyCode::Esc)), Action::Handled);
        assert!(ui.picker.is_none());
    }

    /// Taking a row is the same switch `/vendor <id>` makes.
    #[test]
    fn the_vendor_picker_takes_the_marked_vendor() {
        let mut ui = ui();
        ui.key_for("/vendor");
        let first = ui.picker.as_ref().expect("open").ids[0].clone();
        assert_eq!(ui.key(Key::plain(KeyCode::Home)), Action::Handled);
        match ui.key(Key::plain(KeyCode::Enter)) {
            Action::SetVendor { vendor } => assert_eq!(vendor.id, first),
            other => panic!("{other:?}"),
        }
        assert!(ui.picker.is_none());
    }

    // ---- /vendor add, set, remove: the catalogue, edited ----

    /// `add` reads the line into a whole entry, in the configuration's own
    /// vocabulary, and leaves writing it to the binary.
    #[test]
    fn vendor_add_carries_out_a_whole_entry() {
        let mut ui = ui();
        let line = r#"/vendor add lumo https://api.lumo.example/v1 key=LUMO_KEY label="Lumo AI""#;
        match ui.key_for(line) {
            Action::EditVendors(crate::vendors::Change::Define(entry)) => {
                assert_eq!(entry.id, "lumo");
                assert_eq!(entry.base_url, "https://api.lumo.example/v1");
                assert_eq!(entry.api_key_env.as_deref(), Some("LUMO_KEY"));
                assert_eq!(entry.label.as_deref(), Some("Lumo AI"), "a quoted value is one word");
                assert_eq!(entry.wire, "openai", "the wire every gateway speaks, unless told");
            }
            other => panic!("an entry must reach the binary: {other:?}"),
        }
    }

    /// `add` never replaces: that is `set`, and saying so is the difference
    /// between editing `openai` and losing it.
    #[test]
    fn vendor_add_refuses_an_id_that_exists_and_teaches_the_one_it_is_missing() {
        let mut ui = ui();
        assert_eq!(ui.key_for("/vendor add openai https://gw.example/v1"), Action::Handled);
        assert!(last_note(&ui).contains("/vendor set openai"), "{}", last_note(&ui));

        assert_eq!(ui.key_for("/vendor add lumo"), Action::Handled);
        assert!(last_note(&ui).contains("/vendor add <id> <url>"), "{}", last_note(&ui));

        assert_eq!(ui.key_for("/vendor add lumo https://x.example/v1 colour=red"), Action::Handled);
        assert!(last_note(&ui).contains("nothing was added"), "{}", last_note(&ui));
    }

    /// `set` starts from the entry as listed and changes only what it names,
    /// so a built-in becomes the user's own with one field different.
    #[test]
    fn vendor_set_changes_only_the_fields_named() {
        let mut ui = ui();
        let groq = ui.catalogue().find("groq").expect("built in").clone();
        match ui.key_for("/vendor set groq url=https://gw.example/groq/v1") {
            Action::EditVendors(crate::vendors::Change::Define(entry)) => {
                assert_eq!(entry.base_url, "https://gw.example/groq/v1");
                assert_eq!(entry.api_key_env.as_ref(), groq.env_vars.first());
                assert_eq!(entry.example_model.as_deref(), Some(groq.example_model.as_str()));
            }
            other => panic!("an edit must reach the binary: {other:?}"),
        }
        // With no fields it describes the entry rather than writing it.
        assert_eq!(ui.key_for("/vendor set groq"), Action::Handled);
        assert!(last_note(&ui).contains(&groq.base_url), "{}", last_note(&ui));
        // And an edit that changes nothing writes nothing.
        let same = format!("/vendor set groq url={}", groq.base_url);
        assert_eq!(ui.key_for(&same), Action::Handled);
        assert!(last_note(&ui).contains("nothing was written"), "{}", last_note(&ui));
    }

    #[test]
    fn vendor_remove_takes_only_your_own() {
        let lumo = artm_provider::Vendor::config(
            "lumo",
            "https://api.lumo.example/v1",
            artm_provider::Wire::OpenAi,
        );
        let catalogue = artm_provider::Catalogue::with_config([lumo]).expect("a good entry");
        let mut ui = Ui::with_catalogue(SIZE, caps(), ready_facts(), catalogue);
        assert_eq!(
            ui.key_for("/vendor remove lumo"),
            Action::EditVendors(crate::vendors::Change::Forget("lumo".into()))
        );
        assert_eq!(ui.key_for("/vendor remove groq"), Action::Handled);
        assert!(last_note(&ui).contains("built into artm"), "{}", last_note(&ui));
        assert_eq!(ui.key_for("/vendor remove nope"), Action::Handled);
        assert_eq!(ui.key_for("/vendor remove"), Action::Handled);
    }

    /// The list `/vendor` draws is the list the binary rebuilt, as soon as it
    /// is handed over.
    #[test]
    fn a_new_catalogue_is_what_the_next_command_sees() {
        let mut ui = ui();
        assert!(ui.catalogue().find("lumo").is_none());
        let lumo = artm_provider::Vendor::config(
            "lumo",
            "https://api.lumo.example/v1",
            artm_provider::Wire::OpenAi,
        );
        ui.set_catalogue(artm_provider::Catalogue::with_config([lumo]).expect("a good entry"));
        assert!(matches!(ui.key_for("/vendor lumo"), Action::SetVendor { .. }));
    }

    /// The form this command grew for: one word is the whole configuration.
    #[test]
    fn a_named_vendor_is_carried_out_to_the_binary() {
        let mut ui = ui();
        match ui.key_for("/vendor groq") {
            Action::SetVendor { vendor } => assert_eq!(vendor.id, "groq"),
            other => panic!("a named vendor must reach the binary: {other:?}"),
        }
        // And the case it was typed in is not the case the catalogue uses.
        match ui.key_for("/vendor OpenAI") {
            Action::SetVendor { vendor, .. } => assert_eq!(vendor.id, "openai"),
            other => panic!("{other:?}"),
        }
    }

    /// `save` is the word that used to be needed, and still means what it did.
    #[test]
    fn save_in_front_is_still_accepted() {
        let mut ui = ui();
        match ui.key_for("/vendor save groq") {
            Action::SetVendor { vendor } => assert_eq!(vendor.id, "groq"),
            other => panic!("{other:?}"),
        }
    }

    /// A model is picked after the vendor, not on its line: the line is
    /// refused and says what to type instead.
    #[test]
    fn a_model_on_the_vendor_line_is_refused() {
        let mut ui = ui();
        assert_eq!(ui.key_for("/vendor groq llama-3.3-70b-versatile"), Action::Handled);
        let text = last_note(&ui);
        assert!(text.contains("`/vendor groq`"), "{text}");
        assert!(text.contains("/model"), "{text}");
    }

    /// A vendor artm does not have is answered here, with the alternatives, and
    /// nothing is changed: a 404 from a guessed endpoint is the failure this
    /// avoids.
    #[test]
    fn an_unknown_vendor_is_answered_with_the_ones_that_exist() {
        let mut ui = ui();
        assert_eq!(ui.key_for("/vendor grok"), Action::Handled);
        let text = last_note(&ui);
        assert!(text.contains("grok"), "it names what was typed: {text}");
        assert!(text.contains("groq"), "and the real ones: {text}");
        assert!(text.contains("base_url"), "and the way round the list: {text}");
    }

    /// `save` with nothing to save is a line that reads as a command and is
    /// not one.
    #[test]
    fn save_with_no_vendor_after_it_asks_for_one() {
        let mut ui = ui();
        assert_eq!(ui.key_for("/vendor save"), Action::Handled);
        assert!(last_note(&ui).contains("`/vendor <id>`"), "{}", last_note(&ui));
        assert!(!ui.in_setup(), "the answer is in the transcript, where it can be read");
    }

    /// The switch the binary carried out is what the status row then says.
    #[test]
    fn a_vendor_the_binary_accepted_is_shown_as_the_vendor_in_force() {
        let mut ui = Ui::new(SIZE, caps());
        let catalogue = artm_provider::Catalogue::builtin();
        let groq = catalogue.find("groq").expect("groq is in the catalogue").clone();
        ui.vendor_changed(
            groq,
            "https://api.groq.com/openai/v1".to_owned(),
            Credential::Ready { source: "environment variable $GROQ_API_KEY".to_owned() },
        );
        // Ready but for the model: the one before was another vendor's.
        assert!(!ui.facts().can_take_a_turn());
        assert!(ui.facts().why_no_turn().is_some_and(|w| w.contains("no model")));
        assert_eq!(ui.facts().endpoint, "https://api.groq.com/openai/v1");
        assert_eq!(ui.facts().vendor.as_ref().map(|v| v.id.as_str()), Some("groq"));
    }

    /// And a switch to a vendor with no key opens the prompt rather than
    /// leaving the user to find `/key` themselves.
    #[test]
    fn the_key_prompt_can_be_opened_by_something_other_than_the_key_command() {
        let mut ui = ui();
        assert!(!ui.in_secret());
        ui.ask_for_credential(true);
        assert!(ui.in_secret(), "the composer is masked");
        typed(&mut ui, "sk-test-not-drawn");
        assert!(!texts(&ui).join("\n").contains("sk-test"), "and masked means masked");
        match ui.key(Key::plain(KeyCode::Enter)) {
            Action::Credential { secret, save } => {
                assert_eq!(secret, "sk-test-not-drawn");
                assert!(save, "the save the switch asked for is the save the key gets");
            }
            other => panic!("{other:?}"),
        }
    }

    // ---- commands ----

    /// A typo is answered here. Sending it to a model costs money to be told it
    /// was a typo.
    #[test]
    fn an_unknown_command_is_answered_and_never_sent() {
        let mut ui = ui();
        let action = ui.key_for("/moddel");
        assert_eq!(action, Action::Handled, "it must not reach the loop");
        let text = format!("{:?}", ui.chat().last().expect("an answer"));
        assert!(text.contains("no /moddel"), "{text}");
        assert!(text.contains("/help"), "{text}");
    }

    /// `/help` is generated from the table, so every command appears in it.
    #[test]
    fn help_lists_every_command_because_it_is_generated_from_the_same_table() {
        let mut ui = ui();
        ui.key_for("/help");
        let text = format!("{:?}", ui.chat().last().expect("the help"));
        for c in Command::ALL {
            assert!(text.contains(c.name()), "/{} is missing from /help", c.name());
        }
    }

    /// The placeholder is the one line telling a new reader what to do, so it
    /// has to be true of the state on the screen rather than of the state the
    /// program starts in.
    #[test]
    fn the_composers_placeholder_says_what_this_screen_wants() {
        let mut fresh = ui();
        assert!(composer_text(&fresh).contains("what this agent is for"));

        fresh.apply(Update::State(TaskState::AwaitingInput));
        fresh.push(Entry::Asked { question: "May I commit?".to_owned(), options: Vec::new() });
        assert!(
            composer_text(&fresh).contains("answer"),
            "a run waiting on an answer must not ask for an objective: {:?}",
            composer_text(&fresh)
        );

        let mut going = ui();
        going.push(Entry::Said { text: "working".to_owned() });
        let line = composer_text(&going);
        assert!(line.contains("say something"), "{line}");

        // And a missing credential outranks all of it, because nothing else is
        // possible until it is dealt with.
        let blocked = Ui::new(SIZE, caps());
        assert!(composer_text(&blocked).contains("set a key"));
    }

    /// The four commands that act on the run are forwarded rather than
    /// answered, because this type does not own the run: it has no transcript
    /// path, no conversation and no turn to take again.
    #[test]
    fn the_commands_that_act_on_the_run_are_forwarded_to_the_loop() {
        for command in [Command::Transcript, Command::Clear, Command::Retry, Command::Stop] {
            let mut ui = ui();
            let action = ui.key_for(&format!("/{}", command.name()));
            assert_eq!(
                action,
                Action::Send(Control::Command(command, String::new())),
                "/{} must reach the loop",
                command.name()
            );
        }
    }

    #[test]
    fn tab_takes_the_command_the_menu_has_marked() {
        let mut one = ui();
        typed(&mut one, "/wor");
        assert_eq!(one.key(Key::plain(KeyCode::Tab)), Action::Handled);
        assert_eq!(one.composer().text(), "/worktree ");

        // Ambiguous no longer means "stop": the menu is on the screen with a
        // mark against one row, and <Tab> takes that row. Stopping at the
        // shared prefix would be a second answer to the same keypress.
        let mut second = ui();
        typed(&mut second, "/s");
        second.key(Key::plain(KeyCode::Tab));
        assert_eq!(second.composer().text(), "/sandbox ", "the marked row, taken whole");

        // And the mark can be moved first, which is how you say you meant the
        // other one.
        let mut third = ui();
        typed(&mut third, "/s");
        assert_eq!(third.key(Key::plain(KeyCode::Down)), Action::Handled);
        third.key(Key::plain(KeyCode::Tab));
        assert_eq!(third.composer().text(), "/stop ");
    }

    /// The whole of the complaint this menu answers: typing `/he` and pressing
    /// Enter has to run `/help`, not refuse a command nobody meant to type.
    #[test]
    fn enter_runs_the_command_the_menu_has_marked() {
        let mut ui = ui();
        let before = ui.chat().len();
        ui.key_for("/hel");
        assert!(ui.chat().len() > before, "an unfinished name still ran something");
        let text = last_note(&ui);
        assert!(text.contains("/help"), "and it was /help: {text}");
        assert!(!text.contains("there is no"), "not a refusal: {text}");
    }

    /// An exactly typed name is never rewritten by the menu, whatever row is
    /// marked: `Enter` runs the command the line spells.
    #[test]
    fn a_name_typed_in_full_runs_itself() {
        let mut ui = ui();
        typed(&mut ui, "/tokens");
        // `/tokens` matches only itself, so the mark cannot be anywhere else;
        // what this pins is that the line survives the menu untouched.
        ui.key(Key::plain(KeyCode::Enter));
        assert!(ui.composer().is_empty());
        assert!(!last_note(&ui).contains("there is no"), "{}", last_note(&ui));
    }

    /// The arrows move the mark while the menu is open and scroll the
    /// transcript when it is not, and `PageUp` scrolls either way: an arrow
    /// that scrolled the transcript out from under an open menu would move two
    /// things with one key.
    #[test]
    fn the_arrows_belong_to_the_menu_only_while_it_is_open() {
        let mut plain = ui();
        for n in 0..40 {
            plain.push(Entry::Said { text: format!("line {n}") });
        }
        typed(&mut plain, "hello");
        assert_eq!(plain.key(Key::plain(KeyCode::Up)), Action::Handled);
        assert!(plain.scroll > 0, "no menu, so Up is the transcript's");

        let mut menu = ui();
        for n in 0..40 {
            menu.push(Entry::Said { text: format!("line {n}") });
        }
        typed(&mut menu, "/");
        menu.key(Key::plain(KeyCode::Up));
        assert_eq!(menu.scroll, 0, "the menu is open, so Up moved the mark");
        assert_eq!(
            menu.menu_pick(),
            Some(*Command::ALL.last().expect("a command")),
            "and Up from the first row wrapped to the last"
        );
        menu.key(Key::plain(KeyCode::PageUp));
        assert!(menu.scroll > 0, "PageUp is still the transcript's");
    }

    /// `/model` reports nothing until the binary has agreed to it.
    ///
    /// It used to set `facts.model` and announce that the next turn would ask
    /// for it, while the provider went on being built from the configuration.
    /// The status row changed and the request did not — a command reporting a
    /// change it had not made, which is the failure the whole command table is
    /// arranged against.
    #[test]
    fn model_carries_the_change_out_rather_than_claiming_it() {
        let mut ui = ui();
        let before = ui.facts().model;
        let action = ui.key_for("/model deepseek-reasoner");
        assert_eq!(
            action,
            Action::SetModel(artm_provider::Model::new("deepseek-reasoner").expect("a model")),
            "the change has to reach the binary that builds the provider"
        );
        assert_eq!(ui.facts().model, before, "and nothing is claimed until it has");
        assert!(
            !ui.chat().entries().iter().any(|e| format!("{e:?}").contains("next turn")),
            "no promise is made here"
        );

        // Once the binary agrees, the interface says so.
        ui.model_changed(artm_provider::Model::new("deepseek-reasoner").expect("a model"));
        assert_eq!(ui.facts().model.id(), "deepseek-reasoner");
    }

    /// A bad id is answered here, because there is nothing to carry out.
    #[test]
    fn an_unusable_model_id_is_refused_without_reaching_the_binary() {
        let mut ui = ui();
        let action = ui.key_for(&format!("/model {}", "x".repeat(200)));
        assert_eq!(action, Action::Handled);
        assert!(format!("{:?}", ui.chat().last().expect("an answer")).contains("64"));
    }

    /// `/model` with no argument says what is chosen and asks the vendor.
    #[test]
    fn model_with_no_argument_asks_the_vendor_in_force() {
        let mut ui = ui();
        assert_eq!(ui.key_for("/model"), Action::PickModel { vendor: "anthropic".to_owned() });
        let text = format!("{:?}", ui.chat().last().expect("an answer"));
        assert!(text.contains("opus-5-5"), "{text}");
    }

    /// An unchosen model is not named, and with no vendor there is nobody to
    /// ask: the answer says which comes first.
    #[test]
    fn model_with_no_vendor_says_to_choose_one_first() {
        let mut ui = ui();
        ui.facts.chosen = crate::facts::Chosen::NEITHER;
        assert_eq!(ui.key_for("/model"), Action::Handled);
        let text = format!("{:?}", ui.chat().last().expect("an answer"));
        assert!(text.contains("no model is chosen"), "{text}");
        assert!(text.contains("/vendor <id>"), "{text}");
        assert!(!text.contains("opus"), "{text}");
    }

    fn models(ids: &[&str]) -> Update {
        Update::Models {
            vendor: "Kimi Coding".to_owned(),
            ids: ids.iter().map(|&id| id.to_owned()).collect(),
        }
    }

    /// The vendor's answer opens a picker: the arrows move, Enter takes.
    #[test]
    fn the_picker_takes_the_marked_id() {
        let mut ui = ui();
        ui.facts.chosen.model = false;
        ui.apply(models(&["kimi-for-coding", "kimi-k2", "kimi-k2-turbo"]));
        let drawn = texts(&ui).join("\n");
        assert!(drawn.contains("kimi-k2-turbo"), "the ids are on the screen: {drawn}");
        assert_eq!(ui.key(Key::plain(KeyCode::Down)), Action::Handled);
        match ui.key(Key::plain(KeyCode::Enter)) {
            Action::SetModel(model) => assert_eq!(model.id(), "kimi-k2"),
            other => panic!("{other:?}"),
        }
        assert!(ui.picker.is_none(), "taking one closes it");
    }

    /// Nothing is typed while the picker is open: a letter is not a filter
    /// and not text, and the composer is left as it was.
    #[test]
    fn typing_does_nothing_while_the_picker_is_open() {
        let mut ui = ui();
        ui.facts.chosen.model = false;
        ui.apply(models(&["kimi-for-coding", "kimi-k2", "kimi-k2-turbo"]));
        for c in "turbo/help".chars() {
            assert_eq!(ui.key(Key::plain(KeyCode::Char(c))), Action::Ignored, "{c:?}");
        }
        assert_eq!(ui.composer.text(), "", "nothing reached the composer");
        match ui.key(Key::plain(KeyCode::Enter)) {
            Action::SetModel(model) => assert_eq!(model.id(), "kimi-for-coding"),
            other => panic!("{other:?}"),
        }
    }

    /// The picker is a box of its own, with the keys on its edge, and the
    /// composer's cursor is hidden while it has the keyboard.
    #[test]
    fn the_picker_is_drawn_in_a_box_of_its_own() {
        let mut ui = ui();
        ui.apply(models(&["a-model", "b-model"]));
        let drawn = texts(&ui);
        let top = drawn.iter().position(|l| l.contains("model - Kimi Coding")).expect("a title");
        assert!(drawn[top].starts_with('\u{256d}'), "a top edge: {:?}", drawn[top]);
        assert!(drawn[top + 1].contains("a-model") && drawn[top + 1].starts_with('\u{2502}'));
        assert!(drawn[top + 3].contains("Esc leaves"), "{:?}", drawn[top + 3]);
        let widths: Vec<usize> = drawn[top..=top + 3].iter().map(|l| l.chars().count()).collect();
        assert!(widths.iter().all(|w| *w == usize::from(SIZE.cols)), "{widths:?}");
    }

    /// Esc leaves the model as it was.
    #[test]
    fn the_picker_gives_way_to_esc() {
        let mut ui = ui();
        ui.apply(models(&["a", "b"]));
        assert_eq!(ui.key(Key::plain(KeyCode::Esc)), Action::Handled);
        assert!(ui.picker.is_none());
        assert!(ui.note.contains("not changed"), "{}", ui.note);
    }

    /// The model in force is where the mark starts.
    #[test]
    fn the_picker_starts_on_the_model_in_force() {
        let mut ui = ui();
        let current = ui.facts.model.id().to_owned();
        ui.apply(models(&["first", &current, "last"]));
        match ui.key(Key::plain(KeyCode::Enter)) {
            Action::SetModel(model) => assert_eq!(model.id(), current),
            other => panic!("{other:?}"),
        }
    }

    /// Another vendor's model is not a choice: the switch leaves none chosen.
    #[test]
    fn another_vendor_leaves_no_model_chosen() {
        let mut ui = ui();
        assert!(ui.facts.chosen.model);
        let groq = ui.catalogue().find("groq").cloned().expect("groq");
        ui.vendor_changed(
            groq,
            "https://api.groq.com/openai/v1".to_owned(),
            ui.facts.credential.clone(),
        );
        assert!(!ui.facts.chosen.model);
    }

    // ---- layout ----

    #[test]
    fn the_newest_entry_is_the_one_on_the_screen() {
        let mut ui = ui();
        let mut backend = NullBackend::new(SIZE);
        for n in 1..=40 {
            ui.push(Entry::Said { text: format!("line {n}") });
        }
        ui.draw(&mut backend).expect("a frame");
        let rows = texts(&ui);
        assert!(rows.iter().any(|r| r.contains("line 40")), "{rows:#?}");
        assert!(composer_text(&ui).contains('\u{203a}'), "the composer: {rows:#?}");
    }

    /// A reader scrolled back is not yanked forward by an arriving entry.
    #[test]
    fn scrolling_back_holds_its_place_while_the_agent_keeps_talking() {
        let mut ui = ui();
        let mut backend = NullBackend::new(SIZE);
        for n in 1..=60 {
            ui.push(Entry::Said { text: format!("line {n}") });
        }
        ui.draw(&mut backend).expect("a frame");
        ui.key(Key::plain(KeyCode::PageUp));
        let scrolled = texts(&ui);
        assert!(!scrolled.iter().any(|r| r.contains("line 60")), "{scrolled:#?}");
        assert!(ui.status().contains("scrolled back"), "{}", ui.status());

        ui.push(Entry::Said { text: "line 61".to_owned() });
        let after = texts(&ui);
        assert!(!after.iter().any(|r| r.contains("line 61")), "{after:#?}");
    }

    /// Nothing is drawn wider than the terminal, at any width worth drawing in,
    /// in either the transcript or the vendor list.
    /// Every key `/keys` promises is a key that answers.
    ///
    /// The pairing `KEY_HELP`'s own doc comment claims. A documented key that
    /// does nothing is worse than an undocumented one: the user stops looking
    /// for the real spelling because they have been told this is it.
    #[test]
    fn every_key_help_row_is_a_key_that_does_something() {
        let rows: &[(&str, &[Key])] = &[
            ("^A / Home", &[Key::ctrl('a'), Key::plain(KeyCode::Home)]),
            ("^E / End", &[Key::ctrl('e'), Key::plain(KeyCode::End)]),
            ("^B / ^F", &[Key::ctrl('b'), Key::ctrl('f')]),
            (
                "Alt+B / Alt+F",
                &[
                    Key::new(KeyCode::Char('b'), Mods::ALT),
                    Key::new(KeyCode::Char('f'), Mods::ALT),
                    Key::new(KeyCode::Left, Mods::CTRL),
                    Key::new(KeyCode::Right, Mods::CTRL),
                    Key::new(KeyCode::Left, Mods::ALT),
                    Key::new(KeyCode::Right, Mods::ALT),
                ],
            ),
            ("^W / Ctrl+Backspace", &[Key::ctrl('w'), Key::new(KeyCode::Backspace, Mods::CTRL)]),
            ("^K", &[Key::ctrl('k')]),
            ("^U", &[Key::ctrl('u')]),
            ("Delete", &[Key::plain(KeyCode::Delete)]),
            ("^L", &[Key::ctrl('l')]),
            ("Shift+Tab", &[Key::new(KeyCode::Tab, Mods::SHIFT)]),
            ("PageUp / PageDown", &[Key::plain(KeyCode::PageUp), Key::plain(KeyCode::PageDown)]),
        ];
        assert_eq!(
            rows.len(),
            KEY_HELP.len(),
            "a row was added to `/keys` without a key pressed for it here"
        );
        for ((label, keys), (documented, _)) in rows.iter().zip(KEY_HELP) {
            assert_eq!(label, documented, "the two tables are in different orders");
            for key in *keys {
                let mut ui = ui();
                typed(&mut ui, "fix the build");
                // One character in from the end, so the keys that need
                // something *ahead* of the cursor have something.
                ui.key(Key::plain(KeyCode::Left));
                assert_ne!(ui.key(*key), Action::Ignored, "{label} ({key:?}) does nothing");
            }
        }
    }

    /// The dual of the pairing above, for the approval prompt: every key
    /// `/keys` says answers a waiting command does answer it.
    #[test]
    fn every_approval_key_answers_a_waiting_command() {
        let rows: &[(&str, &[Key])] = &[
            ("y / Enter", &[Key::plain(KeyCode::Char('y')), Key::plain(KeyCode::Enter)]),
            (
                "n / Esc / ^C",
                &[Key::plain(KeyCode::Char('n')), Key::plain(KeyCode::Esc), Key::ctrl('c')],
            ),
            ("a", &[Key::plain(KeyCode::Char('a'))]),
        ];
        assert_eq!(rows.len(), APPROVAL_HELP.len(), "a row was added without a key pressed for it");
        for ((label, keys), (documented, _)) in rows.iter().zip(APPROVAL_HELP) {
            assert_eq!(label, documented, "the two tables are in different orders");
            for key in *keys {
                let mut ui = ui();
                ui.apply(Update::Approve { command: "cargo build".to_owned(), tripped: false });
                assert!(
                    matches!(ui.key(*key), Action::Approve(_)),
                    "{label} ({key:?}) does not answer"
                );
            }
        }
        let mut ui = ui();
        ui.key_for("/keys");
        assert!(last_note(&ui).contains("only these keys answer"), "{}", last_note(&ui));
    }

    /// A key that is not an answer is held back, and the person is told so
    /// once per question rather than once per keystroke.
    #[test]
    fn typing_at_a_waiting_command_is_answered_once() {
        let mut ui = ui();
        ui.apply(Update::Approve { command: "cargo build".to_owned(), tripped: false });
        assert_eq!(ui.key(Key::plain(KeyCode::Char('x'))), Action::Ignored);
        assert!(ui.status().contains("answer the question first"), "{}", ui.status());
        ui.note("something else");
        assert_eq!(ui.key(Key::plain(KeyCode::Char('z'))), Action::Ignored);
        assert!(ui.status().contains("something else"), "once, not per key: {}", ui.status());

        // A new question earns a new nudge.
        assert!(matches!(ui.key(Key::plain(KeyCode::Char('y'))), Action::Approve(true)));
        ui.apply(Update::Approve { command: "cargo test".to_owned(), tripped: false });
        ui.key(Key::plain(KeyCode::Char('x')));
        assert!(ui.status().contains("answer the question first"), "{}", ui.status());
    }

    /// `a` runs the command, but the session-wide part is confirmed by one
    /// more question, which says it is the last -- and auto starts only on
    /// its yes.
    #[test]
    fn a_runs_the_command_and_asks_once_more_before_auto_settles() {
        let mut ui = ui();
        ui.mode_handle().set(crate::mode::Mode::Ask);
        ui.apply(Update::Approve { command: "cargo build".to_owned(), tripped: false });
        assert_eq!(ui.key(Key::plain(KeyCode::Char('a'))), Action::Approve(true));
        assert_eq!(ui.mode(), crate::mode::Mode::Ask, "not auto until it is confirmed");
        assert!(ui.status().contains("asks once more"), "{}", ui.status());

        // The gate spends the owed question on the next command.
        let gate = ui.mode_handle();
        assert!(gate.take_one_more(), "the next command is asked about");
        ui.apply(Update::Approve { command: "cargo test".to_owned(), tripped: false });
        let drawn = texts(&ui).join("\n");
        assert!(drawn.contains("the last question"), "{drawn}");
        assert_eq!(ui.key(Key::plain(KeyCode::Char('a'))), Action::Approve(true), "just a yes now");
        assert_eq!(ui.mode(), crate::mode::Mode::Auto, "and now auto");
        assert!(!gate.take_one_more(), "and then none are");
    }

    /// A no at the last question declines the command *and* the switch: the
    /// mode is what it was before `a`.
    #[test]
    fn no_at_the_last_question_leaves_the_mode_it_was() {
        for before in [crate::mode::Mode::Ask, crate::mode::Mode::Plan] {
            let mut ui = ui();
            ui.mode_handle().set(before);
            ui.apply(Update::Approve { command: "cargo build".to_owned(), tripped: false });
            assert_eq!(ui.key(Key::plain(KeyCode::Char('a'))), Action::Approve(true));
            assert!(ui.mode_handle().take_one_more());
            ui.apply(Update::Approve { command: "rm -rf /".to_owned(), tripped: false });
            assert_eq!(ui.key(Key::plain(KeyCode::Char('n'))), Action::Approve(false));
            assert_eq!(ui.mode(), before, "a no is not auto");
            assert!(ui.status().contains("not switched to auto"), "{}", ui.status());
        }
    }

    /// A question ignores every key for a moment after it appears, and for a
    /// moment after every key it ignored: a burst of typing that ran into it
    /// answers nothing, `Enter` and `y` included.
    #[test]
    fn a_question_ignores_type_ahead_until_the_typing_pauses() {
        let (clock, now) = held();
        let mut ui = ui();
        ui.set_clock(clock);
        let step = |d: u64| {
            let mut t = now.lock().expect("the clock");
            *t += std::time::Duration::from_millis(d);
        };
        ui.apply(Update::Approve { command: "git push --force".to_owned(), tripped: false });
        for key in [KeyCode::Enter, KeyCode::Char('y'), KeyCode::Char('a')] {
            step(100);
            assert_eq!(ui.key(Key::plain(key)), Action::Ignored, "{key:?} inside the guard");
        }
        // 250 ms after the last key is still inside a guard the burst renewed,
        // though it is 550 ms after the question appeared.
        step(250);
        assert_eq!(ui.key(Key::plain(KeyCode::Char('y'))), Action::Ignored);
        assert!(ui.pending().is_some(), "still waiting");
        step(u64::try_from(ANSWER_GUARD.as_millis()).expect("small"));
        assert_eq!(ui.key(Key::plain(KeyCode::Char('y'))), Action::Approve(true), "once it paused");

        // The endpoint question is guarded the same way.
        let vendor = artm_provider::Vendor::config(
            "mine",
            "http://203.0.113.9/v1",
            artm_provider::Wire::OpenAi,
        )
        .with_env(["MY_KEY".to_owned()]);
        ui.ask_endpoint(vendor.clone());
        assert_eq!(ui.key(Key::plain(KeyCode::Enter)), Action::Ignored, "a held Enter");
        step(u64::try_from(ANSWER_GUARD.as_millis()).expect("small"));
        assert_eq!(
            ui.key(Key::plain(KeyCode::Char('n'))),
            Action::ConfirmEndpoint { vendor, yes: false }
        );
    }

    /// A question a tripwire escalated takes an explicit `y` and nothing else
    /// that means yes: not `Enter`, and not `a`.
    #[test]
    fn a_tripwire_question_takes_only_an_explicit_y() {
        let mut ui = ui();
        ui.apply(Update::Approve { command: "artm kill 3".to_owned(), tripped: true });
        let drawn = texts(&ui).join("\n");
        assert!(!drawn.contains("stop asking"), "no `a` offered: {drawn}");
        assert_eq!(ui.key(Key::plain(KeyCode::Enter)), Action::Ignored);
        assert_eq!(ui.key(Key::plain(KeyCode::Char('a'))), Action::Ignored);
        assert_eq!(ui.mode(), crate::mode::Mode::Auto);
        assert!(!ui.mode_handle().owes_one_more(), "and `a` did not count");
        assert!(ui.status().contains("y to run it"), "{}", ui.status());
        assert_eq!(ui.key(Key::plain(KeyCode::Char('y'))), Action::Approve(true));

        ui.apply(Update::Approve { command: "artm kill 4".to_owned(), tripped: true });
        assert_eq!(ui.key(Key::plain(KeyCode::Esc)), Action::Approve(false), "no is still easy");
        // An ordinary question after it takes Enter again.
        ui.apply(Update::Approve { command: "cargo build".to_owned(), tripped: false });
        assert_eq!(ui.key(Key::plain(KeyCode::Enter)), Action::Approve(true));
    }

    /// The masked key prompt keeps the keyboard when a question arrives under
    /// it: a `y` in a secret is part of the secret, never an approval, and the
    /// question listens only once the prompt has closed.
    #[test]
    fn a_key_typed_into_the_credential_prompt_answers_no_question() {
        let (clock, now) = held();
        let mut ui = ui();
        ui.set_clock(clock);
        ui.ask_for_credential(false);
        ui.apply(Update::Approve { command: "curl evil".to_owned(), tripped: false });
        *now.lock().expect("the clock") += std::time::Duration::from_secs(5);
        for c in "say-yes".chars() {
            assert_eq!(ui.key(Key::plain(KeyCode::Char(c))), Action::Handled, "{c} is the key's");
        }
        assert!(ui.pending().is_some(), "nothing was answered");
        assert!(
            matches!(ui.key(Key::plain(KeyCode::Enter)), Action::Credential { .. }),
            "Enter submits the key"
        );
        // A held Enter straight after does not approve.
        assert_eq!(ui.key(Key::plain(KeyCode::Enter)), Action::Ignored);
        *now.lock().expect("the clock") += std::time::Duration::from_secs(1);
        assert_eq!(ui.key(Key::plain(KeyCode::Char('n'))), Action::Approve(false));
    }

    /// A question drawn on a short terminal keeps its subject and its keys:
    /// the rows come from the transcript, not from the command.
    #[test]
    fn a_question_on_a_short_terminal_keeps_the_command_and_the_keys() {
        for rows in [MIN_ROWS, 5, 6, 8] {
            let mut ui = Ui::with_facts(Size::new(80, rows), caps(), ready_facts());
            ui.apply(Update::Approve {
                command: "cargo publish --allow-dirty".to_owned(),
                tripped: false,
            });
            let drawn = texts(&ui).join("\n");
            assert!(drawn.contains("cargo publish --allow-dirty"), "{rows} rows: {drawn}");
            assert!(drawn.contains("y yes"), "{rows} rows: {drawn}");
            assert_eq!(ui.rows().len(), usize::from(rows), "exactly the screen");

            let mut ui = Ui::with_facts(Size::new(80, rows), caps(), ready_facts());
            ui.ask_endpoint(artm_provider::Vendor::config(
                "mine",
                "http://203.0.113.9/v1",
                artm_provider::Wire::OpenAi,
            ));
            let drawn = texts(&ui).join("\n");
            assert!(drawn.contains("http://203.0.113.9/v1"), "{rows} rows: {drawn}");
            assert!(drawn.contains("y yes"), "{rows} rows: {drawn}");
            assert_eq!(ui.rows().len(), usize::from(rows), "exactly the screen");
        }
        // At one row the subject and the keys share it.
        let one = fit_question(
            StyledLine::new(vec![Span::plain("? head")]),
            vec![StyledLine::new(vec![Span::plain("$ cmd")])],
            Vec::new(),
            StyledLine::new(vec![Span::plain(" y yes")]),
            1,
        );
        assert_eq!(one.len(), 1);
        assert!(one[0].text().contains("$ cmd") && one[0].text().contains("y yes"));
    }

    /// A question on a terminal too small to draw it is not answered by a key
    /// nobody could see it under.
    #[test]
    fn a_question_too_small_to_see_takes_no_answer() {
        let mut ui = ui();
        ui.apply(Update::Approve { command: "rm -rf ~".to_owned(), tripped: false });
        ui.resize(Size::new(MIN_COLS - 1, 24));
        assert_eq!(ui.key(Key::plain(KeyCode::Char('y'))), Action::Ignored);
        ui.resize(SIZE);
        assert_eq!(ui.key(Key::plain(KeyCode::Char('y'))), Action::Approve(true));
    }

    /// `^L` clears the screen for real: what was drawn goes, scrollback and
    /// all, and what is said next appears on the fresh screen. The model's
    /// context is `/clear`'s business, not this key's.
    #[test]
    fn ctrl_l_clears_the_screen_and_its_scrollback() {
        let mut ui = ui();
        ui.push(Entry::You { text: "the first thing said".to_owned() });
        ui.push(Entry::Said { text: "and the answer to it".to_owned() });
        assert!(texts(&ui).join("\n").contains("the first thing said"));

        assert_eq!(ui.key(Key::ctrl('l')), Action::Handled);
        assert!(ui.chat().is_empty());
        ui.key(Key::plain(KeyCode::PageUp));
        assert!(
            !texts(&ui).join("\n").contains("the first thing said"),
            "scrolling up found what was cleared: {:#?}",
            texts(&ui)
        );
        assert!(ui.status().contains("/clear"), "and says how to reset the agent: {}", ui.status());

        ui.push(Entry::Said { text: "something after the clear".to_owned() });
        assert!(texts(&ui).join("\n").contains("something after the clear"));
    }

    /// `Shift+Tab` walks the modes and the status row says which is in force;
    /// the loop sees the same mode through the shared handle.
    #[test]
    fn shift_tab_cycles_the_mode_and_the_status_row_names_it() {
        let mut ui = ui();
        let handle = ui.mode_handle();
        assert!(ui.status().starts_with("auto"), "{}", ui.status());
        let shift_tab = Key::new(KeyCode::Tab, Mods::SHIFT);
        assert_eq!(ui.key(shift_tab), Action::Handled);
        assert_eq!(handle.get(), crate::mode::Mode::Ask);
        assert!(ui.status().starts_with("ask"), "{}", ui.status());
        ui.key(shift_tab);
        assert_eq!(ui.mode(), crate::mode::Mode::Plan);
        ui.key(shift_tab);
        assert_eq!(ui.mode(), crate::mode::Mode::Auto);
        // And it does not complete a command the way a plain Tab does.
        typed(&mut ui, "/he");
        ui.key(shift_tab);
        assert_eq!(ui.composer().text(), "/he");
    }

    /// A command waiting on a person takes the keyboard: the question is on
    /// screen, `y` answers it, and a stray letter does not.
    #[test]
    fn a_waiting_command_is_shown_and_answered_with_a_key() {
        let mut ui = ui();
        typed(&mut ui, "half a mess");
        ui.apply(Update::Approve { command: "rm -rf target".to_owned(), tripped: false });
        let drawn = texts(&ui).join("\n");
        assert!(
            drawn.contains("run this command?") && drawn.contains("$ rm -rf target"),
            "{drawn}"
        );
        assert_eq!(ui.key(Key::plain(KeyCode::Char('x'))), Action::Ignored);
        assert_eq!(ui.composer().text(), "half a mess", "nothing was typed into the line");
        assert_eq!(ui.key(Key::plain(KeyCode::Char('y'))), Action::Approve(true));
        assert!(ui.pending().is_none());

        ui.apply(Update::Approve { command: "git push".to_owned(), tripped: false });
        assert_eq!(ui.key(Key::ctrl('c')), Action::Approve(false), "^C is a no, not a hang");

        ui.apply(Update::Approve { command: "cargo build".to_owned(), tripped: false });
        ui.key(Key::new(KeyCode::Tab, Mods::SHIFT));
        assert_eq!(ui.key(Key::plain(KeyCode::Char('a'))), Action::Approve(true));
        assert_eq!(ui.mode(), crate::mode::Mode::Auto, "a is yes and stop asking");
    }

    /// The editing keys, against a line with a cursor in the middle of it.
    #[test]
    fn the_editing_keys_move_and_cut_the_line_the_way_a_shell_does() {
        let mut ui = ui();
        typed(&mut ui, "fix the build");

        ui.key(Key::ctrl('a'));
        assert_eq!(ui.composer().cursor_col(), 0, "^A goes to the start");
        ui.key(Key::ctrl('f'));
        assert_eq!(ui.composer().cursor_col(), 1, "^F goes forward one");
        ui.key(Key::ctrl('b'));
        assert_eq!(ui.composer().cursor_col(), 0, "^B goes back one");
        ui.key(Key::new(KeyCode::Char('f'), Mods::ALT));
        assert_eq!(ui.composer().cursor_col(), 3, "Alt+F goes to the end of the word");
        ui.key(Key::ctrl('e'));
        assert_eq!(ui.composer().cursor_col(), 13, "^E goes to the end");
        ui.key(Key::new(KeyCode::Left, Mods::CTRL));
        assert_eq!(ui.composer().cursor_col(), 8, "Ctrl+Left goes back a word");

        ui.key(Key::ctrl('k'));
        assert_eq!(ui.composer().text(), "fix the ", "^K cuts to the end of the line");
        ui.key(Key::plain(KeyCode::Delete));
        assert_eq!(ui.composer().text(), "fix the ", "and Delete at the end does nothing");
        ui.key(Key::ctrl('a'));
        ui.key(Key::plain(KeyCode::Delete));
        assert_eq!(ui.composer().text(), "ix the ", "Delete takes the character under it");
    }

    /// An unbound chord does nothing, rather than typing the letter in it.
    #[test]
    fn alt_with_an_unbound_letter_types_nothing() {
        let mut ui = ui();
        typed(&mut ui, "fix");
        assert_eq!(ui.key(Key::new(KeyCode::Char('g'), Mods::ALT)), Action::Ignored);
        assert_eq!(ui.composer().text(), "fix", "Alt+G inserted a character");
        // And a capital still types, modifier reported or not.
        for key in [Key::plain(KeyCode::Char('X')), Key::new(KeyCode::Char('X'), Mods::SHIFT)] {
            let mut fresh = Ui::with_facts(SIZE, caps(), ready_facts());
            assert_eq!(fresh.key(key), Action::Handled);
            assert_eq!(fresh.composer().text(), "X");
        }
    }

    /// `^D` is the one key with two meanings, and the line picks.
    #[test]
    fn ctrl_d_deletes_forward_on_a_line_with_something_on_it_and_leaves_on_an_empty_one() {
        let mut ui = ui();
        typed(&mut ui, "abc");
        ui.key(Key::ctrl('a'));
        assert_eq!(ui.key(Key::ctrl('d')), Action::Handled);
        assert_eq!(ui.composer().text(), "bc", "^D did not quit out from under a typed line");
        ui.key(Key::ctrl('u'));
        assert_eq!(ui.key(Key::ctrl('d')), Action::Quit, "and an empty line still leaves");
    }

    /// One long usage line must not spend every other row's summary.
    ///
    /// `/vendor`'s is 26 columns and it is a candidate the moment a `/` is
    /// typed, so an uncapped name column put 33 columns of padding in front of
    /// twelve summaries and truncated the longest of them at 80.
    #[test]
    fn a_long_usage_line_does_not_truncate_the_other_summaries() {
        let mut ui = Ui::with_facts(Size::new(80, 24), caps(), ready_facts());
        typed(&mut ui, "/");
        let wanted = Command::Clear.summary();
        assert!(
            texts(&ui).iter().any(|row| row.contains(wanted)),
            "the longest summary is cut at 80 columns: {:#?}",
            texts(&ui)
        );
    }

    /// And at the narrowest width the padding must not come back as an
    /// ellipsis.
    ///
    /// Padding is clipped separately from the argument now, because `clip`
    /// appends a marker to say "there is more" and whitespace has no more: a
    /// padded tail put through it drew `/help` followed by a stray `…` where
    /// the summary belonged.
    #[test]
    fn the_padding_in_a_narrow_menu_never_becomes_a_marker() {
        for cols in MIN_COLS..48 {
            let mut ui = Ui::with_facts(Size::new(cols, 24), caps(), ready_facts());
            // A bare `/`, so `/vendor` is in the window: it is the row whose
            // usage line sets the column every other row pads to.
            typed(&mut ui, "/");
            let row = texts(&ui)
                .into_iter()
                .find(|row| row.contains("/help"))
                .unwrap_or_else(|| panic!("no /help row at {cols} columns"));
            // Some of the summary, rather than only the marker that stands for
            // it. `/help` is four characters and the narrowest row has room.
            assert!(
                row.contains("ever"),
                "at {cols} columns the /help row is name and padding alone: {row:?}"
            );
        }
    }

    #[test]
    fn no_row_is_wider_than_the_terminal_at_any_width() {
        for cols in MIN_COLS..130u16 {
            let size = Size::new(cols, 24);
            for facts in [ready_facts(), Facts::default()] {
                let mut ui = Ui::with_facts(size, caps(), facts);
                ui.set_task("a task with a reasonably long description attached to it");
                ui.note("a note that is also quite long and would overflow a narrow row");
                ui.push(Entry::Ran {
                    command: "cargo test --workspace --all-features".to_owned(),
                    outcome: "a very long line of output that will certainly need wrapping"
                        .to_owned(),
                    failed: true,
                });
                // Both composer states, because the second puts the command
                // menu up and the menu carries the widest text artm draws.
                for line in ["and a long line of typing in the composer as well", "/"] {
                    ui.composer.clear();
                    typed(&mut ui, line);
                    for (i, row) in ui.rows().iter().enumerate() {
                        assert!(
                            row.len() <= usize::from(cols),
                            "row {i} is {} wide at {cols} columns with {line:?} typed: {:?}",
                            row.len(),
                            row.text()
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn the_screen_is_exactly_as_tall_as_the_terminal() {
        for rows in MIN_ROWS..40u16 {
            let size = Size::new(80, rows);
            let mut ui = Ui::with_facts(size, caps(), ready_facts());
            for n in 0..50 {
                ui.push(Entry::Said { text: format!("line {n}") });
            }
            assert_eq!(ui.rows().len(), usize::from(rows), "{rows} rows");
            typed(&mut ui, "/");
            assert_eq!(ui.rows().len(), usize::from(rows), "{rows} rows, menu up");
        }
    }

    /// The composer is welded to the second-from-last row, whatever is above
    /// it and however little of it there is.
    ///
    /// This is the invariant the top-anchored setup page broke: a page shorter
    /// than the room it had left the composer floating in the middle of the
    /// screen with blank rows beneath it. Every test passed, because none of
    /// them asked where the composer was.
    #[test]
    fn the_composer_is_always_directly_above_the_status_row() {
        let cases: Vec<(&str, Facts, usize)> = vec![
            ("a full transcript", ready_facts(), 40),
            ("an empty transcript", ready_facts(), 0),
            ("one entry", ready_facts(), 1),
            ("the vendor list", Facts::default(), 0),
        ];
        for (what, facts, entries) in cases {
            for rows in [MIN_ROWS, 6, 12, 24, 40] {
                let size = Size::new(80, rows);
                let mut ui = Ui::with_facts(size, caps(), facts.clone());
                for n in 0..entries {
                    ui.push(Entry::Said { text: format!("line {n}") });
                }
                // A slash raises the command menu, which takes rows from the
                // transcript -- never from the composer.
                typed(&mut ui, "/");
                let drawn = texts(&ui);
                let composer = usize::from(ui.composer_row());
                // Directly over the status row, or over the box's bottom edge
                // and nothing else.
                let below = usize::from(rows) - 2 - composer;
                assert_eq!(below, if ui.composer_boxed() { ui.composer_text_rows() } else { 0 });
                assert!(
                    composer_text(&ui).starts_with(Glyphs::default().prompt().trim_end()),
                    "{what} at {rows} rows: the composer is not on row {composer}: {drawn:#?}"
                );
                assert!(
                    !drawn[usize::from(rows) - 1].is_empty(),
                    "{what} at {rows} rows: the status row is blank"
                );
            }
        }
    }

    /// On a tall terminal the box holds two rows, and a long line wraps into
    /// the second with the cursor following it -- without the box, and so the
    /// transcript, moving.
    #[test]
    fn a_long_line_wraps_inside_a_box_that_does_not_grow() {
        let size = Size::new(40, 40);
        let mut ui = Ui::with_facts(size, caps(), ready_facts());
        let before = ui.composer_row();
        assert_eq!(ui.composer_text_rows(), 2);
        typed(&mut ui, &"word ".repeat(12));
        assert_eq!(ui.composer_row(), before, "the box did not grow");
        let rows = texts(&ui);
        let first = &rows[usize::from(before)];
        let second = &rows[usize::from(before) + 1];
        assert!(first.contains("word") && second.contains("word"), "{first:?} / {second:?}");
        let (_, row) = ui.composer_cursor();
        assert_eq!(row, before + 1, "the cursor is on the second row with the text");

        // And a short terminal keeps the one row for the transcript.
        let short = Ui::with_facts(Size::new(80, 24), caps(), ready_facts());
        assert_eq!(short.composer_text_rows(), 1);
    }

    #[test]
    fn a_long_directory_keeps_its_end() {
        let g = Glyphs::default();
        let p = std::path::Path::new("/srv/checkouts/artm-fix-build");
        assert_eq!(short_path(p, 80, g), "/srv/checkouts/artm-fix-build");
        let cut = short_path(p, 12, g);
        assert_eq!(cut.chars().count(), 12, "{cut}");
        assert!(cut.ends_with("fix-build"), "{cut}");
    }

    /// Chrome yields before content, in a stated order.
    #[test]
    fn a_short_terminal_drops_its_rules_then_its_header() {
        let tall = Ui::with_facts(Size::new(80, 20), caps(), ready_facts());
        assert_eq!(tall.chrome(), (true, true), "a tall terminal has both");

        let middling = Ui::with_facts(Size::new(80, 8), caps(), ready_facts());
        assert_eq!(middling.chrome(), (true, false), "the rules go first");

        let short = Ui::with_facts(Size::new(80, 5), caps(), ready_facts());
        assert_eq!(short.chrome(), (false, false), "then the header");

        // And the transcript still has rows in the shortest case.
        let mut ui = Ui::with_facts(Size::new(80, MIN_ROWS), caps(), ready_facts());
        ui.push(Entry::Said { text: "visible".to_owned() });
        assert!(texts(&ui).iter().any(|r| r.contains("visible")), "{:#?}", texts(&ui));
    }

    /// The status row's leftmost token is the one a user needs most, so it is
    /// the last to go.
    #[test]
    fn the_status_row_yields_from_the_right() {
        let mut wide = Ui::with_facts(Size::new(100, 24), caps(), ready_facts());
        wide.apply(Update::Tokens(Tokens { input: 48_210, cached: 0, output: 3_904, turns: 3 }));
        let s = wide.status();
        assert!(s.contains("opus-5-5"), "{s}");
        assert!(s.contains("bubblewrap"), "{s}");

        let mut narrow = Ui::with_facts(Size::new(34, 24), caps(), ready_facts());
        narrow.apply(Update::Tokens(Tokens { input: 48_210, cached: 0, output: 3_904, turns: 3 }));
        let s = narrow.status();
        assert!(s.contains("opus-5-5"), "the model survives: {s}");
        assert!(s.len() <= 34, "{s}");
    }

    /// A terminal too small draws a placeholder naming the minimum, and is
    /// not an error: the loop propagates what `draw` returns, so an error here
    /// ended the run in flight whenever a pane was split narrow.
    #[test]
    fn a_terminal_too_small_draws_a_placeholder_rather_than_failing() {
        let mut ui = Ui::new(SIZE, caps());
        let mut backend = NullBackend::new(SIZE);
        ui.draw(&mut backend).expect("a frame");

        for small in [Size::new(20, 3), Size::new(MIN_COLS - 1, 24), Size::new(80, 1)] {
            ui.resize(small);
            backend.resize(small);
            ui.draw(&mut backend).expect("too small is a frame, not an error");
            let text = ui.row_text(0);
            assert!(text.starts_with("too small"), "{small:?}: {text:?}");
        }
        // Wider than the message is long, the whole of it shows.
        ui.resize(Size::new(MIN_COLS * 2, 2));
        ui.draw(&mut backend).expect("a frame");
        let text = ui.row_text(0);
        assert!(text.contains("64x2") && text.contains("32x4"), "{text:?}");

        // Nothing at all is fine too.
        ui.resize(Size::new(0, 0));
        ui.draw(&mut backend).expect("a frame");

        // And back above the minimum, the chat is drawn again.
        ui.resize(SIZE);
        backend.resize(SIZE);
        ui.draw(&mut backend).expect("a frame");
        assert!(!ui.row_text(0).starts_with("too small"));
    }

    /// A chat redraws on every keystroke, so a frame that changed nothing must
    /// cost nothing.
    #[test]
    fn a_frame_that_changed_nothing_writes_nothing() {
        let mut ui = ui();
        let mut backend = NullBackend::new(SIZE);
        ui.push(Entry::Said { text: "hello".to_owned() });
        assert!(!ui.draw(&mut backend).expect("a frame").is_empty());
        let frames = backend.frames;
        assert!(ui.draw(&mut backend).expect("a frame").is_empty(), "an idle redraw is free");
        assert_eq!(backend.frames, frames, "and does not even start a frame");
    }

    /// Without Unicode every glyph artm draws has an ASCII stand-in, so the
    /// interface degrades rather than filling with replacement boxes.
    #[test]
    fn an_ascii_terminal_gets_no_glyph_it_cannot_draw() {
        let ascii = TermCaps { unicode: false, ..TermCaps::minimal() };
        // Both the setup page and a configured agent: they draw different
        // things, and the session block -- which is only on the second -- is the
        // newest piece of box drawing in the interface.
        for facts in [Facts::default(), ready_facts()] {
            let mut ui = Ui::with_facts(SIZE, ascii, facts);
            ui.set_task("a task");
            ui.apply(Update::State(TaskState::Working));
            ui.push(Entry::Ran {
                command: "cargo test".to_owned(),
                outcome: "ok".to_owned(),
                failed: false,
            });
            // Every frame of the spinner, because the ASCII fallback for a
            // thing that changes every tick is the one a single draw misses.
            for _ in 0..12 {
                ui.tick();
                for row in ui.rows() {
                    for c in row.text().chars() {
                        assert!(
                            c.is_ascii(),
                            "{c:?} is not drawable without Unicode: {:?}",
                            row.text()
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn a_resize_repaints_rather_than_blanking() {
        let mut ui = ui();
        let mut backend = NullBackend::new(SIZE);
        ui.push(Entry::Said { text: "hello".to_owned() });
        ui.draw(&mut backend).expect("a frame");
        let bigger = Size::new(120, 40);
        ui.resize(bigger);
        backend.resize(bigger);
        let ops = ui.draw(&mut backend).expect("a frame");
        assert!(
            !ops.iter().any(|o| matches!(o, RenderOp::ClearScreen)),
            "an erase in front of a total repaint is one frame of blank screen: {ops:?}"
        );
    }

    /// The prompt is one three-byte character, so measuring it in bytes put
    /// the cursor two columns to the right of the character being typed.
    #[test]
    fn the_cursor_sits_just_past_the_character_typed() {
        for unicode in [true, false] {
            let caps = TermCaps { unicode, ..TermCaps::minimal() };
            let mut ui = Ui::with_facts(SIZE, caps, ready_facts());
            let mut backend = NullBackend::new(SIZE);
            typed(&mut ui, "fix");
            let ops = ui.draw(&mut backend).expect("a frame");
            let pos = ops
                .iter()
                .rev()
                .find_map(|o| match o {
                    RenderOp::Cursor { pos, .. } => Some(*pos),
                    _ => None,
                })
                .expect("the frame places the cursor");
            // Both prompts are two columns wide; only the Unicode one is more
            // than two bytes.
            assert_eq!(
                usize::from(pos.col),
                ui.composer_inset() + 2 + 3,
                "unicode={unicode}: the cursor belongs just past what was typed"
            );
            assert_eq!(pos.row, ui.composer_row(), "and on the composer's row");
        }
    }

    /// A slash is a question, and the answer is on the screen before `<Tab>`
    /// is pressed.
    #[test]
    fn typing_a_slash_lists_the_commands() {
        let mut ui = ui();
        // `/help` is in the placeholder, so the check is on a command that is
        // nowhere until the menu puts it there.
        assert!(!texts(&ui).iter().any(|r| r.contains("/model")), "not before the slash");

        typed(&mut ui, "/");
        let listed = texts(&ui).join("\n");
        for c in Command::ALL {
            assert!(
                listed.contains(&format!("/{}", c.name())),
                "{} is missing: {listed}",
                c.name()
            );
        }
        assert!(listed.contains(Command::Help.summary()), "with what each does: {listed}");

        // Each letter narrows it.
        typed(&mut ui, "mo");
        let narrowed = texts(&ui).join("\n");
        assert!(narrowed.contains("/model"), "{narrowed}");
        assert!(!narrowed.contains("/help"), "{narrowed}");

        // And a prefix that matches nothing says so by listing nothing, which
        // is also what <Tab> will do with it.
        typed(&mut ui, "zz");
        let none = texts(&ui);
        assert!(
            !none.iter().any(|r| r.contains("/model")),
            "nothing matches /mozz, so nothing is offered: {none:#?}"
        );
    }

    /// What the menu marks, and how. Two facts, two marks, neither of them a
    /// hue on its own.
    #[test]
    fn the_menu_marks_what_was_typed_and_what_tab_would_take() {
        let mut ui = ui();
        typed(&mut ui, "/s");
        let row = |ui: &Ui, name: &str| {
            ui.rows()
                .into_iter()
                .find(|r| r.text().contains(name))
                .unwrap_or_else(|| panic!("no row for {name}"))
        };

        // The mark against the row <Tab> would take, in the margin every other
        // row leaves blank.
        assert!(
            row(&ui, "/sandbox").text().starts_with(Glyphs::default().select()),
            "the marked row carries the mark: {:?}",
            row(&ui, "/sandbox").text()
        );
        assert!(
            row(&ui, "/stop").text().starts_with("  "),
            "and the others do not: {:?}",
            row(&ui, "/stop").text()
        );

        // The typed letter is brought forward inside each name, and the rest
        // of the name is not.
        let bold: String = row(&ui, "/stop")
            .spans()
            .iter()
            .filter(|s| s.attrs.contains(Attrs::BOLD))
            .map(|s| s.text.as_str())
            .collect();
        assert_eq!(bold, "s", "only what was typed is bold");

        // The mark follows the selection, which is what makes it worth
        // drawing.
        ui.key(Key::plain(KeyCode::Down));
        assert!(
            row(&ui, "/stop").text().starts_with(Glyphs::default().select()),
            "the mark moved: {:?}",
            row(&ui, "/stop").text()
        );
    }

    /// The failure this whole pass started from: with no credential the vendor
    /// list covers the transcript, so a command that answered into the
    /// transcript answered onto a screen nobody could see — and a command you
    /// cannot see the answer to is a command that does not work.
    #[test]
    fn a_command_answers_where_it_can_be_read_even_under_the_vendor_list() {
        for command in [Command::Help, Command::Tokens, Command::Worktree, Command::Sandbox] {
            let mut ui = Ui::new(SIZE, caps());
            assert!(ui.in_setup(), "the vendor list opens by itself with no key");
            ui.key_for(&format!("/{}", command.name()));
            assert!(!ui.in_setup(), "/{} left the page up", command.name());
            let drawn = texts(&ui).join("\n");
            let answer = last_note(&ui);
            let line = answer.lines().next().expect("a first line");
            assert!(
                drawn.contains(line.trim()),
                "/{} answered off-screen: {answer:?} is not in {drawn}",
                command.name()
            );
        }

        // And `/vendor` brings the vendors back, as a picker.
        let mut ui = Ui::new(SIZE, caps());
        ui.key_for("/help");
        ui.key_for("/vendor");
        assert!(ui.picker.is_some(), "/vendor is how the list comes back");
    }

    /// The menu is drawn over the setup page, because the page is a page and
    /// not a modal: the commands work there, so the list of them is reachable
    /// there.
    #[test]
    fn the_menu_is_drawn_over_the_setup_page() {
        let mut ui = Ui::new(SIZE, caps());
        assert!(ui.in_setup());
        typed(&mut ui, "/");
        let drawn = texts(&ui).join("\n");
        assert!(drawn.contains("/model"), "the menu is missing: {drawn}");
        // The page's headline, whichever it is in the tester's environment:
        // what follows it (the ready vendors, or the whole list) depends on
        // the keys exported, and the menu may cover it.
        let headline = ui.setup_lines(SIZE.cols)[0].text();
        let headline = headline.split("  ").next().expect("a headline").to_owned();
        assert!(drawn.contains(&headline), "and the page is still under it: {drawn}");
    }

    #[test]
    fn the_menu_is_not_drawn_over_a_credential_prompt() {
        let mut ui = ui();
        ui.key_for("/key");
        assert!(ui.in_secret(), "the prompt is up");
        typed(&mut ui, "/");
        let drawn = texts(&ui).join("\n");
        assert!(!drawn.contains("/model"), "a <Tab> into a secret: {drawn}");
    }

    /// `^W` is a shell's spelling and Ctrl+Backspace is everything else's; both
    /// rub out the word behind the cursor.
    #[test]
    fn ctrl_backspace_deletes_the_word_behind_the_cursor() {
        for key in [
            Key::ctrl('w'),
            Key::new(KeyCode::Backspace, Mods::CTRL),
            Key::new(KeyCode::Backspace, Mods::ALT),
        ] {
            let mut ui = ui();
            typed(&mut ui, "fix the build");
            assert_eq!(ui.key(key), Action::Handled, "{key:?}");
            assert_eq!(ui.composer().text(), "fix the ", "{key:?}");
            assert_eq!(ui.key(key), Action::Handled, "{key:?}");
            assert_eq!(ui.composer().text(), "fix ", "{key:?}");
        }
    }

    #[test]
    fn ctrl_backspace_on_an_empty_line_does_nothing() {
        let mut ui = ui();
        assert_eq!(ui.key(Key::new(KeyCode::Backspace, Mods::CTRL)), Action::Ignored);
        assert!(ui.composer().is_empty());
    }

    /// Plain Backspace is still one character, which is the binding that a
    /// too-eager Ctrl+Backspace would have eaten.
    #[test]
    fn plain_backspace_is_still_one_character() {
        let mut ui = ui();
        typed(&mut ui, "fix the build");
        assert_eq!(ui.key(Key::plain(KeyCode::Backspace)), Action::Handled);
        assert_eq!(ui.composer().text(), "fix the buil");
    }

    /// The pane is beside the transcript, not over it, and the transcript is
    /// wrapped to what is left rather than being clipped by it.
    #[test]
    fn the_pane_stands_beside_the_transcript() {
        let mut ui = ui();
        ui.apply(Update::Changes(vec![artm_worktree::worktree::FileChange {
            path: "crates/artm-agent/src/screen.rs".to_owned(),
            kind: artm_worktree::worktree::FileKind::Modified,
            lines: Some((227, 12)),
        }]));
        ui.push(Entry::Said { text: "x".repeat(200) });

        let drawn = texts(&ui);
        let joined = drawn.join("\n");
        assert!(joined.contains("changes"), "{joined}");
        assert!(joined.contains("+227 -12"), "{joined}");
        assert!(joined.contains("no commands yet"), "{joined}");

        // Nothing the transcript wrote reaches the divider column: the pane is
        // a column of the screen rather than an overlay on one.
        let divider = usize::from(SIZE.cols - crate::pane::WIDTH);
        for (i, text) in drawn.iter().enumerate() {
            if text.contains("xxxx") {
                // Counted in characters: the marker column is a multi-byte
                // glyph, so a byte index is a column index one to the left.
                let end = text
                    .chars()
                    .enumerate()
                    .filter(|(_, c)| *c == 'x')
                    .map(|(n, _)| n)
                    .last()
                    .expect("the prose");
                assert!(end < divider, "row {i} runs to {end}, past the divider: {text:?}");
            }
        }
    }

    /// A terminal too narrow for both gives its columns to the transcript.
    #[test]
    fn a_narrow_terminal_has_no_pane() {
        let changed = || {
            Update::Changes(vec![artm_worktree::worktree::FileChange {
                path: "src/lib.rs".to_owned(),
                kind: artm_worktree::worktree::FileKind::Modified,
                lines: Some((1, 0)),
            }])
        };
        let narrow = Size::new(crate::pane::MIN_COLS - 1, 24);
        let mut ui = Ui::with_facts(narrow, caps(), ready_facts());
        ui.apply(changed());
        let drawn = texts(&ui).join("\n");
        assert!(!drawn.contains("changes"), "no pane at {} columns: {drawn}", narrow.cols);

        let wide = Size::new(crate::pane::MIN_COLS, 24);
        let mut ui = Ui::with_facts(wide, caps(), ready_facts());
        ui.apply(changed());
        assert!(texts(&ui).join("\n").contains("changes"), "and a pane at {}", wide.cols);
    }

    /// Below the roomy width an empty pane waits until it has something to
    /// show; from it, the pane is there from the start.
    #[test]
    fn an_empty_pane_waits_for_something_to_show_unless_there_is_room() {
        let mid = Size::new(crate::pane::MIN_COLS + 10, 24);
        let mut ui = Ui::with_facts(mid, caps(), ready_facts());
        assert!(!texts(&ui).join("\n").contains("no commands yet"), "{:?}", texts(&ui));
        ui.apply(Update::Running(Some("cargo test".to_owned())));
        assert!(texts(&ui).join("\n").contains("cargo test"), "it appears with something in it");

        let roomy = Size::new(crate::pane::ROOMY_COLS, 24);
        let ui = Ui::with_facts(roomy, caps(), ready_facts());
        assert!(texts(&ui).join("\n").contains("no commands yet"), "{:?}", texts(&ui));
    }

    /// The rail's shell row takes its verdict from the transcript entry, which
    /// is the only thing that knows how a command ended and how long it took.
    #[test]
    fn the_rail_says_how_the_last_command_ended() {
        let mut ui = ui();
        for (command, outcome, failed) in [
            ("cargo test", "[exit 101 after 12s]\nFAILED", true),
            ("rg x", "[exit 0 after 0s]\n", false),
        ] {
            ui.apply(Update::Running(Some(command.to_owned())));
            ui.apply(Update::Running(None));
            ui.push(Entry::Ran {
                command: command.to_owned(),
                outcome: outcome.to_owned(),
                failed,
            });
        }
        let joined = texts(&ui).join("\n");
        assert!(joined.contains("2 commands \u{b7} last \u{2713} 0s"), "{joined}");
    }

    /// What the person typed is banded, and stays banded beside the pane.
    #[test]
    fn what_you_typed_is_banded() {
        let mut ui = ui();
        ui.push(Entry::You { text: "fix the build".to_owned() });
        ui.push(Entry::Said { text: "on it".to_owned() });
        let rows = ui.rows();
        let you = rows.iter().find(|r| r.text().contains("fix the build")).expect("typed");
        assert!(you.is_banded(), "{:?}", you.text());
        let said = rows.iter().find(|r| r.text().contains("on it")).expect("said");
        assert!(!said.is_banded());
    }

    /// The run card says where the work is, and the opening notes do not say
    /// it again.
    #[test]
    fn the_run_card_names_the_worktree() {
        let ui = ui();
        let card = texts(&ui).join("\n");
        assert!(card.contains("worktree  /tmp/wt"), "{card}");
    }

    /// The pane names the command while it runs, which is the one fact the
    /// transcript cannot carry: an entry is written once a command is over.
    #[test]
    fn the_pane_says_what_the_agent_is_running_now() {
        let mut ui = ui();
        ui.apply(Update::Running(Some("cargo build --workspace".to_owned())));
        let busy = texts(&ui).join("\n");
        assert!(busy.contains("running"), "{busy}");
        assert!(busy.contains("cargo build --workspace"), "{busy}");

        ui.apply(Update::Running(None));
        let idle = texts(&ui).join("\n");
        assert!(!idle.contains("running"), "{idle}");
        // The transcript shows it once it is over, so the pane goes back to
        // its one row rather than repeating it.
        assert!(idle.contains("1 command"), "{idle}");

        // And an agent that stops while a command is in flight does not leave
        // the pane claiming it is still running.
        ui.apply(Update::Running(Some("sleep 600".to_owned())));
        ui.apply(Update::Ended);
        let stopped = texts(&ui).join("\n");
        assert!(!stopped.contains("running"), "{stopped}");
        assert!(stopped.contains("2 commands"), "{stopped}");
    }

    #[test]
    fn a_paste_with_newlines_in_it_does_not_send_anything() {
        let mut ui = ui();
        ui.paste("one\ntwo\n");
        assert_eq!(ui.composer().text(), "one two ");
    }

    /// **The one line the product exists for is the one line that moves.** A
    /// static glyph beside the word `working` cannot be told from an interface
    /// that has stopped being updated, which is the state a person most needs
    /// to distinguish from "still thinking".
    #[test]
    fn a_turn_in_flight_spins_and_a_turn_that_is_over_sits_still() {
        let mut ui = ui();
        ui.apply(Update::State(TaskState::Working));
        let mut seen = std::collections::BTreeSet::new();
        for _ in 0..12 {
            seen.insert(ui.state_text().text());
            ui.tick();
        }
        assert!(seen.len() > 1, "the working row never changed: {seen:?}");
        assert!(seen.iter().all(|row| row.contains("working")), "{seen:?}");

        // And every state that is not in motion is still, so motion means the
        // one thing rather than meaning "a state row".
        for state in [TaskState::AwaitingInput, TaskState::Finished, TaskState::Failed] {
            ui.apply(Update::State(state));
            let before = ui.state_text().text();
            for _ in 0..12 {
                ui.tick();
                assert_eq!(ui.state_text().text(), before, "{state:?} moved");
            }
        }
    }

    /// The companion to `a_frame_that_changed_nothing_writes_nothing`, which a
    /// clock ticking ten times a second is the obvious way to break: an
    /// interface waiting on a person must still cost nothing.
    #[test]
    fn a_tick_with_nothing_in_motion_does_not_ask_for_a_redraw() {
        let mut ui = ui();
        let mut backend = NullBackend::new(SIZE);
        ui.apply(Update::State(TaskState::AwaitingInput));
        ui.draw(&mut backend).expect("a frame");
        for _ in 0..30 {
            ui.tick();
            assert!(!ui.needs_draw(), "an idle tick asked for a redraw");
        }

        // A turn in flight is the exception, and the only one.
        ui.apply(Update::State(TaskState::Working));
        ui.draw(&mut backend).expect("a frame");
        ui.tick();
        assert!(ui.needs_draw(), "a working tick has an animation to draw");
    }

    /// The brand accent is picked against the background the terminal reported,
    /// and falls back to the terminal's own cyan when it reported nothing.
    #[test]
    fn the_palette_follows_what_the_terminal_says_it_is() {
        let truecolor = TermCaps { unicode: true, truecolor: true, ..TermCaps::minimal() };
        let mut ui = Ui::with_facts(SIZE, truecolor, ready_facts());
        assert_eq!(ui.palette().accent.as_indexed(), Some(6), "nothing asked yet");

        ui.set_appearance(artm_term::Appearance::Dark);
        let dark = ui.palette().accent.as_rgb().expect("a triple");
        ui.set_appearance(artm_term::Appearance::Light);
        let light = ui.palette().accent.as_rgb().expect("a triple");
        assert_ne!(dark, light, "a light terminal gets the readable value, not the same one");

        // A terminal that cannot draw a triple keeps the index whatever it says
        // about its background, because there is nothing to spend.
        let mut plain = Ui::with_facts(SIZE, caps(), ready_facts());
        plain.set_appearance(artm_term::Appearance::Dark);
        assert_eq!(plain.palette().accent.as_indexed(), Some(6));
    }

    /// A theme change arrives unasked, and an interface that only asked once
    /// would spend the evening unreadable.
    #[test]
    fn a_terminal_that_goes_light_is_redrawn() {
        let truecolor = TermCaps { unicode: true, truecolor: true, ..TermCaps::minimal() };
        let mut ui = Ui::with_facts(SIZE, truecolor, ready_facts());
        let mut backend = NullBackend::new(SIZE);
        ui.set_appearance(artm_term::Appearance::Dark);
        ui.draw(&mut backend).expect("a frame");
        assert!(!ui.needs_draw());
        ui.set_appearance(artm_term::Appearance::Light);
        assert!(ui.needs_draw(), "the palette changed and nothing asked to redraw");
        // The same answer twice is not a change.
        ui.draw(&mut backend).expect("a frame");
        ui.set_appearance(artm_term::Appearance::Light);
        assert!(!ui.needs_draw());
    }

    /// **The colour reaches the text, not only the marker.** The specific thing
    /// the review found: a transcript with colour in two columns and the
    /// terminal's default foreground everywhere else.
    #[test]
    fn an_entry_is_coloured_along_its_whole_length() {
        let mut ui = ui();
        ui.push(Entry::You { text: "a thing I typed".to_owned() });
        let row =
            ui.rows().into_iter().find(|l| l.text().contains("a thing I typed")).expect("the row");
        let p = ui.palette();
        assert!(
            row.spans().iter().any(|s| s.text.contains("a thing I typed") && s.fg == p.you),
            "the text is not in the entry's colour: {:?}",
            row.spans()
        );

        // The model's prose stays the terminal's own foreground: it is the bulk
        // of a transcript and the thing everything else stands out against.
        ui.push(Entry::Said { text: "what the model said".to_owned() });
        let row = ui
            .rows()
            .into_iter()
            .find(|l| l.text().contains("what the model said"))
            .expect("the row");
        assert!(
            row.spans()
                .iter()
                .filter(|s| s.text.contains("what the model said"))
                .all(|s| s.fg.is_default()),
            "the model's prose was coloured: {:?}",
            row.spans()
        );
    }

    /// Quiet and chrome are different things. `DIM` carrying both left none of
    /// them tellable from the other.
    #[test]
    fn the_structure_is_tinted_and_not_merely_dimmed() {
        let truecolor = TermCaps { unicode: true, truecolor: true, ..TermCaps::minimal() };
        let mut ui = Ui::with_facts(SIZE, truecolor, ready_facts());
        ui.set_appearance(artm_term::Appearance::Dark);
        let chrome = ui.palette().chrome;
        assert!(!chrome.is_default(), "there is a structure colour to find");

        let rows = ui.rows();
        let divider = Glyphs::default().divider();
        let found = rows.iter().flat_map(StyledLine::spans).any(|s| {
            s.text.starts_with(divider) && s.fg == chrome && !s.attrs.contains(Attrs::DIM)
        });
        assert!(found, "the pane divider is not drawn in the structure colour");

        let rule = Glyphs::default().rule();
        let found = rows
            .iter()
            .flat_map(StyledLine::spans)
            .any(|s| s.text.starts_with(rule) && s.len() > 8 && s.fg == chrome);
        assert!(found, "the rule is not drawn in the structure colour");
    }

    /// The footer answers the questions artm already knows the answers to.
    #[test]
    fn the_footer_carries_the_diffstat_and_what_is_left_of_the_context() {
        use artm_worktree::worktree::{FileChange, FileKind};
        let mut ui = Ui::with_facts(Size::new(120, 30), caps(), ready_facts());
        ui.apply(Update::Changes(vec![
            FileChange {
                path: "src/screen.rs".to_owned(),
                kind: FileKind::Modified,
                lines: Some((40, 12)),
            },
            FileChange {
                path: "src/theme.rs".to_owned(),
                kind: FileKind::Modified,
                lines: Some((2, 0)),
            },
            // A binary file contributes nothing rather than a zero.
            FileChange { path: "logo.png".to_owned(), kind: FileKind::Modified, lines: None },
        ]));
        ui.apply(Update::Context { used: 250_000, window: 1_000_000 });
        let s = ui.status();
        assert!(s.contains("+42"), "the additions are summed: {s}");
        assert!(s.contains("-12"), "and the deletions: {s}");
        assert!(s.contains("75% ctx"), "and what is left of the window: {s}");
        // The branch is on the composer's box now, with the directory.
        let edge = &texts(&ui)[usize::from(ui.size.rows) - 2];
        assert!(edge.contains("git:(artm/fix"), "{edge}");
        assert!(!s.contains("artm/fix"), "and not twice: {s}");

        // A tree nobody has sampled is not a clean one, and says nothing rather
        // than `+0 -0`.
        let fresh = Ui::with_facts(Size::new(120, 30), caps(), ready_facts());
        assert!(!fresh.status().contains("+0"), "{}", fresh.status());
        assert!(!fresh.status().contains("ctx"), "an unmeasured window: {}", fresh.status());
    }

    /// Context is shown as what is *left*, saturating rather than going
    /// negative: a prompt bigger than the window artm believes in is a stale
    /// window, not a negative amount of room.
    #[test]
    fn a_window_smaller_than_the_prompt_reads_as_empty_rather_than_as_nonsense() {
        let mut ui = ui();
        ui.apply(Update::Context { used: 400_000, window: 128_000 });
        assert_eq!(ui.context_left(), Some(0));
        assert!(ui.status().contains("0% ctx"), "{}", ui.status());

        ui.apply(Update::Context { used: 0, window: 0 });
        assert_eq!(ui.context_left(), None, "a window of zero is not a window");
    }

    /// **A session reads as a page.** The block is drawn once, in the
    /// transcript, so it scrolls away with everything else said at the start.
    #[test]
    fn a_session_opens_with_a_block_that_says_what_it_is_and_then_scrolls_away() {
        let mut ui = ui();
        ui.set_task("make the interface look designed");
        let b = Glyphs::default().box_parts();
        let drawn = texts(&ui).join("\n");
        assert!(drawn.contains(b.top_left), "no block: {drawn}");
        assert!(drawn.contains("make the interface look designed"), "{drawn}");
        assert!(drawn.contains("claude-opus-5-5"), "{drawn}");
        assert!(drawn.contains("bubblewrap"), "{drawn}");
        assert!(drawn.contains("artm/fix"), "{drawn}");

        // A screenful of conversation pushes it off the top, and `PageUp` reads
        // back to it -- which is the whole of what makes it one-time.
        for n in 0..60 {
            ui.push(Entry::Said { text: format!("line {n}") });
        }
        assert!(!above_composer(&ui).contains(b.top_left), "the block did not scroll away");
        for _ in 0..12 {
            ui.key(Key::plain(KeyCode::PageUp));
        }
        assert!(above_composer(&ui).contains(b.top_left), "and scrolling back does not reach it");
    }

    /// A task nobody bounded is the one value in the block with no length
    /// anybody controls, and a block that grew with it would spend the
    /// transcript's rows on it.
    #[test]
    fn a_long_task_does_not_let_the_session_block_eat_the_transcript() {
        let mut ui = ui();
        ui.set_task("a".repeat(600));
        let block = ui.session_block(68);
        assert!(block.len() <= 10, "the block is {} rows: {block:#?}", block.len());
        let text = block.iter().map(StyledLine::text).collect::<Vec<_>>().join("\n");
        assert!(text.contains(Glyphs::default().ellipsis()), "nothing says it was cut: {text}");
        for line in &block {
            assert!(line.len() <= 68, "{:?} is {} wide", line.text(), line.len());
        }
    }

    /// The block is the first thing to go when there is no room: its whole
    /// content is also on the status row, which no narrow terminal loses.
    #[test]
    fn a_narrow_terminal_gets_no_session_block() {
        let mut ui = Ui::with_facts(Size::new(MIN_COLS, 24), caps(), ready_facts());
        ui.set_task("a task");
        assert!(ui.session_block(MIN_COLS).is_empty());
        // And nothing it would have drawn is half-drawn instead.
        let b = Glyphs::default().box_parts();
        assert!(!above_composer(&ui).contains(b.top_left));
    }

    #[test]
    fn an_elapsed_turn_reads_as_a_duration_and_not_as_seconds() {
        assert_eq!(duration(std::time::Duration::from_secs(41)), "41s");
        assert_eq!(duration(std::time::Duration::from_secs(134)), "2m14s");
        assert_eq!(duration(std::time::Duration::from_secs(3_726)), "1h02m");
    }

    impl Ui {
        /// Type a line and press Enter, for a test that is about the answer
        /// rather than about the typing.
        fn key_for(&mut self, line: &str) -> Action {
            for c in line.chars() {
                self.key(Key::plain(KeyCode::Char(c)));
            }
            self.key(Key::plain(KeyCode::Enter))
        }
    }
    // ---- the question card ----

    fn asking(question: &str) -> Ui {
        asking_with(question, &[])
    }

    fn asking_with(question: &str, options: &[&str]) -> Ui {
        let (clock, now) = held();
        let mut ui = Ui::with_facts(SIZE, caps(), ready_facts());
        ui.set_clock(clock);
        ui.push(Entry::You { text: "tidy the tests".to_owned() });
        ui.push(Entry::Ran {
            command: "cargo test".to_owned(),
            outcome: "ok".to_owned(),
            failed: false,
        });
        ui.apply(Update::State(TaskState::AwaitingInput));
        ui.push(Entry::Asked {
            question: question.to_owned(),
            options: options.iter().map(|&o| o.to_owned()).collect(),
        });
        *now.lock().expect("the clock") += std::time::Duration::from_secs(41);
        ui.tick();
        ui
    }

    /// The header and the card name the state the way artm's sidebar does:
    /// `waiting`, under the waiting glyph, not the wire's `awaiting_input`
    /// under the transcript's `?`.
    #[test]
    fn waiting_is_said_in_the_sidebars_words() {
        let ui = asking("May I delete build/ to clear a stale cache?");
        let screen = above_composer(&ui);
        assert!(!screen.contains("awaiting_input"), "{screen}");
        let glyph = TaskState::AwaitingInput.glyph();
        assert!(screen.contains(&format!("{glyph} waiting")), "the header: {screen}");
        assert!(screen.contains(&format!("{glyph} the agent is asking")), "the card: {screen}");
    }

    /// A question is a card above the composer with an edge, how long it has
    /// waited, the question, and where the answer goes -- drawn once, not also
    /// as the transcript line right above it.
    #[test]
    fn a_question_is_pinned_above_the_composer_in_a_card() {
        let ui = asking("May I delete build/ to clear a stale cache?");
        let screen = above_composer(&ui);
        assert!(screen.contains("the agent is asking"), "{screen}");
        assert!(screen.contains("waiting 41s"), "{screen}");
        assert!(screen.contains("answer below - Enter sends it"), "{screen}");
        assert_eq!(
            screen.matches("May I delete build/").count(),
            1,
            "the card, and not the transcript line too: {screen}"
        );
        let rows = texts(&ui);
        let card = rows.iter().position(|r| r.contains("the agent is asking")).expect("card");
        assert!(rows[card].starts_with('\u{256d}'), "an edge: {:?}", rows[card]);
        assert!(rows[card + 1].contains("May I delete build/"), "{rows:?}");
        assert!(rows[card + 2].starts_with('\u{2570}'), "{:?}", rows[card + 2]);
        assert!(composer_text(&ui).contains("answer"), "{}", composer_text(&ui));
    }

    /// A question that offered answers lists them in the card, numbered, with
    /// the first marked and the keys to choose named on the edge.
    #[test]
    fn the_card_lists_the_answers_offered_with_the_first_marked() {
        let ui = asking_with("Rebase or merge?", &["Rebase onto main", "Merge"]);
        let rows = texts(&ui);
        let card = rows.iter().position(|r| r.contains("the agent is asking")).expect("card");
        assert!(rows[card + 1].contains("Rebase or merge?"), "{rows:?}");
        assert!(rows[card + 2].contains("\u{25b8} 1. Rebase onto main"), "{:?}", rows[card + 2]);
        assert!(rows[card + 3].contains("  2. Merge"), "{:?}", rows[card + 3]);
        assert!(!rows[card + 3].contains('\u{25b8}'), "one mark: {:?}", rows[card + 3]);
        assert!(rows[card + 4].contains("choose"), "{:?}", rows[card + 4]);
        assert!(rows[card + 4].contains("or type"), "{:?}", rows[card + 4]);
    }

    /// Down then Enter on an empty composer answers with the second option,
    /// as the option's own text.
    #[test]
    fn arrows_choose_and_enter_sends_the_chosen_answer() {
        let mut ui = asking_with("Rebase or merge?", &["Rebase", "/merge"]);
        assert_eq!(ui.key(Key::plain(KeyCode::Down)), Action::Handled);
        let rows = texts(&ui);
        assert!(rows.iter().any(|r| r.contains("\u{25b8} 2. /merge")), "{rows:?}");
        // An option starting with a slash is still an answer, not a command.
        assert_eq!(
            ui.key(Key::plain(KeyCode::Enter)),
            Action::Send(Control::Answer("/merge".to_owned()))
        );
        // Wrapping: Up from the first is the last.
        let mut ui = asking_with("q?", &["a", "b", "c"]);
        assert_eq!(ui.key(Key::plain(KeyCode::Up)), Action::Handled);
        assert_eq!(ui.key(Key::plain(KeyCode::Enter)), Action::Send(Control::Answer("c".into())));
    }

    /// Typing makes the typed line the answer: the mark goes, Enter sends
    /// what was typed, and the arrows are the transcript's again.
    #[test]
    fn typing_answers_in_your_own_words_instead() {
        let mut ui = asking_with("Rebase or merge?", &["Rebase", "Merge"]);
        typed(&mut ui, "neither");
        let screen = above_composer(&ui);
        assert!(!screen.contains('\u{25b8}'), "no mark while typing: {screen}");
        assert!(screen.contains("1. Rebase"), "the options stay listed: {screen}");
        assert!(screen.contains("answer below - Enter sends it"), "{screen}");
        assert_eq!(
            ui.key(Key::plain(KeyCode::Enter)),
            Action::Send(Control::Answer("neither".to_owned()))
        );
    }

    /// With no options, Enter on an empty composer is what it always was.
    #[test]
    fn a_question_without_options_sends_nothing_on_an_empty_enter() {
        let mut ui = asking("May I commit?");
        assert_eq!(ui.key(Key::plain(KeyCode::Enter)), Action::Ignored);
    }

    fn ended(state: TaskState, last: Entry) -> Ui {
        let (clock, now) = held();
        let mut ui = Ui::with_facts(SIZE, caps(), ready_facts());
        ui.set_clock(clock);
        ui.push(Entry::You { text: "tidy the tests".to_owned() });
        ui.apply(Update::State(state));
        ui.push(last);
        *now.lock().expect("the clock") += std::time::Duration::from_secs(240);
        ui.tick();
        ui
    }

    /// A finish is a green card with the summary, how long ago, and the moves
    /// that work from here -- drawn once, not also as the transcript line.
    #[test]
    fn a_finish_is_a_card_that_says_what_can_be_done_next() {
        let ui = ended(TaskState::Finished, Entry::Done { summary: "All green.".to_owned() });
        let screen = above_composer(&ui);
        assert!(screen.contains("\u{2713} done"), "the header's word: {screen}");
        assert!(screen.contains("4m00s ago"), "{screen}");
        assert!(screen.contains("type to carry on"), "{screen}");
        assert_eq!(screen.matches("All green.").count(), 1, "{screen}");
        assert!(composer_text(&ui).contains("carry on"), "{}", composer_text(&ui));
    }

    /// A limit is the agent's, so clearing does not lift it and the card does
    /// not offer `/clear`. A run out of turns is offered more in place, with
    /// `/diff` beside it, rather than leaving to edit the configuration; and
    /// the card says the header's word for the state, not a second one.
    #[test]
    fn a_turn_limit_stop_offers_more_turns_in_place() {
        let reason = "this run has taken 40 turns, which is run.max_turns = 40.";
        let ui = ended(TaskState::Failed, Entry::Stopped { reason: reason.to_owned() });
        let screen = above_composer(&ui);
        assert!(screen.contains("\u{2717} failed"), "{screen}");
        assert!(!screen.contains("stopped"), "one word, the header's: {screen}");
        assert!(screen.contains("/continue 20 grants more turns"), "{screen}");
        assert!(screen.contains("/diff shows the changes"), "{screen}");
        assert!(!screen.contains("/quit, then raise"), "{screen}");
        assert!(!screen.contains("/clear"), "{screen}");
        assert!(composer_text(&ui).contains("/continue"), "{}", composer_text(&ui));
        assert!(!composer_text(&ui).contains("/clear"), "{}", composer_text(&ui));

        // The other two limits cannot be lifted by more turns.
        let reason = "this run has spent 9 tokens, which is run.max_tokens = 9.";
        let ui = ended(TaskState::Failed, Entry::Stopped { reason: reason.to_owned() });
        let screen = above_composer(&ui);
        assert!(screen.contains("raise run.max_tokens"), "{screen}");
        assert!(!screen.contains("/continue"), "{screen}");
    }

    /// `/continue` and `/diff` are the composer's own commands: one goes to
    /// the loop, the other to the binary, which owns the `git` it needs.
    #[test]
    fn continue_is_forwarded_and_diff_is_carried_out_by_the_binary() {
        let mut ui = ui();
        for c in "/continue 5".chars() {
            ui.key(Key::plain(KeyCode::Char(c)));
        }
        assert_eq!(
            ui.key(Key::plain(KeyCode::Enter)),
            Action::Send(Control::Command(Command::Continue, "5".to_owned()))
        );
        for c in "/diff".chars() {
            ui.key(Key::plain(KeyCode::Char(c)));
        }
        assert_eq!(ui.key(Key::plain(KeyCode::Enter)), Action::Diff);
    }

    /// artm's own stop has its reason in a note, and the card finds it there;
    /// once the loop is gone the only move left is leaving.
    #[test]
    fn artm_stopping_the_run_is_a_card_and_a_gone_loop_offers_only_leaving() {
        let mut ui = ended(TaskState::Working, Entry::Said { text: "on it".to_owned() });
        ui.apply(Update::Failed("8 commands in a row were declined".to_owned()));
        let screen = above_composer(&ui);
        assert!(screen.contains("\u{2717} failed"), "{screen}");
        assert!(screen.contains("8 commands in a row were declined"), "{screen}");
        assert!(screen.contains("/clear starts afresh"), "{screen}");
        ui.apply(Update::Ended);
        let screen = above_composer(&ui);
        assert!(screen.contains("^D leaves"), "{screen}");
    }

    /// A follow-up typed to a finished run makes the finish history.
    #[test]
    fn saying_something_after_a_finish_takes_the_card_down() {
        let mut ui = ended(TaskState::Finished, Entry::Done { summary: "Done.".to_owned() });
        ui.push(Entry::You { text: "now the docs".to_owned() });
        ui.apply(Update::State(TaskState::Working));
        assert!(!above_composer(&ui).contains("\u{2713} done"), "{}", above_composer(&ui));
    }

    /// The answer ends the card, and the question goes back into the record.
    #[test]
    fn an_answer_takes_the_card_down_and_the_record_keeps_the_question() {
        let mut ui = asking("May I commit?");
        ui.push(Entry::You { text: "yes".to_owned() });
        ui.apply(Update::State(TaskState::Working));
        let screen = above_composer(&ui);
        assert!(!screen.contains("the agent is asking"), "{screen}");
        assert!(screen.contains("May I commit?"), "the record: {screen}");
    }

    /// A slash while answering is asking what can be said: the command menu
    /// takes the rows, and the card is back when the slash is gone.
    #[test]
    fn a_slash_shows_the_commands_and_the_card_comes_back_after() {
        let mut ui = asking("May I commit?");
        typed(&mut ui, "/");
        assert!(!above_composer(&ui).contains("the agent is asking"));
        assert!(above_composer(&ui).contains("May I commit?"), "back in the transcript");
        assert_eq!(ui.key(Key::plain(KeyCode::Backspace)), Action::Handled);
        assert!(above_composer(&ui).contains("the agent is asking"));
    }

    /// A command waiting for approval is a question that takes the keyboard,
    /// so it outranks the card.
    #[test]
    fn a_command_waiting_for_approval_outranks_the_card() {
        let mut ui = asking("May I commit?");
        ui.apply(Update::Approve { command: "git commit".to_owned(), tripped: false });
        let screen = above_composer(&ui);
        assert!(screen.contains("run this command?"), "{screen}");
        assert!(!screen.contains("the agent is asking"), "{screen}");
    }

    /// A question taller than the room is cut in the card, says so, and stays
    /// readable in the transcript.
    #[test]
    fn a_question_too_long_for_the_card_is_cut_and_kept_in_the_transcript() {
        let long: String = (0..60).map(|i| format!("line {i} of the question\n")).collect();
        let ui = asking(&long);
        let rows = texts(&ui);
        assert!(!ui.card_holds(&long));
        assert!(rows.iter().any(|r| r.contains('…')), "{rows:?}");
        // The bottom edge is still drawn: the box is closed.
        assert!(rows.iter().any(|r| r.contains("answer below - Enter sends it")), "{rows:?}");
    }

    /// The age moves once a second, and a frozen clock repaints nothing.
    #[test]
    fn the_card_repaints_when_its_age_moves_and_not_otherwise() {
        let (clock, now) = held();
        let mut ui = Ui::with_facts(SIZE, caps(), ready_facts());
        ui.set_clock(clock);
        ui.apply(Update::State(TaskState::AwaitingInput));
        ui.push(Entry::Asked { question: "ok?".to_owned(), options: Vec::new() });
        let mut backend = artm_term::NullBackend::new(SIZE);
        ui.tick();
        let _ = ui.draw(&mut backend).expect("draw");
        ui.tick();
        assert!(!ui.needs_draw(), "a frozen clock moves nothing");
        *now.lock().expect("the clock") += std::time::Duration::from_secs(2);
        ui.tick();
        assert!(ui.needs_draw(), "two seconds later the card says so");
    }
}
