//! The two views the keymap promises: the event log and the dashboard.
//!
//! `<C-Space> e` has been bound to `view.event_log` and `<C-Space> D` to
//! `view.dashboard` since the keymap was written, and both reported their own
//! name on the status row — which is the right stand-in for an action nobody
//! served, and a poor substitute for the thing itself. This module is what
//! they draw.
//!
//! Like [`crate::help`] it is text and arithmetic and nothing else: no
//! compositor, no socket, no client state. What the event log holds is handed
//! to it one event at a time, what the dashboard draws is a borrowed
//! [`Roster`], and both answer with a [`Panel`] — so an empty log, a hundred
//! runs and a terminal too small for a box are all testable without a
//! terminal. [`crate::attach`] decides when one is open and
//! [`crate::paint`] turns the lines into cells.
//!
//! Four decisions:
//!
//! - **Both are overlays, not a pane.** The alternative — replacing the view
//!   pane's content — was rejected because the view pane is *mirrored*: its
//!   size is the size this client sent the daemon, the daemon reflowed the
//!   whole session to it, and a pane that stopped showing the mirror while a
//!   view was up would either keep that size for content that does not need it
//!   or renegotiate the session's geometry to open a log. An overlay costs the
//!   pane underneath for as long as it is up and nothing else. It also keeps
//!   the client's one promise about the screen — *one cursor, one answer* —
//!   intact, because a view is not a second place the cursor can be.
//! - **The panel type is [`crate::help`]'s.** The painter draws exactly one
//!   `Panel` per frame ([`crate::paint::Painter::set_panel`]) and dims its
//!   frame by looking at the characters, so building the same struct here
//!   means there is one overlay draw path, one rect patched per frame and one
//!   thing that can be open. A view-shaped panel type of its own would be a
//!   second of each.
//! - **The log is bounded, and the bound is named.** A client that kept every
//!   event a daemon ever sent would grow without limit for as long as it stays
//!   attached, which is the whole working day. [`EVENT_LOG_CAP`] says how many
//!   it keeps and why, and what fell off the end is *counted* rather than
//!   quietly forgotten: the title says how many were dropped, for the same
//!   reason the roster says that events were.
//! - **Nothing here folds events a second time.** The lines are
//!   [`crate::dash::describe`]'s — the same function `artm dash` prints
//!   through — and the dashboard's rows are the attach loop's own [`Roster`],
//!   which is what `dash` folds into. Two views of run state that disagreed
//!   about what a glyph means would be worse than one view.

use std::collections::{HashMap, VecDeque};

use artm_core::{Rect, SessionId};
use artm_proto::{Event, SessionSummary};

use crate::help::Panel;
use crate::status::Roster;

/// How many events the client keeps.
///
/// 256, and the number is a reading decision rather than a memory one. A line
/// is an event described in a sentence — a hundred bytes or so — so the ring
/// costs tens of kilobytes at this size and would still cost under a megabyte
/// at ten thousand; the reason not to hold ten thousand is that nothing can
/// read them. The panel clips to the rows a terminal has, there is no
/// scrolling (a view with a cursor is a mode, which is [`crate::help`]'s
/// argument and applies here unchanged), and `artm dash` is the unbounded
/// answer for anybody who wants the whole stream: it prints to a pipe, where a
/// log belongs. So the ring is sized to be comfortably more than the deepest
/// terminal anybody attaches with, which keeps "what fell off the end" a
/// consequence of time rather than of window size.
pub const EVENT_LOG_CAP: usize = 256;

/// The box's own rows: two borders, the title, the rule under it, the footer.
const CHROME_ROWS: usize = 5;

/// Recent events, newest first, bounded by [`EVENT_LOG_CAP`].
///
/// Two pieces of state, and the second is the less obvious one, for the reason
/// [`crate::dash::Watcher`] gives: a `SessionClosed` carries an id and nothing
/// else, so a log that did not remember the name from `SessionCreated` would
/// say `sess:3` is gone a minute after saying `backport` was created.
#[derive(Debug, Default, Clone)]
pub struct EventLog {
    /// Newest at the front, so drawing is a walk and the eviction is a pop.
    lines: VecDeque<String>,
    names: HashMap<SessionId, String>,
    /// How many lines the ring has thrown away, so the panel can say so.
    dropped: usize,
    /// Things that were already true when this client attached, above the
    /// stream and outside the ring. See [`Self::notice`].
    notices: Vec<String>,
}

