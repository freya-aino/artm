//! Rendering run state honestly.
//!
//! [`TaskState`], [`Urgency`] and [`Confidence`] arrive from artm-core over the
//! wire, and commit `3a0867a` changed what they mean: they are **facts** now,
//! not heuristics. A state no longer comes from a regex that matched some
//! bytes on a screen; it comes from a model that returned a structured
//! decision, from a command artm itself dispatched, or from a child artm
//! itself reaped.
//!
//! That makes `Confidence` more important rather than less. When everything was
//! a guess, a confidence level was decoration. Now that a state is normally a
//! fact, [`Confidence::Low`] means something specific and narrow: *something
//! was inconsistent and artm is reporting its best reading* — the shell's
//! framing channels disagreed, or a rendered fallback had to be taken from a
//! pane that was resized mid-turn. It is a flag on the one state in a hundred
//! that artm is not sure of.
//!
//! So the rule this module enforces, and the reason it has tests of its own:
//! **a low-confidence state never renders the way a certain one does.** Not a
//! dimmer colour, which a user in a light terminal cannot see; a different
//! glyph. Drawing `◐` for a possibly-awaiting run and `◐` for a definitely-
//! awaiting one would make the product's central signal untrustworthy, and a
//! signal you have to double-check is worse than no signal, because you stop
//! reading it and then miss the real one.
//!
//! The roster's sort is the other half of the same idea. [`Roster::sorted`]
//! puts what is waiting on you at the top — and puts *certain* attention above
//! *uncertain* attention, so the top line is always the one most worth acting
//! on.

use std::fmt::Write as _;

use artm_core::{Confidence, PaneId, RunId, TaskState, Urgency};
use artm_proto::{Event, Payload, RunEvent};
use artm_term::Appearance;

/// Every [`TaskState`], for a property to be asserted over.
///
/// A literal rather than a derive, because `artm-core` ships no iterator and a
/// crate boundary is the wrong place to grow one. It cannot silently fall out
/// of date: [`RowStatus::of`] matches `TaskState` exhaustively, so a tenth
/// state is a build failure in this module before it is a missing row here.
pub const ALL_STATES: [TaskState; 9] = [
    TaskState::Starting,
    TaskState::Working,
    TaskState::Idle,
    TaskState::AwaitingInput,
    TaskState::Stalled,
    TaskState::Finished,
    TaskState::Failed,
    TaskState::Killed,
    TaskState::Unknown,
];

/// What a sidebar row says about itself: a [`TaskState`], plus the one fact
/// about a *viewer* that belongs in the same slot.
///
/// This is the type `crates/artm/SPEC.md`'s
/// [table](../../SPEC.md#what-a-sidebar-row-says) is normative about, and it
/// exists as a type rather than as two fields for the reason
/// [herdr-review.md](../../../herdr-review.md) §2.3 gives: a dot plus a
/// modifier cannot be sorted. `Finished ∧ ¬seen` is a **status**, in its own
/// place in one total order, so a list can be sorted by what wants attention
/// and a project row can aggregate its children without a second dimension to
/// reconcile.
///
/// Seen-ness is the client's and never the daemon's. It is a fact about a
/// person looking at a screen, so it is never sent anywhere and one client
/// looking does not clear another's: see [`Roster::mark_seen`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RowStatus {
    /// The model asked. The state the whole product exists to surface.
    Awaiting,
    /// `Finished ∧ ¬seen`: done while you were looking somewhere else.
    Unseen,
    Working,
    Starting,
    Idle,
    Stalled,
    /// `Finished ∧ seen`.
    Finished,
    Failed,
    Killed,
    Unknown,
}

impl RowStatus {
    /// Every status, for a property to be asserted over.
    pub const ALL: [Self; 10] = [
        Self::Awaiting,
        Self::Unseen,
        Self::Working,
        Self::Starting,
        Self::Idle,
        Self::Stalled,
        Self::Finished,
        Self::Failed,
        Self::Killed,
        Self::Unknown,
    ];

    /// What a row with this state, looked at or not, says.
    #[must_use]
    pub const fn of(state: TaskState, seen: bool) -> Self {
        match state {
            TaskState::AwaitingInput => Self::Awaiting,
            TaskState::Working => Self::Working,
            TaskState::Starting => Self::Starting,
            TaskState::Idle => Self::Idle,
            TaskState::Stalled => Self::Stalled,
            TaskState::Finished => {
                if seen {
                    Self::Finished
                } else {
                    Self::Unseen
                }
            }
            TaskState::Failed => Self::Failed,
            TaskState::Killed => Self::Killed,
            TaskState::Unknown => Self::Unknown,
        }
    }

    /// The one column the row leads with.
    ///
    /// **Every glyph here is different, and that is the requirement rather
    /// than an accident of filling the table in.** The first draft gave `●` to
    /// `AwaitingInput`, `Working` and `Stalled` and told them apart by colour,
    /// under a heading saying colour must never be the only carrier; the
    /// reference implementation ships that exact mistake as its default. artm
    /// ships one vocabulary and it is the distinct one, so the sidebar is
    /// legible with colour stripped, in a light terminal, and to a reader who
    /// cannot tell green from red.
    ///
    /// Two of these differ from [`TaskState::glyph`] — `Starting` and `Idle`
    /// were swapped. They are not any more: `artm-core` carries the one
    /// vocabulary and this method defers to it for every state that *is* a
    /// `TaskState`, adding only the one thing that is not — a finish nobody
    /// has looked at, which is a fact about a viewer rather than about a run.
    /// Two tables for one closed set is how the status bar and the row beside
    /// it came to draw the same run differently.
    #[must_use]
    pub const fn glyph(self) -> char {
        match self {
            // The client's own, because `TaskState` has no word for "seen".
            Self::Unseen => '◆',
            Self::Awaiting => TaskState::AwaitingInput.glyph(),
            Self::Working => TaskState::Working.glyph(),
            Self::Starting => TaskState::Starting.glyph(),
            Self::Idle => TaskState::Idle.glyph(),
            Self::Stalled => TaskState::Stalled.glyph(),
            Self::Finished => TaskState::Finished.glyph(),
            Self::Failed => TaskState::Failed.glyph(),
            Self::Killed => TaskState::Killed.glyph(),
            Self::Unknown => TaskState::Unknown.glyph(),
        }
    }

    /// The same vocabulary in ASCII, for a terminal that cannot draw the
    /// other one.
    ///
    /// Defers to [`artm_core::TaskState::ascii_glyph`] for the nine that are
    /// states and adds only the one that is not, exactly as [`Self::glyph`]
    /// does -- so the two tables cannot disagree about a run, which is the
    /// failure that method's own doc comment is about.
    #[must_use]
    pub const fn ascii_glyph(self) -> char {
        match self {
            // `+` for a finish nobody has looked at: the `v` of a seen finish
            // with something still to do about it.
            Self::Unseen => '+',
            Self::Awaiting => TaskState::AwaitingInput.ascii_glyph(),
            Self::Working => TaskState::Working.ascii_glyph(),
            Self::Starting => TaskState::Starting.ascii_glyph(),
            Self::Idle => TaskState::Idle.ascii_glyph(),
            Self::Stalled => TaskState::Stalled.ascii_glyph(),
            Self::Finished => TaskState::Finished.ascii_glyph(),
            Self::Failed => TaskState::Failed.ascii_glyph(),
            Self::Killed => TaskState::Killed.ascii_glyph(),
            Self::Unknown => TaskState::Unknown.ascii_glyph(),
        }
    }

    /// The glyph to draw, given what the terminal can render.
    #[must_use]
    pub const fn glyph_in(self, unicode: bool) -> char {
        if unicode { self.glyph() } else { self.ascii_glyph() }
    }

    /// What this status is called, in words.
    ///
    /// **One word per glyph, from one table.** `TaskState::as_str` already
    /// names the nine that are states; this adds the one that is not -- a
    /// finish nobody has looked at, which is a fact about a viewer -- and
    /// defers for the rest, for the reason [`Self::glyph`] defers: two tables
    /// for one closed set is how the status bar and the row beside it came to
    /// draw the same run differently.
    #[must_use]
    pub const fn word(self) -> &'static str {
        match self {
            Self::Unseen => "finished, not looked at",
            Self::Awaiting => TaskState::AwaitingInput.as_str(),
            Self::Working => TaskState::Working.as_str(),
            Self::Starting => TaskState::Starting.as_str(),
            Self::Idle => TaskState::Idle.as_str(),
            Self::Stalled => TaskState::Stalled.as_str(),
            Self::Finished => TaskState::Finished.as_str(),
            Self::Failed => TaskState::Failed.as_str(),
            Self::Killed => TaskState::Killed.as_str(),
            Self::Unknown => TaskState::Unknown.as_str(),
        }
    }

    /// The state in a few plain words, for a sentence a person reads: a
    /// title, a status row, the which-key legend. [`Self::word`] is the
    /// wire's spelling and stays what `--json` says; `awaiting_input` in a
    /// title read like a log line beside everything else artm says in English.
    #[must_use]
    pub const fn phrase(self) -> &'static str {
        match self {
            Self::Awaiting => "waiting",
            Self::Unseen => "done, not seen",
            Self::Working => "working",
            Self::Starting => "starting",
            Self::Idle => "idle",
            Self::Stalled => "stalled",
            Self::Finished => "done",
            Self::Failed => "failed",
            Self::Killed => "killed",
            Self::Unknown => "state unknown",
        }
    }

    /// The SGR colour index the glyph is drawn in, as the SPEC's table fixes
    /// it — and `None` for a status drawn in the terminal's own foreground.
    ///
    /// A closed table rather than a palette, because [`TaskState`] is a closed
    /// set. It is drawn: [`crate::paint::StyledLine`] carries a row to the
    /// screen as styled spans rather than as a `String`, so artm's own styling
    /// no longer has to travel as escape bytes inside text that
    /// [`crate::tree`] assembled from a label a model chose. Sanitising still
    /// applies to that text; it is the *channel* that moved out of it.
    ///
    /// ## Why it is a function of the appearance
    ///
    /// These are SGR indices, so the terminal's own theme supplies the hues
    /// and artm supplies only which slot each state takes. Most slots survive
    /// either background. Two do not, and those two are the reason
    /// [`Appearance`] exists at all:
    ///
    /// - **Bright yellow (11) on a white background is unreadable.** It is
    ///   also the one colour that has to be seen from across a room, so it
    ///   cannot simply be dropped: on a light terminal the attention states
    ///   take plain yellow (3) instead, which is a darker olive against white
    ///   and still the same hue.
    /// - **Dim grey (8) can vanish on either**, being near-black on a dark
    ///   background and near-white on a light one. The quiet states therefore
    ///   take **no colour at all** rather than a safer index. The terminal's
    ///   default foreground is by construction readable on the terminal's own
    ///   background, and a state that means "not yet anything" is precisely
    ///   the one where a hue buys nothing and a bad hue costs a row.
    ///
    /// [`Appearance::Unknown`] gets the *light* answer, which is not a guess
    /// dressed up as a default. The light column is the conservative one: its
    /// indices are the unbrightened 0–7 hues, which read against black as well
    /// as against white, whereas the dark column's 9 and 11 do not read against
    /// white. So "avoid the extremes" and "take the light column" are the same
    /// instruction here, and a terminal that would not answer still gets a
    /// legible row rather than one that happens to work in whichever half of
    /// the world artm assumed.
    #[must_use]
    pub const fn colour(self, appearance: Appearance) -> Option<u8> {
        let dark = matches!(appearance, Appearance::Dark);
        match self {
            // The two that mean *this row wants you*, in the one colour that
            // has to be seen from across a room — as bright as the background
            // will carry.
            Self::Awaiting | Self::Unseen => Some(if dark { 11 } else { 3 }),
            Self::Working | Self::Finished => Some(2),
            // See above: the terminal's own foreground, on purpose.
            Self::Starting | Self::Idle => None,
            Self::Stalled => Some(5),
            // Bright red pops off black and goes pink against white, where the
            // unbrightened red is what keeps the contrast.
            Self::Failed | Self::Killed | Self::Unknown => Some(if dark { 9 } else { 1 }),
        }
    }

    /// How loudly this status asks for you, or `None` for one that does not.
    ///
    /// **Only the sidebar's question now.** This used to be the order in which
    /// a waiting agent *claimed the view*; on 2026-12-28 the user decided artm
    /// never moves the view by itself (see
    /// [The panes](../../SPEC.md#the-panes)), and what is next for you is the
    /// inbox's first-in-first-out order, not this one. What is left is a
    /// project row asking "what is under me that matters", which wants the
    /// worst child rather than the oldest. `Working`, `Starting` and `Idle`
    /// never ask.
    ///
    /// [`Self::Unseen`] takes the slot immediately above a seen `Finished`.
    #[must_use]
    pub const fn attention_rank(self) -> Option<u8> {
        match self {
            Self::Awaiting => Some(0),
            Self::Unknown => Some(1),
            Self::Stalled => Some(2),
            Self::Unseen => Some(3),
            Self::Finished => Some(4),
            Self::Failed | Self::Killed => Some(5),
            Self::Working | Self::Starting | Self::Idle => None,
        }
    }

    /// The fallback order among the statuses that never ask for you.
    ///
    /// A project whose agents are all working still has a state to show, and
    /// `Working` is more of an answer than `Idle` is.
    const fn quiet_rank(self) -> u8 {
        match self {
            Self::Working => 0,
            Self::Starting => 1,
            _ => 2,
        }
    }

    /// The state a parent row borrows from its children.
    ///
    /// The worst of them by [`Self::attention_rank`], falling back to the
    /// liveliest of the ones that never ask. `None` for a parent with nothing
    /// under it —
    /// which draws no glyph at all, because a project with no agents has no
    /// state and `Idle` would be a claim nobody made.
    #[must_use]
    pub fn worst(children: impl IntoIterator<Item = Self>) -> Option<Self> {
        children.into_iter().min_by_key(|s| (s.attention_rank().unwrap_or(u8::MAX), s.quiet_rank()))
    }
}

/// How a state is drawn given how sure artm is of it.
///
/// Three forms rather than two, because `Medium` is a real third thing: a turn
/// whose text was derived rather than observed is not inconsistent, it is just
/// second-hand.
///
/// ## Why the qualifier is still a column and not a transform of the dot
///
/// [ADR-0043](../../SPEC.md#adr-0043--a-sidebar-row-is-a-dot-a-name-and-where-the-work-is)
/// asked for the `~`/`?` suffixes to go: `Medium` would draw the dot hollow
/// and `Low` would draw it dim. Implementing it showed that is not available,
/// and the SPEC has been corrected rather than approximated.
///
/// **Hollowness is already spent.** The nine-state vocabulary is built out of
/// the filled/hollow axis — `●` against `○` is *exactly* `Working` against
/// `Idle` — so "the same dot, hollow" is another state's dot for the two
/// states anybody looks at most. A hollow twin for each of the ten statuses
/// means twenty glyphs, several of them near-identical pairs
/// (`✓`/`✔`, `✗`/`✘`), which is a worse answer than a second column.
///
/// **Dim is nothing.** A row reaches the screen as a `String` and
/// `crate::paint`'s `sanitize` removes every control character in it, so there
/// is no attribute to set. A qualifier that renders as nothing is a maybe
/// rendered as a certainty, which is the one thing this module exists to
/// prevent.
///
/// So the qualifier keeps its column, and only its vocabulary moves towards
/// the ADR: `◦` for `Medium` — the hollow mark the ADR named, as a mark rather
/// than as a transform — and `?` unchanged for `Low`, because it is the one
/// character that reads as *artm is not sure* to somebody who has never read a
/// specification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StateGlyph {
    /// What goes in a one-column slot.
    pub glyph: char,
    /// A marker drawn immediately after it, or `None` when the state is
    /// certain. This is the part that must not be dropped to save a column.
    pub qualifier: Option<char>,
}

/// The mark for a state that was derived rather than observed.
pub const DERIVED: char = '◦';

/// The mark for a state artm is reporting as its best reading.
pub const UNCONFIRMED: char = '?';

