//! Windows and sessions.

use std::collections::BTreeMap;
use std::path::PathBuf;

use artm_core::{
    ClientId, Dir, PaneId, Rect, SessionId, Size, SlotMap, WindowId, WorkspaceId, WorktreeId,
};

use crate::layout::{Axis, LayoutTree};
use crate::pane::Pane;

/// A tab: one layout tree over a set of panes.
#[derive(Debug)]
pub struct Window {
    pub id: WindowId,
    pub name: String,
    pub layout: LayoutTree,
    pub focus: PaneId,
}

impl Window {
    #[must_use]
    pub fn new(id: WindowId, name: String, first: PaneId) -> Self {
        Self { id, name, layout: LayoutTree::leaf(first), focus: first }
    }

    /// Pane rects for `area`, honouring zoom.
    ///
    /// A zoomed pane takes the whole area and the others get nothing — returned as
    /// a single entry rather than zero-sized rects, so callers do not have to
    /// special-case invisible panes.
    #[must_use]
    pub fn rects(&self, area: Rect, zoomed: Option<PaneId>) -> Vec<(PaneId, Rect)> {
        match zoomed {
            Some(p) if self.layout.contains(p) => vec![(p, area)],
            _ => self.layout.rects(area),
        }
    }

    /// Move focus geometrically, returning the new focus if it changed.
    pub fn focus_dir(&mut self, area: Rect, dir: Dir) -> Option<PaneId> {
        let next = self.layout.neighbor(area, self.focus, dir)?;
        self.focus = next;
        Some(next)
    }

    /// Exchange two of this window's panes, leaving the rects alone.
    ///
    /// Both panes must be in *this* window: the layout tree is per window, so
    /// swapping across one would have to move a pane between trees, which is a
    /// different operation with different consequences for focus and for which
    /// window a pane reports itself in. A pane this window does not hold is a
    /// `false` here rather than a silent no-op, so the daemon can say so.
    ///
    /// Focus is deliberately untouched, and therefore follows the pane rather
    /// than the position: a user who swaps the focused pane leftwards is moving
    /// the thing they are working in, not handing focus to whatever used to be
    /// on the left.
    pub fn swap_panes(&mut self, a: PaneId, b: PaneId) -> bool {
        self.layout.swap(a, b)
    }

    /// Move the divider beside `pane` by `delta` cells.
    ///
    /// Cells, not weight: see [`LayoutTree::resize_cells`] for the floor this
    /// enforces and what it refuses.
    pub fn resize_pane(&mut self, area: Rect, pane: PaneId, dir: Dir, delta: i16) -> bool {
        self.layout.resize_cells(area, pane, dir, delta)
    }

    /// Put every split's shares back to even.
    ///
    /// Always "applied", including for a window that is already even or holds a
    /// single pane: `=` means "the layout is even now", which is true
    /// afterwards either way, and refusing it would make a user press it twice
    /// to find out nothing was wrong. Focus and zoom are view state and are
    /// left alone.
    pub fn equalize(&mut self) {
        self.layout.equalize();
    }
}

/// A detachable session.
#[derive(Debug)]
pub struct Session {
    pub id: SessionId,
    pub name: String,
    pub workspace: WorkspaceId,
    /// The worktree this session works in. `None` means the workspace root.
    ///
    /// Several sessions may reference one worktree; that is allowed but blocks
    /// automatic pruning of it.
    pub worktree: Option<WorktreeId>,
    pub cwd: PathBuf,
    pub windows: Vec<Window>,
    pub panes: SlotMap<PaneId, Pane>,
    pub active_window: usize,
    /// Session-scoped environment overlay applied to new panes.
    pub env: BTreeMap<String, String>,
    pub attached: Vec<ClientId>,
    pub zoomed: Option<PaneId>,
    pub created_ms: u64,
    pub last_activity_ms: u64,
}

impl Session {
    #[must_use]
    pub fn window(&self) -> Option<&Window> {
        self.windows.get(self.active_window)
    }

    #[must_use]
    pub fn window_mut(&mut self) -> Option<&mut Window> {
        self.windows.get_mut(self.active_window)
    }

    #[must_use]
    pub fn find_window(&self, id: WindowId) -> Option<&Window> {
        self.windows.iter().find(|w| w.id == id)
    }

    pub fn find_window_mut(&mut self, id: WindowId) -> Option<&mut Window> {
        self.windows.iter_mut().find(|w| w.id == id)
    }

    #[must_use]
    pub fn focus(&self) -> Option<PaneId> {
        self.window().map(|w| w.focus)
    }