impl EventLog {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adopt the session names a listing carries.
    ///
    /// The same seeding [`crate::dash::Watcher::seeded`] does, and for the same
    /// reason: a session that existed before this client attached has no
    /// `SessionCreated` in the stream, so without this its closure would be
    /// reported by id.
    pub fn seed_names(&mut self, sessions: &[SessionSummary]) {
        for s in sessions {
            self.names.insert(s.id, s.name.clone());
        }
    }

    /// Fold one event's *description* in.
    ///
    /// `roster` is the caller's, already holding this event: the line names the
    /// state the roster now has rather than the one it is leaving, which is the
    /// order [`crate::dash::Watcher::absorb`] established. Taking it borrowed is
    /// what keeps this out of the business of folding run state — the attach
    /// loop has exactly one [`Roster`] and this is a reader of it.
    ///
    /// An event `dash` has nothing to say about — a metrics sample, a pane
    /// title — adds no line, because a log of samples is one nobody reads.
    pub fn absorb(&mut self, ev: &Event, roster: &Roster) {
        let Some(line) = crate::dash::describe(ev, roster, &mut self.names) else {
            return;
        };
        // See `dash::clock_hms`: the timestamp rides every event on the wire
        // and both readers used to drop it, which left a panel a user leaves
        // open with no answer to "when did that happen".
        self.lines.push_front(format!("{} {line}", crate::dash::clock_hms(ev.ts_ms)));
        while self.lines.len() > EVENT_LOG_CAP {
            self.lines.pop_back();
            self.dropped += 1;
        }
    }

    /// Record something that was true *before* the stream started.
    ///
    /// A configuration warning is the case this exists for: "your project
    /// config was ignored" is not an event, it happened before this client
    /// opened a socket, and it is the single most important thing the client
    /// knows. Three properties, each deliberate:
    ///
    /// - **Outside the ring.** A notice is never evicted. The cap exists to
    ///   stop a long-lived client holding every event a daemon ever sent;
    ///   there are a handful of notices, they are bounded by the
    ///   configuration, and a busy minute must not be able to push "artm is
    ///   ignoring your settings" off the end.
    /// - **Above the stream**, because it is older than all of it and because
    ///   it is the reason the user opened this panel.
    /// - **In arrival order**, not newest-first. The lines below are a log and
    ///   read backwards; these are a list and read forwards.
    pub fn notice(&mut self, line: impl Into<String>) {
        self.notices.push(line.into());
    }

    /// How many notices there are, for a caller that wants to say so elsewhere.
    #[must_use]
    pub fn notice_count(&self) -> usize {
        self.notices.len()
    }

    /// The notices, in the order they were recorded.
    pub fn notices(&self) -> impl Iterator<Item = &str> + '_ {
        self.notices.iter().map(String::as_str)
    }

    /// The lines, newest first.
    pub fn lines(&self) -> impl Iterator<Item = &str> + '_ {
        self.lines.iter().map(String::as_str)
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.lines.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.lines.is_empty()
    }

    /// How many lines the ring has thrown away.
    #[must_use]
    pub const fn dropped(&self) -> usize {
        self.dropped
    }

    /// The panel this log draws in `area`, or `None` if it cannot hold a box.
    #[must_use]
    pub fn panel(&self, area: Rect) -> Option<Panel> {
        // The title names the notices because they break the one rule the rest
        // of the panel keeps: they are not events and they do not read
        // newest-first. A reader who is told "2 notices" reads the `!` rows
        // forwards and the rest backwards without having to work it out.
        // The title says UTC because the rows carry a clock and nothing else
        // on screen says which clock it is. See `dash::clock_hms`.
        let mut title = String::from("events · UTC · newest first");
        if !self.notices.is_empty() {
            title = format!(
                "events · UTC · {} notice{}, then newest first",
                self.notices.len(),
                if self.notices.len() == 1 { "" } else { "s" }
            );
        }
        if self.dropped > 0 {
            title.push_str(&format!(" · {} dropped", self.dropped));
        }
        let mut body: Vec<String> = self.notices.iter().map(|n| format!("! {n}")).collect();
        if self.lines.is_empty() {
            // Said rather than drawn as an empty box: a client attaches to a
            // quiet daemon all the time, and nothing is a fact here. Still said
            // under a notice, because the notice is not an event and a reader
            // who sees only it would otherwise wonder what fell off the end.
            if !body.is_empty() {
                body.push(String::new());
            }
            body.push("nothing has happened since this client attached".to_owned());
        } else {
            if !body.is_empty() {
                body.push(String::new());
            }
            body.extend(self.lines.iter().cloned());
        }
        frame(&title, &body, area)
    }
}