impl StateGlyph {
    /// The row's glyph: a [`RowStatus`] qualified by how sure artm is of it.
    ///
    /// What the sidebar draws. [`Self::of`] is what everything with a
    /// `TaskState` and no notion of seen-ness draws, and the two agree on the
    /// qualifier by construction.
    #[must_use]
    pub const fn for_row(status: RowStatus, confidence: Confidence) -> Self {
        Self::for_row_in(status, confidence, true)
    }

    /// The same, in the vocabulary the terminal can draw.
    ///
    /// `unicode` comes from `artm_term::TermCaps::unicode`, overridden by
    /// `ui.glyphs`. The qualifiers (`~` and `?`) are ASCII already, which is
    /// why only the glyph changes.
    #[must_use]
    pub const fn for_row_in(status: RowStatus, confidence: Confidence, unicode: bool) -> Self {
        Self { glyph: status.glyph_in(unicode), qualifier: Self::mark(confidence) }
    }

    const fn mark(confidence: Confidence) -> Option<char> {
        match confidence {
            Confidence::Certain => None,
            // Derived rather than observed: the state is right, the reading of
            // it is second-hand.
            Confidence::Medium => Some(DERIVED),
            // Something was inconsistent. The glyph still says which way artm
            // read it, because "unknown" would throw away information the user
            // wants, but it is never shown bare.
            Confidence::Low => Some(UNCONFIRMED),
        }
    }

    #[must_use]
    pub fn of(state: TaskState, confidence: Confidence) -> Self {
        Self { glyph: state.glyph(), qualifier: Self::mark(confidence) }
    }

    /// The two-column rendering.
    #[must_use]
    pub fn render(self) -> String {
        match self.qualifier {
            Some(q) => format!("{}{q}", self.glyph),
            None => format!("{} ", self.glyph),
        }
    }

    /// The long form in plain words, for a sentence on the attach screen: the
    /// status row, a confirmation. `waiting (derived)` where [`Self::describe`]
    /// says `awaiting_input (derived)` — that spelling is the wire's, and it
    /// stays for `artm ls` and `--json`, where a script reads it.
    #[must_use]
    pub fn say(state: TaskState, confidence: Confidence) -> String {
        // `seen` is true: "done, not seen" is about the sidebar's dot, and a
        // sentence naming one run says what it did.
        let words = RowStatus::of(state, true).phrase();
        match confidence {
            Confidence::Certain => words.to_owned(),
            Confidence::Medium => format!("{words} (derived)"),
            Confidence::Low => format!("{words} (unconfirmed)"),
        }
    }

    /// The long form, for a pane header or `artm ls`.
    #[must_use]
    pub fn describe(state: TaskState, confidence: Confidence) -> String {
        match confidence {
            Confidence::Certain => state.as_str().to_owned(),
            Confidence::Medium => format!("{} (derived)", state.as_str()),
            Confidence::Low => format!("{} (unconfirmed)", state.as_str()),
        }
    }
}

/// One run, as the roster shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RosterEntry {
    pub run: RunId,
    pub pane: PaneId,
    /// Which project this agent belongs to, once the inventory has said.
    ///
    /// `None` until then, and a tree draws such an agent apart rather than
    /// under a guessed project: a `RunEvent` names a run and a pane and never
    /// the session they are in, so this cannot be folded from the event stream.
    /// See [`Roster::adopt_agents`].
    pub session: Option<artm_core::SessionId>,
    /// The harness this agent came from, once the inventory has said.
    ///
    /// A name for a line that has room for it, and nothing more: it is never
    /// consulted about whether a client may type, because every agent is a
    /// child process in a pane's pty and reads what you send it.
    ///
    /// `None` after the inventory has spoken is a *fact* — an agent artm did
    /// not start has no name artm could print — which is why it is
    /// [`Self::listed`] and not this field that says whether the client is
    /// still owed an answer.
    pub harness: Option<String>,
    /// Whether an inventory listing has described this agent.
    ///
    /// The client hears of a run through `RunEvent::Started`, which names a run
    /// and a pane and nothing else. Everything else — which session it is in,
    /// which harness it came from — arrives with `AgentList`, and this is how
    /// the client knows it has not arrived yet rather than inferring it from a
    /// field that is legitimately empty.
    pub listed: bool,
    pub label: String,
    /// Shown when the user set no label. The harness name used to serve this
    /// purpose; artm is the harness now, so there is no name to borrow and the
    /// run's own id is what is left.
    pub fallback_name: String,
    pub state: TaskState,
    pub confidence: Confidence,
    pub urgency: Urgency,
    /// When the current state began, in milliseconds since the Unix epoch,
    /// from the daemon's timestamp on the event that set it.
    ///
    /// `None` when no event has said: a row made from the attach snapshot or
    /// from the agent listing, neither of which carries the time. The sidebar
    /// then draws no age rather than one counted from when the client happened
    /// to hear about the run.
    pub since_ms: Option<u64>,
    /// What the agent said about its current state: the question it is
    /// waiting on, what it just did. The harness's own words, shown and never
    /// parsed. Cleared by any transition that does not carry one, because a
    /// note is about the state it was reported with.
    pub note: Option<String>,
    /// What the agent says it has spent, as of the daemon's last answer.
    /// `None` for a harness that does not count, which is a row with an empty
    /// cell and not a row that spent nothing.
    pub tokens: Option<artm_proto::TokenCount>,
    pub exit_code: Option<i32>,
    /// The worktree this agent is working in, once the inventory has said.
    ///
    /// `None` is two different things and both draw the same: an inventory
    /// that has not arrived, and an agent running in the session's own folder
    /// — which is the common case today and not a worktree at all. Neither can
    /// have changes attributed to it, so neither is ever drawn with a change
    /// marker, and `}` passes over both.
    pub worktree: Option<artm_core::WorktreeId>,
    /// Whether `state` is a stand-in rather than something artm was told.
    ///
    /// [`Roster::ensure`] makes a row from the attach snapshot before any event
    /// about the run has arrived, and has to draw *some* state. That guess must
    /// not outrank the listing that follows: [`Roster::adopt_agents`] refuses
    /// to overwrite a folded event's state, and without this flag it could not
    /// tell a folded event from the guess, so an agent that was already
    /// waiting when you attached stayed `Starting` until its next transition.
    /// Cleared by the first event or listing that states the run's state.
    pub placeholder: bool,
}

impl RosterEntry {
    #[must_use]
    pub fn new(run: RunId, pane: PaneId) -> Self {
        Self {
            run,
            pane,
            session: None,
            harness: None,
            listed: false,
            label: String::new(),
            // `run:3`, as every CLI listing writes it -- not `raw()`, which is
            // the packed id with the generation in its high bits and read as
            // `run 4294967300` in the sidebar.
            fallback_name: run.to_string(),
            // Unknown, not Starting: artm has heard a run exists and nothing
            // more, and `TaskState::default()` is `Unknown` for this reason.
            state: TaskState::default(),
            confidence: Confidence::default(),
            urgency: Urgency::default(),
            since_ms: None,
            note: None,
            tokens: None,
            exit_code: None,
            worktree: None,
            placeholder: false,
        }
    }

    /// Whether this is a call to action artm is sure about.
    ///
    /// The distinction the sort and the counts rest on: a `needs_attention`
    /// state at `Confidence::Low` is a *maybe*, and a product that shouts about
    /// maybes trains you to ignore it.
    /// The harness's name, for a line that has room for it.
    #[must_use]
    pub fn harness(&self) -> Option<&str> {
        self.harness.as_deref()
    }

    #[must_use]
    pub fn is_certainly_waiting(&self) -> bool {
        self.state.needs_attention() && self.confidence == Confidence::Certain
    }

    #[must_use]
    pub fn is_possibly_waiting(&self) -> bool {
        self.state.needs_attention() && self.confidence != Confidence::Certain
    }

    /// The display name: the label if the user set one, else the run's id.
    #[must_use]
    pub fn name(&self) -> &str {
        if self.label.is_empty() { &self.fallback_name } else { &self.label }
    }

    /// One line, clipped to `width`.
    ///
    /// The state qualifier is written *before* the name, so narrowing the pane
    /// can never be what hides the fact that a state is unconfirmed.
    #[must_use]
    pub fn line(&self, width: u16) -> String {
        let mut s = String::new();
        let glyph = StateGlyph::of(self.state, self.confidence);
        s.push_str(&glyph.render());
        // No `!` against the name for high urgency any more. The sidebar
        // stopped printing one when its rows became two lines; this line is
        // what the agents picker and `artm dash` show, and `!fix-cart-total`
        // there read as part of the label. Urgency is the state's own: the
        // waiting glyph says it, in amber where there is colour.
        s.push(' ');
        let _ = write!(s, "{}", self.name());
        if let Some(code) = self.exit_code {
            let _ = write!(s, " ({code})");
        }
        clip(&s, width)
    }
}

/// How loudly a state is announced, for an agent learned of from a listing
/// rather than from an event.
///
/// The daemon's own `urgency_of`, restated here because an `AgentSummary`
/// carries a state and no urgency — and it carries none on purpose: urgency is
/// a function of the state, and a wire field for it would be a second copy to
/// disagree with this one.
#[must_use]
pub const fn urgency_for(state: TaskState) -> Urgency {
    match state {
        TaskState::AwaitingInput => Urgency::High,
        TaskState::Failed | TaskState::Killed => Urgency::Normal,
        _ => Urgency::Low,
    }
}

/// Clip to a column count without splitting a character.
///
/// Width here is display **columns**, measured per grapheme cluster by
/// [`crate::paint::width_of`]. It used to be `char`s, on the argument that
/// artm-grid owned the double-width question and a roster line was only a label
/// and a glyph -- but the label is chosen by a user or a model, so a CJK branch
/// name or an emoji in it was mis-measured rather than over-clipped, and the
/// row it was on overran the sidebar's frame into the view pane.
///
/// Unlike [`crate::paint::fit`] this does not pad: a clip marks itself with `…`
/// and the callers here compose further text after it.
pub(crate) fn clip(s: &str, width: u16) -> String {
    let w = usize::from(width);
    if crate::paint::width_of(s) <= w {
        return s.to_owned();
    }
    if w == 0 {
        return String::new();
    }
    // One column for the ellipsis, and `fit` trims the rest without splitting
    // a cluster. Trailing pad is stripped: `fit` pads to exactly `cols` and a
    // clipped string that came up short of the boundary (a wide cluster
    // dropped at the edge) would otherwise carry spaces before its `…`.
    let mut out = crate::paint::fit(s, w.saturating_sub(1)).trim_end().to_owned();
    out.push('…');
    out
}

/// The session's tabs, for the status row.
///
/// ## Why the tabs are a segment and not a row of their own
///
/// A row of its own is what every other multiplexer draws, and it is the wrong
/// trade at this screen size. The workbench carves **one** row off the bottom
/// for the status line and refuses a terminal under
/// [`MIN_ROWS`](crate::workbench::MIN_ROWS) outright; a second reserved row
/// would come out of the view — the pane that holds the agent's own screen,
/// which is the thing the product exists to show — and it would come out of it
/// at every height, including the ones where there was barely a pane to begin
/// with. The tab list is a handful of digits. It fits beside the session name
/// it belongs to, next to the other session-scoped facts already on that row,
/// and it costs no rows at all.
///
/// ## Why the tabs are numbers
///
/// A window has a `name` in artm-session and **no wire type carries it**:
/// `SessionSnapshot` names the active window and every `PaneSummary` names the
/// window its pane is in, and that is the whole of what a client is told. A
/// field for the name would be as breaking as an inserted variant under
/// postcard (artm-proto's ADR-0004), so it is a message of its own when
/// somebody wants it, and until then a number is the honest label. The number
/// is the tab's **position**, which is what `<Tab>` moves through, and not the
/// window id — an id is a slot and a generation, and "window 7 of 3" is not a
/// thing a user can act on.
/// A session's windows in tab order, as a client can infer it from its panes.
///
/// Inferred, and the inference is worth stating: a snapshot carries a `window`
/// per pane and the id of the active one, and nothing else about windows. Ids
/// come from one monotonic allocator and a window is appended to its session,
/// so id order **is** tab order — the invariant `artm_session::Session::new_window`
/// documents and `Registry::new_window_id` exists to keep. A session whose tabs
/// drew in the wrong order would be this assumption breaking, which is why it is
/// named here rather than left in a sort call.
///
/// **One function, two views.** The status row's `tabs 1 [2] 3` and the
/// sidebar's tab rows are two pictures of one fact, and they are allowed to be
/// — the status row is the only one that survives a collapsed or very narrow
/// sidebar, and it costs no rows at all. They cannot *disagree*, because both
/// of them order the windows here and both read the same adopted snapshot.
pub(crate) fn window_order(panes: &[artm_proto::PaneSummary]) -> Vec<artm_core::WindowId> {
    let mut out: Vec<artm_core::WindowId> = Vec::new();
    for p in panes {
        if !out.contains(&p.window) {
            out.push(p.window);
        }
    }
    out.sort_by_key(|w| artm_core::Key::slot(*w));
    out
}

pub(crate) fn tabs(windows: &[artm_core::WindowId], active: Option<artm_core::WindowId>) -> String {
    let mut s = String::from("tabs");
    for (i, w) in windows.iter().enumerate() {
        let n = i + 1;
        if Some(*w) == active {
            // Brackets rather than colour: a status row is drawn in one style,
            // and a user in a light terminal cannot see a dimmer digit.
            let _ = write!(&mut s, " [{n}]");
        } else {
            let _ = write!(&mut s, " {n}");
        }
    }
    s
}

/// What one worktree has in it, as the client was told.
///
/// [`artm_proto::WorktreeChanged`] without the id, which is the map's key. A
/// value of this type is always an *answer*: a worktree nobody has sampled has
/// no entry at all, and `Changed::default()` means a sample that found nothing
/// — a fact, and a different one from silence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Changed {
    pub uncommitted: u32,
    pub commits: u32,
}

impl Changed {
    /// Whether anything at all has happened here.
    #[must_use]
    pub const fn any(&self) -> bool {
        self.uncommitted > 0 || self.commits > 0
    }

    /// One number for the sidebar: everything, added up.
    ///
    /// The two halves are summed rather than drawn apart because the row has
    /// one slot for them, and because the distinction a glance wants is
    /// *something or nothing* — which of the two kinds it is matters once you
    /// are already looking at the agent.
    #[must_use]
    pub const fn total(&self) -> u32 {
        self.uncommitted.saturating_add(self.commits)
    }
}

/// The marker for a worktree with something in it.
///
/// `±` for the reason the state glyphs are what they are: one column, no
/// colour, legible in a terminal font, and already meaning "changed" to anybody
/// who has read a diff. It is drawn with a count and only when the count is
/// known and non-zero — the rule [`crate::spaces::Space::shells`] follows, and
/// for the same reason it keeps [`crate::spaces::Space::panes`] behind an
/// `Option`: a zero is noise the eye has to subtract, and a marker for a
/// worktree nobody has looked at would be a claim nobody made.
pub const CHANGED: char = '±';

/// How many further agreeing reports publish a damped transition early.
///
/// Two, where the reference uses three, and the difference is the difference
/// between a sample and a report. herdr is watching a *screen*: its three
/// confirmations are three more looks at a spinner that has stopped, and a
/// third look is cheap because a fourth is already on its way. artm's evidence
/// is a `RunEvent` the harness chose to send, so a second agreeing report is
/// already much stronger than herdr's third sample — and, more to the point,
/// there may never be a third, because a run that has genuinely gone idle has
/// nothing further to report. Requiring three would make the deadline do all
/// the work in every case, which is a constant pretending to be a mechanism.
///
/// Two means: one corroboration publishes immediately, and otherwise
/// [`DAMP_DEADLINE`] decides.
pub const DAMP_CONFIRMATIONS: u8 = 2;

/// How long a transition whose evidence is an absence is held.
///
/// 400 ms, and the number is taken from the finding itself:
/// [herdr-review.md](../../../herdr-review.md) §3.3 opens with *"artm can be
/// certain its model called `ask_user` and still tell the user about a state
/// that ended 400 ms ago"*. That is the error the damping exists to avoid, so
/// the damping must not spend more than it on the opposite error. A window
/// equal to the complaint is the largest one that cannot be the complaint.
///
/// It is also four of this loop's [`crate::attach::IDLE_TICK`]s, which matters
/// for a reason that is not aesthetic: the client re-examines its own state at
/// roughly 10 Hz, so a deadline that is not a comfortable multiple of a tick
/// is a deadline whose real length is whatever the next poll happened to be.
/// And it sits under the ~500 ms where a person stops reading a pause as
/// "nothing has happened yet" and starts reading it as "this is stuck".
pub const DAMP_DEADLINE: std::time::Duration = std::time::Duration::from_millis(400);

