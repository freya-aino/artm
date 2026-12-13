//! One sidebar: projects, the agents in them, and what each one is doing.
//!
//! This replaced two panes, and the first thing to say about it is what it
//! deliberately is not: **it folds no events.** [`crate::spaces::Spaces`] folds
//! the session stream and [`crate::status::Roster`] folds the run stream, both
//! with their own tests, and this module is a projection of the two plus a
//! cursor. A tree that re-folded either would be a second fold to keep in step
//! with `dash.rs`'s, and the one thing worse than two panes asking the same
//! question is two answers to it.
//!
//! ## Why one pane instead of two
//!
//! The spaces pane and the agents pane were two folds of one question — *what
//! is going on, and where?* — and answering it meant reading two lists and
//! joining them in your head: this agent is waiting, and that project is the
//! one it is in, and those are two different lines in two different panes. A
//! tree says it once.
//!
//! ## What a row has to get right
//!
//! - **A state's qualifier comes before its label**, so narrowing the sidebar
//!   can never be what hides the fact that a state is uncertain. That rule is
//!   [`crate::status`]'s and it is the one assertion carried here verbatim: a
//!   maybe must not render like a certainty at any width.
//! - **An agent is drawn under its own project, or nowhere near one.** A
//!   `RunEvent` names a run and a pane and never the session they are in, so
//!   until the inventory arrives an agent goes under [`ELSEWHERE`] rather than
//!   under whichever project happened to be attached. A wrong parent is worse
//!   than an admitted unknown one.
//! - **A worktree nobody has looked at draws nothing.** The change marker
//!   ([`crate::status::CHANGED`]) appears only where a count is both *known*
//!   and non-zero. Unknown and clean look the same on the row — and they have
//!   to, because the alternative is a row asserting a repository is clean when
//!   no `git status` has been taken. The difference is still carried: `] w`
//!   says something different for each.
//! - **Whatever is waiting on you is at the top**, projects included: the
//!   project holding a certainly-waiting agent sorts first, which is the same
//!   rule `Roster::sorted` applies inside one.

use std::fmt::Write as _;

use artm_core::{PaneId, RunId, SessionId};
use artm_proto::PaneSummary;

use crate::spaces::Spaces;
use crate::status::{CHANGED, Roster, StateGlyph, clip};

/// The group an agent goes in when its project is not known yet.
pub const ELSEWHERE: &str = "elsewhere";

/// What a row stands for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Node {
    /// A project: one of this daemon's sessions.
    Project(SessionId),
    /// An agent, wherever it is running.
    Agent(RunId),
    /// A pane of the attached project with no agent in it.
    Terminal(PaneId),
    /// The group agents go in while their project is unknown. Not selectable:
    /// there is nothing to show for it.
    Elsewhere,
}

/// One drawn line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    pub node: Node,
    /// 0 for a project, 1 for what is under one.
    pub depth: u8,
    /// The line as drawn, cursor marker and all.
    pub text: String,
}

/// Everything the tree draws from, borrowed for the length of one frame.
///
/// A struct rather than four arguments because every caller passes all four and
/// three of them are references into the client's own state; and because a
/// signature that reads `rows(&view, width, rows)` is one a test can set up
/// without a daemon, a terminal or a socket.
#[derive(Debug, Clone, Copy)]
pub struct View<'a> {
    pub spaces: &'a Spaces,
    pub roster: &'a Roster,
    /// The panes of the attached session, from the snapshot the client adopted.
    pub panes: &'a [PaneSummary],
    /// Which project this client is attached to, if any.
    pub attached: Option<SessionId>,
}

/// The sidebar's cursor, and the lines it draws.
#[derive(Debug, Default, Clone)]
pub struct AgentTree {
    cursor: Option<Node>,
}

/// The marker for the row the cursor is on.
const CURSOR: char = '▸';

/// The marker on the project this client is attached to.
const HERE: char = '◀';

impl AgentTree {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub const fn cursor(&self) -> Option<Node> {
        self.cursor
    }

    /// What the view pane should be showing: the pane behind the cursor.
    ///
    /// `None` for a project row and for the elsewhere group, which have no pane
    /// of their own — the view then says so rather than showing the last pane
    /// the cursor happened to pass over.
    #[must_use]
    pub fn selected_pane(&self, view: &View<'_>) -> Option<(SessionId, PaneId)> {
        match self.cursor? {
            Node::Agent(run) => {
                let e = view.roster.get(run)?;
                Some((e.session?, e.pane))
            }
            Node::Terminal(pane) => Some((view.attached?, pane)),
            Node::Project(_) | Node::Elsewhere => None,
        }
    }