/// What the dashboard table is drawn from: the facts the attach loop holds.
#[derive(Debug, Clone, Copy)]
pub struct Table<'a> {
    pub roster: &'a Roster,
    pub spaces: &'a crate::spaces::Spaces,
    /// The clock the ages are counted against; `None` draws no ages.
    pub now_ms: Option<u64>,
    pub appearance: artm_term::Appearance,
    pub unicode: bool,
}

/// The column names, in order. `±` is the worktree's change count, and
/// `tokens` what the agent says it has read and written.
const COLUMNS: [&str; 8] = ["state", "agent", "project", "branch", "age", "±", "tokens", "note"];

/// Where the note is, which is the column that takes what is left.
const NOTE: usize = 7;

/// The widest the agent, project and branch columns grow before clipping,
/// so one long branch name cannot take the note's room from every row.
const CAPS: [usize; 3] = [24, 16, 32];

/// The narrowest a note is worth drawing at. Below this the note goes, and
/// then the branch, then the project, before any row is clipped.
const MIN_NOTE: usize = 12;

/// Two spaces between columns.
const SEP: &str = "  ";

impl Table<'_> {
    /// The dashboard: one row per run across every project, the ones waiting
    /// on you first, with what the sidebar has no room for on one line.
    ///
    /// **A table and not a box of tallies.** The panel this replaced was an
    /// unlabelled `◐1 ●4`, the same tally with enum names, and the rows the
    /// sidebar already drew — nothing in it was new, so there was no reason to
    /// open it. What the sidebar cannot do is put every run of every project
    /// side by side with its branch, its age, its changes and its note, which
    /// is the screen somebody running eight agents wants.
    ///
    /// In [`Roster::sorted`]'s order — waiting first — which is the sidebar's
    /// claim order and the order `n` walks. Each row is a [`Picker`](crate::picker::Picker) row whose
    /// choice is the run, so `<CR>` goes to it the way `<C-Space> a` does, and
    /// typing filters on the whole line: `waiting` leaves the waiting ones,
    /// a project's name that project's.
    ///
    /// `cols` is the width the rows are laid out to.
    #[must_use]
    pub fn rows(&self, cols: usize) -> (String, Vec<crate::picker::Row>) {
        use crate::paint::width_of;
        let entries = self.roster.sorted();
        let cells: Vec<[String; 8]> = entries
            .iter()
            .map(|e| {
                let status = self.roster.row_status(e);
                let glyph =
                    crate::status::StateGlyph::for_row_in(status, e.confidence, self.unicode);
                let project = e
                    .session
                    .and_then(|s| self.spaces.entries().find(|sp| sp.session == s))
                    .map_or_else(String::new, |sp| sp.label().to_owned());
                let age = match (self.now_ms, e.since_ms) {
                    (Some(now), Some(since)) => crate::tree::age(now.saturating_sub(since)),
                    _ => String::new(),
                };
                let changed = self
                    .roster
                    .changes_for(e)
                    .filter(crate::status::Changed::any)
                    .map_or_else(String::new, |c| format!("±{}", c.total()));
                [
                    format!("{} {}", glyph.render().trim_end(), status.phrase()),
                    e.name().to_owned(),
                    project,
                    self.roster.work_of(e).unwrap_or_default().to_owned(),
                    age,
                    changed,
                    e.tokens.map_or_else(String::new, |t| {
                        format!("{} in {} out", compact(t.input), compact(t.output))
                    }),
                    e.note.clone().unwrap_or_default(),
                ]
            })
            .collect();

        // Each column as wide as its widest cell or its name, capped.
        let mut widths: [usize; 8] = std::array::from_fn(|c| {
            cells.iter().map(|r| width_of(&r[c])).chain([width_of(COLUMNS[c])]).max().unwrap_or(0)
        });
        for (c, cap) in [1, 2, 3].into_iter().zip(CAPS) {
            widths[c] = widths[c].min(cap);
        }
        // A column nobody has a value for is not drawn: no runs have a branch
        // in a project that uses no worktrees, and a header over an empty
        // column is a promise the rows do not keep.
        let mut drawn: [bool; 8] =
            std::array::from_fn(|c| c < 2 || cells.iter().any(|r| !r[c].is_empty()));
        let used = |drawn: &[bool; 8], widths: &[usize; 8]| {
            (0..NOTE).filter(|c| drawn[*c]).map(|c| widths[c] + SEP.len()).sum::<usize>()
        };
        // Narrow screens give up the note, then the branch, then the tokens,
        // then the project.
        for drop in [NOTE, 3, 6, 2] {
            if !drawn[NOTE] || cols.saturating_sub(used(&drawn, &widths)) >= MIN_NOTE {
                break;
            }
            drawn[drop] = false;
        }
        if drawn[NOTE] {
            widths[NOTE] = cols.saturating_sub(used(&drawn, &widths));
        }

        let line = |cells: &[String; 8]| {
            let mut out = String::new();
            for c in (0..8).filter(|c| drawn[*c]) {
                if !out.is_empty() {
                    out.push_str(SEP);
                }
                let cell = fit_cell(&cells[c], widths[c]);
                // The numbers are right-aligned, so their units line up.
                if c == 4 || c == 5 {
                    out.push_str(&" ".repeat(widths[c] - width_of(&cell)));
                    out.push_str(&cell);
                } else {
                    out.push_str(&cell);
                    out.push_str(&" ".repeat(widths[c] - width_of(&cell)));
                }
            }
            out.trim_end().to_owned()
        };
        let header = line(&COLUMNS.map(str::to_owned));
        let rows = entries
            .iter()
            .zip(&cells)
            .map(|(e, cells)| {
                let row = crate::picker::Row::new(line(cells), crate::picker::Choice::Agent(e.run));
                match self.roster.row_status(e).colour(self.appearance) {
                    Some(c) => row.tinted(widths[0], artm_grid::Color::indexed(c)),
                    None => row,
                }
            })
            .collect();
        (header, rows)
    }

    /// The caption: how many runs, how many want you, and a warning first when
    /// the counts may be understated.
    #[must_use]
    pub fn caption(&self) -> String {
        let n = self.roster.sorted().len();
        let mut caption = format!("dashboard · {n} run{}", if n == 1 { "" } else { "s" });
        let waiting = self
            .roster
            .sorted()
            .iter()
            .filter(|e| self.roster.row_status(e) == crate::status::RowStatus::Awaiting)
            .count();
        if waiting > 0 {
            caption.push_str(&format!(" · {waiting} waiting"));
        }
        if self.roster.is_lagged() {
            caption.insert_str(0, "! events were dropped — counts understated · ");
        }
        caption
    }

    /// A fresh picker over the table, cursor on the first row.
    #[must_use]
    pub fn picker(&self, cols: usize) -> crate::picker::Picker {
        let (header, rows) = self.rows(cols);
        crate::picker::Picker::new(self.caption(), rows)
            .with_header(header)
            .spanning()
            .saying_when_empty("no runs")
            .entering("goes to it")
    }
}

