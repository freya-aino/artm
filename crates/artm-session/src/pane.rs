//! Panes.

use artm_core::{PaneId, RunId, Size, WindowId};
use artm_grid::Grid;
use artm_pty::{ExitStatus, PtyHandle};
use serde::{Deserialize, Serialize};

/// What a pane is for.
///
/// `Agent` carries nothing. Before the pivot it named the harness the agent had
/// been launched from, because artm drove somebody else's CLI and the name was
/// the only handle it had on what was running. artm *is* the harness now, so
/// there is no name left to carry: every agent pane is the same kind of agent.
/// The pane's identity as a *run* lives in [`Pane::run`], which is also what
/// `artm-proto`'s `PaneSummary` puts on the wire — putting a `RunId` in here too
/// would be a second copy of the same fact, settable at a different moment (a
/// pane is created before its run is attached) and therefore able to disagree
/// with the first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PaneKind {
    /// A plain shell.
    Shell,
    /// An artm-rendered view rather than a child process: the dashboard, a
    /// picker, a transcript viewer. Has no PTY.
    Viewer { view: ViewKind },
}

/// The artm-rendered views a [`PaneKind::Viewer`] pane can be showing.
///
/// There is no `CacheReport` and no `McpStatus`. The pivot deleted the cache
/// layer outright and removed MCP brokering so completely that `artm-config` v2
/// refuses a config file containing an `[mcp]` section; a view is a window onto
/// state that something owns, and nothing owns either of those any more.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ViewKind {
    Dashboard,
    AgentPicker,
    WorktreePicker,
    SessionPicker,
    EventLog,
    Transcript,
}

/// One terminal pane.
///
/// The `grid` is owned here and never shared, which is what lets the daemon parse
/// PTY output with no locking at all on its hot path.
#[derive(Debug)]
pub struct Pane {
    pub id: PaneId,
    pub window: WindowId,
    pub kind: PaneKind,
    /// `None` for viewer panes, which have no child.
    pub pty: Option<PtyHandle>,
    pub grid: Grid,
    pub run: Option<RunId>,
    pub cwd: std::path::PathBuf,
    /// Set from OSC 0/2 unless the user named the pane explicitly.
    pub title_override: Option<String>,
    pub exit: Option<ExitStatus>,
    pub zoomed: bool,
    /// Set when the grid changed and a delta is owed to attached clients.
    pub dirty: bool,
    /// Also forward raw PTY bytes to clients that asked for passthrough.
    pub passthrough: bool,
}

impl Pane {
    #[must_use]
    pub fn new(
        id: PaneId,
        window: WindowId,
        kind: PaneKind,
        size: Size,
        cwd: std::path::PathBuf,
        limits: artm_grid::Limits,
    ) -> Self {
        Self {
            id,
            window,
            kind,
            pty: None,
            grid: Grid::new(size, limits),
            run: None,
            cwd,
            title_override: None,
            exit: None,
            zoomed: false,
            dirty: true,
            passthrough: false,
        }
    }

    /// The title to display: an explicit name, else the child's OSC title, else
    /// a default derived from the kind.
    #[must_use]
    pub fn title(&self) -> &str {
        if let Some(t) = &self.title_override {
            return t;
        }
        let from_child = self.grid.title();
        if !from_child.is_empty() {
            return from_child;
        }
        match &self.kind {
            PaneKind::Shell => "shell",
            PaneKind::Viewer { .. } => "view",
        }
    }

    /// Whether there is an agent in this pane.
    ///
    /// Having a run in it, and nothing else. There used to be a
    /// `PaneKind::Agent` that meant "artm's own turn loop renders here and
    /// there is no pty"; that kind of pane stopped existing when the harness
    /// became a process
    /// ([ADR-0038](../../artm-agent/SPEC.md#adr-0038--the-harness-is-a-process-and-its-interface-is-a-chat)),
    /// so every pane with an agent in it is now an ordinary pane with a child
    /// — and what distinguishes it is the run, which was always the fact that
    /// mattered.
    #[must_use]
    pub const fn is_agent(&self) -> bool {
        self.run.is_some()
    }

    #[must_use]
    pub const fn is_alive(&self) -> bool {
        self.exit.is_none()
    }

    /// Feed PTY output into the grid and mark the pane dirty.
    pub fn feed(&mut self, bytes: &[u8]) {
        self.grid.feed(bytes);
        self.dirty = true;
    }
}

/// The panes of one session, keyed by an id this collection did not mint.
///
/// A `BTreeMap` rather than a [`SlotMap`](artm_core::SlotMap), for the reason
/// `artmd`'s run table is one: a `PaneId` is allocated by the
/// [`Registry`](crate::Registry), which owns pane numbering across every
/// session, so there is no slot here to recycle and nothing to recycle it to.
/// A per-session slot map was the ambiguity itself — it restarted at slot 0 in
/// every session, so the first pane of every session had the same id — and the
/// fix is where the id comes from, not how it is stored.
///
/// Ordering is by id, which is creation order, because ids only ever climb.
/// Lookup is therefore exact: an id this session does not hold is absent,
/// whether it belongs to another session or to a pane that is gone, and
/// neither can be mistaken for a live pane of this one.
#[derive(Debug, Default)]
pub struct PaneSet {
    panes: std::collections::BTreeMap<PaneId, Pane>,
}

impl PaneSet {
    #[must_use]
    pub const fn new() -> Self {
        Self { panes: std::collections::BTreeMap::new() }
    }