/// A transition held back until something confirms it or its deadline passes.
///
/// One per run, newest replacing older. See [`Roster::apply_at`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Held {
    run: RunId,
    to: TaskState,
    confidence: Confidence,
    urgency: Urgency,
    /// When it was parked, so the deadline is measured rather than counted in
    /// polls.
    since: std::time::Instant,
    /// How many further reports have agreed with it since.
    agreed: u8,
    /// The daemon's timestamp on the report that was parked, so a published
    /// transition's age counts from when it happened, not from when the
    /// damping let it through.
    ts_ms: u64,
}

/// Every run the client knows about, built from the event stream.
///
/// From events and nothing else: the roster never asks for a cell of terminal
/// content, which is what makes it affordable to keep on screen next to a
/// live shell. A monitoring subscription is `RUN | SESSION | NOTIFY |
/// WORKTREE` and carries no frames at all.
#[derive(Debug, Default, Clone)]
pub struct Roster {
    entries: Vec<RosterEntry>,
    /// What each worktree has in it, as of the daemon's last sample.
    ///
    /// A map rather than a field on an entry, because changes belong to a
    /// *worktree* and two agents can share one — and because a project's own
    /// worktree has no agent to hang it off at all. A worktree absent from the
    /// map has no known status, which is the only way the daemon says
    /// "unknown": see [`artm_proto::DaemonMsg::WorktreeChanges`].
    changes: std::collections::BTreeMap<artm_core::WorktreeId, Changed>,
    /// The last event sequence applied, so a reconnect can resume rather than
    /// replay, and a `SubscriberLagged` is visible as a gap.
    last_seq: u64,
    /// Set by `SubscriberLagged`: this roster is missing events and says so
    /// rather than showing a confident but incomplete list.
    lagged: bool,
    /// Which worktree is which, from the inventory.
    ///
    /// What lets an agent row say **where its work is**: the branch when there
    /// is one, the path's last component when `HEAD` is detached. Absent until
    /// a `WorktreeList` arrives, and absent for good against a daemon that
    /// withholds `Features::WORKTREE_ADMIN` — in which case a row draws
    /// nothing rather than a placeholder.
    worktrees: std::collections::BTreeMap<artm_core::WorktreeId, Work>,
    /// Whether a `WorktreeList` has been adopted at all, which distinguishes
    /// "this daemon has no worktrees" from "nobody has asked yet".
    worktrees_listed: bool,
    /// Worktrees an agent names that the last `WorktreeList` did not describe.
    ///
    /// The daemon answered and does not know them, so asking again on every
    /// event batch would ask forever. See [`Self::wants_worktrees`].
    worktrees_absent: std::collections::BTreeSet<artm_core::WorktreeId>,
    /// Runs the last `AgentList` did not describe, by the same argument. See
    /// [`Self::wants_inventory`].
    unlisted: std::collections::BTreeSet<RunId>,
    /// Runs the last `AgentNotes` did not describe, by the same argument. See
    /// [`Self::wants_notes`].
    unnoted: std::collections::BTreeSet<RunId>,
    /// Whether a state has changed since the client last asked what every
    /// agent has spent. See [`Self::wants_tokens`].
    tokens_stale: bool,
    /// Which finished runs this viewer has looked at.
    ///
    /// **The client's, and never the daemon's.** Seen-ness is a fact about a
    /// person in front of a screen, so there is no wire field for it and one
    /// client looking does not clear another's. Keyed by run rather than
    /// stored on the entry because a run that finishes *again* is unseen
    /// again, and the clearing in [`Self::apply_run`] is one line that way.
    seen: std::collections::BTreeSet<RunId>,
    /// When each run entered the inbox, for the runs that have.
    ///
    /// **Entering the inbox is not the same as the last state change.** An
    /// agent that went `Stalled` and then asked a question has needed you
    /// since it stalled, so a move between two states that both want you
    /// keeps the time it first did; only leaving the inbox — a state that
    /// does not want you, or a finish this viewer has looked at — forgets it.
    /// See [`Self::inbox`].
    entered: std::collections::BTreeMap<RunId, Entered>,
    /// A counter for [`Entered::order`].
    entered_count: u64,
    /// Transitions parked by the damping rule. One per run, newest first.
    held: Vec<Held>,
}

/// When one run entered the inbox.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Entered {
    /// The daemon's clock, in milliseconds since the Unix epoch: the event's
    /// `ts_ms` when this client saw the run enter, or `AgentNote::state_since_ms`
    /// for a run that was already in a state wanting you when the client
    /// attached. `None` until one of them has said.
    at_ms: Option<u64>,
    /// The order this client noticed it in: the tie-break between two runs
    /// with the same time, or with none.
    order: u64,
}

/// Whether a run in `state` is one the inbox holds.
///
/// Everything that needs the user to come and look: a question, a turn that
/// went quiet, and every way a run can end — finished, failed (a turn limit is
/// a failure), killed — plus `Unknown`, which is what an agent the daemon
/// lost reads as. `Starting`, `Working` and `Idle` are not news.
#[must_use]
pub const fn wants_you(state: TaskState) -> bool {
    matches!(
        state,
        TaskState::AwaitingInput
            | TaskState::Stalled
            | TaskState::Finished
            | TaskState::Failed
            | TaskState::Killed
            | TaskState::Unknown
    )
}

/// One worktree, as the row needs it.
///
/// [`artm_proto::WorktreeSummary`] cut down to the two fields a row reads, so
/// the roster does not hold a wire type it would then have to keep in step
/// with. `None` for `branch` is a detached `HEAD`, which is a fact and not a
/// gap: the path is what names such a worktree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Work {
    pub path: String,
    pub branch: Option<String>,
}

impl Work {
    /// What the row says: the branch, or the path's last component.
    ///
    /// Nothing at all when the path has no last component either — `/` is not
    /// a name, and a row saying `/` would be worse than a row saying nothing.
    #[must_use]
    pub fn label(&self) -> Option<&str> {
        if let Some(b) = self.branch.as_deref().filter(|b| !b.is_empty()) {
            return Some(b);
        }
        std::path::Path::new(&self.path)
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|n| !n.is_empty())
    }
}

impl Roster {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub const fn last_seq(&self) -> u64 {
        self.last_seq
    }

    #[must_use]
    pub const fn is_lagged(&self) -> bool {
        self.lagged
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    #[must_use]
    pub fn get(&self, run: RunId) -> Option<&RosterEntry> {
        self.entries.iter().find(|e| e.run == run)
    }

    pub fn entries(&self) -> impl Iterator<Item = &RosterEntry> + '_ {
        self.entries.iter()
    }

    /// Whether this viewer has looked at a run since it finished.
    #[must_use]
    pub fn is_seen(&self, run: RunId) -> bool {
        self.seen.contains(&run)
    }

    /// What one row says about itself, seen-ness folded in.
    #[must_use]
    pub fn row_status(&self, e: &RosterEntry) -> RowStatus {
        RowStatus::of(e.state, self.is_seen(e.run))
    }

    /// Note that the viewer has looked at a run.
    ///
    /// Idempotent, and called from the frame rather than from a gesture: the
    /// sidebar's cursor *is* what the view shows, so a run the cursor is
    /// resting on is a run being looked at, and anything finer would be a
    /// second answer to "which agent are you looking at". Looking is also what
    /// takes a finished, failed, killed or stalled run out of the inbox; a
    /// question stays until it is answered. See [`Self::inbox`].
    pub fn mark_seen(&mut self, run: RunId) {
        self.seen.insert(run);
    }

    /// Adopt a `WorktreeList`.
    ///
    /// A whole answer, so it replaces rather than merges, for the reason
    /// [`Self::adopt_changes`] already gives: arriving late, twice or out of
    /// order then changes nothing, and a worktree that has dropped out of the
    /// answer has gone.
    pub fn adopt_worktrees(&mut self, worktrees: &[artm_proto::WorktreeSummary]) {
        self.worktrees = worktrees
            .iter()
            .map(|w| (w.id, Work { path: w.path.clone(), branch: w.branch.clone() }))
            .collect();
        self.worktrees_listed = true;
        self.worktrees_absent = self
            .entries
            .iter()
            .filter_map(|e| e.worktree)
            .filter(|w| !self.worktrees.contains_key(w))
            .collect();
    }

    /// Whether the inventory is worth asking for.
    ///
    /// True until one has arrived, because the listing is a **baseline** and
    /// not a repair — a client that only asked once an agent turned up in an
    /// unknown worktree would draw that agent with no branch for a round trip,
    /// which is the row's most interesting field missing at exactly the moment
    /// the row appears. True again whenever an agent names a worktree the last
    /// answer did not describe — unless that answer already arrived while the
    /// agent was naming it, in which case the daemon does not know it either
    /// and the worktree is recorded as absent rather than asked for forever.
    #[must_use]
    pub fn wants_worktrees(&self) -> bool {
        !self.worktrees_listed
            || self
                .entries
                .iter()
                .filter_map(|e| e.worktree)
                .any(|w| !self.worktrees.contains_key(&w) && !self.worktrees_absent.contains(&w))
    }

    /// Where one agent's work is, as the row draws it.
    ///
    /// `None` for an agent with no worktree — the common case, and not a gap:
    /// a run in the session's own folder has no branch of its own. `None` too
    /// when the inventory has not arrived or the daemon withheld it, and the
    /// row then draws nothing rather than a placeholder.
    #[must_use]
    pub fn work_of(&self, e: &RosterEntry) -> Option<&str> {
        self.worktrees.get(&e.worktree?)?.label()
    }

    /// One worktree, as the inventory described it.
    #[must_use]
    pub fn worktree_of(&self, id: artm_core::WorktreeId) -> Option<&Work> {
        self.worktrees.get(&id)
    }

    /// Adopt an `AgentList`: which project each agent is in, and what is
    /// running it.
    ///
    /// The two facts a `RunEvent` cannot carry. Everything else in the summary
    /// is applied **only to an agent this roster has never heard of**, because
    /// the event stream is fresher than any listing: an inventory that
    /// overwrote a state already folded would walk a run backwards every time
    /// the client asked.
    pub fn adopt_agents(&mut self, agents: &[artm_proto::AgentSummary]) {
        for a in agents {
            let before = self.before(a.run);
            match self.entries.iter_mut().find(|e| e.run == a.run) {
                Some(e) => {
                    e.session = Some(a.session);
                    e.harness = a.harness.clone();
                    e.listed = true;
                    e.pane = a.pane;
                    e.worktree = a.worktree;
                    if e.label.is_empty()
                        && let Some(label) = &a.label
                    {
                        e.label = label.clone();
                    }
                    // A row the snapshot made has folded nothing, so there is
                    // no fresher state for this listing to walk backwards.
                    if e.placeholder {
                        e.state = a.state;
                        e.confidence = a.confidence;
                        e.urgency = crate::status::urgency_for(a.state);
                        e.exit_code = a.exit_code;
                        e.placeholder = false;
                    }
                }
                None => {
                    let mut e = RosterEntry::new(a.run, a.pane);
                    e.session = Some(a.session);
                    e.harness = a.harness.clone();
                    e.listed = true;
                    e.label = a.label.clone().unwrap_or_default();
                    e.state = a.state;
                    e.confidence = a.confidence;
                    e.urgency = crate::status::urgency_for(a.state);
                    e.exit_code = a.exit_code;
                    e.worktree = a.worktree;
                    self.entries.push(e);
                }
            }
            // A listing carries no time; `AgentNotes` fills it in.
            self.restated(a.run, before, None);
        }
        // Every event that arrived before this answer was published before
        // the daemon built it -- one ordered stream -- so a run it still does
        // not describe is one it has nothing to say about. Recorded, so
        // `wants_inventory` stops asking for it on every batch.
        self.unlisted = self
            .entries
            .iter()
            .filter(|e| e.session.is_none() || !e.listed)
            .map(|e| e.run)
            .collect();
    }

    /// Know about a run the attached session's snapshot names, before its
    /// `RunEvent::Started` has arrived.
    ///
    /// The snapshot and the event travel separately, and a pane that has just
    /// become an agent's — a shell that ran `claude` — is drawn from the
    /// snapshot: without an entry its row would be neither a shell (it has a
    /// run) nor an agent (the roster has not heard of it), and the cursor on it
    /// would have nowhere to go. The event, when it comes, fills in the rest.
    pub fn ensure(&mut self, run: RunId, pane: PaneId, session: artm_core::SessionId) {
        if self.entries.iter().any(|e| e.run == run) {
            return;
        }
        let mut e = RosterEntry::new(run, pane);
        e.session = Some(session);
        e.state = TaskState::Starting;
        e.placeholder = true;
        self.entries.push(e);
    }

    /// Forget the agents of `session` whose pane it no longer has.
    ///
    /// A pane outlives its agent's exit — the daemon keeps it so the output
    /// can be read — so a pane that has *gone* is one the daemon closed: an
    /// agent noticed in a shell, which goes when it exits, or a pane somebody
    /// closed. A row for it would be a row whose view is nothing. Returns the
    /// runs forgotten.
    pub fn forget_gone(&mut self, session: artm_core::SessionId, panes: &[PaneId]) -> Vec<RunId> {
        let gone: Vec<RunId> = self
            .entries
            .iter()
            .filter(|e| e.session == Some(session) && !panes.contains(&e.pane))
            .map(|e| e.run)
            .collect();
        if !gone.is_empty() {
            self.entries.retain(|e| !gone.contains(&e.run));
            self.held.retain(|h| !gone.contains(&h.run));
            self.entered.retain(|r, _| !gone.contains(r));
        }
        gone
    }

    /// [`Self::forget_gone`] for runs that have ended, and only those.
    ///
    /// For an `AgentList`, which arrives on its own schedule: a live run's
    /// `Started` can land before the snapshot that holds its pane, and that
    /// row must not be dropped for being early. An ended run with no pane is
    /// one whose pane was closed, and the daemon lists it because it keeps
    /// the record.
    pub fn forget_ended_gone(&mut self, session: artm_core::SessionId, panes: &[PaneId]) {
        let gone: Vec<RunId> = self
            .entries
            .iter()
            .filter(|e| e.session == Some(session) && !panes.contains(&e.pane))
            .filter(|e| {
                matches!(e.state, TaskState::Finished | TaskState::Failed | TaskState::Killed)
            })
            .map(|e| e.run)
            .collect();
        for run in gone {
            self.forget(run);
        }
    }

    /// Drop one run's row.
    pub fn forget(&mut self, run: RunId) {
        self.entries.retain(|e| e.run != run);
        self.held.retain(|h| h.run != run);
        self.entered.remove(&run);
    }

    /// Attribute agents whose panes belong to a session the client can see.
    ///
    /// A run whose pane is in that session's own pane set **is** a run in that
    /// session; this is arithmetic on two facts, not a guess, and it is what
    /// keeps an agent in front of you from spending a round trip under
    /// "elsewhere". An agent whose pane is not in the list is left alone: it is
    /// somewhere else, and only the inventory can say where.
    pub fn attribute(&mut self, session: artm_core::SessionId, panes: &[PaneId]) {
        for e in self.entries.iter_mut().filter(|e| e.session.is_none()) {
            if panes.contains(&e.pane) {
                e.session = Some(session);
            }
        }
    }

    /// Fill in what an agent last said, and since when, for rows no event has
    /// described yet.
    ///
    /// **Only those rows.** A row an event has set is fresher than any
    /// listing, which is the rule [`Self::adopt_agents`] follows for state:
    /// the event stream and this answer are one ordered stream, but a client
    /// that reconnects can hold an event the listing it asked for predates.
    pub fn adopt_notes(&mut self, notes: &[artm_proto::AgentNote]) {
        for e in self.entries.iter_mut().filter(|e| e.since_ms.is_none()) {
            if let Some(n) = notes.iter().find(|n| n.run == e.run) {
                e.since_ms = Some(n.state_since_ms);
                e.note = n.note.clone().filter(|s| !s.trim().is_empty());
            }
        }
        // A run that was already wanting you when this client attached
        // entered the inbox when it entered that state, as far as anything
        // can say: the daemon's time for it, not the moment a listing landed.
        for n in notes {
            if let Some(entered) = self.entered.get_mut(&n.run)
                && entered.at_ms.is_none()
            {
                entered.at_ms = Some(n.state_since_ms);
            }
        }
        self.unnoted =
            self.entries.iter().filter(|e| e.since_ms.is_none()).map(|e| e.run).collect();
    }