/// A token count in at most four characters, the way the agent's own footer
/// writes it: `950`, `7.2k`, `96k`, `1.3M`.
pub(crate) fn compact(n: u64) -> String {
    // Integer arithmetic, so a count never rounds up past its unit's edge
    // into `1000k`.
    match n {
        0..1_000 => n.to_string(),
        1_000..10_000 => format!("{}.{}k", n / 1_000, n % 1_000 / 100),
        10_000..1_000_000 => format!("{}k", n / 1_000),
        1_000_000..10_000_000 => format!("{}.{}M", n / 1_000_000, n % 1_000_000 / 100_000),
        _ => format!("{}M", n / 1_000_000),
    }
}

/// `s` in `width` columns, ending in `…` when it was cut.
fn fit_cell(s: &str, width: usize) -> String {
    if crate::paint::width_of(s) <= width {
        return s.to_owned();
    }
    let mut out = crate::paint::fit(s, width.saturating_sub(1)).trim_end().to_owned();
    out.push('…');
    out
}

/// Lay `body` out as a centred box inside `area`, titled and footed.
///
/// One row per line, in the order given, clipped to what the area holds. The
/// box is [`Panel::boxed`]'s — the same one the which-key panel, the prompt and
/// the picker are drawn in — because a box drawn two ways is two sets of
/// off-by-ones for a painter that writes every cell of the rect a panel claims.
/// The minimum below which there is no box worth drawing is `boxed`'s too, and
/// so is the refusal.
///
/// What is left here is the one thing `boxed` cannot know: how many rows did
/// not fit, which is a fact about the list the caller is holding. That costs
/// repeating `boxed`'s own arithmetic for the body's height, and
/// `what_does_not_fit_is_counted_on_the_footer` is what keeps the two in step.
#[must_use]
pub fn frame(title: &str, body: &[String], area: Rect) -> Option<Panel> {
    let body_h = usize::from(area.h).saturating_sub(2).saturating_sub(CHROME_ROWS).max(1);
    let hidden = body.len().saturating_sub(body_h);
    let footer = if hidden == 0 {
        "<Esc> closes · other keys close it and act".to_owned()
    } else {
        format!("{hidden} more · <Esc> closes")
    };
    Panel::boxed(title, body, &footer, area)
}

