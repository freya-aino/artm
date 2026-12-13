//! The two views the keymap promises: the event log and the dashboard.
//!
//! `<leader> e` has been bound to `view.event_log` and `<leader> d` to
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
//!   through — and the dashboard's facts are the attach loop's own [`Roster`],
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

/// The least a view panel can usefully be, which is [`crate::help`]'s floor for
/// [`crate::help`]'s reason: below this there is no box worth drawing, and the
/// screen the workbench refuses to draw on at all
/// ([`crate::workbench::MIN_ROWS`]) leaves exactly this much.
const MIN_PANEL: (u16, u16) = (24, 7);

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
        self.lines.push_front(line);
        while self.lines.len() > EVENT_LOG_CAP {
            self.lines.pop_back();
            self.dropped += 1;
        }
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
        let title = if self.dropped == 0 {
            "events · newest first".to_owned()
        } else {
            format!("events · newest first · {} dropped", self.dropped)
        };
        let body: Vec<String> = if self.lines.is_empty() {
            // Said rather than drawn as an empty box: a client attaches to a
            // quiet daemon all the time, and nothing is a fact here.
            vec!["nothing has happened since this client attached".to_owned()]
        } else {
            self.lines.iter().cloned().collect()
        };
        frame(&title, &body, area)
    }
}

/// The dashboard's lines: run state as the event stream left it.
///
/// Three bands — what the status row says, the per-state counts, then one line
/// per run in the roster's own order — and all three come out of [`Roster`],
/// which is what [`crate::dash`] folds events into. `artm dash` prints the same
/// facts to stdout; this is them on a screen.
///
/// The lagged flag leads, when it is set, because every number under it is
/// understated and a count that may be wrong should say so before it is read
/// rather than after.
#[must_use]
pub fn dashboard_lines(roster: &Roster) -> Vec<String> {
    let mut lines = Vec::new();
    if roster.is_lagged() {
        lines.push("! events were dropped — the counts below are understated".to_owned());
    }
    if roster.is_empty() {
        lines.push("no runs".to_owned());
        return lines;
    }
    lines.push(roster.summary());
    let counts = roster
        .state_counts()
        .into_iter()
        .map(|(state, n)| format!("{}{n} {state}", state.glyph()))
        .collect::<Vec<_>>()
        .join(" · ");
    if !counts.is_empty() {
        lines.push(counts);
    }
    for e in roster.sorted() {
        // Unclipped: `frame` clips to the box, and a width measured here would
        // be a second opinion about how wide the box turned out to be.
        let mut line = e.line(u16::MAX);
        // The one fact this view has that the sidebar's tree does not show on
        // the agent's own row: what is running it. `None` after the inventory
        // has spoken is a fact rather than a gap (see `RosterEntry::harness`),
        // so nothing is said about it.
        if let Some(h) = e.harness() {
            line.push_str(" · ");
            line.push_str(h);
        }
        lines.push(line);
    }
    lines
}

/// The dashboard as a panel centred in `area`.
#[must_use]
pub fn dashboard(roster: &Roster, area: Rect) -> Option<Panel> {
    frame("dashboard · run states", &dashboard_lines(roster), area)
}

/// Lay `body` out as a centred box inside `area`, titled and footed.
///
/// One row per line, in the order given, clipped to what the area holds — the
/// same shape [`crate::help::Panel::place`] produces, so the painter needs no
/// second draw path, and the same refusal below the smallest box worth
/// drawing. What does not fit is counted on the footer rather than scrolled
/// to, and the box keeps a column of `area` on each side so it reads as
/// floating over the panes.
#[must_use]
pub fn frame(title: &str, body: &[String], area: Rect) -> Option<Panel> {
    if area.w < MIN_PANEL.0 || area.h < MIN_PANEL.1 {
        return None;
    }
    let max_w = usize::from(area.w.saturating_sub(2));
    let max_h = usize::from(area.h).saturating_sub(2);
    // Never less than one row of content: at the smallest size `MIN_PANEL`
    // admits, the box gives up its margin rather than its only line.
    let body_h = max_h.saturating_sub(CHROME_ROWS).max(1);
    let inner_max = max_w.saturating_sub(2);

    let shown = body.len().min(body_h);
    let hidden = body.len() - shown;
    let footer = if hidden == 0 {
        "any key closes".to_owned()
    } else {
        format!("{hidden} more · any key closes")
    };

    let inner = body
        .iter()
        .take(shown)
        .map(|l| l.chars().count())
        .max()
        .unwrap_or(1)
        .max(title.chars().count())
        .max(footer.chars().count())
        .min(inner_max)
        .max(1);

    let rows = shown.max(1);
    let mut lines = Vec::with_capacity(rows + CHROME_ROWS);
    lines.push(format!("┌{}┐", "─".repeat(inner)));
    lines.push(format!("│{}│", pad(title, inner)));
    lines.push(format!("├{}┤", "─".repeat(inner)));
    for i in 0..rows {
        lines.push(format!("│{}│", pad(body.get(i).map_or("", String::as_str), inner)));
    }
    lines.push(format!("│{}│", pad(&footer, inner)));
    lines.push(format!("└{}┘", "─".repeat(inner)));

    let w = u16::try_from(inner + 2).unwrap_or(u16::MAX).min(area.w);
    let h = u16::try_from(lines.len()).unwrap_or(u16::MAX).min(area.h);
    let x = area.x + (area.w - w) / 2;
    let y = area.y + (area.h - h) / 2;
    Some(Panel { rect: Rect::new(x, y, w, h), lines })
}

/// Clip or pad `s` to exactly `width` characters.
fn pad(s: &str, width: usize) -> String {
    let mut out: String = s.chars().take(width).collect();
    let have = out.chars().count();
    if have < width {
        out.push_str(&" ".repeat(width - have));
    }
    out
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
        assert_eq!(log.lines().next(), Some("session backport closed"));
    }

    /// The dashboard is the roster, which is what `dash` folds into: the same
    /// glyph, the same qualifier on an unconfirmed state, the same counts.
    #[test]
    fn the_dashboard_draws_the_run_states_the_stream_folded() {
        let (_, roster) = log_of(&[started(1, run(1), "fix-tests"), waiting(2, run(1))]);
        let lines = dashboard_lines(&roster);
        assert!(lines[0].contains('1'), "the summary counts the waiting run: {lines:?}");
        assert!(
            lines.iter().any(|l| l.contains("awaiting_input")),
            "the per-state counts name the state: {lines:?}"
        );
        assert!(
            lines.iter().any(|l| l.contains("fix-tests")),
            "and the run has a line of its own: {lines:?}"
        );
    }

    /// Nothing folded yet is a fact, not an error.
    #[test]
    fn a_dashboard_with_no_runs_says_no_runs() {
        assert_eq!(dashboard_lines(&Roster::new()), vec!["no runs".to_owned()]);
        let panel = dashboard(&Roster::new(), AREA).expect("fits");
        assert!(panel.lines.join("\n").contains("no runs"));
    }

    /// The rule `status.rs` exists to enforce, carried into this view too: a
    /// count that is missing events must say so before it is read.
    #[test]
    fn a_lagged_roster_warns_above_its_own_counts() {
        let mut roster = Roster::new();
        roster.apply(&event(1, Payload::SubscriberLagged { dropped: 9, resume_seq: 1 }));
        let lines = dashboard_lines(&roster);
        assert!(lines[0].starts_with('!'), "the warning leads: {lines:?}");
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
                            line.chars().count(),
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
        assert!(roomy.lines[roomy.lines.len() - 2].contains("any key closes"), "{roomy:?}");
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