    /// Whether any agent's row is still missing its age, which only an event
    /// or `AgentNotes` can give it. A run the last answer did not describe is
    /// not asked about again.
    #[must_use]
    pub fn wants_notes(&self) -> bool {
        self.entries.iter().any(|e| e.since_ms.is_none() && !self.unnoted.contains(&e.run))
    }

    /// Take what the daemon says each agent has spent. Runs it does not
    /// mention keep what they had: a harness that stopped counting has not
    /// un-spent anything.
    pub fn adopt_tokens(&mut self, tokens: &[artm_proto::RunTokens]) {
        for t in tokens {
            if let Some(e) = self.entries.iter_mut().find(|e| e.run == t.run) {
                e.tokens = Some(t.tokens);
            }
        }
    }

    /// Whether the counts are worth asking for again, which they are after
    /// any state change: a harness sends its count just ahead of the state
    /// that ends a turn, so a change is when there is a new one. Cleared by
    /// asking, not by the answer, so a change that lands while a question is
    /// out is asked about once more.
    #[must_use]
    pub const fn wants_tokens(&self) -> bool {
        self.tokens_stale
    }

    /// The question has gone out. See [`Self::wants_tokens`].
    pub const fn tokens_asked(&mut self) {
        self.tokens_stale = false;
    }

    /// Whether any agent is still missing the facts only the inventory has.
    ///
    /// What the client asks before asking the daemon again: an agent heard of
    /// through `RunEvent::Started` has no session until a listing says so. A
    /// run the last listing already left undescribed is not waiting: see
    /// [`Self::adopt_agents`].
    #[must_use]
    pub fn wants_inventory(&self) -> bool {
        self.entries
            .iter()
            .any(|e| (e.session.is_none() || !e.listed) && !self.unlisted.contains(&e.run))
    }

    /// Fold one event in, as of now.
    pub fn apply(&mut self, ev: &Event) {
        self.apply_at(ev, std::time::Instant::now());
    }

    /// Fold one event in, as of `now`.
    ///
    /// The clock is a parameter and not a call to
    /// [`std::time::Instant::now`](std::time::Instant::now) because the
    /// damping rule below has a deadline in it, and a test that asserted on a
    /// deadline by sleeping would be measuring the machine it ran on.
    ///
    /// ## Damping the transition whose evidence is an absence
    ///
    /// [herdr-review.md](../../../herdr-review.md) §3.3 is the finding:
    /// structured truth removes guessing *what* and does nothing about *when*.
    /// artm can be certain its model called `ask_user` and still put a state on
    /// screen 400 ms after it ended.
    ///
    /// Exactly one transition is held: **`Working → Idle` reported as
    /// [`artm_proto::Reason::Quiescence`]** — artm's equivalent of "the spinner
    /// stopped". Its evidence is an *absence*: no output for longer than the
    /// shell's grace, with a foreign process group still in the foreground.
    /// Nothing happened, and nothing happening is the weakest evidence there
    /// is, so it is held until [`DAMP_CONFIRMATIONS`] further reports agree or
    /// [`DAMP_DEADLINE`] passes.
    ///
    /// Every other reason on that transition names something artm *saw* — an
    /// exit status, a tool call it dispatched, framing that stopped agreeing, a
    /// harness that said so — and is published at once.
    ///
    /// **A transition into a state that wants the user is never damped.** Not
    /// as a consequence of the rule above but as a rule of its own, asserted
    /// separately, because it is the asymmetry the whole mechanism rests on:
    /// never damp *needs you*, always damp *probably done*. A human waiting
    /// four hundred milliseconds longer than they had to is the failure this
    /// product cannot have.
    pub fn apply_at(&mut self, ev: &Event, now: std::time::Instant) {
        self.last_seq = self.last_seq.max(ev.seq);
        match &ev.payload {
            Payload::Run(run_event) => self.apply_run(run_event, ev.ts_ms, now),
            Payload::SubscriberLagged { .. } => self.lagged = true,
            Payload::PaneExited { pane, code, .. } => {
                for e in self.entries.iter_mut().filter(|e| e.pane == *pane) {
                    e.exit_code = *code;
                }
            }
            _ => {}
        }
    }

    /// Fold a batch in, as a `DaemonMsg::Events` carries it.
    pub fn apply_all(&mut self, events: &[Event]) {
        let now = std::time::Instant::now();
        for ev in events {
            self.apply_at(ev, now);
        }
    }

    /// Clear the lag flag, after a resync.
    pub fn clear_lagged(&mut self) {
        self.lagged = false;
    }

    /// Whether a transition is the one whose evidence is an absence.
    ///
    /// A free function of the three facts the event carries, so the rule can be
    /// read — and asserted — without a roster.
    #[must_use]
    pub fn should_hold(from: TaskState, to: TaskState, reason: &artm_proto::Reason) -> bool {
        // Said first and on its own, because it is the asymmetry rather than a
        // consequence of the match below: a state that wants the user is
        // published the moment artm hears of it.
        if to.needs_attention() {
            return false;
        }
        matches!(
            (from, to, reason),
            (TaskState::Working, TaskState::Idle, artm_proto::Reason::Quiescence { .. })
        )
    }

    /// Publish every held transition whose deadline has passed.
    ///
    /// Returns whether anything moved, so the caller knows to repaint. Called
    /// from the attach loop's pass rather than from a timer of its own: the
    /// loop already wakes on a deadline it computes, and a second clock would
    /// be a second answer to when this happens.
    pub fn settle(&mut self, now: std::time::Instant) -> bool {
        let due: Vec<Held> = self
            .held
            .iter()
            .copied()
            .filter(|h| now.saturating_duration_since(h.since) >= DAMP_DEADLINE)
            .collect();
        if due.is_empty() {
            return false;
        }
        self.held.retain(|h| now.saturating_duration_since(h.since) < DAMP_DEADLINE);
        for h in due {
            self.publish(h);
        }
        true
    }

    /// When the loop next has to come back here, if ever.
    ///
    /// The one deadline this module owns, handed to
    /// [`crate::attach::Timer`] so that a wake is the
    /// *minimum* of what everything wants rather than whatever asked last.
    #[must_use]
    pub fn next_deadline(&self) -> Option<std::time::Instant> {
        self.held.iter().map(|h| h.since + DAMP_DEADLINE).min()
    }

    /// How many transitions are parked. For a test, and for a status row that
    /// must be able to assert it is not reading them.
    #[must_use]
    pub fn held(&self) -> usize {
        self.held.len()
    }

    /// Apply a held transition to its entry.
    fn publish(&mut self, h: Held) {
        let before = self.before(h.run);
        if let Some(e) = self.entries.iter_mut().find(|e| e.run == h.run) {
            e.state = h.to;
            e.confidence = h.confidence;
            e.urgency = h.urgency;
            e.since_ms = Some(h.ts_ms);
            e.note = None;
            e.placeholder = false;
        }
        self.restated(h.run, before, Some(h.ts_ms));
    }

    /// What [`Self::restated`] needs to know about a run before it changes:
    /// its state, and whether it is in the inbox.
    fn before(&self, run: RunId) -> Option<(TaskState, bool)> {
        self.get(run).map(|e| (e.state, self.in_inbox(e)))
    }

    /// Keep the inbox in step with a run whose state may just have changed.
    ///
    /// The rules, in full:
    ///
    /// - A state that does not [want you](wants_you) takes the run out.
    /// - A run not in the inbox that reaches a state wanting you enters it,
    ///   as of `at_ms`.
    /// - A run already in the inbox that moves to another state wanting you
    ///   keeps its place: it has needed you since it first did.
    /// - Any change of state is something this viewer has not seen, so the
    ///   seen mark goes with it. A question you looked at and that then failed
    ///   is a failure you have not looked at.
    fn restated(&mut self, run: RunId, before: Option<(TaskState, bool)>, at_ms: Option<u64>) {
        let Some(e) = self.get(run) else {
            self.entered.remove(&run);
            return;
        };
        let (state, placeholder) = (e.state, e.placeholder);
        if before.is_some_and(|(was, _)| was != state) {
            self.seen.remove(&run);
        }
        if placeholder || !wants_you(state) {
            self.entered.remove(&run);
            return;
        }
        let was_in = before.is_some_and(|(_, was_in)| was_in);
        if !was_in || !self.entered.contains_key(&run) {
            self.entered_count += 1;
            self.entered.insert(run, Entered { at_ms, order: self.entered_count });
        }
    }

    /// Whether a run is in the inbox.
    ///
    /// It entered and has not left: its state still wants you, and it is
    /// either a question — which stays until it is answered, whoever has
    /// looked at it — or something this viewer has not looked at yet.
    #[must_use]
    pub fn in_inbox(&self, e: &RosterEntry) -> bool {
        self.entered.contains_key(&e.run)
            && !e.placeholder
            && wants_you(e.state)
            && (e.state == TaskState::AwaitingInput || !self.is_seen(e.run))
    }

    /// The inbox: every run that needs you, oldest first, across every
    /// project.
    ///
    /// **First in, first out, by when each run started needing you** — not
    /// by state, not by project and not by urgency. With hundreds of agents
    /// running in the background, the one that has waited longest is the one
    /// to go to next, and an order that let a newer, louder agent jump the
    /// queue would starve the quiet one at the back.
    ///
    /// One exception, kept from the roster's old order because it is the rule
    /// the whole status module rests on: **a maybe never goes ahead of a
    /// certainty.** A question artm read off the screen at low confidence
    /// queues, first-in-first-out, behind every item artm is sure of, so `n`
    /// never skips a definite question to show you a guess.
    ///
    /// A run whose entry time nobody has said yet — learned from a listing,
    /// against a daemon too old to send `AgentNotes` — sorts as the oldest: it
    /// was already waiting when this client arrived.
    #[must_use]
    pub fn inbox(&self) -> Vec<RunId> {
        let mut items: Vec<(u8, u64, u64, RunId)> = self
            .entries
            .iter()
            .filter(|e| self.in_inbox(e))
            .filter_map(|e| {
                let entered = self.entered.get(&e.run)?;
                let tier = u8::from(e.confidence != Confidence::Certain);
                Some((tier, entered.at_ms.unwrap_or(0), entered.order, e.run))
            })
            .collect();
        items.sort_unstable();
        items.into_iter().map(|(.., run)| run).collect()
    }

    /// The inbox, for one project.
    #[must_use]
    pub fn inbox_in(&self, session: artm_core::SessionId) -> Vec<RunId> {
        self.inbox()
            .into_iter()
            .filter(|r| self.get(*r).is_some_and(|e| e.session == Some(session)))
            .collect()
    }

    /// Where `agent.focus_next_awaiting` goes from `from`.
    ///
    /// The item after `from` in the inbox when `from` is in it, wrapping;
    /// otherwise the oldest. So `n` from anywhere goes to whatever has waited
    /// longest, and `n` again from an unanswered question walks on rather
    /// than standing still — while a finish you have just looked at has left
    /// the inbox, so the next `n` is the oldest of what remains.
    #[must_use]
    pub fn inbox_next(&self, from: Option<RunId>) -> Option<RunId> {
        let inbox = self.inbox();
        match from.and_then(|r| inbox.iter().position(|x| *x == r)) {
            Some(i) => inbox.get((i + 1) % inbox.len()).copied(),
            None => inbox.first().copied(),
        }
    }

    fn apply_run(&mut self, ev: &RunEvent, ts_ms: u64, now: std::time::Instant) {
        let run = match ev {
            RunEvent::Started { run, .. }
            | RunEvent::StateChanged { run, .. }
            | RunEvent::Finished { run, .. }
            | RunEvent::Orphaned { run } => Some(*run),
            RunEvent::Metrics { .. } => None,
        };
        let before = run.and_then(|r| self.before(r));
        self.fold_run(ev, ts_ms, now);
        if let Some(run) = run {
            self.restated(run, before, Some(ts_ms));
        }
    }

    fn fold_run(&mut self, ev: &RunEvent, ts_ms: u64, now: std::time::Instant) {
        // A run that said anything other than "still idle" has overtaken
        // whatever was parked for it: one pending thing per run, newest
        // replacing older, and nothing replayed from a queue.
        match ev {
            RunEvent::Started { run, pane, label, .. } => {
                self.held.retain(|h| h.run != *run);
                // A run that is starting again has not been looked at since,
                // whatever was true of the run that bore this id before.
                self.seen.remove(run);
                let mut entry = RosterEntry::new(*run, *pane);
                if let Some(l) = label {
                    entry.label = l.clone();
                }
                // Starting, at Certain: artm launched it, so this one really is
                // observed rather than read off a screen.
                entry.state = TaskState::Starting;
                entry.confidence = Confidence::Certain;
                entry.since_ms = Some(ts_ms);
                match self.entries.iter_mut().find(|e| e.run == *run) {
                    Some(slot) => *slot = entry,
                    None => self.entries.push(entry),
                }
            }
            RunEvent::StateChanged {
                run,
                from,
                to,
                confidence,
                urgency,
                reason,
                duration_in_prev_ms,
            } => {
                let _ = duration_in_prev_ms;
                self.tokens_stale = true;
                // An agreeing report for something already parked: the
                // corroboration the damping is waiting for.
                if let Some(h) = self.held.iter_mut().find(|h| h.run == *run && h.to == *to) {
                    h.agreed = h.agreed.saturating_add(1);
                    h.confidence = *confidence;
                    h.urgency = *urgency;
                    if h.agreed >= DAMP_CONFIRMATIONS {
                        let h = *h;
                        self.held.retain(|x| x.run != *run);
                        self.publish(h);
                    }
                    return;
                }
                // Anything else overtakes whatever was parked for this run:
                // one pending thing per run, newest replacing older.
                self.held.retain(|h| h.run != *run);
                if Self::should_hold(*from, *to, reason) {
                    self.held.push(Held {
                        run: *run,
                        to: *to,
                        confidence: *confidence,
                        urgency: *urgency,
                        since: now,
                        agreed: 0,
                        ts_ms,
                    });
                    return;
                }
                if let Some(e) = self.entries.iter_mut().find(|e| e.run == *run) {
                    e.state = *to;
                    e.confidence = *confidence;
                    e.urgency = *urgency;
                    e.since_ms = Some(ts_ms);
                    e.note = match reason {
                        artm_proto::Reason::HarnessReported { detail } => {
                            detail.clone().filter(|d| !d.trim().is_empty())
                        }
                        _ => None,
                    };
                    e.placeholder = false;
                }
            }
            RunEvent::Finished { run, code, outcome, .. } => {
                self.tokens_stale = true;
                self.held.retain(|h| h.run != *run);
                // A run that has finished *again* is a finish nobody has
                // looked at, whatever was true of the last one.
                self.seen.remove(run);
                if let Some(e) = self.entries.iter_mut().find(|e| e.run == *run) {
                    e.state = match outcome {
                        artm_core::OutcomeClass::Success => TaskState::Finished,
                        artm_core::OutcomeClass::UserAbort => TaskState::Killed,
                        _ => TaskState::Failed,
                    };
                    // A reaped child is the definition of observed.
                    e.confidence = Confidence::Certain;
                    e.exit_code = *code;
                    e.urgency =
                        if e.state == TaskState::Failed { Urgency::High } else { Urgency::Normal };
                    e.since_ms = Some(ts_ms);
                    e.note = None;
                    e.placeholder = false;
                }
            }
            RunEvent::Orphaned { run } => {
                self.held.retain(|h| h.run != *run);
                if let Some(e) = self.entries.iter_mut().find(|e| e.run == *run) {
                    e.state = TaskState::Unknown;
                    // The daemon restarted and the process is gone. artm knows
                    // that much for certain, and `Unknown` is the honest state.
                    e.confidence = Confidence::Certain;
                }
            }
            RunEvent::Metrics { .. } => {}
        }
    }