#[cfg(test)]
mod tests {
    use super::*;
    use artm_core::{Confidence, Key as _, PaneId, RunId, TaskState, Urgency};
    use artm_proto::{Payload, RunEvent, event::Reason};

    /// The area an 80x24 terminal leaves for the panes.
    const AREA: Rect = Rect::new(0, 0, 80, 23);

    fn run(n: u32) -> RunId {
        RunId::from_parts(n, 1)
    }

    fn pane(n: u32) -> PaneId {
        PaneId::from_parts(n, 1)
    }

    fn event(seq: u64, payload: Payload) -> Event {
        Event { seq, ts_ms: seq * 1000, payload }
    }

    fn started(seq: u64, id: RunId, label: &str) -> Event {
        event(
            seq,
            Payload::Run(RunEvent::Started {
                run: id,
                pane: pane(1),
                label: Some(label.to_owned()),
                worktree: None,
            }),
        )
    }

    fn waiting(seq: u64, id: RunId) -> Event {
        event(
            seq,
            Payload::Run(RunEvent::StateChanged {
                run: id,
                from: TaskState::Working,
                to: TaskState::AwaitingInput,
                confidence: Confidence::Certain,
                reason: Reason::ModelAsked,
                duration_in_prev_ms: 72_000,
                urgency: Urgency::High,
            }),
        )
    }

    /// Fold a batch the way the attach loop does: the roster first, then the
    /// log, one event at a time.
    fn log_of(events: &[Event]) -> (EventLog, Roster) {
        let mut roster = Roster::new();
        let mut log = EventLog::new();
        for ev in events {
            roster.apply(ev);
            log.absorb(ev, &roster);
        }
        (log, roster)
    }

    /// The view's reason for existing: what happened, to what, newest first.
    #[test]
    fn the_log_names_what_happened_and_to_what_with_the_newest_at_the_top() {
        let (log, _) = log_of(&[started(1, run(1), "fix-tests"), waiting(2, run(1))]);
        let lines: Vec<&str> = log.lines().collect();
        assert_eq!(lines.len(), 2);
        assert!(lines[0].contains("working → awaiting_input"), "{lines:?}");
        assert!(lines[0].contains("fix-tests"), "the line names the run: {lines:?}");
        assert!(lines[1].contains("started"), "and the older line is below it: {lines:?}");
    }

    /// The bound. A client that held every event a daemon ever sent is a leak,
    /// and the cap is the only thing standing between this and one.
    #[test]
    fn the_ring_forgets_the_oldest_rather_than_growing_without_end() {
        let mut roster = Roster::new();
        let mut log = EventLog::new();
        for seq in 0..(EVENT_LOG_CAP * 2) {
            let ev = started(seq as u64 + 1, run(u32::try_from(seq).unwrap() + 1), "many");
            roster.apply(&ev);
            log.absorb(&ev, &roster);
        }
        assert_eq!(log.len(), EVENT_LOG_CAP, "the ring holds exactly its cap");
        assert_eq!(log.dropped(), EVENT_LOG_CAP, "and says how many it threw away");
        let panel = log.panel(AREA).expect("80x24 holds a box");
        assert!(panel.lines[1].contains("dropped"), "which the title admits: {:?}", panel.lines[1]);
    }

    /// A notice outranks the ring. The cap exists to bound a long-lived
    /// client's memory, not to let a busy minute push "artm is ignoring your
    /// configuration" off the end of the one panel that would have said so.
    #[test]
    fn a_notice_survives_a_ring_that_has_wrapped_twice_over() {
        let mut roster = Roster::new();
        let mut log = EventLog::new();
        log.notice("ignoring untrusted project config; run `artm trust`");
        for seq in 0..(EVENT_LOG_CAP * 2) {
            let ev = started(seq as u64 + 1, run(u32::try_from(seq).unwrap() + 1), "many");
            roster.apply(&ev);
            log.absorb(&ev, &roster);
        }
        assert_eq!(log.notice_count(), 1, "notices are not in the ring");
        let panel = log.panel(AREA).expect("80x24 holds a box");
        let body = panel.lines.join("\n");
        assert!(body.contains("artm trust"), "and the panel still says it: {body}");
    }

