//! The spaces pane: the projects this daemon is holding.
//!
//! The top-left pane, above the agents list. It answers the question you have
//! the moment you reattach — *what else is open?* — without making you detach
//! to run `artm ls`, which is the only way the client could answer it before.
//!
//! ## What a "space" is here, and what it is not yet
//!
//! A space is a **session**, grouped under its workspace. That is one step
//! short of what the pane is for: a space wants to be a *project*, named for
//! the directory the work is in, and two things stand between this pane and
//! that name.
//!
//! 1. **The daemon has one workspace.** `artmd` creates every session with
//!    `WorkspaceId::from_parts(0, 1)` — see its `create_session` — so grouping
//!    by workspace today puts everything in one group. The grouping is written
//!    anyway, and the group header is drawn only when the sessions genuinely
//!    span more than one workspace, so the pane starts telling the truth the
//!    day the daemon does.
//! 2. **No path reaches the client.** `Session::cwd` exists daemon-side and
//!    [`artm_proto::SessionSummary`] does not carry it. Adding a field to that
//!    struct is not an additive wire change — postcard is not self-describing,
//!    which is the whole argument of `artm-proto/tests/golden.rs` — so a real
//!    project label is a `PROTO_MAJOR` bump or a feature-gated message, and
//!    neither belongs in a layout change. Until then the label is the
//!    session's name, which for a session artm named is its branch.
//!
//! ## Why it is folded from events rather than polled
//!
//! The same reason [`crate::status::Roster`] is: a client that re-listed
//! sessions on a timer would be asking the daemon for state it is already
//! being sent. The baseline is one `ListSessions` before the attach, and
//! `SessionCreated`/`SessionClosed`/`SessionAttached`/`SessionDetached` keep it
//! current. Run-state counts are the exception and are honest about it — see
//! [`Spaces::set_states`].

use std::fmt::Write as _;

use artm_core::{SessionId, TaskState, WorkspaceId, WorktreeId};
use artm_proto::{Event, Payload, SessionSummary};

use crate::status::clip;

/// One session, as the spaces pane draws it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Space {
    pub session: SessionId,
    pub name: String,
    pub workspace: WorkspaceId,
    pub worktree: Option<WorktreeId>,
    /// How many clients are attached. Drawn as a marker, not a number: the
    /// interesting fact is "someone else is in here", not how many.
    pub attached: u32,
    /// Per-state run counts. See [`Spaces::set_states`] for which of these are
    /// live and which are as of the listing.
    pub run_states: Vec<(TaskState, u32)>,
}

impl Space {
    #[must_use]
    fn from_summary(s: &SessionSummary) -> Self {
        Self {
            session: s.id,
            name: s.name.clone(),
            workspace: s.workspace,
            worktree: s.worktree,
            attached: s.attached,
            run_states: s.run_states.clone(),
        }
    }

    /// The counts, as `◐1 ●2`, with the zeros left out.
    ///
    /// A zero is noise in a pane this narrow, and "no runs here" is better said
    /// by an empty column than by a row of zeros the eye has to subtract.
    #[must_use]
    pub fn counts(&self) -> String {
        let mut s = String::new();
        for (state, n) in self.run_states.iter().filter(|(_, n)| *n > 0) {
            if !s.is_empty() {
                s.push(' ');
            }
            let _ = write!(s, "{}{n}", state.glyph());
        }
        s
    }
}

/// Every session the client knows of, and which one it is attached to.
#[derive(Debug, Default, Clone)]
pub struct Spaces {
    spaces: Vec<Space>,
    current: Option<SessionId>,
    /// Whether a listing has been adopted at all. Distinguishes "this daemon
    /// has no sessions" from "nobody has asked yet", which look the same in an
    /// empty vector and read very differently in a pane.
    listed: bool,
}

/// The marker for the session this client is attached to.
const HERE: char = '▸';

/// The marker for a session another client is also attached to.
const SHARED: char = '·';