    /// The display order: certain calls to action first, then maybes, then a
    /// finish nobody has looked at, then work in progress.
    ///
    /// Within a band, by urgency and then by run id, so the list does not
    /// reshuffle under the user's cursor every time a metric arrives.
    #[must_use]
    pub fn sorted(&self) -> Vec<&RosterEntry> {
        let mut out: Vec<&RosterEntry> = self.entries.iter().collect();
        out.sort_by_key(|e| (self.band(e), std::cmp::Reverse(e.urgency), e.run.raw()));
        out
    }

    /// The lines the roster pane draws.
    #[must_use]
    pub fn render(&self, width: u16, rows: u16) -> Vec<String> {
        let mut lines = Vec::new();
        if self.lagged {
            // Said first, because every count below it is understated.
            lines.push(clip("! events were dropped — list may be stale", width));
        }
        if self.entries.is_empty() {
            lines.push(clip("no runs", width));
            return lines;
        }
        lines.push(clip(&self.summary(), width));
        for e in self.sorted() {
            if lines.len() >= usize::from(rows) {
                break;
            }
            lines.push(e.line(width));
        }
        lines
    }

    /// Per-state run counts, in the order [`TaskState`] declares them.
    ///
    /// The shape `artm_proto::SessionSummary::run_states` uses, so the spaces
    /// pane can draw the session this client is attached to from the roster it
    /// already has rather than re-listing sessions to find out what it is
    /// already being told. Zero-count states are left out: a count of zero is
    /// not a fact the pane has room for.
    #[must_use]
    pub fn state_counts(&self) -> Vec<(TaskState, u32)> {
        let mut out: Vec<(TaskState, u32)> = Vec::new();
        for e in &self.entries {
            match out.iter_mut().find(|(s, _)| *s == e.state) {
                Some((_, n)) => *n += 1,
                None => out.push((e.state, 1)),
            }
        }
        // By glyph, which is stable and has no bearing on meaning: the point
        // is only that two frames with the same runs draw the same line, so
        // the counts do not reorder themselves under the user's eye.
        out.sort_by_key(|(s, _)| s.glyph());
        out
    }

    /// The counts the status bar shows.
    ///
    /// Certain and uncertain attention are counted separately, and the
    /// uncertain count is only shown when it is non-zero. "2 waiting" that
    /// might be one is not a number worth printing.
    #[must_use]
    pub fn summary(&self) -> String {
        self.summary_in(0)
    }

    /// The same counts, **in words where there is room for words**.
    ///
    /// `◐0 ●2` is two glyphs and two numbers with no key anywhere in the
    /// product, which is a vocabulary a user has to learn by reading
    /// `status.rs`. Where the row can afford it they get `2 waiting · 3
    /// working` instead, and the glyphs are the fallback rather than the
    /// default.
    ///
    /// The glyph form is still what a narrow row gets, and it is still a
    /// distinct glyph per state (see [`RowStatus::glyph`]) rather than colour,
    /// so nothing is lost by falling back -- only compressed.
    ///
    /// `cols` is a budget and not a width: this composes to fit within it and
    /// says so by picking a form, which is why it takes the number rather than
    /// being clipped afterwards by [`crate::attach::Segment::compose`]. Zero
    /// means "no budget stated", which is the glyph form.
    #[must_use]
    pub fn summary_in(&self, cols: usize) -> String {
        let certain = self.entries.iter().filter(|e| e.is_certainly_waiting()).count();
        let possible = self.entries.iter().filter(|e| e.is_possibly_waiting()).count();
        let busy = self.entries.iter().filter(|e| e.state.is_busy()).count();

        let mut words = String::new();
        let _ = write!(words, "{certain} waiting");
        if possible > 0 {
            let _ = write!(words, " (+{possible}?)");
        }
        let _ = write!(words, " · {busy} working");
        if cols > 0 && crate::paint::width_of(&words) <= cols {
            return words;
        }

        let mut s = String::new();
        let _ = write!(s, "{}{certain} ", TaskState::AwaitingInput.glyph());
        if possible > 0 {
            let _ = write!(s, "(+{possible}?) ");
        }
        let _ = write!(s, "{}{busy}", TaskState::Working.glyph());
        s
    }

    /// The ten statuses and what each one means, generated from
    /// [`RowStatus::ALL`].
    ///
    /// **Generated, so it cannot go stale.** The vocabulary is a closed set, so
    /// a legend written by hand would be a second table to keep in step with
    /// the first -- which is the failure `RowStatus::glyph`'s own doc comment
    /// is about. A status added to the enum appears here on the next build.
    #[must_use]
    pub fn legend() -> Vec<(char, &'static str)> {
        // The phrases, not the wire's words: a legend is read by a person,
        // and `awaiting_input` beside a sidebar that says `waiting` taught
        // two names for one state.
        RowStatus::ALL.iter().map(|s| (s.glyph(), s.phrase())).collect()
    }

    /// Adopt a `WorktreeChanges` reply.
    ///
    /// Replaces the map wholesale, like `SessionPaths` does and for the same
    /// reason: it is a whole answer, so arriving late, twice or out of order
    /// changes nothing. A worktree that has dropped out of the answer has gone
    /// back to unknown, which is the truth — it was removed, or the daemon lost
    /// the record — and keeping the last number would be showing a count for a
    /// directory that may not exist.
    pub fn adopt_changes(&mut self, changes: &[artm_proto::WorktreeChanged]) {
        self.changes = changes
            .iter()
            .map(|c| (c.worktree, Changed { uncommitted: c.uncommitted, commits: c.commits }))
            .collect();
    }

    /// What is in one worktree, or `None` if nobody has sampled it.
    #[must_use]
    pub fn changes_of(&self, worktree: artm_core::WorktreeId) -> Option<Changed> {
        self.changes.get(&worktree).copied()
    }

    /// What is in the worktree one agent is working in.
    ///
    /// `None` for an agent with no worktree, which is the common case: a run in
    /// the session's own folder has nothing artm could attribute changes to.
    #[must_use]
    pub fn changes_for(&self, e: &RosterEntry) -> Option<Changed> {
        e.worktree.and_then(|w| self.changes_of(w))
    }

    /// Whether any agent is working in a worktree at all.
    ///
    /// What `}` asks before saying nothing has changed, because the two cases
    /// read completely differently: "nothing has changed" is news about the
    /// agents, and "no agent is in a worktree" is news about this daemon's
    /// configuration.
    #[must_use]
    pub fn any_worktree(&self) -> bool {
        self.entries.iter().any(|e| e.worktree.is_some())
    }

    /// Whether any worktree's status is known at all.
    ///
    /// Distinguishes "sampled and clean" from "not sampled", which the key must
    /// say differently: one of them means there is nothing to go to, and the
    /// other means nobody knows yet.
    #[must_use]
    pub fn any_changes_known(&self) -> bool {
        self.entries.iter().any(|e| self.changes_for(e).is_some())
    }

    /// The run `agent.prev_changed` should jump to.
    ///
    /// [`Self::next_changed`]'s ordering walked the other way, so `}` and
    /// `{` are inverses rather than two traversals that disagree at the ends.
    #[must_use]
    pub fn prev_changed(&self, before: Option<RunId>) -> Option<RunId> {
        let ordered = self.changed_order();
        if ordered.is_empty() {
            return None;
        }
        match before.and_then(|r| ordered.iter().position(|x| *x == r)) {
            Some(i) => Some(ordered[(i + ordered.len() - 1) % ordered.len()]),
            None => ordered.last().copied(),
        }
    }

    /// The run `}` should jump to: the next agent that has done something.
    ///
    /// The same shape as [`Self::inbox_next`] down to the wrap, because it
    /// is the same gesture pointed at a different question and two keys that
    /// moved a cursor differently would be two things to learn. What it is
    /// *not* is a filter on state: an agent that has finished and left a diff
    /// behind is the most interesting thing on this list, and a dead run with
    /// uncommitted work is exactly what somebody pressing this has lost track
    /// of.
    #[must_use]
    pub fn next_changed(&self, after: Option<RunId>) -> Option<RunId> {
        let ordered = self.changed_order();
        if ordered.is_empty() {
            return None;
        }
        match after.and_then(|r| ordered.iter().position(|x| *x == r)) {
            Some(i) => Some(ordered[(i + 1) % ordered.len()]),
            None => Some(ordered[0]),
        }
    }

    /// The agents with known, non-zero changes, in the order the sidebar draws
    /// them.
    ///
    /// `sorted()` rather than an order of its own: the cursor lands where the
    /// eye already is, and a traversal that visited rows in a different order
    /// than they are drawn is a cursor that appears to jump backwards.
    fn changed_order(&self) -> Vec<RunId> {
        self.sorted()
            .into_iter()
            .filter(|e| self.changes_for(e).is_some_and(|c| c.any()))
            .map(|e| e.run)
            .collect()
    }
}