    /// Above the stream and marked, because it is older than all of it and is
    /// the reason the panel was opened.
    #[test]
    fn notices_lead_the_panel_and_the_title_says_how_many() {
        let (mut log, _) = log_of(&[started(1, run(1), "fix-tests")]);
        log.notice("ui.status_right is set and artm does not honour it yet");
        log.notice("defaults.harness names \"codex\", which no [[harness]] defines");

        let panel = log.panel(AREA).expect("80x24 holds a box");
        assert!(
            panel.lines[1].contains("2 notices"),
            "the title counts them: {:?}",
            panel.lines[1]
        );
        let first = panel.lines.iter().position(|l| l.contains("status_right")).expect("notice");
        let event = panel.lines.iter().position(|l| l.contains("fix-tests")).expect("the event");
        assert!(first < event, "notices come first: {:?}", panel.lines);
        assert!(
            panel.lines.iter().any(|l| l.contains("! ui.status_right")),
            "and are marked as not being events: {:?}",
            panel.lines
        );
        // Recorded forwards: these are a list, not a log.
        let second = panel.lines.iter().position(|l| l.contains("codex")).expect("notice");
        assert!(first < second, "in the order they were recorded: {:?}", panel.lines);
    }

    /// The quiet-daemon sentence still applies under a notice: a reader who saw
    /// only the notice would otherwise wonder what fell off the end.
    #[test]
    fn a_notice_does_not_stand_in_for_the_events_that_have_not_happened() {
        let mut log = EventLog::new();
        log.notice("project config changed since it was trusted; re-run `artm trust`");
        let panel = log.panel(AREA).expect("80x24 holds a box");
        let body = panel.lines.join("\n");
        assert!(body.contains("re-run `artm trust`"), "{body}");
        assert!(body.contains("nothing has happened since this client attached"), "{body}");
    }

    /// A sample is not a thing that happened. `dash` says nothing about one and
    /// neither does this, or a log of CPU readings is what you read instead of
    /// the event you were looking for.
    #[test]
    fn a_metrics_sample_adds_no_line() {
        let (log, _) = log_of(&[
            started(1, run(1), "fix-tests"),
            event(
                2,
                Payload::Run(RunEvent::Metrics {
                    run: run(1),
                    cpu_pct: 12.0,
                    cpu_ewma: 12.0,
                    rss_bytes: 1024,
                    children: 0,
                    out_bytes: 0,
                    idle_ms: 0,
                }),
            ),
        ]);
        assert_eq!(log.len(), 1, "{:?}", log.lines().collect::<Vec<_>>());
    }

    /// Attaching to a quiet daemon is the common case, and an empty box would
    /// look like a view that failed to draw.
    #[test]
    fn an_empty_log_says_so_rather_than_drawing_an_empty_box() {
        let panel = EventLog::new().panel(AREA).expect("fits");
        let text = panel.lines.join("\n");
        assert!(text.contains("nothing has happened"), "{text}");
    }

    /// A session closing carries an id and nothing else, so the name has to
    /// have been remembered from the listing that named it.
    #[test]
    fn a_session_is_named_by_what_the_listing_called_it() {
        let session = SessionId::from_parts(3, 1);
        let mut log = EventLog::new();
        log.seed_names(&[SessionSummary {
            id: session,
            name: "backport".to_owned(),
            workspace: artm_core::WorkspaceId::from_parts(1, 1),
            worktree: None,
            panes: 1,
            windows: 1,
            attached: 0,
            run_states: Vec::new(),
            created_ms: 0,
            last_activity_ms: 0,
            memory_bytes: 0,
        }]);
        let roster = Roster::new();
        log.absorb(&event(1, Payload::SessionClosed { session }), &roster);
        assert_eq!(log.lines().next(), Some("00:00:01 session backport closed"));
    }

    /// The dashboard drawn over `roster` in `area`, as the attach loop draws it.
    fn dashboard(roster: &Roster, area: Rect) -> Option<Panel> {
        let spaces = crate::spaces::Spaces::new();
        let table = Table {
            roster,
            spaces: &spaces,
            now_ms: None,
            appearance: artm_term::Appearance::default(),
            unicode: true,
        };
        table.picker(usize::from(area.w).saturating_sub(4)).panel(area)
    }