    /// The agent the cursor is on, if it is on one.
    #[must_use]
    pub const fn selected_agent(&self) -> Option<RunId> {
        match self.cursor {
            Some(Node::Agent(run)) => Some(run),
            _ => None,
        }
    }

    /// The project the cursor is in: its own, or the one it is under.
    #[must_use]
    pub fn selected_project(&self, view: &View<'_>) -> Option<SessionId> {
        match self.cursor? {
            Node::Project(session) => Some(session),
            Node::Agent(run) => view.roster.get(run).and_then(|e| e.session),
            Node::Terminal(_) => view.attached,
            Node::Elsewhere => None,
        }
    }

    pub fn select(&mut self, node: Node) {
        self.cursor = Some(node);
    }

    /// Move the cursor by whole rows, clamped at both ends.
    ///
    /// Clamped rather than wrapped: a list you can fall off the bottom of is a
    /// list you lose your place in, and the top of this one is where the thing
    /// that wants you is.
    pub fn move_by(&mut self, view: &View<'_>, delta: i32) {
        let nodes: Vec<Node> = self.nodes(view).into_iter().filter(Self::selectable).collect();
        if nodes.is_empty() {
            self.cursor = None;
            return;
        }
        // From nowhere, the first move lands on an end rather than one row in:
        // `j` with no cursor means "start at the top", and anything else makes
        // the first keystroke skip a row.
        let Some(at) = self.cursor.and_then(|c| nodes.iter().position(|n| *n == c)) else {
            self.cursor = if delta < 0 { nodes.last().copied() } else { nodes.first().copied() };
            return;
        };
        let next = i64::try_from(at).unwrap_or(0) + i64::from(delta);
        let last = i64::try_from(nodes.len() - 1).unwrap_or(0);
        let next = usize::try_from(next.clamp(0, last)).unwrap_or(0);
        self.cursor = nodes.get(next).copied();
    }

    /// Put the cursor on an agent, and on nothing else.
    ///
    /// What `<leader> n` lands with: the run is what the caller found, and the
    /// tree's job is only to agree with it so the view and the sidebar cannot
    /// disagree about what is selected.
    pub fn select_agent(&mut self, run: RunId) {
        self.cursor = Some(Node::Agent(run));
    }

    /// Drop a cursor that no longer stands for anything.
    ///
    /// Called when the roster or the session list changes: a cursor on an agent
    /// that has gone would keep the view pointed at a dead pane, and the pane
    /// behind it may since have been reused.
    pub fn reconcile(&mut self, view: &View<'_>) {
        let Some(cursor) = self.cursor else { return };
        if !self.nodes(view).contains(&cursor) {
            self.cursor = None;
        }
    }

    const fn selectable(node: &Node) -> bool {
        !matches!(node, Node::Elsewhere)
    }

    /// Every node, in drawn order.
    fn nodes(&self, view: &View<'_>) -> Vec<Node> {
        self.rows_inner(view, u16::MAX, u16::MAX, false).into_iter().map(|r| r.node).collect()
    }

    /// The lines the pane draws.
    #[must_use]
    pub fn render(&self, view: &View<'_>, width: u16, rows: u16) -> Vec<String> {
        self.rows(view, width, rows).into_iter().map(|r| r.text).collect()
    }

    /// The rows the pane draws, with what each one stands for.
    #[must_use]
    pub fn rows(&self, view: &View<'_>, width: u16, rows: u16) -> Vec<Row> {
        self.rows_inner(view, width, rows, true)
    }

    fn rows_inner(&self, view: &View<'_>, width: u16, rows: u16, text: bool) -> Vec<Row> {
        let mut out: Vec<Row> = Vec::new();
        if rows == 0 {
            return out;
        }
        let push = |row: Row, out: &mut Vec<Row>| -> bool {
            if out.len() >= usize::from(rows) {
                return false;
            }
            out.push(row);
            true
        };

        for session in self.project_order(view) {
            let Some(space) = view.spaces.entries().find(|s| s.session == session) else {
                continue;
            };
            let here = view.attached == Some(session);
            if !push(
                Row {
                    node: Node::Project(session),
                    depth: 0,
                    text: if text {
                        self.project_line(view, space, here, width)
                    } else {
                        String::new()
                    },
                },
                &mut out,
            ) {
                return out;
            }
            for e in view.roster.sorted().into_iter().filter(|e| e.session == Some(session)) {
                if !push(
                    Row {
                        node: Node::Agent(e.run),
                        depth: 1,
                        text: if text { self.agent_line(view, e, width) } else { String::new() },
                    },
                    &mut out,
                ) {
                    return out;
                }
            }
            // Terminals, for the one project whose panes this client can see.
            if here {
                for p in view.panes.iter().filter(|p| p.run.is_none()) {
                    if !push(
                        Row {
                            node: Node::Terminal(p.id),
                            depth: 1,
                            text: if text { self.terminal_line(p, width) } else { String::new() },
                        },
                        &mut out,
                    ) {
                        return out;
                    }
                }
            }
        }

        // Agents whose project is not known yet, under a group that says so.
        let orphans: Vec<&crate::status::RosterEntry> =
            view.roster.sorted().into_iter().filter(|e| e.session.is_none()).collect();
        if !orphans.is_empty() {
            if !push(
                Row {
                    node: Node::Elsewhere,
                    depth: 0,
                    text: if text { clip(ELSEWHERE, width) } else { String::new() },
                },
                &mut out,
            ) {
                return out;
            }
            for e in orphans {
                if !push(
                    Row {
                        node: Node::Agent(e.run),
                        depth: 1,
                        text: if text { self.agent_line(view, e, width) } else { String::new() },
                    },
                    &mut out,
                ) {
                    return out;
                }
            }
        }

        if out.is_empty() {
            out.push(Row { node: Node::Elsewhere, depth: 0, text: clip("no projects", width) });
        }
        out
    }