    #[must_use]
    pub fn pane(&self, id: PaneId) -> Option<&Pane> {
        self.panes.get(id)
    }

    pub fn pane_mut(&mut self, id: PaneId) -> Option<&mut Pane> {
        self.panes.get_mut(id)
    }

    /// Agent panes whose run needs the user, newest window first.
    ///
    /// This is what `<leader>n` walks, and the reason it lives here rather than in
    /// the client: the daemon knows every session, so the jump can cross sessions.
    pub fn panes_awaiting(&self) -> impl Iterator<Item = PaneId> + '_ {
        self.panes.iter().filter(|(_, p)| p.is_agent() && p.is_alive()).map(|(id, _)| id)
    }

    /// Resize every pane's grid to match a new client size.
    pub fn apply_size(&mut self, size: Size) -> Vec<(PaneId, Size)> {
        let area = Rect::new(0, 0, size.cols, size.rows);
        let zoomed = self.zoomed;
        let mut changed = Vec::new();
        let assignments: Vec<(PaneId, Rect)> =
            self.windows.get(self.active_window).map(|w| w.rects(area, zoomed)).unwrap_or_default();
        for (id, rect) in assignments {
            if let Some(p) = self.panes.get_mut(id) {
                let want = rect.size();
                if p.grid.size() != want && !want.is_empty() {
                    // Truncate rather than rewrap: see artm_grid::Reflow.
                    let _ = p.grid.resize(want, artm_grid::Reflow::Truncate);
                    p.dirty = true;
                    changed.push((id, want));
                }
            }
        }
        changed
    }

    /// Split `target`, building the new pane once its id is known.
    ///
    /// The builder exists because a `Pane` stores its own id and the slot map
    /// owns id allocation; see [`SlotMap::insert_with`].
    pub fn split(
        &mut self,
        target: PaneId,
        axis: Axis,
        build: impl FnOnce(PaneId, WindowId) -> Pane,
    ) -> Option<PaneId> {
        let window_id = self.window()?.id;
        if !self.window()?.layout.contains(target) {
            return None;
        }
        let id = self.panes.insert_with(|id| build(id, window_id));
        let w = self.find_window_mut(window_id)?;
        if !w.layout.split(target, axis, id) {
            // Roll back rather than leaving an unreachable pane registered.
            self.panes.remove(id);
            return None;
        }
        w.focus = id;
        // Zoom is cancelled by a split: staying zoomed would hide the pane just
        // created, which is never what was meant.
        self.zoomed = None;
        Some(id)
    }

    /// Close a pane, moving focus to a neighbour. Refuses the last pane of the
    /// last window.
    pub fn close_pane(&mut self, id: PaneId, area: Rect) -> bool {
        let Some(wi) = self.windows.iter().position(|w| w.layout.contains(id)) else {
            return false;
        };
        let single_window = self.windows.len() == 1;
        let w = &mut self.windows[wi];
        if w.layout.len() == 1 {
            if single_window {
                return false;
            }
            self.windows.remove(wi);
            self.active_window = self.active_window.min(self.windows.len().saturating_sub(1));
            self.panes.remove(id);
            return true;
        }
        let successor = w
            .layout
            .neighbor(area, id, Dir::Right)
            .or_else(|| w.layout.neighbor(area, id, Dir::Left))
            .or_else(|| w.layout.next_pane(id));
        if !w.layout.close(id) {
            return false;
        }
        if w.focus == id {
            w.focus = successor
                .filter(|p| w.layout.contains(*p))
                .unwrap_or_else(|| w.layout.panes().first().copied().unwrap_or(id));
        }
        if self.zoomed == Some(id) {
            self.zoomed = None;
        }
        self.panes.remove(id);
        true
    }

    #[must_use]
    pub fn memory_bytes(&self) -> u64 {
        self.panes.values().map(|p| p.grid.memory_bytes() as u64).sum()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pane::PaneKind;
    use artm_core::Key;

    fn shell(id: PaneId, window: WindowId) -> Pane {
        Pane::new(
            id,
            window,
            PaneKind::Shell,
            Size::new(80, 24),
            "/tmp".into(),
            artm_grid::Limits::default(),
        )
    }

    /// A one-pane session, plus that pane's id.
    fn session() -> (Session, PaneId) {
        let win = WindowId::from_parts(0, 1);
        let mut panes = SlotMap::new();
        let first = panes.insert_with(|id| shell(id, win));
        let s = Session {
            id: SessionId::from_parts(0, 1),
            name: "test".into(),
            workspace: WorkspaceId::from_parts(0, 1),
            worktree: None,
            cwd: "/tmp".into(),
            windows: vec![Window::new(win, "main".into(), first)],
            panes,
            active_window: 0,
            env: BTreeMap::new(),
            attached: Vec::new(),
            zoomed: None,
            created_ms: 0,
            last_activity_ms: 0,
        };
        (s, first)
    }

    const AREA: Rect = Rect { x: 0, y: 0, w: 80, h: 24 };

    #[test]
    fn splitting_registers_the_pane_and_moves_focus() {
        let (mut s, a) = session();
        let id = s.split(a, Axis::Cols, shell).unwrap();
        assert_eq!(s.panes.len(), 2);
        assert_eq!(s.focus(), Some(id), "a new pane takes focus");
        assert!(s.window().unwrap().layout.contains(id));
        assert_eq!(s.pane(id).unwrap().id, id, "the pane knows its own id");
    }

    #[test]
    fn splitting_an_absent_pane_registers_nothing() {
        let (mut s, _) = session();
        let before = s.panes.len();
        assert_eq!(s.split(PaneId::from_parts(99, 1), Axis::Cols, shell), None);
        assert_eq!(s.panes.len(), before, "a failed split must not leak a pane");
    }

    #[test]
    fn splitting_cancels_zoom_so_the_new_pane_is_visible() {
        let (mut s, a) = session();
        s.zoomed = Some(a);
        s.split(a, Axis::Cols, shell);
        assert_eq!(s.zoomed, None);
    }

    #[test]
    fn closing_the_last_pane_of_the_last_window_is_refused() {
        let (mut s, a) = session();
        assert!(!s.close_pane(a, AREA));
        assert_eq!(s.panes.len(), 1);
    }

    #[test]
    fn closing_moves_focus_to_a_surviving_neighbour() {
        let (mut s, a) = session();
        let b = s.split(a, Axis::Cols, shell).unwrap();
        assert!(s.close_pane(b, AREA));
        assert_eq!(s.focus(), Some(a), "focus must land on a pane that still exists");
        assert_eq!(s.panes.len(), 1);
        assert!(s.pane(b).is_none(), "the closed pane is gone from the registry");
    }

    #[test]
    fn a_zoomed_pane_takes_the_whole_area() {
        let (mut s, a) = session();
        s.split(a, Axis::Cols, shell);
        let w = s.window().unwrap();
        assert_eq!(w.rects(AREA, None).len(), 2);
        assert_eq!(w.rects(AREA, Some(a)), vec![(a, AREA)], "zoom hides the others entirely");
    }

    #[test]
    fn resizing_the_session_resizes_every_visible_grid() {
        let (mut s, a) = session();
        s.split(a, Axis::Cols, shell);
        let changed = s.apply_size(Size::new(100, 30));
        assert_eq!(changed.len(), 2, "both panes should be resized");
        assert_eq!(
            changed.iter().map(|(_, sz)| sz.cols).sum::<u16>(),
            100,
            "panes still tile the width"
        );
        assert!(changed.iter().all(|(_, sz)| sz.rows == 30));
    }

    #[test]
    fn focus_dir_follows_the_layout_and_stops_at_the_edge() {
        let (mut s, a) = session();
        let b = s.split(a, Axis::Cols, shell).unwrap();
        let w = s.window_mut().unwrap();
        w.focus = a;
        assert_eq!(w.focus_dir(AREA, Dir::Right), Some(b));
        assert_eq!(w.focus_dir(AREA, Dir::Right), None, "nothing past the right edge");
        assert_eq!(w.focus, b, "a failed move leaves focus alone");
    }

    /// A swap moves the panes and nothing else: same rects, same focus, and the
    /// focused pane is the one that moved.
    #[test]
    fn swapping_two_panes_exchanges_them_and_leaves_focus_on_the_pane_that_moved() {
        let (mut s, a) = session();
        let b = s.split(a, Axis::Cols, shell).unwrap();
        let w = s.window_mut().unwrap();
        w.focus = b;
        let before: Vec<Rect> = w.rects(AREA, None).into_iter().map(|(_, r)| r).collect();
        assert!(w.swap_panes(a, b));
        let after = w.rects(AREA, None);
        assert_eq!(after.iter().map(|(_, r)| *r).collect::<Vec<_>>(), before, "no rect may move");
        assert_eq!(after[0].0, b, "the swapped pane took the other's place");
        assert_eq!(w.focus, b, "focus follows the pane, not the position");
    }

    #[test]
    fn swapping_a_pane_with_itself_or_with_an_absent_one_is_refused() {
        let (mut s, a) = session();
        let b = s.split(a, Axis::Cols, shell).unwrap();
        let w = s.window_mut().unwrap();
        assert!(!w.swap_panes(a, a), "a pane is already where it is");
        assert!(!w.swap_panes(a, PaneId::from_parts(99, 1)), "a pane this window does not hold");
        assert_eq!(w.layout.panes(), vec![a, b], "a refused swap changes nothing");
    }

    #[test]
    fn resizing_a_pane_moves_the_divider_and_refuses_the_only_pane() {
        let (mut s, a) = session();
        {
            let w = s.window_mut().unwrap();
            assert!(!w.resize_pane(AREA, a, Dir::Right, 3), "one pane has no divider to move");
        }
        let b = s.split(a, Axis::Cols, shell).unwrap();
        let w = s.window_mut().unwrap();
        let before = w.rects(AREA, None)[0].1.w;
        assert!(w.resize_pane(AREA, a, Dir::Right, 3));
        let after = w.rects(AREA, None);
        assert_eq!(after[0].1.w, before + 3, "the delta is in cells");
        assert_eq!(after[1].0, b);
        assert_eq!(after[0].1.w + after[1].1.w, AREA.w, "and the panes still tile the width");
    }

    /// `=` is idempotent on purpose: a window that is already even reports
    /// success rather than making the user press it again to find out why not.
    #[test]
    fn equalizing_is_applied_even_to_a_window_that_is_already_even() {
        let (mut s, a) = session();
        {
            let w = s.window_mut().unwrap();
            w.equalize();
            assert_eq!(w.layout, crate::LayoutTree::leaf(a), "one pane is already even");
        }
        s.split(a, Axis::Cols, shell);
        let w = s.window_mut().unwrap();
        w.resize_pane(AREA, a, Dir::Right, 20);
        let widths = |w: &Window| -> Vec<u16> {
            w.rects(AREA, None).into_iter().map(|(_, r)| r.w).collect()
        };
        assert_ne!(widths(w), vec![40, 40]);
        w.equalize();
        assert_eq!(widths(w), vec![40, 40]);
        w.equalize();
        assert_eq!(widths(w), vec![40, 40], "equalizing an even window keeps it even");
    }

    /// The whole window-level reason these operations are not just the tree's:
    /// focus names a pane, and no layout change may leave it naming one that is
    /// not in the layout.
    #[test]
    fn random_window_operations_leave_focus_on_a_pane_that_exists() {
        let (mut s, first) = session();
        let mut live = vec![first];
        let mut state = 0x9e37_79b9u32;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            state
        };
        for step in 0..200 {
            let r = next();
            let target = live[(r as usize) % live.len()];
            match r % 6 {
                0 | 1 => {
                    let axis = if r % 2 == 0 { Axis::Cols } else { Axis::Rows };
                    if let Some(id) = s.split(target, axis, shell) {
                        live.push(id);
                    }
                }
                2 => {
                    if live.len() > 1 && s.close_pane(target, AREA) {
                        live.retain(|p| *p != target);
                    }
                }
                3 => {
                    let other = live[(next() as usize) % live.len()];
                    s.window_mut().unwrap().swap_panes(target, other);
                }
                4 => {
                    let dir = match r % 4 {
                        0 => Dir::Left,
                        1 => Dir::Right,
                        2 => Dir::Up,
                        _ => Dir::Down,
                    };
                    #[allow(clippy::cast_possible_truncation)]
                    let delta = (r % 40) as i16 - 20;
                    s.window_mut().unwrap().resize_pane(AREA, target, dir, delta);
                }
                _ => s.window_mut().unwrap().equalize(),
            }
            let w = s.window().unwrap();
            assert!(
                w.layout.contains(w.focus),
                "step {step}: focus {} is not in the layout {:?}",
                w.focus,
                w.layout.panes()
            );
            assert_eq!(w.layout.len(), live.len(), "step {step}: a pane was lost or duplicated");
            assert!(
                live.iter().all(|p| s.pane(*p).is_some()),
                "step {step}: a live pane left the registry"
            );
        }
    }

    #[test]
    fn memory_accounting_sums_the_panes() {
        let (mut s, a) = session();
        s.split(a, Axis::Cols, shell);
        assert_eq!(s.memory_bytes(), 2 * 80 * 24 * 16);
    }
}