impl Roster {
    /// Which display band an entry falls in. Lower sorts first.
    ///
    /// The SPEC's total order — `AwaitingInput`, `Finished ∧ ¬seen`, `Working`,
    /// `Finished ∧ seen`, then the rest — laid over the certain/uncertain split
    /// this module already had, which is not negotiable and is not in the SPEC
    /// because it is a property of the roster rather than of the row: a
    /// `needs_attention` state at `Confidence::Low` is a *maybe*, and a product
    /// that shouts about maybes trains you to ignore it. So bands 0 and 1 are
    /// the two halves of `AwaitingInput`, and the SPEC's order resumes at 2.
    ///
    /// A method rather than a free function because seen-ness lives on the
    /// roster: it is a fact about a viewer, not about a run.
    fn band(&self, e: &RosterEntry) -> u8 {
        if e.is_certainly_waiting() {
            0
        } else if e.is_possibly_waiting() {
            1
        } else if self.row_status(e) == RowStatus::Unseen {
            // Above `Working`, which is the whole point: an agent that finished
            // while you were in another project must not read like one you read
            // ten minutes ago, and must not sort below one still typing.
            2
        } else if e.state.is_busy() {
            3
        } else if e.state == TaskState::Finished {
            4
        } else if e.state == TaskState::Idle {
            5
        } else {
            6
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use artm_core::{Key, OutcomeClass};
    use artm_proto::Reason;

    fn run(n: u32) -> RunId {
        RunId::from_parts(n, 1)
    }

    fn pane(n: u32) -> PaneId {
        PaneId::from_parts(n, 1)
    }

    fn ev(seq: u64, payload: Payload) -> Event {
        Event { seq, ts_ms: seq * 10, payload }
    }

    fn started(seq: u64, n: u32, label: &str) -> Event {
        ev(
            seq,
            Payload::Run(RunEvent::Started {
                run: run(n),
                pane: pane(n),
                label: Some(label.to_owned()),
                worktree: None,
            }),
        )
    }

    /// A transition with an explicit report behind it, which is never damped.
    ///
    /// The reason matters and used to be `Quiescence` here by accident: a
    /// `Working → Idle` reported as quiescence is the one transition
    /// [`Roster::should_hold`] parks, so a helper that used it would have had
    /// every test in this module silently asserting the damped path. The
    /// damped path has tests that say so.
    fn changed(seq: u64, n: u32, to: TaskState, confidence: Confidence, urgency: Urgency) -> Event {
        reported(
            seq,
            n,
            TaskState::Working,
            to,
            confidence,
            urgency,
            Reason::HarnessReported { detail: None },
        )
    }

    /// A `Working → Idle` whose only evidence is that nothing happened.
    fn went_quiet(seq: u64, n: u32) -> Event {
        reported(
            seq,
            n,
            TaskState::Working,
            TaskState::Idle,
            Confidence::Certain,
            Urgency::Low,
            Reason::Quiescence { idle_ms: 1000 },
        )
    }

    fn reported(
        seq: u64,
        n: u32,
        from: TaskState,
        to: TaskState,
        confidence: Confidence,
        urgency: Urgency,
        reason: Reason,
    ) -> Event {
        ev(
            seq,
            Payload::Run(RunEvent::StateChanged {
                run: run(n),
                from,
                to,
                confidence,
                reason,
                duration_in_prev_ms: 500,
                urgency,
            }),
        )
    }

    // ---- the rule this module exists for ----

    /// The central requirement: a state artm is not sure of must not look like
    /// one it is sure of.
    #[test]
    fn a_low_confidence_state_never_renders_the_same_as_a_certain_one() {
        for state in [
            TaskState::Starting,
            TaskState::Working,
            TaskState::Idle,
            TaskState::AwaitingInput,
            TaskState::Stalled,
            TaskState::Finished,
            TaskState::Failed,
            TaskState::Killed,
            TaskState::Unknown,
        ] {
            let certain = StateGlyph::of(state, Confidence::Certain);
            let medium = StateGlyph::of(state, Confidence::Medium);
            let low = StateGlyph::of(state, Confidence::Low);
            assert_eq!(certain.qualifier, None, "{state:?}");
            assert!(medium.qualifier.is_some(), "{state:?} at medium must be marked");
            assert!(low.qualifier.is_some(), "{state:?} at low must be marked");
            assert_ne!(certain.render(), low.render(), "{state:?}");
            assert_ne!(medium.render(), low.render(), "{state:?} must distinguish the two doubts");
            assert_ne!(
                StateGlyph::describe(state, Confidence::Certain),
                StateGlyph::describe(state, Confidence::Low),
                "{state:?}"
            );
            assert!(
                StateGlyph::describe(state, Confidence::Low).contains("unconfirmed"),
                "{state:?}"
            );
        }
    }

    /// The qualifier is the whole point, so it must survive the one thing that
    /// would otherwise drop it: a pane too narrow for the label.
    #[test]
    fn narrowing_the_roster_pane_clips_the_label_and_not_the_qualifier() {
        let mut e = RosterEntry::new(run(1), pane(1));
        e.label = "an extremely long run label that will not fit".into();
        e.state = TaskState::AwaitingInput;
        e.confidence = Confidence::Low;
        for width in 4..40u16 {
            let line = e.line(width);
            assert!(
                line.starts_with(&format!("{}?", TaskState::AwaitingInput.glyph())),
                "at width {width} the qualifier was lost: {line:?}"
            );
            assert!(line.chars().count() <= usize::from(width), "at width {width}: {line:?}");
        }
    }

    #[test]
    fn urgency_is_not_pressed_against_the_name() {
        let mut e = RosterEntry::new(run(1), pane(1));
        e.state = TaskState::AwaitingInput;
        e.confidence = Confidence::Certain;
        e.label = "fix".to_owned();
        e.urgency = Urgency::High;
        let high = e.line(40);
        e.urgency = Urgency::Normal;
        assert_eq!(high, e.line(40), "the glyph carries it, not a mark");
        assert!(high.ends_with(" fix"), "{high:?}");
    }

    #[test]
    fn a_certain_call_to_action_and_a_maybe_are_counted_separately() {
        let mut r = Roster::new();
        r.apply(&started(1, 1, "sure"));
        r.apply(&started(2, 2, "unsure"));
        r.apply(&changed(3, 1, TaskState::AwaitingInput, Confidence::Certain, Urgency::High));
        r.apply(&changed(4, 2, TaskState::AwaitingInput, Confidence::Low, Urgency::High));

        assert!(r.get(run(1)).unwrap().is_certainly_waiting());
        assert!(!r.get(run(2)).unwrap().is_certainly_waiting());
        assert!(r.get(run(2)).unwrap().is_possibly_waiting());

        let summary = r.summary();
        assert!(summary.contains("◐1"), "{summary}");
        assert!(summary.contains("(+1?)"), "an uncertain waiter must not be added in: {summary}");
    }

    #[test]
    fn a_summary_with_no_maybes_does_not_print_a_zero() {
        let mut r = Roster::new();
        r.apply(&started(1, 1, "a"));
        r.apply(&changed(2, 1, TaskState::AwaitingInput, Confidence::Certain, Urgency::Normal));
        assert!(!r.summary().contains('?'), "{}", r.summary());
    }

    // ---- the sort ----

    #[test]
    fn the_roster_floats_what_is_waiting_for_you_to_the_top() {
        let mut r = Roster::new();
        for i in 1..=4u32 {
            r.apply(&started(u64::from(i), i, &format!("r{i}")));
        }
        r.apply(&changed(10, 1, TaskState::Working, Confidence::Certain, Urgency::Low));
        r.apply(&changed(11, 2, TaskState::Finished, Confidence::Certain, Urgency::Low));
        r.apply(&changed(12, 3, TaskState::AwaitingInput, Confidence::Certain, Urgency::High));
        r.apply(&changed(13, 4, TaskState::Idle, Confidence::Certain, Urgency::Low));

        let order: Vec<&str> = r.sorted().iter().map(|e| e.name()).collect();
        assert_eq!(order[0], "r3", "the waiting run must be first: {order:?}");
        // `r2` has finished and nobody has looked at it, which is its own place
        // in the order and is **above** the run still working. Before
        // seen-ness folded into the status this read `r3, r1, r4, r2` and a
        // finish nobody had read sorted last of all.
        assert_eq!(order, vec!["r3", "r2", "r1", "r4"], "{order:?}");
    }

    #[test]
    fn a_certain_waiter_outranks_an_uncertain_one() {
        let mut r = Roster::new();
        r.apply(&started(1, 1, "maybe"));
        r.apply(&started(2, 2, "definitely"));
        r.apply(&changed(3, 1, TaskState::AwaitingInput, Confidence::Low, Urgency::High));
        r.apply(&changed(4, 2, TaskState::AwaitingInput, Confidence::Certain, Urgency::Low));
        let order: Vec<&str> = r.sorted().iter().map(|e| e.name()).collect();
        assert_eq!(
            order,
            vec!["definitely", "maybe"],
            "a sure thing must come before a maybe even at lower urgency"
        );
    }

    #[test]
    fn the_inbox_puts_a_certain_run_ahead_of_a_maybe_then_cycles() {
        let mut r = Roster::new();
        r.apply(&started(1, 1, "a"));
        r.apply(&started(2, 2, "b"));
        assert_eq!(r.inbox_next(None), None, "nothing is waiting yet");

        r.apply(&changed(3, 1, TaskState::AwaitingInput, Confidence::Low, Urgency::High));
        r.apply(&changed(4, 2, TaskState::AwaitingInput, Confidence::Certain, Urgency::Low));
        assert_eq!(r.inbox(), vec![run(2), run(1)], "the maybe queues behind the certainty");
        assert_eq!(r.inbox_next(None), Some(run(2)));
        assert_eq!(r.inbox_next(Some(run(2))), Some(run(1)));
        assert_eq!(r.inbox_next(Some(run(1))), Some(run(2)), "the cycle wraps");
    }

    // ---- the inbox ----

    fn finished(seq: u64, n: u32, outcome: OutcomeClass) -> Event {
        ev(
            seq,
            Payload::Run(RunEvent::Finished {
                run: run(n),
                code: Some(0),
                signal: None,
                outcome,
                duration_ms: 1,
                worktree_dirty: false,
            }),
        )
    }

    /// First in, first out, by when each run started needing you — not by
    /// state, urgency or run id. A failure that happened before a question
    /// was asked is ahead of it, however loud the question is.
    #[test]
    fn the_inbox_is_first_in_first_out_across_states() {
        let mut r = Roster::new();
        for i in 1..=4u32 {
            r.apply(&started(u64::from(i), i, &format!("r{i}")));
        }
        r.apply(&changed(10, 3, TaskState::Stalled, Confidence::Certain, Urgency::Normal));
        r.apply(&finished(11, 1, OutcomeClass::Success));
        r.apply(&changed(12, 4, TaskState::AwaitingInput, Confidence::Certain, Urgency::High));
        r.apply(&finished(13, 2, OutcomeClass::Failure));
        assert_eq!(r.inbox(), vec![run(3), run(1), run(4), run(2)]);
        assert_eq!(r.inbox_next(None), Some(run(3)), "n goes to the oldest");
    }

    /// Entering the inbox is not the last state change: a run that stalled
    /// and then asked has needed you since it stalled.
    #[test]
    fn a_move_between_two_states_that_want_you_keeps_its_place() {
        let mut r = Roster::new();
        r.apply(&started(1, 1, "a"));
        r.apply(&started(2, 2, "b"));
        r.apply(&changed(10, 1, TaskState::Stalled, Confidence::Certain, Urgency::Normal));
        r.apply(&changed(11, 2, TaskState::AwaitingInput, Confidence::Certain, Urgency::High));
        r.apply(&changed(12, 1, TaskState::AwaitingInput, Confidence::Certain, Urgency::High));
        assert_eq!(r.inbox(), vec![run(1), run(2)], "a still entered first");

        // Answered, and asking again: that is a new entry, at the back.
        r.apply(&changed(13, 1, TaskState::Working, Confidence::Certain, Urgency::Normal));
        assert_eq!(r.inbox(), vec![run(2)], "an answered question leaves");
        r.apply(&changed(14, 1, TaskState::AwaitingInput, Confidence::Certain, Urgency::High));
        assert_eq!(r.inbox(), vec![run(2), run(1)]);
    }

    /// A question stays until it is answered; everything else leaves once it
    /// has been looked at.
    #[test]
    fn looking_takes_an_ending_out_of_the_inbox_and_leaves_a_question_in() {
        let mut r = Roster::new();
        for i in 1..=5u32 {
            r.apply(&started(u64::from(i), i, &format!("r{i}")));
        }
        r.apply(&changed(10, 1, TaskState::AwaitingInput, Confidence::Certain, Urgency::High));
        r.apply(&finished(11, 2, OutcomeClass::Success));
        r.apply(&finished(12, 3, OutcomeClass::Failure));
        r.apply(&finished(13, 4, OutcomeClass::UserAbort));
        r.apply(&changed(14, 5, TaskState::Stalled, Confidence::Certain, Urgency::Normal));
        assert_eq!(r.inbox().len(), 5);
        for i in 1..=5u32 {
            r.mark_seen(run(i));
        }
        assert_eq!(r.inbox(), vec![run(1)], "only the question is left");
        r.apply(&changed(20, 1, TaskState::Working, Confidence::Certain, Urgency::Normal));
        assert!(r.inbox().is_empty(), "and answering it is what takes it out");
    }

    /// A question you looked at and that then failed is a failure you have not
    /// looked at — and it keeps the place it had.
    #[test]
    fn a_new_state_is_unseen_even_if_the_old_one_was_looked_at() {
        let mut r = Roster::new();
        r.apply(&started(1, 1, "a"));
        r.apply(&started(2, 2, "b"));
        r.apply(&changed(10, 1, TaskState::AwaitingInput, Confidence::Certain, Urgency::High));
        r.apply(&changed(11, 2, TaskState::AwaitingInput, Confidence::Certain, Urgency::High));
        r.mark_seen(run(1));
        r.apply(&finished(12, 1, OutcomeClass::Failure));
        assert_eq!(r.inbox(), vec![run(1), run(2)]);
        assert!(!r.is_seen(run(1)));
    }

    /// A run that was already waiting when the client attached entered the
    /// inbox when the daemon says it entered that state, not when the listing
    /// landed.
    #[test]
    fn a_listed_run_takes_its_entry_time_from_the_notes() {
        let summary = |n: u32, state: TaskState| artm_proto::AgentSummary {
            run: run(n),
            session: artm_core::SessionId::from_parts(1, 1),
            pane: pane(n),
            harness: None,
            label: Some(format!("r{n}")),
            state,
            confidence: Confidence::Certain,
            exit_code: None,
            worktree: None,
        };
        let mut r = Roster::new();
        r.adopt_agents(&[summary(1, TaskState::AwaitingInput), summary(2, TaskState::Finished)]);
        r.apply(&started(3, 3, "fresh"));
        r.apply(&changed(500, 3, TaskState::AwaitingInput, Confidence::Certain, Urgency::High));
        r.adopt_notes(&[
            artm_proto::AgentNote { run: run(1), state_since_ms: 900, note: None },
            artm_proto::AgentNote { run: run(2), state_since_ms: 100, note: None },
        ]);
        assert_eq!(r.inbox(), vec![run(2), run(1), run(3)]);
    }

    // ---- folding events ----

    #[test]
    fn a_run_artm_launched_is_starting_at_full_confidence() {
        let mut r = Roster::new();
        r.apply(&started(1, 1, "mine"));
        let e = r.get(run(1)).unwrap();
        assert_eq!(e.state, TaskState::Starting);
        assert_eq!(
            e.confidence,
            Confidence::Certain,
            "artm dispatched this run, so its existence is observed and not inferred"
        );
        assert_eq!(e.name(), "mine");
    }

    /// Was `a_run_with_no_label_shows_its_harness`, which asserted the name
    /// fell back to the harness that launched the run. There is no such
    /// harness any more, so the run's own id is the fallback -- and it still
    /// must not be empty, because a roster line with no name is unusable.
    #[test]
    fn a_run_with_no_label_shows_its_run_id() {
        let mut r = Roster::new();
        r.apply(&ev(
            1,
            Payload::Run(RunEvent::Started {
                run: run(1),
                pane: pane(1),
                label: None,
                worktree: None,
            }),
        ));
        let e = r.get(run(1)).unwrap();
        assert_eq!(e.name(), run(1).to_string());
        assert!(e.line(60).contains(e.name()), "{}", e.line(60));
    }

    #[test]
    fn a_finished_run_is_certain_because_the_child_was_reaped() {
        let mut r = Roster::new();
        r.apply(&started(1, 1, "a"));
        r.apply(&changed(2, 1, TaskState::Working, Confidence::Low, Urgency::Low));
        r.apply(&ev(
            3,
            Payload::Run(RunEvent::Finished {
                run: run(1),
                code: Some(0),
                signal: None,
                outcome: OutcomeClass::Success,
                duration_ms: 1234,
                worktree_dirty: false,
            }),
        ));
        let e = r.get(run(1)).unwrap();
        assert_eq!(e.state, TaskState::Finished);
        assert_eq!(e.confidence, Confidence::Certain);
        assert_eq!(e.exit_code, Some(0));
    }

    #[test]
    fn a_failed_run_is_raised_to_high_urgency_without_being_asked() {
        let mut r = Roster::new();
        r.apply(&started(1, 1, "a"));
        r.apply(&ev(
            2,
            Payload::Run(RunEvent::Finished {
                run: run(1),
                code: Some(1),
                signal: None,
                outcome: OutcomeClass::Failure,
                duration_ms: 1,
                worktree_dirty: true,
            }),
        ));
        let e = r.get(run(1)).unwrap();
        assert_eq!(e.state, TaskState::Failed);
        assert_eq!(e.urgency, Urgency::High, "a failure is something you need to be told about");
        assert!(e.is_certainly_waiting(), "Failed needs attention");
    }

    /// Two tests lived here, `a_flapping_run_is_latched_to_unknown_and_says_so`
    /// and `a_low_confidence_transition_does_not_clear_a_flap_latch`. They
    /// covered `RunEvent::StateFlapping` and the `flapping` latch on a roster
    /// entry, both deleted by `c9be930` on the grounds that the flap guard
    /// existed because prioritised regex rules contradicted each other, and
    /// facts do not flap. There is nothing left to latch and nothing left to
    /// clear, so the tests are gone rather than rewritten against a state the
    /// protocol can no longer report.
    #[test]
    fn an_orphaned_run_is_unknown_and_artm_is_certain_of_that() {
        let mut r = Roster::new();
        r.apply(&started(1, 1, "a"));
        r.apply(&ev(2, Payload::Run(RunEvent::Orphaned { run: run(1) })));
        let e = r.get(run(1)).unwrap();
        assert_eq!(e.state, TaskState::Unknown);
        assert_eq!(e.confidence, Confidence::Certain, "the process is definitely gone");
    }

    #[test]
    fn metrics_do_not_disturb_the_list() {
        let mut r = Roster::new();
        r.apply(&started(1, 1, "a"));
        r.apply(&changed(2, 1, TaskState::Working, Confidence::Certain, Urgency::Low));
        let before = r.get(run(1)).unwrap().clone();
        r.apply(&ev(
            3,
            Payload::Run(RunEvent::Metrics {
                run: run(1),
                cpu_pct: 90.0,
                cpu_ewma: 80.0,
                rss_bytes: 1 << 20,
                children: 2,
                out_bytes: 100,
                idle_ms: 0,
            }),
        ));
        assert_eq!(*r.get(run(1)).unwrap(), before, "a metric must not reshuffle the roster");
    }

    /// A roster missing events must say so. A confident but incomplete list is
    /// worse than an admittedly incomplete one, because the user acts on it.
    #[test]
    fn a_lagged_subscriber_says_the_list_may_be_stale() {
        let mut r = Roster::new();
        r.apply(&started(1, 1, "a"));
        assert!(!r.is_lagged());
        r.apply(&ev(2, Payload::SubscriberLagged { dropped: 40, resume_seq: 42 }));
        assert!(r.is_lagged());
        let lines = r.render(60, 10);
        assert!(lines[0].contains("dropped"), "{lines:?}");
        r.clear_lagged();
        assert!(!r.render(60, 10)[0].contains("dropped"));
    }

    #[test]
    fn the_last_sequence_is_tracked_so_a_reconnect_can_resume() {
        let mut r = Roster::new();
        r.apply_all(&[started(5, 1, "a"), started(9, 2, "b"), started(7, 3, "c")]);
        assert_eq!(r.last_seq(), 9, "the highest seq seen, not the last one applied");
        assert_eq!(r.len(), 3);
    }

    #[test]
    fn a_pane_exit_reaches_the_run_in_that_pane() {
        let mut r = Roster::new();
        r.apply(&started(1, 1, "a"));
        r.apply(&ev(2, Payload::PaneExited { pane: pane(1), code: Some(130), signal: None }));
        assert_eq!(r.get(run(1)).unwrap().exit_code, Some(130));
    }

    #[test]
    fn restarting_a_run_replaces_its_entry_rather_than_duplicating_it() {
        let mut r = Roster::new();
        r.apply(&started(1, 1, "a"));
        r.apply(&changed(2, 1, TaskState::Failed, Confidence::Certain, Urgency::High));
        r.apply(&started(3, 1, "a"));
        assert_eq!(r.len(), 1);
        assert_eq!(r.get(run(1)).unwrap().state, TaskState::Starting);
    }

    #[test]
    fn an_empty_roster_says_so_rather_than_drawing_nothing() {
        let r = Roster::new();
        assert_eq!(r.render(20, 5), vec!["no runs"]);
        assert!(r.is_empty());
    }

    #[test]
    fn the_roster_never_draws_more_lines_than_the_pane_has_rows() {
        let mut r = Roster::new();
        for i in 1..=30u32 {
            r.apply(&started(u64::from(i), i, &format!("run-{i}")));
        }
        let lines = r.render(30, 8);
        assert!(lines.len() <= 8, "{} lines in 8 rows", lines.len());
        for l in &lines {
            assert!(l.chars().count() <= 30, "{l:?}");
        }
    }

    /// A tab you cannot see is a tab that does not exist, and the one you are
    /// on has to be the one that is marked — a tab bar that marked the wrong
    /// one would be worse than none, because `<Tab>` would then look broken.
    #[test]
    fn the_tab_bar_numbers_by_position_and_marks_the_one_you_are_on() {
        let ids: Vec<artm_core::WindowId> =
            (0..3).map(|n| artm_core::WindowId::from_parts(n, 1)).collect();
        assert_eq!(tabs(&ids, Some(ids[1])), "tabs 1 [2] 3");
        assert_eq!(tabs(&ids, Some(ids[0])), "tabs [1] 2 3");
        // One window still draws a tab bar: a user who cannot see that there is
        // one tab cannot tell whether `t` did anything.
        assert_eq!(tabs(&ids[..1], Some(ids[0])), "tabs [1]");
        // An active window that is not in the list marks nothing rather than
        // marking the first: the two facts come from one snapshot, so they
        // cannot disagree, and guessing here would hide it if they ever did.
        assert_eq!(tabs(&ids, None), "tabs 1 2 3");
        assert_eq!(tabs(&[], None), "tabs");
    }

    // ---- `}` and `{` ----

    fn worktree(n: u32) -> artm_core::WorktreeId {
        <artm_core::WorktreeId as Key>::from_parts(n, 1)
    }

    fn agent(n: u32, wt: Option<u32>) -> artm_proto::AgentSummary {
        artm_proto::AgentSummary {
            session: artm_core::SessionId::from_parts(1, 1),
            pane: pane(n),
            run: run(n),
            label: Some(format!("a{n}")),
            harness: None,
            state: TaskState::Working,
            confidence: Confidence::Certain,
            exit_code: None,
            worktree: wt.map(worktree),
        }
    }

    fn seen(n: u32, uncommitted: u32, commits: u32) -> artm_proto::WorktreeChanged {
        artm_proto::WorktreeChanged { worktree: worktree(n), uncommitted, commits }
    }

    /// The one case the whole mechanism is shaped around. A worktree nobody has
    /// sampled must not be jumped to and must not be reported as clean: if this
    /// regresses, `}` sends somebody to a repository on the strength of no
    /// information at all.
    #[test]
    fn an_unsampled_worktree_is_neither_jumped_to_nor_called_clean() {
        let mut r = Roster::new();
        r.adopt_agents(&[agent(1, Some(1))]);
        assert!(r.any_worktree(), "the agent has a worktree");
        assert!(!r.any_changes_known(), "and nobody has looked in it");
        assert_eq!(r.next_changed(None), None);
        assert_eq!(r.changes_of(worktree(1)), None);
    }

    /// A sampled, clean worktree is an *answer*, and the difference from the
    /// case above is what lets the key say two different things.
    #[test]
    fn a_sampled_clean_worktree_is_known_and_still_not_jumped_to() {
        let mut r = Roster::new();
        r.adopt_agents(&[agent(1, Some(1))]);
        r.adopt_changes(&[seen(1, 0, 0)]);
        assert!(r.any_changes_known(), "a zero is an answer");
        assert_eq!(r.next_changed(None), None, "there is still nothing to go to");
    }

    /// The common case today: a run in the session's own folder. Nothing can be
    /// attributed to it, so the key must say so rather than say nothing has
    /// changed — which would be a claim about agents rather than about artm.
    #[test]
    fn with_nothing_in_a_worktree_at_all_there_is_nothing_to_jump_to() {
        let mut r = Roster::new();
        r.adopt_agents(&[agent(1, None), agent(2, None)]);
        assert!(!r.any_worktree());
        assert!(!r.any_changes_known());
        assert_eq!(r.next_changed(None), None);
        assert_eq!(r.prev_changed(None), None);
    }

    /// The traversal itself, and the invariant it shares with `<C-Space> n`: the
    /// two directions are inverses, and both wrap. A `}` that stopped at the
    /// end would leave the last changed agent unreachable from the first.
    #[test]
    fn the_two_directions_are_inverses_and_the_cycle_wraps() {
        let mut r = Roster::new();
        r.adopt_agents(&[agent(1, Some(1)), agent(2, Some(2)), agent(3, Some(3))]);
        // Only two of the three have anything in them.
        r.adopt_changes(&[seen(1, 2, 0), seen(2, 0, 0), seen(3, 0, 4)]);

        let first = r.next_changed(None).expect("one of them has changes");
        let second = r.next_changed(Some(first)).expect("and another");
        assert_ne!(first, second);
        assert_ne!(second, run(2), "the clean one is never visited");
        assert_eq!(r.next_changed(Some(second)), Some(first), "the cycle wraps");
        assert_eq!(r.prev_changed(Some(second)), Some(first), "the two must be inverses");
        assert_eq!(
            r.prev_changed(None),
            Some(second),
            "a first `{{` lands on the far end, not where `}}` would"
        );
    }

    /// Committed work counts. An agent that finished its task and committed is
    /// the most interesting row on the list, and its tree is clean by every
    /// uncommitted measure.
    #[test]
    fn commits_alone_are_enough_to_be_changed() {
        let mut r = Roster::new();
        r.adopt_agents(&[agent(1, Some(1))]);
        r.adopt_changes(&[seen(1, 0, 3)]);
        assert_eq!(r.next_changed(None), Some(run(1)));
        assert_eq!(r.changes_of(worktree(1)).map(|c| c.total()), Some(3));
    }

    /// A whole answer replaces the last one, so a worktree that has dropped out
    /// of it goes back to unknown rather than keeping a count for a directory
    /// that may since have been removed.
    #[test]
    fn a_worktree_missing_from_a_later_answer_goes_back_to_unknown() {
        let mut r = Roster::new();
        r.adopt_agents(&[agent(1, Some(1))]);
        r.adopt_changes(&[seen(1, 5, 0)]);
        assert!(r.any_changes_known());
        r.adopt_changes(&[]);
        assert!(!r.any_changes_known(), "it was not kept");
        assert_eq!(r.next_changed(None), None);
    }

    // ---- the row's glyph vocabulary ----

    /// The legend is generated from the closed set, so it cannot go stale --
    /// which is the objection this module raises against a written table, and
    /// the objection is right about a *written* one.
    /// The companion to the colour-stripped property, one layer down: the
    /// sidebar must be legible with **Unicode** stripped too.
    #[test]
    fn every_row_status_has_a_distinct_ascii_glyph_as_well() {
        let mut ascii: Vec<char> = RowStatus::ALL.iter().map(|s| s.ascii_glyph()).collect();
        ascii.sort_unstable();
        ascii.dedup();
        assert_eq!(ascii.len(), RowStatus::ALL.len(), "ten states, ten characters");
        for s in RowStatus::ALL {
            assert!(s.ascii_glyph().is_ascii(), "{s:?} must draw without UTF-8");
            assert_eq!(s.glyph_in(true), s.glyph());
            assert_eq!(s.glyph_in(false), s.ascii_glyph());
        }
        // The two that mean *this row wants you*, loudest in both tables.
        assert_eq!(RowStatus::Awaiting.ascii_glyph(), '!');
        assert_eq!(RowStatus::Working.ascii_glyph(), '*');
    }

    /// The counts are worth asking for after a state change, since a
    /// harness sends its count just ahead of one; asking settles it, and a
    /// change while the question is out makes it worth asking again.
    #[test]
    fn a_state_change_makes_the_token_counts_worth_asking_for() {
        let mut r = Roster::new();
        assert!(!r.wants_tokens(), "nothing has happened");
        r.apply(&started(1, 1, "fix"));
        assert!(!r.wants_tokens(), "a start is not the end of a turn");
        r.apply(&changed(2, 1, TaskState::AwaitingInput, Confidence::Certain, Urgency::High));
        assert!(r.wants_tokens());
        r.tokens_asked();
        assert!(!r.wants_tokens());
        r.apply(&changed(3, 1, TaskState::Working, Confidence::Certain, Urgency::Low));
        assert!(r.wants_tokens(), "changed again while the answer was on its way");
        r.adopt_tokens(&[artm_proto::RunTokens {
            run: run(1),
            tokens: artm_proto::TokenCount { input: 5, cached: 0, output: 1 },
        }]);
        assert_eq!(r.entries().next().and_then(|e| e.tokens).map(|t| t.input), Some(5));
        r.adopt_tokens(&[]);
        assert!(
            r.entries().next().and_then(|e| e.tokens).is_some(),
            "an answer that leaves a run out does not un-spend it"
        );
    }

    #[test]
    fn the_legend_names_every_status_and_is_generated_from_the_set() {
        let legend = Roster::legend();
        assert_eq!(legend.len(), RowStatus::ALL.len(), "one row per status, by construction");
        for s in RowStatus::ALL {
            let (glyph, word) = legend
                .iter()
                .find(|(g, _)| *g == s.glyph())
                .copied()
                .unwrap_or_else(|| panic!("{s:?} has no legend row"));
            assert_eq!(glyph, s.glyph());
            assert!(!word.is_empty(), "{s:?} must have a word");
        }
        // Distinct words as well as distinct glyphs: a legend with two rows
        // reading the same thing explains nothing.
        let mut words: Vec<&str> = legend.iter().map(|(_, w)| *w).collect();
        words.sort_unstable();
        let before = words.len();
        words.dedup();
        assert_eq!(words.len(), before, "every status needs its own word");
        // In the words the sidebar and the dashboard use, not the wire's.
        for (_, word) in &legend {
            assert!(!word.contains('_'), "a person reads the legend: {word:?}");
        }
        assert!(legend.contains(&(RowStatus::Awaiting.glyph(), "waiting")), "{legend:?}");
    }

    /// The words where there is room, the glyphs where there is not, and the
    /// glyphs are still one per state so nothing is lost by falling back.
    #[test]
    fn the_counts_are_named_in_words_when_the_row_can_afford_them() {
        let roster = Roster::new();
        let wide = roster.summary_in(40);
        assert!(wide.contains("waiting"), "{wide:?}");
        assert!(wide.contains("working"), "{wide:?}");

        let narrow = roster.summary_in(8);
        assert!(narrow.contains(TaskState::AwaitingInput.glyph()), "{narrow:?}");
        assert!(!narrow.contains("waiting"), "{narrow:?}");
        assert_eq!(narrow, roster.summary(), "no budget stated is the glyph form");
    }

    /// The one requirement the whole table rests on, asserted as a property
    /// rather than as nine assertions: a reader with colour stripped, in a
    /// light terminal, or who cannot tell green from red must still be able to
    /// tell two states apart. The first draft of this table collided
    /// `AwaitingInput`, `Working` and `Stalled` on one `●` and told them apart
    /// by colour, under a heading saying colour must never be the only
    /// carrier. If this regresses, the sidebar's central signal becomes
    /// unreadable for exactly the readers it was written for.
    #[test]
    fn every_row_status_draws_a_glyph_no_other_status_draws() {
        let mut seen: Vec<char> = Vec::new();
        for s in RowStatus::ALL {
            let g = s.glyph();
            assert!(!seen.contains(&g), "{s:?} draws {g:?}, which another status already draws");
            seen.push(g);
        }
        assert_eq!(seen.len(), RowStatus::ALL.len());
        // And the table covers the state space: every `TaskState` maps into it,
        // both ways round, so there is no state the sidebar cannot draw.
        let mut reached: Vec<RowStatus> = Vec::new();
        for state in ALL_STATES {
            for looked_at in [true, false] {
                let s = RowStatus::of(state, looked_at);
                if !reached.contains(&s) {
                    reached.push(s);
                }
            }
        }
        assert_eq!(reached.len(), RowStatus::ALL.len(), "reached {reached:?}");
    }

    /// Colour reinforces the glyph and never replaces it. `AwaitingInput` and
    /// an unread finish share the one colour that has to be seen from across a
    /// room, which is only safe *because* they are different glyphs.
    #[test]
    fn the_two_statuses_that_want_you_share_the_attention_colour() {
        for a in [Appearance::Dark, Appearance::Light, Appearance::Unknown] {
            assert_eq!(
                RowStatus::Awaiting.colour(a),
                RowStatus::Unseen.colour(a),
                "both mean `this row wants you`, in {a}"
            );
        }
        assert_ne!(RowStatus::Awaiting.glyph(), RowStatus::Unseen.glyph());
    }

    /// The whole reason the appearance capability exists: bright yellow (11) is
    /// the attention colour on a dark terminal and is unreadable on a white
    /// one, so the attention states must not be the same index in both. If this
    /// regresses, a user in a light terminal loses the one signal the product
    /// exists to deliver — and loses it invisibly, because the row still draws.
    #[test]
    fn the_attention_colour_is_not_the_same_index_in_a_light_terminal() {
        assert_eq!(RowStatus::Awaiting.colour(Appearance::Dark), Some(11));
        assert_ne!(
            RowStatus::Awaiting.colour(Appearance::Light),
            Some(11),
            "bright yellow on white is unreadable"
        );
    }

    /// A terminal that would not say must still get a legible row. The light
    /// column is the conservative one — unbrightened 0–7 hues read against
    /// either background — so `Unknown` takes it rather than guessing dark, and
    /// never takes an index that only works on one background.
    #[test]
    fn an_unknown_appearance_takes_the_column_that_reads_on_both() {
        for s in RowStatus::ALL {
            assert_eq!(
                s.colour(Appearance::Unknown),
                s.colour(Appearance::Light),
                "{s:?} must not guess dark"
            );
            if let Some(i) = s.colour(Appearance::Unknown) {
                assert!(i < 8, "{s:?} took a bright index ({i}) that only one background carries");
            }
        }
    }

    /// Dim grey (8) is near-black on a dark terminal and near-white on a light
    /// one, so the quiet states take the terminal's own foreground instead of
    /// an index. A regression here puts "not yet anything" rows at the mercy of
    /// whichever background the user happens to have.
    #[test]
    fn no_row_is_ever_drawn_in_the_grey_that_vanishes_on_both() {
        for s in RowStatus::ALL {
            for a in [Appearance::Dark, Appearance::Light, Appearance::Unknown] {
                assert_ne!(s.colour(a), Some(8), "{s:?} in {a}");
            }
        }
        assert_eq!(RowStatus::Idle.colour(Appearance::Dark), None);
        assert_eq!(RowStatus::Starting.colour(Appearance::Light), None);
    }

    /// A project row shows the loudest thing under it.
    #[test]
    fn a_parent_borrows_the_worst_of_its_children_by_the_attention_rank() {
        assert_eq!(
            RowStatus::worst([RowStatus::Working, RowStatus::Awaiting, RowStatus::Idle]),
            Some(RowStatus::Awaiting)
        );
        // `Unknown` outranks everything but a question, because the framing
        // broke and that is not a quiet state.
        assert_eq!(
            RowStatus::worst([RowStatus::Finished, RowStatus::Unknown]),
            Some(RowStatus::Unknown)
        );
        // An unread finish outranks a read one, and nothing else moves.
        assert_eq!(
            RowStatus::worst([RowStatus::Finished, RowStatus::Unseen]),
            Some(RowStatus::Unseen)
        );
        // Nothing here asks, so the liveliest wins rather than the first.
        assert_eq!(
            RowStatus::worst([RowStatus::Idle, RowStatus::Working, RowStatus::Starting]),
            Some(RowStatus::Working)
        );
        assert_eq!(RowStatus::worst([]), None, "a project with nothing under it has no state");
    }

    // ---- seen-ness ----

    /// The failure without this: an agent that finished while you were in
    /// another project looks exactly like one you read ten minutes ago. Its
    /// place in the order is what makes a list sortable by what wants
    /// attention, which a dot plus a modifier could not be.
    #[test]
    fn an_unread_finish_sorts_above_working_and_clears_when_it_is_looked_at() {
        let mut r = Roster::new();
        r.apply(&started(1, 1, "working"));
        r.apply(&started(2, 2, "done"));
        r.apply(&changed(3, 1, TaskState::Working, Confidence::Certain, Urgency::Low));
        r.apply(&ev(
            4,
            Payload::Run(RunEvent::Finished {
                run: run(2),
                code: Some(0),
                signal: None,
                outcome: OutcomeClass::Success,
                duration_ms: 1,
                worktree_dirty: false,
            }),
        ));
        let done = r.get(run(2)).expect("the finished run").clone();
        assert_eq!(r.row_status(&done), RowStatus::Unseen);
        assert_eq!(
            r.sorted().iter().map(|e| e.name()).collect::<Vec<_>>(),
            vec!["done", "working"],
            "an unread finish wants you more than a run still typing does"
        );

        r.mark_seen(run(2));
        let done = r.get(run(2)).expect("the finished run").clone();
        assert_eq!(r.row_status(&done), RowStatus::Finished);
        assert_eq!(done.state, TaskState::Finished, "the *state* never moved; only the viewer did");
        assert_eq!(
            r.sorted().iter().map(|e| e.name()).collect::<Vec<_>>(),
            vec!["working", "done"]
        );
    }

    /// A finish nobody has read must come back as unread when the run finishes
    /// *again*, or a resumed-and-refinished agent is silently marked as
    /// already dealt with.
    #[test]
    fn a_second_finish_is_unread_again() {
        let finish = |seq| {
            ev(
                seq,
                Payload::Run(RunEvent::Finished {
                    run: run(1),
                    code: Some(0),
                    signal: None,
                    outcome: OutcomeClass::Success,
                    duration_ms: 1,
                    worktree_dirty: false,
                }),
            )
        };
        let mut r = Roster::new();
        r.apply(&started(1, 1, "a"));
        r.apply(&finish(2));
        r.mark_seen(run(1));
        assert!(r.is_seen(run(1)));
        r.apply(&finish(3));
        assert!(!r.is_seen(run(1)), "a fresh finish is a fresh thing to read");
    }

    // ---- where the work is ----

    /// The branch when there is one, the path's last component when `HEAD` is
    /// detached, and **nothing** when the inventory has not arrived — never a
    /// placeholder, because a row that says `-` has made a claim.
    #[test]
    fn an_agent_row_says_the_branch_or_the_folder_and_otherwise_nothing() {
        let wt = |n: u32, path: &str, branch: Option<&str>| artm_proto::WorktreeSummary {
            id: worktree(n),
            path: path.to_owned(),
            repo: "/src/artm".to_owned(),
            branch: branch.map(str::to_owned),
            created_by_artm: true,
            in_use_by: 1,
        };
        let mut r = Roster::new();
        r.adopt_agents(&[agent(1, Some(1)), agent(2, Some(2)), agent(3, None)]);
        let entry = |r: &Roster, n: u32| r.get(run(n)).expect("the agent").clone();

        assert!(r.wants_worktrees(), "nobody has asked yet");
        assert_eq!(r.work_of(&entry(&r, 1)), None, "and nothing is drawn until somebody has");

        r.adopt_worktrees(&[
            wt(1, "/src/wt/fix", Some("artm/fix-1")),
            wt(2, "/src/wt/loose", None),
        ]);
        assert!(!r.wants_worktrees());
        assert_eq!(r.work_of(&entry(&r, 1)), Some("artm/fix-1"));
        assert_eq!(r.work_of(&entry(&r, 2)), Some("loose"), "a detached HEAD is named by its path");
        assert_eq!(r.work_of(&entry(&r, 3)), None, "an agent in the session's own folder has none");

        // An agent turning up in a worktree the last answer did not describe
        // is what makes the listing worth asking for again.
        r.adopt_agents(&[agent(4, Some(9))]);
        assert!(r.wants_worktrees());

        // The daemon answered and still does not describe it: that worktree is
        // known to be absent, not asked for on every event batch forever.
        r.adopt_worktrees(&[wt(1, "/src/wt/fix", Some("artm/fix-1"))]);
        assert!(!r.wants_worktrees(), "an answer that lacks it is final");
        r.adopt_agents(&[agent(5, Some(10))]);
        assert!(r.wants_worktrees(), "a worktree nobody has asked about yet still asks");
    }

    /// A run the inventory does not describe, after the daemon has answered,
    /// is not asked about again on every batch.
    #[test]
    fn a_run_the_inventory_left_out_is_not_asked_for_forever() {
        let mut r = Roster::new();
        r.apply(&started(1, 7, "orphan"));
        assert!(r.wants_inventory(), "a run heard of by event has no session yet");
        r.adopt_agents(&[]);
        assert!(!r.wants_inventory(), "the daemon answered without it");
    }

    // ---- time: damping the transition whose evidence is an absence ----

    /// §3.3 of the review, which is the whole of part two: artm can be certain
    /// its model called `ask_user` and still report a state that ended 400 ms
    /// ago. A `Working → Idle` backed by nothing but silence is the one
    /// transition held, and if this regresses the sidebar flickers to "idle"
    /// every time an agent pauses to think.
    #[test]
    fn a_working_to_idle_backed_by_silence_is_held_and_then_published() {
        let t0 = std::time::Instant::now();
        let mut r = Roster::new();
        r.apply_at(&started(1, 1, "a"), t0);
        r.apply_at(&changed(2, 1, TaskState::Working, Confidence::Certain, Urgency::Low), t0);

        r.apply_at(&went_quiet(3, 1), t0);
        assert_eq!(r.held(), 1, "it is parked");
        assert_eq!(r.get(run(1)).unwrap().state, TaskState::Working, "and not yet on the row");
        assert_eq!(r.next_deadline(), Some(t0 + DAMP_DEADLINE));

        // A tick inside the window changes nothing.
        assert!(!r.settle(t0 + DAMP_DEADLINE / 2));
        assert_eq!(r.get(run(1)).unwrap().state, TaskState::Working);

        assert!(r.settle(t0 + DAMP_DEADLINE), "the deadline publishes it");
        assert_eq!(r.get(run(1)).unwrap().state, TaskState::Idle);
        assert_eq!(r.held(), 0);
        assert_eq!(r.next_deadline(), None, "and the loop has nothing left to come back for");
    }

    /// The early exit: a corroborating report does not have to wait out the
    /// deadline. Without it the constant does all the work and the
    /// confirmation count is decoration.
    #[test]
    fn an_agreeing_report_publishes_a_held_transition_before_its_deadline() {
        let t0 = std::time::Instant::now();
        let mut r = Roster::new();
        r.apply_at(&started(1, 1, "a"), t0);
        r.apply_at(&went_quiet(2, 1), t0);
        for i in 1..DAMP_CONFIRMATIONS {
            r.apply_at(&went_quiet(2 + u64::from(i), 1), t0);
            assert_eq!(r.held(), 1, "still short of {DAMP_CONFIRMATIONS}");
        }
        r.apply_at(&went_quiet(2 + u64::from(DAMP_CONFIRMATIONS), 1), t0);
        assert_eq!(r.held(), 0);
        assert_eq!(r.get(run(1)).unwrap().state, TaskState::Idle);
    }

    /// **The asymmetry the whole mechanism rests on.** Never damp "needs you";
    /// always damp "probably done". A human waiting four hundred milliseconds
    /// longer than they had to is the failure this product cannot have, so
    /// this is asserted on its own and not as a consequence of the rule above.
    #[test]
    fn a_transition_into_a_state_that_wants_the_user_is_never_held() {
        let t0 = std::time::Instant::now();
        let mut r = Roster::new();
        r.apply_at(&started(1, 1, "a"), t0);
        // Quiescence — the weakest evidence there is — into the state the
        // product exists for. Published at once all the same.
        r.apply_at(
            &reported(
                2,
                1,
                TaskState::Working,
                TaskState::AwaitingInput,
                Confidence::Certain,
                Urgency::High,
                Reason::Quiescence { idle_ms: 1000 },
            ),
            t0,
        );
        assert_eq!(r.held(), 0, "nothing was parked");
        assert_eq!(r.get(run(1)).unwrap().state, TaskState::AwaitingInput);
        assert_eq!(r.next_deadline(), None);

        for to in ALL_STATES.into_iter().filter(|s| s.needs_attention()) {
            assert!(
                !Roster::should_hold(TaskState::Working, to, &Reason::Quiescence { idle_ms: 1 }),
                "{to:?} wants the user"
            );
        }
    }

    /// Only the transition whose evidence is an absence. Every other reason on
    /// that same transition names something artm *saw*, and damping an
    /// observation would be inventing a delay nobody asked for.
    #[test]
    fn a_working_to_idle_with_a_report_behind_it_is_published_at_once() {
        let t0 = std::time::Instant::now();
        let mut r = Roster::new();
        r.apply_at(&started(1, 1, "a"), t0);
        r.apply_at(&changed(2, 1, TaskState::Idle, Confidence::Certain, Urgency::Low), t0);
        assert_eq!(r.held(), 0);
        assert_eq!(r.get(run(1)).unwrap().state, TaskState::Idle);
        assert!(!Roster::should_hold(
            TaskState::Idle,
            TaskState::Idle,
            &Reason::Quiescence { idle_ms: 1 }
        ));
        assert!(!Roster::should_hold(
            TaskState::Working,
            TaskState::Idle,
            &Reason::Exited { code: Some(0), signal: None }
        ));
    }

    /// At most one pending thing per run, newest replacing older. A queue of
    /// transitions would be a second source of truth for a row, which is the
    /// thing §3.3's second rule names: recompute from live state, never replay.
    #[test]
    fn a_newer_transition_replaces_the_one_already_held_rather_than_queueing() {
        let t0 = std::time::Instant::now();
        let mut r = Roster::new();
        r.apply_at(&started(1, 1, "a"), t0);
        r.apply_at(&went_quiet(2, 1), t0);
        assert_eq!(r.held(), 1);
        // The model asked. Published immediately, and the stale "probably
        // done" goes with it rather than landing afterwards.
        r.apply_at(
            &reported(
                3,
                1,
                TaskState::Working,
                TaskState::AwaitingInput,
                Confidence::Certain,
                Urgency::High,
                Reason::ModelAsked,
            ),
            t0,
        );
        assert_eq!(r.held(), 0, "the park was dropped, not queued behind the publish");
        assert!(!r.settle(t0 + DAMP_DEADLINE * 2), "and never comes due");
        assert_eq!(r.get(run(1)).unwrap().state, TaskState::AwaitingInput);
    }

    /// The counts the status row reads are a function of the roster, and a
    /// transition that is being held is not in the roster yet. If this
    /// regresses, the row is being built from a queue.
    #[test]
    fn the_summary_counts_live_state_and_not_what_is_held() {
        let t0 = std::time::Instant::now();
        let mut r = Roster::new();
        r.apply_at(&started(1, 1, "a"), t0);
        r.apply_at(&changed(2, 1, TaskState::Working, Confidence::Certain, Urgency::Low), t0);
        let before = r.summary();
        r.apply_at(&went_quiet(3, 1), t0);
        assert_eq!(r.summary(), before, "a held transition is not on the status row");
        r.settle(t0 + DAMP_DEADLINE);
        assert_ne!(r.summary(), before, "and is, once it is the roster's own state");
    }

    #[test]
    fn clipping_leaves_an_ellipsis_so_truncation_is_visible() {
        assert_eq!(clip("short", 10), "short");
        assert_eq!(clip("abcdefghij", 5), "abcd…");
        assert_eq!(clip("abc", 0), "");

        // **This asserted the bug.** `日本語…` is seven display columns, and it
        // was the expected answer for a width of *four* -- because the clip
        // counted `char`s and so did the assertion. A row like that overran the
        // sidebar's frame into the pane beside it. Two columns for the one
        // character that fits, one for the ellipsis.
        assert_eq!(clip("日本語のラベル", 4), "日…", "a width is columns, not characters");
        assert_eq!(crate::paint::width_of(&clip("日本語のラベル", 4)), 3);
        assert!(
            crate::paint::width_of(&clip("日本語のラベル", 9)) <= 9,
            "and no width overruns: {:?}",
            clip("日本語のラベル", 9)
        );

        // A combining mark is one column, not two characters, so a name using
        // one is no longer clipped a column early.
        let decomposed = "e\u{301}clair";
        assert_eq!(
            clip(decomposed, 6),
            decomposed,
            "six columns is six columns, so nothing is clipped -- it used to count seven \
             `char`s and lose the r"
        );
    }

    // ---- an agent that was running before the client attached ----

    /// The attach snapshot names a run before any event about it has arrived,
    /// so `ensure` makes a row with a placeholder state. The listing that
    /// follows is the only thing that knows the run's state, and it must win
    /// over a placeholder: no event was ever folded into that row, so there is
    /// nothing fresher for the listing to walk backwards.
    #[test]
    fn a_listing_fills_in_a_row_the_snapshot_made() {
        let mut r = Roster::new();
        let session = artm_core::SessionId::from_parts(1, 1);
        r.ensure(run(3), pane(3), session);

        let mut waiting = agent(3, None);
        waiting.label = Some("fix-cart-total".into());
        waiting.state = TaskState::AwaitingInput;
        r.adopt_agents(&[waiting]);

        let e = r.get(run(3)).expect("the row is still there");
        assert_eq!(e.name(), "fix-cart-total", "the label from the listing is the name");
        assert_eq!(
            e.state,
            TaskState::AwaitingInput,
            "the listing's state replaces the placeholder"
        );
        assert_eq!(e.confidence, Confidence::Certain, "and so does its confidence");
    }

    /// **A note belongs to the state it was reported with.** The question an
    /// agent asked is not still its question once it is working again, and a
    /// sidebar that kept it would be telling you to answer something already
    /// answered.
    #[test]
    fn a_note_lasts_as_long_as_the_state_it_came_with() {
        let mut r = Roster::new();
        let asked = Reason::HarnessReported { detail: Some("approve: rm -rf build/?".to_owned()) };
        r.apply_all(&[
            started(1, 1, "fix-cart"),
            reported(
                2,
                1,
                TaskState::Working,
                TaskState::AwaitingInput,
                Confidence::Certain,
                Urgency::High,
                asked,
            ),
        ]);
        let e = r.get(run(1)).expect("the run");
        assert_eq!(e.note.as_deref(), Some("approve: rm -rf build/?"));
        assert_eq!(e.since_ms, Some(20), "the daemon's clock, from the event");

        r.apply_all(&[changed(3, 1, TaskState::Working, Confidence::Certain, Urgency::Low)]);
        let e = r.get(run(1)).expect("the run");
        assert_eq!(e.note, None, "answered, so no longer asked");
        assert_eq!(e.since_ms, Some(30));

        // A blank note is no note: a second line of spaces is a row of pane
        // spent saying nothing.
        let blank = Reason::HarnessReported { detail: Some("  ".to_owned()) };
        r.apply_all(&[reported(
            4,
            1,
            TaskState::Working,
            TaskState::AwaitingInput,
            Confidence::Certain,
            Urgency::High,
            blank,
        )]);
        assert_eq!(r.get(run(1)).expect("the run").note, None);
    }

    /// An agent that asked before you attached still says what it asked: the
    /// listing fills in what no event did, and walks back nothing one did.
    #[test]
    fn a_late_attach_reads_the_question_and_keeps_what_events_said() {
        let mut r = Roster::new();
        r.adopt_agents(&[artm_proto::AgentSummary {
            session: artm_core::SessionId::from_parts(0, 1),
            pane: pane(1),
            run: run(1),
            label: Some("fix-cart".to_owned()),
            harness: None,
            state: TaskState::AwaitingInput,
            confidence: Confidence::Certain,
            exit_code: None,
            worktree: None,
        }]);
        r.apply_all(&[started(2, 2, "coupons")]);
        assert!(r.wants_notes(), "a listed row has no age yet");
        r.adopt_notes(&[
            artm_proto::AgentNote { run: run(1), state_since_ms: 5, note: Some("approve?".into()) },
            artm_proto::AgentNote { run: run(2), state_since_ms: 1, note: Some("stale".into()) },
        ]);
        let one = r.get(run(1)).expect("listed");
        assert_eq!((one.since_ms, one.note.as_deref()), (Some(5), Some("approve?")));
        let two = r.get(run(2)).expect("started");
        assert_eq!((two.since_ms, two.note.as_deref()), (Some(20), None), "the event is fresher");
        assert!(!r.wants_notes());
    }

    /// A damped transition is aged from when it happened, not from when the
    /// damping let it through: the state was true from the start.
    #[test]
    fn a_damped_transition_is_aged_from_when_it_was_reported() {
        let t0 = std::time::Instant::now();
        let mut r = Roster::new();
        r.apply_at(&started(1, 1, "fix-cart"), t0);
        r.apply_at(&changed(2, 1, TaskState::Working, Confidence::Certain, Urgency::Low), t0);
        r.apply_at(&went_quiet(3, 1), t0);
        assert!(r.settle(t0 + DAMP_DEADLINE));
        let e = r.get(run(1)).expect("the run");
        assert_eq!(e.state, TaskState::Idle);
        assert_eq!(e.since_ms, Some(30));
    }

    /// A row that *has* folded an event keeps that event's state: the stream is
    /// fresher than any listing, which is the rule `adopt_agents` exists for.
    #[test]
    fn a_listing_does_not_walk_back_a_state_an_event_set() {
        let mut r = Roster::new();
        let session = artm_core::SessionId::from_parts(1, 1);
        r.ensure(run(3), pane(3), session);
        r.apply(&started(1, 3, "done-one"));
        r.apply(&changed(
            2,
            3,
            TaskState::Finished,
            Confidence::Certain,
            urgency_for(TaskState::Finished),
        ));

        let mut stale = agent(3, None);
        stale.state = TaskState::Working;
        r.adopt_agents(&[stale]);

        assert_eq!(r.get(run(3)).expect("row").state, TaskState::Finished);
    }

    /// A name nobody gave reads the way the CLI writes the id, `run:3`, not as
    /// the packed `u64` with the generation in its high bits.
    #[test]
    fn an_unlabelled_run_is_named_as_the_cli_names_it() {
        let e = RosterEntry::new(run(3), pane(3));
        assert_eq!(e.name(), run(3).to_string());
        assert!(!e.name().contains(&run(3).raw().to_string()));
    }
}