    /// Projects, with whatever is waiting on you first.
    ///
    /// Then the attached one, then the daemon's own order — which is stable, so
    /// a list that is not about to change does not reshuffle under the cursor.
    fn project_order(&self, view: &View<'_>) -> Vec<SessionId> {
        let mut sessions: Vec<SessionId> = view.spaces.entries().map(|s| s.session).collect();
        sessions.sort_by_key(|s| {
            let waiting = view
                .roster
                .entries()
                .filter(|e| e.session == Some(*s))
                .any(crate::status::RosterEntry::is_certainly_waiting);
            (u8::from(!waiting), u8::from(view.attached != Some(*s)), s.raw())
        });
        sessions
    }

    fn project_line(
        &self,
        view: &View<'_>,
        space: &crate::spaces::Space,
        here: bool,
        width: u16,
    ) -> String {
        let cursor = self.marker(Node::Project(space.session));
        let counts = space.counts();
        let mut line = format!("{cursor} {}", space.label());
        if here {
            line.push(' ');
            line.push(HERE);
        }
        if !counts.is_empty() {
            line.push(' ');
            line.push_str(&counts);
        }
        // Only for a project you are not in. The one you are in lists its
        // shells as rows below this line, and a count beside a list of the
        // things it counts is the kind of duplication that goes out of step.
        if !here {
            let shells = space.shells();
            if !shells.is_empty() {
                line.push(' ');
                line.push_str(&shells);
            }
        }
        // And last of all, the project's total, which is the same number its
        // agents' rows carry added up rather than a count of how many of them
        // have changes: one meaning for `±n` at every depth. Last because it is
        // the first thing a narrowing pane should give up — the order on this
        // row is states, then shells, then this, which is the order of how
        // badly you want each of them when there is only room for one.
        if let Some(total) = Self::project_changes(view, space)
            && total > 0
        {
            let _ = write!(line, " {CHANGED}{total}");
        }
        clip(&line, width)
    }

    /// How much has changed in this project, or `None` if nothing here is
    /// known.
    ///
    /// Every distinct worktree under it: the ones its agents are working in,
    /// and the session's own if it has one. Deduplicated by worktree id,
    /// because two agents sharing a worktree share its changes and adding them
    /// twice would make a project look busier than it is.
    ///
    /// `None` when not one of them has been sampled — not zero. A project drawn
    /// as "nothing has changed here" on the strength of no information is the
    /// one thing this mechanism must not do, and it is the case that arises
    /// every time a client has just attached.
    fn project_changes(view: &View<'_>, space: &crate::spaces::Space) -> Option<u32> {
        let mut seen: Vec<artm_core::WorktreeId> = Vec::new();
        let mut total: Option<u32> = None;
        let worktrees = view
            .roster
            .entries()
            .filter(|e| e.session == Some(space.session))
            .filter_map(|e| e.worktree)
            .chain(space.worktree);
        for w in worktrees {
            if seen.contains(&w) {
                continue;
            }
            seen.push(w);
            if let Some(c) = view.roster.changes_of(w) {
                total = Some(total.unwrap_or(0).saturating_add(c.total()));
            }
        }
        total
    }

