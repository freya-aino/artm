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

/// How a state is drawn given how sure artm is of it.
///
/// Three forms rather than two, because `Medium` is a real third thing: a turn
/// whose text was derived rather than observed is not inconsistent, it is just
/// second-hand.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StateGlyph {
    /// What goes in a one-column slot.
    pub glyph: char,
    /// A marker drawn immediately after it, or `None` when the state is
    /// certain. This is the part that must not be dropped to save a column.
    pub qualifier: Option<char>,
}

impl StateGlyph {
    #[must_use]
    pub fn of(state: TaskState, confidence: Confidence) -> Self {
        match confidence {
            Confidence::Certain => Self { glyph: state.glyph(), qualifier: None },
            // Derived rather than observed: the state is right, the reading of
            // it is second-hand.
            Confidence::Medium => Self { glyph: state.glyph(), qualifier: Some('~') },
            // Something was inconsistent. The glyph still says which way artm
            // read it, because "unknown" would throw away information the user
            // wants, but it is never shown bare.
            Confidence::Low => Self { glyph: state.glyph(), qualifier: Some('?') },
        }
    }

    /// The two-column rendering.
    #[must_use]
    pub fn render(self) -> String {
        match self.qualifier {
            Some(q) => format!("{}{q}", self.glyph),
            None => format!("{} ", self.glyph),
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
    /// Milliseconds in the current state, from the event that set it.
    pub in_state_ms: u64,
    pub exit_code: Option<i32>,
    /// The worktree this agent is working in, once the inventory has said.
    ///
    /// `None` is two different things and both draw the same: an inventory
    /// that has not arrived, and an agent running in the session's own folder
    /// — which is the common case today and not a worktree at all. Neither can
    /// have changes attributed to it, so neither is ever drawn with a change
    /// marker, and `] w` passes over both.
    pub worktree: Option<artm_core::WorktreeId>,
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
            fallback_name: format!("run {}", run.raw()),
            // Unknown, not Starting: artm has heard a run exists and nothing
            // more, and `TaskState::default()` is `Unknown` for this reason.
            state: TaskState::default(),
            confidence: Confidence::default(),
            urgency: Urgency::default(),
            in_state_ms: 0,
            exit_code: None,
            worktree: None,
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
        if self.urgency == Urgency::High {
            s.push('!');
        } else {
            s.push(' ');
        }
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
/// Width here is characters, not display columns: artm-grid owns the
/// double-width question and a roster line is a label and a glyph, not
/// arbitrary terminal output. A label pasted from a CJK branch name will be
/// over-clipped rather than mis-measured, and over-clipping is the safe
/// direction — it cannot push the status bar off the row.
pub(crate) fn clip(s: &str, width: u16) -> String {
    let w = usize::from(width);
    if s.chars().count() <= w {
        return s.to_owned();
    }
    if w == 0 {
        return String::new();
    }
    let mut out: String = s.chars().take(w.saturating_sub(1)).collect();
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
/// is the tab's **position**, which is what `g t` moves through, and not the
/// window id — an id is a slot and a generation, and "window 7 of 3" is not a
/// thing a user can act on.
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
        }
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

    /// Whether any agent is still missing the facts only the inventory has.
    ///
    /// What the client asks before asking the daemon again: an agent heard of
    /// through `RunEvent::Started` has no session until a listing says so.
    #[must_use]
    pub fn wants_inventory(&self) -> bool {
        self.entries.iter().any(|e| e.session.is_none() || !e.listed)
    }

    /// Fold one event in.
    pub fn apply(&mut self, ev: &Event) {
        self.last_seq = self.last_seq.max(ev.seq);
        match &ev.payload {
            Payload::Run(run_event) => self.apply_run(run_event),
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
        for ev in events {
            self.apply(ev);
        }
    }

    /// Clear the lag flag, after a resync.
    pub fn clear_lagged(&mut self) {
        self.lagged = false;
    }

    fn apply_run(&mut self, ev: &RunEvent) {
        match ev {
            RunEvent::Started { run, pane, label, .. } => {
                let mut entry = RosterEntry::new(*run, *pane);
                if let Some(l) = label {
                    entry.label = l.clone();
                }
                // Starting, at Certain: artm launched it, so this one really is
                // observed rather than read off a screen.
                entry.state = TaskState::Starting;
                entry.confidence = Confidence::Certain;
                match self.entries.iter_mut().find(|e| e.run == *run) {
                    Some(slot) => *slot = entry,
                    None => self.entries.push(entry),
                }
            }
            RunEvent::StateChanged {
                run, to, confidence, urgency, duration_in_prev_ms, ..
            } => {
                if let Some(e) = self.entries.iter_mut().find(|e| e.run == *run) {
                    e.state = *to;
                    e.confidence = *confidence;
                    e.urgency = *urgency;
                    e.in_state_ms = 0;
                    let _ = duration_in_prev_ms;
                }
            }
            RunEvent::Finished { run, code, outcome, .. } => {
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
                }
            }
            RunEvent::Orphaned { run } => {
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

    /// The display order: certain calls to action first, then maybes, then
    /// work in progress, then everything finished.
    ///
    /// Within a band, by urgency and then by run id, so the list does not
    /// reshuffle under the user's cursor every time a metric arrives.
    #[must_use]
    pub fn sorted(&self) -> Vec<&RosterEntry> {
        let mut out: Vec<&RosterEntry> = self.entries.iter().collect();
        out.sort_by_key(|e| (band(e), std::cmp::Reverse(e.urgency), e.run.raw()));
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
        let certain = self.entries.iter().filter(|e| e.is_certainly_waiting()).count();
        let possible = self.entries.iter().filter(|e| e.is_possibly_waiting()).count();
        let busy = self.entries.iter().filter(|e| e.state.is_busy()).count();
        let mut s = String::new();
        let _ = write!(s, "{}{certain} ", TaskState::AwaitingInput.glyph());
        if possible > 0 {
            let _ = write!(s, "(+{possible}?) ");
        }
        let _ = write!(s, "{}{busy}", TaskState::Working.glyph());
        s
    }

    /// The run `agent.focus_prev_awaiting` should jump to.
    ///
    /// The same ordering as [`Self::next_awaiting`], walked the other way, so
    /// `<leader> n` and `<leader> N` are inverses of each other rather than two
    /// traversals that disagree at the ends of the list.
    #[must_use]
    pub fn prev_awaiting(&self, before: Option<RunId>) -> Option<RunId> {
        let ordered: Vec<RunId> = self
            .sorted()
            .into_iter()
            .filter(|e| e.state.needs_attention())
            .map(|e| e.run)
            .collect();
        if ordered.is_empty() {
            return None;
        }
        match before.and_then(|r| ordered.iter().position(|x| *x == r)) {
            Some(i) => Some(ordered[(i + ordered.len() - 1) % ordered.len()]),
            // Nothing selected yet: the last one, so that a first `<leader> N`
            // lands on the far end of the list rather than on the same entry a
            // first `<leader> n` would.
            None => ordered.last().copied(),
        }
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
    /// What `] w` asks before saying nothing has changed, because the two cases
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
    /// [`Self::next_changed`]'s ordering walked the other way, so `] w` and
    /// `[ w` are inverses rather than two traversals that disagree at the ends.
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

    /// The run `] w` should jump to: the next agent that has done something.
    ///
    /// The same shape as [`Self::next_awaiting`] down to the wrap, because it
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

    /// The run the "go to what is waiting for me" binding should jump to.
    ///
    /// Certain first. Jumping the user to a maybe when a definite one exists is
    /// the single most annoying thing this feature could do.
    #[must_use]
    pub fn next_awaiting(&self, after: Option<RunId>) -> Option<RunId> {
        let ordered: Vec<RunId> = self
            .sorted()
            .into_iter()
            .filter(|e| e.state.needs_attention())
            .map(|e| e.run)
            .collect();
        if ordered.is_empty() {
            return None;
        }
        match after.and_then(|r| ordered.iter().position(|x| *x == r)) {
            Some(i) => Some(ordered[(i + 1) % ordered.len()]),
            None => Some(ordered[0]),
        }
    }
}

/// Which display band an entry falls in. Lower sorts first.
fn band(e: &RosterEntry) -> u8 {
    if e.is_certainly_waiting() {
        0
    } else if e.is_possibly_waiting() {
        1
    } else if e.state.is_busy() {
        2
    } else if e.state == TaskState::Idle {
        3
    } else {
        4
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

    fn changed(seq: u64, n: u32, to: TaskState, confidence: Confidence, urgency: Urgency) -> Event {
        ev(
            seq,
            Payload::Run(RunEvent::StateChanged {
                run: run(n),
                from: TaskState::Working,
                to,
                confidence,
                reason: Reason::Quiescence { idle_ms: 1000 },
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
    fn high_urgency_is_marked_and_lower_urgency_is_not() {
        let mut e = RosterEntry::new(run(1), pane(1));
        e.state = TaskState::AwaitingInput;
        e.confidence = Confidence::Certain;
        e.urgency = Urgency::High;
        assert!(e.line(40).contains('!'), "{}", e.line(40));
        e.urgency = Urgency::Normal;
        assert!(!e.line(40).contains('!'), "{}", e.line(40));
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
        assert_eq!(order, vec!["r3", "r1", "r4", "r2"], "{order:?}");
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
    fn the_jump_to_what_is_waiting_prefers_a_certain_run_then_cycles() {
        let mut r = Roster::new();
        r.apply(&started(1, 1, "a"));
        r.apply(&started(2, 2, "b"));
        assert_eq!(r.next_awaiting(None), None, "nothing is waiting yet");

        r.apply(&changed(3, 1, TaskState::AwaitingInput, Confidence::Low, Urgency::High));
        r.apply(&changed(4, 2, TaskState::AwaitingInput, Confidence::Certain, Urgency::Low));
        assert_eq!(r.next_awaiting(None), Some(run(2)), "the certain one is jumped to first");
        assert_eq!(r.next_awaiting(Some(run(2))), Some(run(1)));
        assert_eq!(r.next_awaiting(Some(run(1))), Some(run(2)), "the cycle wraps");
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
        assert_eq!(e.name(), format!("run {}", run(1).raw()));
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
    /// one would be worse than none, because `g t` would then look broken.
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

    // ---- `] w` and `[ w` ----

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
    /// regresses, `] w` sends somebody to a repository on the strength of no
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

    /// The traversal itself, and the invariant it shares with `<leader> n`: the
    /// two directions are inverses, and both wrap. A `] w` that stopped at the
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
            "a first `[ w` lands on the far end, not where `] w` would"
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

    #[test]
    fn clipping_leaves_an_ellipsis_so_truncation_is_visible() {
        assert_eq!(clip("short", 10), "short");
        assert_eq!(clip("abcdefghij", 5), "abcd…");
        assert_eq!(clip("abc", 0), "");
        assert_eq!(clip("日本語のラベル", 4), "日本語…", "a clip must not split a character");
    }
}
