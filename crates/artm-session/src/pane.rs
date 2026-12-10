//! Panes.

use artm_core::{PaneId, RunId, Size, WindowId};
use artm_grid::Grid;
use artm_pty::{ExitStatus, PtyHandle};
use serde::{Deserialize, Serialize};

/// What a pane is for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PaneKind {
    /// A plain shell.
    Shell,
    /// An agent launched from a named harness.
    Agent { harness: String },
    /// An artm-rendered view rather than a child process: the dashboard, a
    /// picker, a transcript viewer. Has no PTY.
    Viewer { view: ViewKind },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ViewKind {
    Dashboard,
    AgentPicker,
    WorktreePicker,
    SessionPicker,
    CacheReport,
    McpStatus,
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
    /// the harness or kind.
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
            PaneKind::Agent { harness } => harness,
            PaneKind::Viewer { .. } => "view",
        }
    }

    #[must_use]
    pub fn is_agent(&self) -> bool {
        matches!(self.kind, PaneKind::Agent { .. })
    }

    #[must_use]
    pub const fn is_alive(&self) -> bool {
        self.exit.is_none()
    }

    /// The harness id, if this is an agent pane.
    #[must_use]
    pub fn harness(&self) -> Option<&str> {
        match &self.kind {
            PaneKind::Agent { harness } => Some(harness),
            _ => None,
        }
    }

    /// Feed PTY output into the grid and mark the pane dirty.
    pub fn feed(&mut self, bytes: &[u8]) {
        self.grid.feed(bytes);
        self.dirty = true;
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
        let mut p = pane(PaneKind::Agent { harness: "claude".into() });
        assert_eq!(p.title(), "claude", "falls back to the harness name");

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

    #[test]
    fn agent_panes_are_identifiable_and_expose_their_harness() {
        let a = pane(PaneKind::Agent { harness: "aider".into() });
        assert!(a.is_agent());
        assert_eq!(a.harness(), Some("aider"));
        let s = pane(PaneKind::Shell);
        assert!(!s.is_agent());
        assert_eq!(s.harness(), None);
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