    /// An agent's line: the state first, then the name, then the harness.
    ///
    /// The glyph and its qualifier lead, because they are the thing that must
    /// survive a narrow pane; the harness's name goes last, because it is the
    /// thing you can afford to lose.
    fn agent_line(&self, view: &View<'_>, e: &crate::status::RosterEntry, width: u16) -> String {
        let cursor = self.marker(Node::Agent(e.run));
        let glyph = StateGlyph::of(e.state, e.confidence);
        let urgent = if e.urgency == artm_core::Urgency::High { "!" } else { " " };
        let mut line = format!("{cursor}  {}{urgent}{}", glyph.render(), e.name());
        // Before the harness name, because this is the fact worth keeping when
        // the pane narrows and the harness is the thing you can afford to lose.
        // Nothing at all for an agent with no worktree, and nothing for one
        // whose worktree has not been sampled: the absence of a marker is how
        // an unknown is drawn, exactly as it is for a count of zero.
        if let Some(c) = view.roster.changes_for(e)
            && c.any()
        {
            let _ = write!(line, " {CHANGED}{}", c.total());
        }
        if let Some(h) = e.harness() {
            line.push_str("  ");
            line.push_str(h);
        }
        clip(&line, width)
    }

    fn terminal_line(&self, pane: &PaneSummary, width: u16) -> String {
        let cursor = self.marker(Node::Terminal(pane.id));
        clip(&format!("{cursor}  ▫ {}", pane.title), width)
    }