    /// One row per run under a header naming the columns, the state in words
    /// and not as `awaiting_input`, and the caption counting what wants you.
    #[test]
    fn the_dashboard_is_a_table_of_every_run() {
        let (_, roster) = log_of(&[
            started(1, run(1), "fix-tests"),
            started(2, run(2), "write-docs"),
            waiting(3, run(2)),
        ]);
        let panel = dashboard(&roster, Rect::new(0, 0, 100, 20)).expect("fits");
        let text = panel.lines.join("\n");
        assert!(panel.lines[1].contains("dashboard · 2 runs · 1 waiting"), "{text}");
        let header = &panel.lines[3];
        for column in ["state", "agent"] {
            assert!(header.contains(column), "{header:?}");
        }
        assert!(!text.contains("awaiting_input"), "{text}");
        // Waiting first, whatever order the runs started in.
        assert!(
            panel.lines[4].contains("waiting") && panel.lines[4].contains("write-docs"),
            "{text}"
        );
        assert!(panel.lines[5].contains("fix-tests"), "{text}");
        assert!(panel.highlight.is_some_and(|h| h.y == 4), "the cursor is on the first run");
    }

    /// Typing narrows the table on the whole line, so a state's word is a
    /// filter; `<CR>` takes the run the cursor is on.
    #[test]
    fn typing_a_state_filters_the_table_and_enter_takes_the_run() {
        use artm_config::{Key, KeyCode, Mods};
        let (_, roster) = log_of(&[
            started(1, run(1), "fix-tests"),
            started(2, run(2), "write-docs"),
            waiting(3, run(2)),
        ]);
        let spaces = crate::spaces::Spaces::new();
        let table = Table {
            roster: &roster,
            spaces: &spaces,
            now_ms: None,
            appearance: artm_term::Appearance::default(),
            unicode: true,
        };
        let mut picker = table.picker(96);
        for c in "start".chars() {
            let _ = picker.key(Key { code: KeyCode::Char(c), mods: Mods::empty() });
        }
        assert_eq!(picker.shown().len(), 1, "only the starting run");
        assert_eq!(
            picker.key(Key { code: KeyCode::Enter, mods: Mods::empty() }),
            crate::picker::Picked::Taken(crate::picker::Choice::Agent(run(1)))
        );
    }

    /// A narrow screen gives up the note and the columns beside the name, never
    /// the state or the name.
    #[test]
    fn a_narrow_table_keeps_the_state_and_the_name() {
        let (_, roster) = log_of(&[started(1, run(1), "fix-tests"), waiting(2, run(1))]);
        let panel = dashboard(&roster, Rect::new(0, 0, 30, 12)).expect("fits");
        let row = &panel.lines[4];
        assert!(row.contains("waiting") && row.contains("fix-tests"), "{row:?}");
    }

    /// What an agent has spent is a column of its own, written the way the
    /// agent's footer writes it, and empty -- not zero -- for a harness that
    /// does not count. With nobody counting, there is no column at all.
    #[test]
    fn the_tokens_column_shows_what_a_counting_agent_has_spent() {
        let (_, mut roster) =
            log_of(&[started(1, run(1), "fix-tests"), started(2, run(2), "by-hand")]);
        let none = dashboard(&roster, Rect::new(0, 0, 100, 20)).expect("fits");
        assert!(!none.lines[3].contains("tokens"), "nobody counts: {:?}", none.lines[3]);

        roster.adopt_tokens(&[artm_proto::RunTokens {
            run: run(1),
            tokens: artm_proto::TokenCount { input: 96_400, cached: 80_000, output: 7_250 },
        }]);
        let panel = dashboard(&roster, Rect::new(0, 0, 100, 20)).expect("fits");
        let text = panel.lines.join("\n");
        assert!(panel.lines[3].contains("tokens"), "{text}");
        let counted = panel.lines.iter().find(|l| l.contains("fix-tests")).expect("{text}");
        assert!(counted.contains("96k in 7.2k out"), "{counted:?}");
        let by_hand = panel.lines.iter().find(|l| l.contains("by-hand")).expect("{text}");
        assert!(!by_hand.contains(" in ") && !by_hand.contains('0'), "{by_hand:?}");
    }

    /// Four characters at most, never rounded up across a unit's edge.
    #[test]
    fn a_token_count_is_written_short() {
        for (n, s) in [
            (0, "0"),
            (950, "950"),
            (1_000, "1.0k"),
            (7_250, "7.2k"),
            (9_999, "9.9k"),
            (96_400, "96k"),
            (999_999, "999k"),
            (1_300_000, "1.3M"),
            (42_000_000, "42M"),
        ] {
            assert_eq!(compact(n), s, "{n}");
        }
    }

