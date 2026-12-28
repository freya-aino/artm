//! The spaces pane: the projects this daemon is holding.
//!
//! The top-left pane, above the agents list. It answers the question you have
//! the moment you reattach — *what else is open?* — without making you detach
//! to run `artm ls`, which is the only way the client could answer it before.
//!
//! ## What a "space" is, and what it is called
//!
//! A space is a **session**, labelled by the folder its shell is in and
//! grouped under its workspace.
//!
//! The folder is the name a person recognises a project by, and it is not the
//! session's name: a session may be called anything, and artm's own default
//! names one after a branch. So the label is the last component of the
//! session's working directory — `artm` for `/home/fey/Programming/artm` —
//! which is what `herdr` calls a workspace's identity cwd.
//!
//! The path arrives on [`artm_proto::ClientMsg::ListSessionPaths`], its own
//! message gated on [`artm_proto::Features::SESSION_PATHS`] rather than a
//! field on [`artm_proto::SessionSummary`]: under postcard a new field is
//! exactly as breaking as an inserted variant, which is the argument of
//! `artm-proto/tests/golden.rs`, and a feature-gated message is how this
//! protocol grows without a major bump. A session whose path has not arrived
//! — or whose daemon is too old to send one — is drawn under its name
//! instead, which is why [`Space::label`] has a fallback rather than an
//! `expect`.
//!
//! One thing still stands between this pane and the grouping it draws:
//! **the daemon has one workspace.** `artmd` creates every session with
//! `WorkspaceId::from_parts(0, 1)` — see its `create_session` — so grouping by
//! workspace today puts everything in one group. The grouping is written
//! anyway, and the group header is drawn only when the sessions genuinely span
//! more than one workspace, so the pane starts telling the truth the day the
//! daemon does.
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
use artm_proto::{Event, Payload, SessionPath, SessionSummary};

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
    /// The session's working directory, once the daemon has sent it.
    pub cwd: Option<String>,
    /// The branch that folder is on, read from its git files. `None` outside
    /// a repository, and until the folder is known. See [`crate::gitref`].
    pub branch: Option<String>,
    /// How many panes the session has, as of the last listing.
    ///
    /// `None` until a listing says, which is not the same as zero: a session
    /// learned about from a `SessionCreated` event carries a name and nothing
    /// else, and a project drawn as having no shells when it has one would be
    /// worse than a project drawn with nothing. The same shape and the same
    /// reason as [`Self::cwd`].
    pub panes: Option<u32>,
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
            cwd: None,
            branch: None,
            panes: Some(s.panes),
        }
    }

    /// What the pane calls this space: the folder, or the session's name.
    ///
    /// The last component of the path, because that is the project — the rest
    /// of it is where the project happens to live, which is usually the same
    /// for all of them and would push the only distinguishing part off the end
    /// of a narrow pane.
    ///
    /// A path with no last component to take (`/`, or one that is all
    /// separators) falls back to the session's name rather than drawing a line
    /// with nothing on it.
    #[must_use]
    pub fn label(&self) -> &str {
        self.cwd
            .as_deref()
            .and_then(|cwd| {
                std::path::Path::new(cwd)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .filter(|n| !n.is_empty())
            })
            .unwrap_or(&self.name)
    }

    /// What a project you are **not** in says about itself: `▫2`.
    ///
    /// The sidebar lists a project's shells as rows, but only for the project
    /// this client is attached to — the daemon sends pane summaries for that
    /// one and for no other — so every other project used to be a bare folder
    /// name whatever was inside it. The listing has carried
    /// [`SessionSummary::panes`] all along and this crate dropped it.
    ///
    /// Empty when the count is not known yet or is zero: an empty project is
    /// about to be closed or has just lost its last shell, and `▫0` is a thing
    /// the eye has to subtract, which is the argument [`Self::counts`] already
    /// makes about zeros.
    #[must_use]
    pub fn shells(&self) -> String {
        match self.panes {
            Some(n) if n > 0 => format!("{SHELL}{n}"),
            _ => String::new(),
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
    /// Sessions a `SessionPaths` answer arrived without. The daemon has said
    /// it does not know their folder, so asking again would be asked forever;
    /// see [`Self::wants_paths`]. Counts need no such set: a listing either
    /// counts a session or drops it, see [`Self::merge`].
    paths_absent: Vec<SessionId>,
}

/// The glyph a pane count is drawn with, the same one the sidebar's own
/// terminal rows use — so `▫2` and two `▫ shell` rows are visibly the same
/// fact, counted in one place and listed in the other.
pub const SHELL: char = '▫';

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

    /// Adopt a `SessionPaths` reply: the folder each session's shell is in.
    ///
    /// Merged into the spaces already listed rather than replacing them,
    /// because the two answers are about different things — names and counts
    /// come from `ListSessions`, paths from here — and they arrive
    /// independently. A session the client has not heard of yet is ignored:
    /// its `SessionCreated` will arrive, and the paths are asked for again
    /// when it does.
    pub fn adopt_paths(&mut self, paths: &[SessionPath]) {
        for path in paths {
            if let Some(space) = self.spaces.iter_mut().find(|s| s.session == path.session) {
                space.cwd = Some(path.cwd.clone());
                space.branch = crate::gitref::branch_of(std::path::Path::new(&path.cwd));
            }
        }
        // The answer is the daemon's whole knowledge as of now: a session
        // listed here and still without a folder has none to give, and is
        // not asked about again.
        self.paths_absent =
            self.spaces.iter().filter(|s| s.cwd.is_none()).map(|s| s.session).collect();
    }

    /// Read every known folder's branch again, and say whether any changed.
    ///
    /// A checkout in a project's shell changes its branch without telling
    /// anyone, so the loop calls this every few seconds rather than once.
    pub fn refresh_branches(&mut self) -> bool {
        let mut changed = false;
        for space in &mut self.spaces {
            let now = space
                .cwd
                .as_deref()
                .and_then(|c| crate::gitref::branch_of(std::path::Path::new(c)));
            if now != space.branch {
                space.branch = now;
                changed = true;
            }
        }
        changed
    }

    /// Whether any listed space is still waiting for its folder.
    ///
    /// What the client asks before asking the daemon again: a session created
    /// while attached has a name and no path until the next answer arrives.
    ///
    /// A space the last answer already left without a folder is not waiting:
    /// the daemon has said it does not know, and asking on every event batch
    /// would ask forever.
    #[must_use]
    pub fn wants_paths(&self) -> bool {
        self.spaces.iter().any(|s| s.cwd.is_none() && !self.paths_absent.contains(&s.session))
    }

    /// Whether any space is missing its pane count, so the client knows to ask
    /// for a listing again.
    ///
    /// The same contract as [`Self::wants_paths`]: a session learned about
    /// from an event has no counts until something lists it, and the client
    /// asks rather than guessing or leaving the row half-drawn forever.
    #[must_use]
    pub fn wants_counts(&self) -> bool {
        self.spaces.iter().any(|s| s.panes.is_none())
    }

    /// Fold a fresh listing into the spaces already held.
    ///
    /// Merged rather than adopted, which [`Self::adopt`] cannot be once the
    /// client is attached: a listing carries no `cwd`, so replacing the vector
    /// would throw away every folder name the sidebar is currently drawing and
    /// make the pane flicker back to session names. A session the listing does
    /// not mention has been closed and is dropped, because a project that no
    /// longer exists is not orientation.
    pub fn merge(&mut self, list: &[SessionSummary]) {
        self.spaces.retain(|s| list.iter().any(|l| l.id == s.session));
        for summary in list {
            match self.spaces.iter_mut().find(|s| s.session == summary.id) {
                Some(space) => {
                    space.name = summary.name.clone();
                    space.worktree = summary.worktree;
                    space.attached = summary.attached;
                    space.panes = Some(summary.panes);
                    // Deliberately not `run_states`: for the attached session
                    // those are live, set from the roster by
                    // `Spaces::set_states`, and a listing's copy is older than
                    // what the client has already folded in.
                    if space.run_states.is_empty() {
                        space.run_states = summary.run_states.clone();
                    }
                }
                None => self.spaces.push(Space::from_summary(summary)),
            }
        }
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
                    // The event carries no path and no counts; the client asks
                    // for both. See `wants_paths` and `wants_counts`.
                    cwd: None,
                    branch: None,
                    panes: None,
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
        let name = format!("{marker} {}", s.label());
        // One space between the name and the counts, at the least.
        // Columns, not `char`s: a project label is whatever the user called
        // the directory, so a CJK name here used to push the counts off the
        // right of the sidebar. See [`crate::paint::width_of`].
        let counts_w = crate::paint::width_of(&counts);
        if counts.is_empty() || w < counts_w + 1 + MIN_NAME_COLS {
            return clip(&name, width);
        }
        let room = w - counts_w - 1;
        let name = clip(&name, u16::try_from(room).unwrap_or(u16::MAX));
        let pad = room.saturating_sub(crate::paint::width_of(&name));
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

    /// The request this pane was asked for: a space is named for its folder,
    /// not for whatever the session happens to be called.
    #[test]
    fn a_space_is_labelled_by_the_folder_its_shell_is_in() {
        let mut spaces = Spaces::new();
        spaces.adopt(&[summary(1, "topic-branch", 1)]);
        assert!(spaces.wants_paths(), "a listing carries no paths");
        assert_eq!(spaces.entries().next().expect("one space").label(), "topic-branch");

        spaces.adopt_paths(&[SessionPath {
            session: session(1),
            cwd: "/home/fey/Programming/artm".to_owned(),
        }]);
        assert!(!spaces.wants_paths());
        assert_eq!(
            spaces.entries().next().expect("one space").label(),
            "artm",
            "the last component, not the whole path"
        );
        let lines = spaces.render(24, 4);
        assert!(lines[0].contains("artm"), "{lines:?}");
        assert!(!lines[0].contains("topic-branch"), "{lines:?}");
    }

    /// A path with no last component is not a label, and the name is better
    /// than a line with nothing on it.
    #[test]
    fn a_rootless_path_falls_back_to_the_sessions_name() {
        let mut spaces = Spaces::new();
        spaces.adopt(&[summary(1, "work", 1), summary(2, "other", 1)]);
        spaces.adopt_paths(&[
            SessionPath { session: session(1), cwd: "/".to_owned() },
            SessionPath { session: session(2), cwd: String::new() },
        ]);
        let labels: Vec<&str> = spaces.sorted().iter().map(|s| s.label()).collect();
        assert_eq!(labels, vec!["work", "other"]);
    }

    /// The two answers arrive independently, so neither may clobber the other.
    #[test]
    fn a_later_listing_keeps_the_folders_it_already_knows() {
        let mut spaces = Spaces::new();
        spaces.adopt(&[summary(1, "work", 1)]);
        spaces
            .adopt_paths(&[SessionPath { session: session(1), cwd: "/home/fey/koki".to_owned() }]);
        // A path for a session nobody has listed is dropped rather than
        // inventing a space.
        spaces.adopt_paths(&[SessionPath { session: session(9), cwd: "/elsewhere".to_owned() }]);
        assert_eq!(spaces.len(), 1);
        assert_eq!(spaces.entries().next().expect("one space").label(), "koki");

        // And a session created while attached wants its folder asked for.
        spaces.apply(&ev(
            1,
            Payload::SessionCreated {
                session: session(2),
                name: "fresh".to_owned(),
                workspace: workspace(1),
            },
        ));
        assert!(spaces.wants_paths(), "the new session has no folder yet");
        assert_eq!(spaces.sorted()[1].label(), "fresh", "and reads as its name until it does");
    }

    /// The daemon answered and named no folder for a session: it does not know
    /// one, and asking again on every event batch would ask forever.
    #[test]
    fn a_path_the_answer_left_out_is_not_asked_for_again() {
        let mut spaces = Spaces::new();
        spaces.adopt(&[summary(1, "work", 1)]);
        assert!(spaces.wants_paths());
        spaces.adopt_paths(&[]);
        assert!(!spaces.wants_paths(), "known to be absent");
        spaces.apply(&ev(
            1,
            Payload::SessionCreated {
                session: session(2),
                name: "fresh".to_owned(),
                workspace: workspace(1),
            },
        ));
        assert!(spaces.wants_paths(), "a session nobody has asked about still asks");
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

    /// The count the listing has always carried and this crate used to drop.
    #[test]
    fn a_listing_carries_the_pane_count_and_an_event_does_not() {
        let mut spaces = Spaces::new();
        let mut s1 = summary(1, "artm", 1);
        s1.panes = 3;
        spaces.adopt(&[s1]);
        assert_eq!(spaces.sorted()[0].shells(), "▫3");
        assert!(!spaces.wants_counts(), "a listed session needs nothing");

        spaces.apply(&ev(
            1,
            Payload::SessionCreated {
                session: session(2),
                name: "fresh".to_owned(),
                workspace: workspace(1),
            },
        ));
        let fresh = spaces.entries().find(|s| s.session == session(2)).expect("the new session");
        assert_eq!(fresh.panes, None, "an event says nothing about panes");
        assert_eq!(fresh.shells(), "", "and an unknown count draws nothing rather than zero");
        assert!(spaces.wants_counts(), "so the client knows to ask for a listing");
    }

    /// A listing arriving mid-session fills the gap in without undoing the
    /// folder names, which it does not carry.
    #[test]
    fn merging_a_listing_keeps_what_the_listing_does_not_carry() {
        let mut spaces = Spaces::new();
        spaces.adopt(&[summary(1, "artm", 1)]);
        spaces
            .adopt_paths(&[SessionPath { session: session(1), cwd: "/home/fey/artm".to_owned() }]);
        spaces.set_states(session(1), vec![(TaskState::AwaitingInput, 2)]);
        assert_eq!(spaces.sorted()[0].label(), "artm");

        let mut again = summary(1, "artm", 1);
        again.panes = 5;
        again.attached = 2;
        spaces.merge(&[again, summary(2, "koki", 1)]);

        let first = spaces.entries().find(|s| s.session == session(1)).expect("still there");
        assert_eq!(first.panes, Some(5), "the count the merge came for");
        assert_eq!(first.attached, 2);
        assert_eq!(first.cwd.as_deref(), Some("/home/fey/artm"), "the folder survives a merge");
        assert_eq!(
            first.counts(),
            "◐2",
            "and so do the live run counts, which are newer than any listing"
        );
        assert!(spaces.entries().any(|s| s.session == session(2)), "a new one is taken on");
        assert!(!spaces.wants_counts());
    }

    /// A session the listing no longer mentions has been closed.
    #[test]
    fn merging_drops_a_session_the_daemon_no_longer_holds() {
        let mut spaces = Spaces::new();
        spaces.adopt(&[summary(1, "artm", 1), summary(2, "koki", 1)]);
        spaces.merge(&[summary(1, "artm", 1)]);
        assert_eq!(spaces.entries().count(), 1);
        assert!(spaces.entries().all(|s| s.session == session(1)));
    }
}