    fn marker(&self, node: Node) -> char {
        if self.cursor == Some(node) { CURSOR } else { ' ' }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use artm_core::{Confidence, Key as _, TaskState, Urgency};
    use artm_proto::{AgentSummary, Event, Payload, RunEvent, SessionSummary};

    fn session(n: u32) -> SessionId {
        SessionId::from_parts(n, 1)
    }

    fn pane(n: u32) -> PaneId {
        PaneId::from_parts(n, 1)
    }

    fn run(n: u32) -> RunId {
        RunId::from_parts(n, 1)
    }

    fn summary(n: u32, name: &str) -> SessionSummary {
        SessionSummary {
            id: session(n),
            name: name.to_owned(),
            workspace: artm_core::WorkspaceId::from_parts(1, 1),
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

    fn started(seq: u64, n: u32, pane_n: u32, label: &str) -> Event {
        Event {
            seq,
            ts_ms: 0,
            payload: Payload::Run(RunEvent::Started {
                run: run(n),
                pane: pane(pane_n),
                label: Some(label.to_owned()),
                worktree: None,
            }),
        }
    }

    fn changed(seq: u64, n: u32, to: TaskState, confidence: Confidence) -> Event {
        Event {
            seq,
            ts_ms: 0,
            payload: Payload::Run(RunEvent::StateChanged {
                run: run(n),
                from: TaskState::Working,
                to,
                confidence,
                reason: artm_proto::Reason::HarnessReported { detail: None },
                duration_in_prev_ms: 0,
                urgency: if to == TaskState::AwaitingInput { Urgency::High } else { Urgency::Low },
            }),
        }
    }

    fn agent(n: u32, in_session: u32, harness: Option<&str>) -> AgentSummary {
        AgentSummary {
            session: session(in_session),
            pane: pane(n),
            run: run(n),
            label: None,
            harness: harness.map(ToOwned::to_owned),
            state: TaskState::Working,
            confidence: Confidence::Certain,
            exit_code: None,
            worktree: None,
        }
    }

    /// Two sessions, two agents, one of them waiting.
    fn populated() -> (Spaces, Roster) {
        let mut spaces = Spaces::new();
        spaces.adopt(&[summary(1, "artm"), summary(2, "koki")]);
        spaces.set_current(session(1));

        let mut roster = Roster::new();
        roster.apply_all(&[
            started(1, 10, 10, "build"),
            started(2, 20, 20, "review"),
            changed(3, 20, TaskState::AwaitingInput, Confidence::Certain),
        ]);
        roster.adopt_agents(&[agent(10, 1, Some("claude")), agent(20, 2, Some("artm-agent"))]);
        (spaces, roster)
    }

    fn view<'a>(spaces: &'a Spaces, roster: &'a Roster, panes: &'a [PaneSummary]) -> View<'a> {
        View { spaces, roster, panes, attached: Some(session(1)) }
    }

    /// The shape the sidebar exists to draw.
    #[test]
    fn agents_are_drawn_under_their_own_project() {
        let (spaces, roster) = populated();
        let tree = AgentTree::new();
        let v = view(&spaces, &roster, &[]);
        let rows = tree.rows(&v, 40, 20);

        let shape: Vec<(u8, &str)> = rows.iter().map(|r| (r.depth, r.text.trim())).collect();
        // koki first: it holds the agent that is certainly waiting.
        assert_eq!(shape[0].0, 0, "a project is at depth 0: {shape:?}");
        assert!(shape[0].1.contains("koki"), "the waiting agent's project leads: {shape:?}");
        assert_eq!(rows[1].node, Node::Agent(run(20)));
        assert_eq!(rows[1].depth, 1, "its agent is under it");
        assert!(shape[2].1.contains("artm"), "{shape:?}");
        assert_eq!(rows[3].node, Node::Agent(run(10)));
    }

    /// A `RunEvent` carries no session, so an agent heard of before the
    /// inventory has to go somewhere honest.
    #[test]
    fn an_agent_whose_project_is_unknown_is_drawn_elsewhere_and_not_under_a_guess() {
        let mut spaces = Spaces::new();
        spaces.adopt(&[summary(1, "artm")]);
        spaces.set_current(session(1));
        let mut roster = Roster::new();
        roster.apply_all(&[started(1, 7, 7, "fix")]);
        assert!(roster.wants_inventory(), "an agent with no session wants the listing");

        let tree = AgentTree::new();
        let v = view(&spaces, &roster, &[]);
        let rows = tree.rows(&v, 40, 20);
        let elsewhere = rows.iter().position(|r| r.node == Node::Elsewhere).expect("the group");
        assert!(
            rows[..elsewhere].iter().all(|r| r.node != Node::Agent(run(7))),
            "the agent must not be drawn under the attached project: {rows:?}"
        );
        assert_eq!(rows[elsewhere + 1].node, Node::Agent(run(7)));
        assert!(rows[elsewhere].text.contains(ELSEWHERE));
    }

    /// The rule carried verbatim from `status`: a maybe must never render like
    /// a certainty, at any width.
    #[test]
    fn a_low_confidence_state_never_renders_like_a_certain_one_in_a_row() {
        let mut spaces = Spaces::new();
        spaces.adopt(&[summary(1, "artm")]);
        let mut roster = Roster::new();
        roster.apply_all(&[
            started(1, 1, 1, "sure"),
            changed(2, 1, TaskState::AwaitingInput, Confidence::Certain),
            started(3, 2, 2, "maybe"),
            changed(4, 2, TaskState::AwaitingInput, Confidence::Low),
        ]);
        roster.adopt_agents(&[agent(1, 1, None), agent(2, 1, None)]);
        let tree = AgentTree::new();
        let v = view(&spaces, &roster, &[]);

        for width in 8..40u16 {
            let rows = tree.rows(&v, width, 20);
            let sure = rows.iter().find(|r| r.node == Node::Agent(run(1))).expect("sure");
            let maybe = rows.iter().find(|r| r.node == Node::Agent(run(2))).expect("maybe");
            assert_ne!(
                sure.text.trim(),
                maybe.text.trim(),
                "at {width} columns a maybe reads as a certainty"
            );
            assert!(maybe.text.contains('?'), "the qualifier survives {width} columns");
        }
    }

    #[test]
    fn the_attached_project_is_marked_and_shows_its_terminals() {
        let (spaces, roster) = populated();
        let panes = vec![
            PaneSummary {
                id: pane(1),
                window: artm_core::WindowId::from_parts(0, 1),
                title: "zsh".to_owned(),
                size: artm_core::Size::new(80, 24),
                rect: artm_core::Rect::new(0, 0, 80, 24),
                run: None,
                state: None,
                exited: None,
            },
            PaneSummary {
                id: pane(10),
                window: artm_core::WindowId::from_parts(0, 1),
                title: "claude".to_owned(),
                size: artm_core::Size::new(80, 24),
                rect: artm_core::Rect::new(0, 0, 80, 24),
                run: Some(run(10)),
                state: None,
                exited: None,
            },
        ];
        let tree = AgentTree::new();
        let v = view(&spaces, &roster, &panes);
        let rows = tree.rows(&v, 40, 20);

        let here = rows
            .iter()
            .find(|r| r.node == Node::Project(session(1)))
            .expect("the attached project");
        assert!(here.text.contains(HERE), "the attached project is marked: {:?}", here.text);
        assert!(
            rows.iter().any(|r| r.node == Node::Terminal(pane(1))),
            "a pane with no agent is a terminal in the tree: {rows:?}"
        );
        assert!(
            !rows.iter().any(|r| r.node == Node::Terminal(pane(10))),
            "and a pane with an agent is drawn as the agent, once: {rows:?}"
        );
    }

    #[test]
    fn the_cursor_moves_through_every_selectable_row_and_stops_at_the_ends() {
        let (spaces, roster) = populated();
        let mut tree = AgentTree::new();
        let v = view(&spaces, &roster, &[]);

        tree.move_by(&v, 1);
        assert_eq!(tree.cursor(), Some(Node::Project(session(2))), "it starts at the top");
        let mut from_nowhere = AgentTree::new();
        from_nowhere.move_by(&v, -1);
        assert_eq!(
            from_nowhere.cursor(),
            Some(Node::Agent(run(10))),
            "and upwards from nowhere starts at the bottom"
        );
        tree.move_by(&v, 1);
        assert_eq!(tree.cursor(), Some(Node::Agent(run(20))));
        tree.move_by(&v, -5);
        assert_eq!(tree.cursor(), Some(Node::Project(session(2))), "clamped, not wrapped");
        tree.move_by(&v, 99);
        assert_eq!(tree.cursor(), Some(Node::Agent(run(10))), "and clamped at the bottom");

        let row = tree
            .rows(&v, 40, 20)
            .into_iter()
            .find(|r| r.node == Node::Agent(run(10)))
            .expect("the row");
        assert!(row.text.starts_with(CURSOR), "the cursor is marked where it is: {:?}", row.text);
    }

    /// The view pane follows the cursor, and a row with no pane says so rather
    /// than leaving the last one up.
    #[test]
    fn only_a_row_with_a_pane_behind_it_has_one() {
        let (spaces, roster) = populated();
        let mut tree = AgentTree::new();
        let v = view(&spaces, &roster, &[]);

        tree.select(Node::Agent(run(20)));
        assert_eq!(tree.selected_pane(&v), Some((session(2), pane(20))));
        assert_eq!(tree.selected_project(&v), Some(session(2)));
        assert_eq!(tree.selected_agent(), Some(run(20)));

        tree.select(Node::Project(session(1)));
        assert_eq!(tree.selected_pane(&v), None, "a project is not a pane");
        assert_eq!(tree.selected_agent(), None);

        tree.select(Node::Terminal(pane(3)));
        assert_eq!(
            tree.selected_pane(&v),
            Some((session(1), pane(3))),
            "a terminal is a pane of the attached project"
        );
    }

    /// An agent that has gone must not leave the view pointed at its pane: the
    /// slot may have been handed to something else by now.
    #[test]
    fn a_cursor_on_an_agent_that_has_gone_is_dropped() {
        let (spaces, roster) = populated();
        let mut tree = AgentTree::new();
        tree.select(Node::Agent(run(99)));
        tree.reconcile(&view(&spaces, &roster, &[]));
        assert_eq!(tree.cursor(), None);

        tree.select(Node::Agent(run(10)));
        tree.reconcile(&view(&spaces, &roster, &[]));
        assert_eq!(tree.cursor(), Some(Node::Agent(run(10))), "and one that is still there stays");
    }

    #[test]
    fn the_tree_never_draws_more_rows_than_the_pane_has() {
        let (spaces, roster) = populated();
        let tree = AgentTree::new();
        let v = view(&spaces, &roster, &[]);
        for rows in 0..6u16 {
            assert!(tree.rows(&v, 40, rows).len() <= usize::from(rows), "{rows} rows");
        }
    }

    #[test]
    fn an_empty_daemon_says_so_rather_than_drawing_nothing() {
        let spaces = Spaces::new();
        let roster = Roster::new();
        let v = View { spaces: &spaces, roster: &roster, panes: &[], attached: None };
        let rows = AgentTree::new().rows(&v, 20, 10);
        assert_eq!(rows.len(), 1);
        assert!(rows[0].text.contains("no projects"), "{rows:?}");
    }

    /// The inventory carries two facts a `RunEvent` cannot, and must not
    /// overwrite the one the event stream owns.
    #[test]
    fn an_inventory_fills_in_the_project_without_rewinding_the_state() {
        let mut roster = Roster::new();
        roster.apply_all(&[
            started(1, 5, 5, "fix"),
            changed(2, 5, TaskState::AwaitingInput, Confidence::Certain),
        ]);
        // The listing is older: it still thinks the agent is working.
        roster.adopt_agents(&[agent(5, 1, Some("claude"))]);
        let e = roster.get(run(5)).expect("the agent");
        assert_eq!(e.session, Some(session(1)), "the session is adopted");
        assert_eq!(e.harness(), Some("claude"));
        assert_eq!(
            e.state,
            TaskState::AwaitingInput,
            "but a listing must not walk the state backwards"
        );
        assert!(!roster.wants_inventory(), "and the agent is no longer missing anything");
    }

    /// An agent the client has never heard an event for still belongs in the
    /// tree: it was started before this client attached.
    #[test]
    fn an_inventory_introduces_agents_this_client_never_saw_start() {
        let mut roster = Roster::new();
        roster.adopt_agents(&[AgentSummary {
            state: TaskState::AwaitingInput,
            label: Some("older".to_owned()),
            ..agent(9, 1, Some("claude"))
        }]);
        let e = roster.get(run(9)).expect("introduced by the listing");
        assert_eq!(e.name(), "older");
        assert_eq!(e.state, TaskState::AwaitingInput);
        assert_eq!(e.urgency, Urgency::High, "urgency comes from the state, not from the wire");
        assert!(e.is_certainly_waiting());
    }

    /// What the harness name is, and what it is not.
    #[test]
    fn a_harness_name_is_a_label_and_an_unlisted_agent_is_still_owed_an_answer() {
        let mut roster = Roster::new();
        roster.apply_all(&[started(1, 1, 1, "named"), started(2, 2, 2, "anonymous")]);
        roster.adopt_agents(&[agent(1, 1, Some("claude")), agent(2, 1, None)]);
        assert_eq!(roster.get(run(1)).expect("named").harness(), Some("claude"));
        assert_eq!(
            roster.get(run(2)).expect("anonymous").harness(),
            None,
            "an agent artm did not start has no name artm could print"
        );
        assert!(
            !roster.wants_inventory(),
            "both were listed, so there is nothing left to ask for: a nameless agent is an \
             answer, not a missing one"
        );

        let mut bare = Roster::new();
        bare.apply_all(&[started(1, 3, 3, "fresh")]);
        assert!(
            bare.wants_inventory(),
            "an agent heard of through an event alone has not been described yet"
        );
    }

    /// What a project you are not in now says about itself.
    ///
    /// The sidebar can only list shells for the project this client is
    /// attached to — the daemon sends pane summaries for that one and no other
    /// — so every other project was a bare folder name whatever was inside it,
    /// and the count the listing carries was being dropped on the floor.
    #[test]
    fn a_project_you_are_not_in_shows_how_many_shells_it_has() {
        let mut spaces = Spaces::new();
        let mut here = summary(1, "artm");
        here.panes = 4;
        let mut there = summary(2, "koki");
        there.panes = 2;
        spaces.adopt(&[here, there]);
        spaces.set_current(session(1));
        let roster = Roster::new();
        let tree = AgentTree::new();
        let lines = tree.render(&view(&spaces, &roster, &[]), 40, 10);

        let theirs = lines.iter().find(|l| l.contains("koki")).expect("the other project");
        assert!(theirs.contains("▫2"), "a project you are not in says what is in it: {theirs:?}");
        let mine = lines.iter().find(|l| l.contains("artm")).expect("the attached project");
        assert!(
            !mine.contains("▫4"),
            "the project you are in lists its shells as rows instead: {mine:?}"
        );
    }

    /// An empty project and one whose count has not arrived both stay quiet,
    /// for the reason the state counts already leave their zeros out.
    #[test]
    fn a_project_with_no_shells_or_no_count_yet_says_nothing() {
        let mut spaces = Spaces::new();
        let mut empty = summary(2, "empty");
        empty.panes = 0;
        spaces.adopt(&[summary(1, "artm"), empty]);
        spaces.set_current(session(1));
        // A session learned about from an event, which carries no count.
        spaces.apply(&Event {
            seq: 9,
            ts_ms: 0,
            payload: Payload::SessionCreated {
                session: session(3),
                name: "fresh".to_owned(),
                workspace: artm_core::WorkspaceId::from_parts(1, 1),
            },
        });
        let roster = Roster::new();
        let lines = AgentTree::new().render(&view(&spaces, &roster, &[]), 40, 10);
        for name in ["empty", "fresh"] {
            let line = lines.iter().find(|l| l.contains(name)).expect(name);
            assert!(!line.contains('▫'), "{name} has nothing to count: {line:?}");
        }
    }

    /// Both facts fit on one row, and the agents come first: a project with an
    /// agent waiting is the thing the sidebar exists to surface, and the shell
    /// count is orientation behind it.
    #[test]
    fn agents_and_shells_sit_on_the_same_row_in_that_order() {
        let (mut spaces, roster) = populated();
        spaces.set_states(session(2), roster.state_counts());
        let mut there = summary(2, "koki");
        there.panes = 3;
        spaces.merge(&[summary(1, "artm"), there]);
        let line = AgentTree::new()
            .render(&view(&spaces, &roster, &[]), 60, 10)
            .into_iter()
            .find(|l| l.contains("koki"))
            .expect("the other project");
        let glyph = line.find('◐').or_else(|| line.find('●')).expect("a state glyph: {line:?}");
        let shells = line.find('▫').expect("the shell count");
        assert!(glyph < shells, "states lead, shells follow: {line:?}");
    }

    // ---- the change marker ----

    fn worktree(n: u32) -> artm_core::WorktreeId {
        <artm_core::WorktreeId as artm_core::Key>::from_parts(n, 1)
    }

    fn seen(n: u32, uncommitted: u32, commits: u32) -> artm_proto::WorktreeChanged {
        artm_proto::WorktreeChanged { worktree: worktree(n), uncommitted, commits }
    }

    /// Unknown draws nothing. If this regresses, every freshly attached client
    /// shows a sidebar asserting that every repository in it is clean.
    #[test]
    fn an_unsampled_worktree_puts_no_marker_on_any_row() {
        let mut spaces = Spaces::new();
        spaces.adopt(&[summary(1, "artm")]);
        let mut roster = Roster::new();
        roster.apply_all(&[started(1, 10, 10, "build")]);
        roster.adopt_agents(&[AgentSummary { worktree: Some(worktree(1)), ..agent(10, 1, None) }]);

        let tree = AgentTree::new();
        let lines = tree.render(&view(&spaces, &roster, &[]), 60, 10);
        assert!(
            lines.iter().all(|l| !l.contains('\u{b1}')),
            "nothing has been sampled, so nothing may be claimed: {lines:?}"
        );
    }

    /// And a sampled, clean one draws nothing either — the same as unknown, on
    /// purpose. A marker meaning "clean" would be a column of them.
    #[test]
    fn a_clean_worktree_puts_no_marker_on_any_row() {
        let mut spaces = Spaces::new();
        spaces.adopt(&[summary(1, "artm")]);
        let mut roster = Roster::new();
        roster.apply_all(&[started(1, 10, 10, "build")]);
        roster.adopt_agents(&[AgentSummary { worktree: Some(worktree(1)), ..agent(10, 1, None) }]);
        roster.adopt_changes(&[seen(1, 0, 0)]);

        let tree = AgentTree::new();
        let lines = tree.render(&view(&spaces, &roster, &[]), 60, 10);
        assert!(lines.iter().all(|l| !l.contains('\u{b1}')), "{lines:?}");
    }

    /// The row and its project both say it, and both say the same number: one
    /// meaning for the marker at every depth.
    #[test]
    fn a_changed_worktree_marks_the_agent_and_sums_onto_its_project() {
        let mut spaces = Spaces::new();
        spaces.adopt(&[summary(1, "artm")]);
        let mut roster = Roster::new();
        roster.apply_all(&[started(1, 10, 10, "build"), started(2, 11, 11, "review")]);
        roster.adopt_agents(&[
            AgentSummary { worktree: Some(worktree(1)), ..agent(10, 1, None) },
            AgentSummary { worktree: Some(worktree(2)), ..agent(11, 1, None) },
        ]);
        roster.adopt_changes(&[seen(1, 3, 1), seen(2, 0, 2)]);

        let tree = AgentTree::new();
        let lines = tree.render(&view(&spaces, &roster, &[]), 60, 10);
        let project = &lines[0];
        assert!(project.contains("\u{b1}6"), "the project sums its worktrees: {project:?}");
        assert!(lines.iter().any(|l| l.contains("\u{b1}4")), "the first agent: {lines:?}");
        assert!(lines.iter().any(|l| l.contains("\u{b1}2")), "the second agent: {lines:?}");
    }

    /// Two agents in one worktree share its changes. Adding the same count
    /// twice would make a project look busier the more agents are pointed at
    /// one directory.
    #[test]
    fn two_agents_in_one_worktree_are_not_counted_twice_on_the_project() {
        let mut spaces = Spaces::new();
        spaces.adopt(&[summary(1, "artm")]);
        let mut roster = Roster::new();
        roster.apply_all(&[started(1, 10, 10, "a"), started(2, 11, 11, "b")]);
        roster.adopt_agents(&[
            AgentSummary { worktree: Some(worktree(1)), ..agent(10, 1, None) },
            AgentSummary { worktree: Some(worktree(1)), ..agent(11, 1, None) },
        ]);
        roster.adopt_changes(&[seen(1, 5, 0)]);

        let tree = AgentTree::new();
        let lines = tree.render(&view(&spaces, &roster, &[]), 60, 10);
        assert!(lines[0].contains("\u{b1}5"), "one worktree, one count: {:?}", lines[0]);
    }

    /// An agent with no worktree at all — the common case today — is drawn
    /// exactly as it was before any of this existed.
    #[test]
    fn an_agent_with_no_worktree_is_never_marked() {
        let mut spaces = Spaces::new();
        spaces.adopt(&[summary(1, "artm")]);
        let mut roster = Roster::new();
        roster.apply_all(&[started(1, 10, 10, "build")]);
        roster.adopt_agents(&[agent(10, 1, None)]);
        roster.adopt_changes(&[seen(1, 9, 9)]);

        let tree = AgentTree::new();
        let lines = tree.render(&view(&spaces, &roster, &[]), 60, 10);
        assert!(
            lines.iter().all(|l| !l.contains('\u{b1}')),
            "changes belong to a worktree, and this agent is in none: {lines:?}"
        );
    }
}