    /// Nothing folded yet is a fact, not an error.
    #[test]
    fn a_dashboard_with_no_runs_says_no_runs() {
        let panel = dashboard(&Roster::new(), AREA).expect("fits");
        assert!(panel.lines.join("\n").contains("no runs"));
    }

    /// The rule `status.rs` exists to enforce, carried into this view too: a
    /// count that is missing events must say so before it is read.
    #[test]
    fn a_lagged_roster_warns_before_its_own_counts() {
        let mut roster = Roster::new();
        roster.apply(&event(1, Payload::SubscriberLagged { dropped: 9, resume_seq: 1 }));
        let panel = dashboard(&roster, Rect::new(0, 0, 120, 20)).expect("fits");
        assert!(panel.lines[1].starts_with("│!"), "the warning leads: {:?}", panel.lines[1]);
    }

    /// The invariant the painter is written against: it patches a rect, and a
    /// line shorter or longer than the rect would leave a hole in the box or
    /// spill out of it.
    #[test]
    fn every_line_is_exactly_as_wide_as_the_rect() {
        let (log, roster) = log_of(&[started(1, run(1), "fix-tests"), waiting(2, run(1))]);
        for cols in [24u16, 40, 60, 80, 132, 300] {
            for rows in [7u16, 8, 12, 24, 60] {
                let area = Rect::new(0, 0, cols, rows);
                for panel in [log.panel(area), dashboard(&roster, area)] {
                    let panel = panel.expect("fits");
                    assert!(panel.rect.w <= cols && panel.rect.h <= rows, "{cols}x{rows}");
                    assert_eq!(panel.lines.len(), usize::from(panel.rect.h), "{cols}x{rows}");
                    for line in &panel.lines {
                        assert_eq!(
                            crate::paint::width_of(line),
                            usize::from(panel.rect.w),
                            "{cols}x{rows}: {line:?}"
                        );
                    }
                }
            }
        }
    }

    /// A terminal too small for a box gets no box rather than a broken one —
    /// the same answer `help` gives, because covering the status row to show a
    /// log would hide the one line that says where you are.
    #[test]
    fn a_terminal_too_small_for_a_box_gets_none_rather_than_a_broken_one() {
        let (log, roster) = log_of(&[started(1, run(1), "fix-tests")]);
        for area in [Rect::new(0, 0, 23, 20), Rect::new(0, 0, 80, 6), Rect::new(0, 0, 0, 0)] {
            assert!(log.panel(area).is_none(), "{area:?}");
            assert!(dashboard(&roster, area).is_none(), "{area:?}");
        }
    }

    /// Clipping is counted, not silent: a log on a short terminal has to say
    /// that there is more of it, or it is indistinguishable from a log that is
    /// all there.
    #[test]
    fn what_does_not_fit_is_counted_on_the_footer() {
        let mut roster = Roster::new();
        let mut log = EventLog::new();
        for seq in 1..=40u64 {
            let ev = started(seq, run(u32::try_from(seq).unwrap()), "many");
            roster.apply(&ev);
            log.absorb(&ev, &roster);
        }
        let panel = log.panel(Rect::new(0, 0, 60, 12)).expect("fits");
        let footer = &panel.lines[panel.lines.len() - 2];
        let shown = panel.lines.len() - CHROME_ROWS;
        let hidden: usize = footer
            .trim_start_matches('\u{2502}')
            .split_whitespace()
            .next()
            .and_then(|n| n.parse().ok())
            .expect("the count leads the footer");
        assert_eq!(shown + hidden, log.len(), "every line is either drawn or counted");

        let roomy = log.panel(Rect::new(0, 0, 100, 60)).expect("fits");
        assert!(roomy.lines[roomy.lines.len() - 2].contains("<Esc> closes"), "{roomy:?}");
    }

    /// The box is the one `paint` knows how to dim, which it decides by looking
    /// at the characters rather than at the rows.
    #[test]
    fn the_box_is_drawn_with_the_frame_characters_the_painter_dims() {
        let panel = dashboard(&Roster::new(), AREA).expect("fits");
        assert!(panel.lines[0].chars().all(crate::help::is_frame), "{:?}", panel.lines[0]);
        assert_eq!(
            panel.lines[1].chars().filter(|c| crate::help::is_frame(*c)).count(),
            2,
            "a body row is frame at each end and nowhere else: {:?}",
            panel.lines[1]
        );
    }
}