    /// Register a pane under its own id, returning it.
    ///
    /// The pane carries the id rather than being handed one, so the key and
    /// [`Pane::id`] cannot disagree.
    pub fn insert(&mut self, pane: Pane) -> PaneId {
        let id = pane.id;
        let previous = self.panes.insert(id, pane);
        debug_assert!(previous.is_none(), "a pane id was minted twice: {id:?}");
        id
    }

    pub fn remove(&mut self, id: PaneId) -> Option<Pane> {
        self.panes.remove(&id)
    }

    #[must_use]
    pub fn get(&self, id: PaneId) -> Option<&Pane> {
        self.panes.get(&id)
    }

    pub fn get_mut(&mut self, id: PaneId) -> Option<&mut Pane> {
        self.panes.get_mut(&id)
    }

    #[must_use]
    pub fn contains(&self, id: PaneId) -> bool {
        self.panes.contains_key(&id)
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.panes.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.panes.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = (PaneId, &Pane)> + '_ {
        self.panes.iter().map(|(id, p)| (*id, p))
    }

    pub fn iter_mut(&mut self) -> impl Iterator<Item = (PaneId, &mut Pane)> + '_ {
        self.panes.iter_mut().map(|(id, p)| (*id, p))
    }

    pub fn keys(&self) -> impl Iterator<Item = PaneId> + '_ {
        self.panes.keys().copied()
    }

    pub fn values(&self) -> impl Iterator<Item = &Pane> + '_ {
        self.panes.values()
    }

    pub fn values_mut(&mut self) -> impl Iterator<Item = &mut Pane> + '_ {
        self.panes.values_mut()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use artm_core::Key;

    fn pane(kind: PaneKind) -> Pane {
        Pane::new(
            PaneId::from_parts(1, 1),
            WindowId::from_parts(1, 1),
            kind,
            Size::new(80, 24),
            "/tmp".into(),
            artm_grid::Limits::default(),
        )
    }

    #[test]
    fn title_prefers_an_explicit_name_then_osc_then_the_kind() {
        let mut p = pane(PaneKind::Shell);
        assert_eq!(p.title(), "shell", "falls back to the kind");

        p.feed(b"\x1b]0;building\x07");
        assert_eq!(p.title(), "building", "the child's OSC title wins over the kind");

        p.title_override = Some("my pane".into());
        assert_eq!(p.title(), "my pane", "an explicit name wins over everything");
    }

    #[test]
    fn shell_and_viewer_panes_have_sensible_default_titles() {
        assert_eq!(pane(PaneKind::Shell).title(), "shell");
        assert_eq!(pane(PaneKind::Viewer { view: ViewKind::Dashboard }).title(), "view");
    }

    /// An agent in a pane is a run in a pane, and nothing else.
    #[test]
    fn a_pane_holds_an_agent_exactly_when_it_holds_a_run() {
        let mut p = pane(PaneKind::Shell);
        assert!(!p.is_agent(), "a pane with no run in it is a terminal");
        p.run = Some(RunId::from_parts(1, 1));
        assert!(p.is_agent(), "and one with a run in it is where an agent is");
        assert!(p.is_alive(), "which says nothing about the kind: it is still a pane with a pty");
    }

    #[test]
    fn no_pane_kind_names_a_concept_the_pivot_deleted() {
        // `PaneKind` and `ViewKind` are a serialized surface, so the set of
        // variants is an interface rather than an implementation detail. This
        // crate has no JSON writer to inspect the wire spelling with, but the
        // derived `Debug` is generated from the same variant names, so it is a
        // faithful enough witness for what we are asserting: that no pane kind
        // names a harness, the deleted cache layer, or MCP brokering.
        //
        // The array is written out one variant at a time on purpose. The `match`
        // below is exhaustive with no wildcard arm, so adding a variant and
        // forgetting it here is a compile error, not a silently unchecked case.
        let all = [
            PaneKind::Shell,
            PaneKind::Viewer { view: ViewKind::Dashboard },
            PaneKind::Viewer { view: ViewKind::AgentPicker },
            PaneKind::Viewer { view: ViewKind::WorktreePicker },
            PaneKind::Viewer { view: ViewKind::SessionPicker },
            PaneKind::Viewer { view: ViewKind::EventLog },
            PaneKind::Viewer { view: ViewKind::Transcript },
        ];
        for kind in all {
            let shown = format!("{kind:?}").to_ascii_lowercase();
            assert!(!shown.contains("harness"), "{shown} still names a harness");
            assert!(!shown.contains("cache"), "{shown} names the deleted cache layer");
            assert!(!shown.contains("mcp"), "{shown} names MCP brokering");
            // Exhaustive, wildcard-free: the compiler is the real assertion.
            match kind {
                PaneKind::Shell => {}
                PaneKind::Viewer { view } => match view {
                    ViewKind::Dashboard
                    | ViewKind::AgentPicker
                    | ViewKind::WorktreePicker
                    | ViewKind::SessionPicker
                    | ViewKind::EventLog
                    | ViewKind::Transcript => {}
                },
            }
        }
    }

    #[test]
    fn feeding_output_marks_the_pane_dirty() {
        let mut p = pane(PaneKind::Shell);
        p.dirty = false;
        p.feed(b"hello");
        assert!(p.dirty, "a dirty pane is what schedules the next frame");
        assert_eq!(p.grid.line_text(0).unwrap(), "hello");
    }

    #[test]
    fn a_pane_is_alive_until_it_records_an_exit() {
        let mut p = pane(PaneKind::Shell);
        assert!(p.is_alive());
        p.exit = Some(ExitStatus { code: Some(0), signal: None });
        assert!(!p.is_alive());
    }
}
