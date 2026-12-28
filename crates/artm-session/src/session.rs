//! Windows and sessions.

use std::collections::BTreeMap;
use std::path::PathBuf;

use artm_core::{ClientId, Dir, PaneId, Rect, SessionId, Size, WindowId, WorkspaceId, WorktreeId};

use crate::layout::{Axis, LayoutTree};
use crate::pane::{Pane, PaneSet};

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

    /// Give `old`'s slot to `new`, which is not in the layout yet, and the
    /// focus with it if `old` had it. `old` leaves the layout.
    pub fn replace_pane(&mut self, old: PaneId, new: PaneId) -> bool {
        if !self.layout.replace(old, new) {
            return false;
        }
        if self.focus == old {
            self.focus = new;
        }
        true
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
    pub panes: PaneSet,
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

    /// Split `target`, building the new pane from an id the caller minted.
    ///
    /// `id` comes from [`Registry::new_pane_id`](crate::Registry::new_pane_id),
    /// which owns the one pane-id allocator every session draws from: a pane id
    /// is unique across the daemon and is never reused, and a session that
    /// numbered its own panes is exactly what made `pane:0` ambiguous. The
    /// builder stays a closure because a `Pane` also needs the window it lands
    /// in, which only this method knows.
    ///
    /// A refused split returns the id to nobody. Nothing recycles pane ids, so
    /// a number spent on an operation that failed is spent — the same price
    /// `artmd` already pays for a window id allocated before the session is
    /// borrowed.
    pub fn split(
        &mut self,
        id: PaneId,
        target: PaneId,
        axis: Axis,
        build: impl FnOnce(PaneId, WindowId) -> Pane,
    ) -> Option<PaneId> {
        let window_id = self.window()?.id;
        if !self.window()?.layout.contains(target) {
            return None;
        }
        let id = self.panes.insert(build(id, window_id));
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

    /// Add a window with one pane in it, and make it the active one.
    ///
    /// Both ids come from the caller because both allocators are the
    /// [`Registry`](crate::Registry)'s: it owns the one window-id allocator
    /// every session's windows are drawn from, and the one pane-id allocator
    /// every session's panes are. The pane is still built by a closure for the
    /// reason [`Self::split`]'s is.
    ///
    /// **Appended, never inserted.** The tab order *is* this vector's order, so
    /// a window added anywhere but the end would renumber the tabs the user can
    /// see. Ids come from a monotonic allocator, so position and id order agree
    /// — which is what lets a client infer the tab order from a snapshot's pane
    /// set without a wire type for it.
    pub fn new_window(
        &mut self,
        id: WindowId,
        name: String,
        pane_id: PaneId,
        build: impl FnOnce(PaneId, WindowId) -> Pane,
    ) -> PaneId {
        let pane = self.panes.insert(build(pane_id, id));
        self.windows.push(Window::new(id, name, pane));
        self.active_window = self.windows.len() - 1;
        // Zoom is a property of the window you were in, and the pane it names
        // is not in this one. Leaving it set would hide every pane of the new
        // window behind a pane that is not in it — the same argument `split`
        // makes, one level up.
        self.zoomed = None;
        pane
    }

    /// Make `id` the active window. False when this session has no such window.
    pub fn select_window(&mut self, id: WindowId) -> bool {
        let Some(at) = self.windows.iter().position(|w| w.id == id) else {
            return false;
        };
        if at != self.active_window {
            self.active_window = at;
            // Same argument as `new_window`: a zoom names a pane of the window
            // it was made in.
            self.zoomed = None;
        }
        true
    }

    /// Move the active window along the tab order, wrapping, and return it.
    ///
    /// Wrapping rather than stopping, because `<Tab>` is how you get round a
    /// session and a last tab that swallowed the key would be indistinguishable
    /// from a key that is not bound. `None` only for a session with no windows,
    /// which no other method in this crate can produce.
    pub fn cycle_window(&mut self, delta: i32) -> Option<WindowId> {
        let len = i64::try_from(self.windows.len()).ok()?;
        if len == 0 {
            return None;
        }
        let from = i64::try_from(self.active_window).unwrap_or(0);
        let to = (from + i64::from(delta)).rem_euclid(len);
        let at = usize::try_from(to).ok()?;
        let id = self.windows.get(at)?.id;
        self.select_window(id);
        Some(id)
    }

    /// Close a window and every pane in it, returning the panes it took.
    ///
    /// `None` for the **last** window, which is the same refusal as closing the
    /// last pane of the last window and is the same rule: a session with nothing
    /// in it is not a state artm has a screen for. A layout operation never
    /// destroys a session; `KillSession` does, and the user has to say so.
    ///
    /// The panes come back rather than being silently dropped because their
    /// children are not this crate's to end — a `Pane` holds a
    /// [`PtyHandle`](artm_pty::PtyHandle) and never calls through it — so the
    /// caller is handed the list it needs to reap them.
    pub fn close_window(&mut self, id: WindowId) -> Option<Vec<PaneId>> {
        if self.windows.len() <= 1 {
            return None;
        }
        let at = self.windows.iter().position(|w| w.id == id)?;
        let window = self.windows.remove(at);
        let taken: Vec<PaneId> = window.layout.panes();
        for pane in &taken {
            self.panes.remove(*pane);
            if self.zoomed == Some(*pane) {
                self.zoomed = None;
            }
        }
        // The tab to the left of the gap, which is where every tabbed thing
        // leaves you, and never past the end.
        if self.active_window >= at {
            self.active_window = self.active_window.saturating_sub(1).min(self.windows.len() - 1);
        }
        Some(taken)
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

    /// A pane id out of one process-wide counter.
    ///
    /// These tests build sessions by hand, where the real thing is handed ids
    /// by `Registry::new_pane_id`. One counter for the whole test binary keeps
    /// the property the registry guarantees — no id twice, ever — without a
    /// registry, and starting it well clear of the ids written as literals
    /// below keeps the two from meeting.
    fn mint() -> PaneId {
        static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(1_000);
        PaneId::from_parts(NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed), 1)
    }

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
        let mut panes = PaneSet::new();
        let first = panes.insert(shell(mint(), win));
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
        let id = s.split(mint(), a, Axis::Cols, shell).unwrap();
        assert_eq!(s.panes.len(), 2);
        assert_eq!(s.focus(), Some(id), "a new pane takes focus");
        assert!(s.window().unwrap().layout.contains(id));
        assert_eq!(s.pane(id).unwrap().id, id, "the pane knows its own id");
    }

    #[test]
    fn splitting_an_absent_pane_registers_nothing() {
        let (mut s, _) = session();
        let before = s.panes.len();
        assert_eq!(s.split(mint(), PaneId::from_parts(99, 1), Axis::Cols, shell), None);
        assert_eq!(s.panes.len(), before, "a failed split must not leak a pane");
    }

    #[test]
    fn splitting_cancels_zoom_so_the_new_pane_is_visible() {
        let (mut s, a) = session();
        s.zoomed = Some(a);
        s.split(mint(), a, Axis::Cols, shell);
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
        let b = s.split(mint(), a, Axis::Cols, shell).unwrap();
        assert!(s.close_pane(b, AREA));
        assert_eq!(s.focus(), Some(a), "focus must land on a pane that still exists");
        assert_eq!(s.panes.len(), 1);
        assert!(s.pane(b).is_none(), "the closed pane is gone from the registry");
    }

    #[test]
    fn a_zoomed_pane_takes_the_whole_area() {
        let (mut s, a) = session();
        s.split(mint(), a, Axis::Cols, shell);
        let w = s.window().unwrap();
        assert_eq!(w.rects(AREA, None).len(), 2);
        assert_eq!(w.rects(AREA, Some(a)), vec![(a, AREA)], "zoom hides the others entirely");
    }

    #[test]
    fn resizing_the_session_resizes_every_visible_grid() {
        let (mut s, a) = session();
        s.split(mint(), a, Axis::Cols, shell);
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
        let b = s.split(mint(), a, Axis::Cols, shell).unwrap();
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
        let b = s.split(mint(), a, Axis::Cols, shell).unwrap();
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
        let b = s.split(mint(), a, Axis::Cols, shell).unwrap();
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
        let b = s.split(mint(), a, Axis::Cols, shell).unwrap();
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
        s.split(mint(), a, Axis::Cols, shell);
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
                    if let Some(id) = s.split(mint(), target, axis, shell) {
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

    /// A tab arrives with something in it. A window with no pane has no focus,
    /// and `Session::focus` returning `None` is what a client draws as an
    /// empty screen.
    #[test]
    fn a_new_window_arrives_active_with_one_pane_in_it() {
        let (mut s, a) = session();
        let two = WindowId::from_parts(1, 1);
        let pane = s.new_window(two, "2".into(), mint(), shell);
        assert_eq!(s.windows.len(), 2);
        assert_eq!(s.active_window, 1, "a tab you cannot see is a tab that was not created");
        assert_eq!(s.window().unwrap().id, two);
        assert_eq!(s.focus(), Some(pane));
        assert_ne!(pane, a, "the new window has a pane of its own");
    }

    /// Zoom names a pane of the window it was made in, so carrying it into
    /// another window would hide every pane of the window you just moved to.
    #[test]
    fn changing_window_cancels_a_zoom_from_the_window_you_left() {
        let (mut s, a) = session();
        s.zoomed = Some(a);
        let two = WindowId::from_parts(1, 1);
        s.new_window(two, "2".into(), mint(), shell);
        assert_eq!(s.zoomed, None);
        s.zoomed = Some(a);
        assert!(s.select_window(two), "already here, and the zoom is not this window's");
        s.zoomed = Some(a);
        s.cycle_window(1);
        assert_eq!(s.zoomed, None);
    }

    /// `<Tab>` past the last tab must land on the first, not stop: a key that
    /// does nothing at the end is indistinguishable from a key that is not
    /// bound.
    #[test]
    fn cycling_wraps_in_both_directions_and_counts() {
        let (mut s, _) = session();
        let ids: Vec<WindowId> = (1..3)
            .map(|n| {
                let id = WindowId::from_parts(n, 1);
                s.new_window(id, n.to_string(), mint(), shell);
                id
            })
            .collect();
        let first = s.windows[0].id;
        assert_eq!(s.window().unwrap().id, ids[1]);
        assert_eq!(s.cycle_window(1), Some(first), "the last tab wraps to the first");
        assert_eq!(s.cycle_window(-1), Some(ids[1]), "and back again");
        assert_eq!(s.cycle_window(2), Some(ids[0]), "a count moves that many tabs");
        assert_eq!(s.cycle_window(-5), Some(ids[1]), "a count larger than the ring still wraps");
    }

    #[test]
    fn selecting_a_window_of_another_session_changes_nothing() {
        let (mut s, _) = session();
        s.new_window(WindowId::from_parts(1, 1), "2".into(), mint(), shell);
        let before = s.active_window;
        assert!(!s.select_window(WindowId::from_parts(77, 1)));
        assert_eq!(s.active_window, before);
    }

    /// The rule `close_pane` already enforces one level down, and it has to be
    /// the same rule: a session with no windows has no panes, and nothing in
    /// this crate may produce one.
    #[test]
    fn closing_the_last_window_is_refused_like_the_last_pane() {
        let (mut s, a) = session();
        let only = s.window().unwrap().id;
        assert_eq!(s.close_window(only), None);
        assert_eq!(s.windows.len(), 1);
        assert_eq!(s.panes.len(), 1);
        assert!(!s.close_pane(a, AREA), "and the pane rule agrees with it");
    }

    #[test]
    fn closing_a_window_takes_its_panes_and_leaves_the_tab_to_its_left() {
        let (mut s, a) = session();
        let two = WindowId::from_parts(1, 1);
        let b = s.new_window(two, "2".into(), mint(), shell);
        let c = s.split(mint(), b, Axis::Rows, shell).unwrap();
        assert_eq!(s.panes.len(), 3);
        let mut taken = s.close_window(two).expect("not the last window");
        taken.sort_by_key(|p| p.slot());
        assert_eq!(taken, vec![b, c], "every pane of the window comes back to be reaped");
        assert_eq!(s.panes.len(), 1, "and none of them is still registered");
        assert_eq!(s.active_window, 0);
        assert_eq!(s.focus(), Some(a), "the surviving tab keeps its own focus");
    }

    /// The arithmetic invariant, over random tab and pane operations: a pane
    /// belongs to exactly one window, every window's panes tile its area, and
    /// the session never reaches a state with nothing in it. A failure here is
    /// a corrupted screen rather than an error, which is why it is checked and
    /// not argued.
    #[test]
    fn random_window_and_pane_sequences_keep_one_window_per_pane() {
        for seed in 0..40u32 {
            let mut state = seed.wrapping_mul(2_654_435_761).wrapping_add(1);
            let mut next = move || {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                state
            };
            let (mut s, _) = session();
            let mut window_ids = 1u32;

            for step in 0..50 {
                let r = next();
                let panes: Vec<PaneId> = s.panes.iter().map(|(id, _)| id).collect();
                let target = panes[(r as usize) % panes.len()];
                let windows: Vec<WindowId> = s.windows.iter().map(|w| w.id).collect();
                let window = windows[(next() as usize) % windows.len()];
                match r % 10 {
                    0..=2 => {
                        let axis = if r % 2 == 0 { Axis::Cols } else { Axis::Rows };
                        s.split(mint(), target, axis, shell);
                    }
                    3..=4 => {
                        s.new_window(
                            WindowId::from_parts(window_ids, 1),
                            "w".into(),
                            mint(),
                            shell,
                        );
                        window_ids += 1;
                    }
                    5..=6 => {
                        s.close_pane(target, AREA);
                    }
                    7 => {
                        s.close_window(window);
                    }
                    8 => {
                        s.select_window(window);
                    }
                    #[allow(clippy::cast_possible_wrap)]
                    _ => {
                        s.cycle_window((r % 7) as i32 - 3);
                    }
                }

                let where_ = format!("seed {seed} step {step}");
                assert!(!s.windows.is_empty(), "{where_}: a session with no windows");
                assert!(
                    s.active_window < s.windows.len(),
                    "{where_}: the active window is past the end"
                );
                let mut seen: Vec<PaneId> = Vec::new();
                for w in &s.windows {
                    let in_window = w.layout.panes();
                    assert!(!in_window.is_empty(), "{where_}: a window with no panes");
                    assert!(
                        in_window.contains(&w.focus),
                        "{where_}: a window focused on a pane it does not hold"
                    );
                    for p in &in_window {
                        assert!(
                            !seen.contains(p),
                            "{where_}: pane {p} belongs to two windows at once"
                        );
                        assert!(
                            s.pane(*p).is_some(),
                            "{where_}: window {} holds unregistered pane {p}",
                            w.id
                        );
                        seen.push(*p);
                    }
                    // Every window tiles its own area, not just the active one:
                    // a tab is laid out the moment it is selected, and an
                    // inactive window with a broken layout is a screen that
                    // breaks when you switch to it.
                    let rects = w.rects(AREA, None);
                    assert_eq!(rects.len(), in_window.len(), "{where_}: a pane with no rect");
                    let covered: u32 =
                        rects.iter().map(|(_, r)| u32::from(r.w) * u32::from(r.h)).sum();
                    assert_eq!(
                        covered,
                        u32::from(AREA.w) * u32::from(AREA.h),
                        "{where_}: window {} does not tile its area",
                        w.id
                    );
                }
                assert_eq!(
                    seen.len(),
                    s.panes.len(),
                    "{where_}: a registered pane belongs to no window"
                );
            }
        }
    }

    #[test]
    fn memory_accounting_sums_the_panes() {
        let (mut s, a) = session();
        s.split(mint(), a, Axis::Cols, shell);
        assert_eq!(s.memory_bytes(), 2 * 80 * 24 * 16);
    }
}