/// The narrowest a name may be squeezed to before the counts are given up.
///
/// A marker, a space, and six columns of name. Below that the counts are
/// winning an argument they should lose: see [`Spaces::line`].
const MIN_NAME_COLS: usize = 8;

impl Spaces {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adopt a `ListSessions` reply as the baseline.
    pub fn adopt(&mut self, list: &[SessionSummary]) {
        self.spaces = list.iter().map(Space::from_summary).collect();
        self.listed = true;
    }

    /// Mark the session this client is attached to.
    pub fn set_current(&mut self, session: SessionId) {
        self.current = Some(session);
    }

    #[must_use]
    pub const fn current(&self) -> Option<SessionId> {
        self.current
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.spaces.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.spaces.is_empty()
    }

    pub fn entries(&self) -> impl Iterator<Item = &Space> + '_ {
        self.spaces.iter()
    }

    /// Replace one session's run counts.
    ///
    /// Called with the attached session's counts as the roster folds events, so
    /// the line for the session you are *in* is live. Every other line's counts
    /// are as of the listing, and that asymmetry is deliberate: run events
    /// carry a [`artm_core::RunId`] and no session, so a client cannot
    /// attribute another session's run to it without asking. Showing a stale
    /// count for a session you are not looking at beats showing none.
    pub fn set_states(&mut self, session: SessionId, states: Vec<(TaskState, u32)>) {
        if let Some(s) = self.spaces.iter_mut().find(|s| s.session == session) {
            s.run_states = states;
        }
    }

    /// Fold one event in.
    pub fn apply(&mut self, ev: &Event) {
        match &ev.payload {
            Payload::SessionCreated { session, name, workspace } => {
                if self.spaces.iter().any(|s| s.session == *session) {
                    return;
                }
                self.spaces.push(Space {
                    session: *session,
                    name: name.clone(),
                    workspace: *workspace,
                    worktree: None,
                    attached: 0,
                    run_states: Vec::new(),
                });
                self.listed = true;
            }
            Payload::SessionClosed { session } => self.spaces.retain(|s| s.session != *session),
            Payload::SessionAttached { session, clients }
            | Payload::SessionDetached { session, clients } => {
                if let Some(s) = self.spaces.iter_mut().find(|s| s.session == *session) {
                    s.attached = *clients;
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

    /// The order the pane draws them in: the attached session first, then by
    /// workspace, then as the daemon listed them.
    ///
    /// The attached one is pinned to the top for the same reason the roster
    /// floats what is waiting on you: the line you want is the one you should
    /// not have to look for. Everything below it keeps the daemon's order,
    /// which is stable, rather than a recency sort that would move lines under
    /// the cursor.
    #[must_use]
    pub fn sorted(&self) -> Vec<&Space> {
        let mut out: Vec<&Space> = self.spaces.iter().collect();
        out.sort_by_key(|s| {
            (
                if Some(s.session) == self.current { 0 } else { 1 },
                s.workspace.raw(),
                s.session.raw(),
            )
        });
        out
    }

    /// Whether the sessions span more than one workspace.
    ///
    /// Drives the group header: with one workspace a header is a row of pane
    /// spent saying nothing.
    #[must_use]
    fn spans_workspaces(&self) -> bool {
        let mut seen: Option<WorkspaceId> = None;
        for s in &self.spaces {
            match seen {
                None => seen = Some(s.workspace),
                Some(w) if w == s.workspace => {}
                Some(_) => return true,
            }
        }
        false
    }

    /// The lines the spaces pane draws.
    ///
    /// Clipped to `rows` here rather than by the painter, so what falls off the
    /// bottom is chosen — the sessions furthest from you — rather than whatever
    /// the grid happened to truncate.
    #[must_use]
    pub fn render(&self, width: u16, rows: u16) -> Vec<String> {
        let mut lines = Vec::new();
        if rows == 0 {
            return lines;
        }
        if self.spaces.is_empty() {
            lines.push(clip(if self.listed { "no sessions" } else { "not listed yet" }, width));
            return lines;
        }
        let grouped = self.spans_workspaces();
        let mut group: Option<WorkspaceId> = None;
        for s in self.sorted() {
            if lines.len() >= usize::from(rows) {
                break;
            }
            if grouped && group != Some(s.workspace) {
                group = Some(s.workspace);
                lines.push(clip(&s.workspace.to_string(), width));
                if lines.len() >= usize::from(rows) {
                    break;
                }
            }
            lines.push(self.line(s, width));
        }
        lines
    }

    /// One session's line: a marker, its name, and its counts.
    ///
    /// The counts are pushed to the right edge when there is room for them and
    /// dropped entirely when there is not. Dropping them is the right failure:
    /// the name is what makes the line identifiable, and a line reading `◐1 ●2`
    /// with the name clipped away names no space at all.
    #[must_use]
    fn line(&self, s: &Space, width: u16) -> String {
        let here = Some(s.session) == self.current;
        let marker = if here {
            HERE
        } else if s.attached > 0 {
            SHARED
        } else {
            ' '
        };
        let counts = s.counts();
        let w = usize::from(width);
        let name = format!("{marker} {}", s.name);
        // One space between the name and the counts, at the least.
        if counts.is_empty() || w < counts.chars().count() + 1 + MIN_NAME_COLS {
            return clip(&name, width);
        }
        let room = w - counts.chars().count() - 1;
        let name = clip(&name, u16::try_from(room).unwrap_or(u16::MAX));
        let pad = room - name.chars().count();
        format!("{name}{}{counts}", " ".repeat(pad + 1))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use artm_core::Key as _;

    fn session(n: u32) -> SessionId {
        SessionId::from_parts(n, 1)
    }

    fn workspace(n: u32) -> WorkspaceId {
        WorkspaceId::from_parts(n, 1)
    }

    fn summary(n: u32, name: &str, ws: u32) -> SessionSummary {
        SessionSummary {
            id: session(n),
            name: name.to_owned(),
            workspace: workspace(ws),
            worktree: None,
            panes: 1,
            windows: 1,
            attached: 0,
            run_states: Vec::new(),
            created_ms: 0,
            last_activity_ms: 0,
            memory_bytes: 0,
        }
    }

    fn ev(seq: u64, payload: Payload) -> Event {
        Event { seq, ts_ms: seq, payload }
    }

    #[test]
    fn an_unlisted_pane_says_so_rather_than_claiming_the_daemon_is_empty() {
        let lines = Spaces::new().render(20, 4);
        assert_eq!(lines, vec!["not listed yet".to_owned()]);
        let mut spaces = Spaces::new();
        spaces.adopt(&[]);
        assert_eq!(spaces.render(20, 4), vec!["no sessions".to_owned()]);
    }

    #[test]
    fn the_attached_session_is_marked_and_floated_to_the_top() {
        let mut spaces = Spaces::new();
        spaces.adopt(&[summary(1, "main", 1), summary(2, "fix-x", 1)]);
        spaces.set_current(session(2));
        let lines = spaces.render(20, 4);
        assert!(lines[0].starts_with(HERE), "the attached session leads: {lines:?}");
        assert!(lines[0].contains("fix-x"), "{lines:?}");
        assert!(lines[1].contains("main"), "{lines:?}");
    }

    #[test]
    fn a_session_another_client_is_in_is_marked_differently_from_this_one() {
        let mut spaces = Spaces::new();
        spaces.adopt(&[
            summary(1, "main", 1),
            SessionSummary { attached: 1, ..summary(2, "review", 1) },
        ]);
        spaces.set_current(session(1));
        let lines = spaces.render(20, 4);
        assert!(lines[0].starts_with(HERE), "{lines:?}");
        assert!(lines[1].starts_with(SHARED), "another client's session is marked: {lines:?}");
    }

    #[test]
    fn counts_are_drawn_at_the_right_edge_and_dropped_before_the_name_is() {
        let mut spaces = Spaces::new();
        spaces.adopt(&[summary(1, "main", 1)]);
        spaces.set_states(session(1), vec![(TaskState::AwaitingInput, 1), (TaskState::Working, 2)]);
        let wide = spaces.render(24, 4);
        assert!(wide[0].contains("main"), "{wide:?}");
        assert!(wide[0].trim_end().ends_with("●2"), "the counts sit at the edge: {wide:?}");
        // Too narrow for both: the name survives, the counts go.
        let narrow = spaces.render(8, 4);
        assert!(narrow[0].contains("mai"), "{narrow:?}");
        assert!(!narrow[0].contains('●'), "the counts are dropped, not the name: {narrow:?}");
    }

    #[test]
    fn a_zero_count_is_not_drawn() {
        let mut spaces = Spaces::new();
        spaces.adopt(&[summary(1, "main", 1)]);
        spaces.set_states(session(1), vec![(TaskState::AwaitingInput, 0), (TaskState::Working, 1)]);
        let lines = spaces.render(24, 4);
        assert!(!lines[0].contains('◐'), "a zero is not a count worth a column: {lines:?}");
        assert!(lines[0].contains('●'), "{lines:?}");
    }

    /// The group header is the feature that is ready before the daemon is.
    #[test]
    fn one_workspace_draws_no_header_and_two_do() {
        let mut spaces = Spaces::new();
        spaces.adopt(&[summary(1, "main", 1), summary(2, "fix-x", 1)]);
        let flat = spaces.render(24, 8);
        assert!(flat.iter().all(|l| !l.starts_with("ws:")), "{flat:?}");

        spaces.adopt(&[summary(1, "main", 1), summary(2, "other", 2)]);
        let grouped = spaces.render(24, 8);
        assert_eq!(
            grouped.iter().filter(|l| l.starts_with("ws:")).count(),
            2,
            "one header per workspace: {grouped:?}"
        );
    }

    #[test]
    fn a_session_created_while_attached_appears_and_a_closed_one_goes() {
        let mut spaces = Spaces::new();
        spaces.adopt(&[summary(1, "main", 1)]);
        spaces.apply(&ev(
            1,
            Payload::SessionCreated {
                session: session(2),
                name: "review".to_owned(),
                workspace: workspace(1),
            },
        ));
        assert_eq!(spaces.len(), 2);
        // Twice is once: the daemon publishes to every subscriber and a
        // reconnect may replay.
        spaces.apply(&ev(
            2,
            Payload::SessionCreated {
                session: session(2),
                name: "review".to_owned(),
                workspace: workspace(1),
            },
        ));
        assert_eq!(spaces.len(), 2, "a repeated creation is not a second space");

        spaces.apply(&ev(3, Payload::SessionClosed { session: session(1) }));
        assert_eq!(spaces.len(), 1);
        assert_eq!(spaces.entries().next().map(|s| s.name.as_str()), Some("review"));
    }

    #[test]
    fn an_attach_elsewhere_marks_that_session_as_shared() {
        let mut spaces = Spaces::new();
        spaces.adopt(&[summary(1, "main", 1), summary(2, "review", 1)]);
        spaces.set_current(session(1));
        spaces.apply(&ev(1, Payload::SessionAttached { session: session(2), clients: 1 }));
        let lines = spaces.render(24, 4);
        assert!(lines[1].starts_with(SHARED), "{lines:?}");
        spaces.apply(&ev(2, Payload::SessionDetached { session: session(2), clients: 0 }));
        let lines = spaces.render(24, 4);
        assert!(lines[1].starts_with(' '), "{lines:?}");
    }

    #[test]
    fn the_pane_never_draws_more_lines_than_it_has_rows() {
        let mut spaces = Spaces::new();
        let list: Vec<SessionSummary> = (1..=9).map(|n| summary(n, &format!("s{n}"), 1)).collect();
        spaces.adopt(&list);
        assert_eq!(spaces.render(24, 3).len(), 3);
        assert!(spaces.render(24, 0).is_empty());
    }
}
