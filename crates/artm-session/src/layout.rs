//! The layout tree.
//!
//! Pure integer geometry with no syscalls and no I/O, which is why it is fully
//! implemented from the first commit rather than stubbed: there is nothing to
//! stub, and a layout bug shows up as a corrupted screen rather than an error.
//!
//! The one invariant everything else rests on: for any area, the computed rects
//! **exactly tile** it — no overlaps, no gaps, no pane outside. That is enforced
//! by a property test over random split and close sequences, not by inspection.

use artm_core::{Dir, PaneId, Rect};
use serde::{Deserialize, Serialize};
use smallvec::SmallVec;

/// Which way a split's children are arranged.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Axis {
    /// Children sit side by side, dividing width. `artm`'s `v` / vsplit.
    Cols,
    /// Children stack, dividing height. `artm`'s `s` / split.
    Rows,
}

impl Axis {
    #[must_use]
    pub const fn of(dir: Dir) -> Self {
        if dir.is_horizontal() { Self::Cols } else { Self::Rows }
    }

    #[must_use]
    pub const fn other(self) -> Self {
        match self {
            Self::Cols => Self::Rows,
            Self::Rows => Self::Cols,
        }
    }
}

/// Relative weights are `u16` and always at least `MIN_WEIGHT`, so a pane can be
/// made small but never vanish — a zero-sized pane has no cursor position and
/// nothing to render into.
const MIN_WEIGHT: u16 = 1;

/// Total weight a fresh split hands out, giving resize useful granularity.
const UNIT_WEIGHT: u16 = 1000;

/// The smallest extent a resize may leave a pane, in cells.
///
/// One cell, and the floor is in cells rather than in weight because weight is
/// the wrong unit for this promise: [`MIN_WEIGHT`] already keeps a child's
/// weight non-zero and a pane with weight 1 out of 1000 still computes to zero
/// columns in anything narrower than a thousand. Zero is the size that breaks
/// things downstream — `Grid::resize` refuses an empty size and
/// [`Session::apply_size`](crate::Session::apply_size) skips a pane whose rect
/// is empty, so such a pane keeps the winsize it had and its shell wraps at a
/// column nobody can see.
///
/// Not a more comfortable floor, such as the handful of columns a prompt wants,
/// because this crate must still tile an area smaller than
/// `panes * floor` — a terminal can be 7 columns wide and a layout can have
/// four panes in it. A floor that large would hold only on big screens, and a
/// rule that quietly stops holding is worse than a small one that always does.
/// A resize cannot take a pane to zero; nothing promises it can keep one
/// readable.
const MIN_CELLS: u64 = 1;

/// Each child's rect, in order, by cumulative division.
///
/// The one place the split arithmetic lives: [`LayoutTree::compute`] lays out
/// with it and [`LayoutTree::resize_cells`] inverts it, and a resize computed
/// against arithmetic that differs from the layout's by one cell would move a
/// divider somewhere other than where the user watched it go.
///
/// Sizes come from *cumulative* weights rather than per-child rounding, which is
/// what guarantees the children end exactly on the parent's edge instead of
/// drifting by a cell per split. `u64` throughout: `extent * acc` exceeds `u32`
/// once a handful of children carry large weights, and a tiling that panics on
/// a wide terminal is not a tiling.
fn child_areas(axis: Axis, children: &[Child], area: Rect) -> SmallVec<[Rect; 8]> {
    let mut out = SmallVec::new();
    let total = total_weight(children);
    if total == 0 {
        return out;
    }
    let extent = u64::from(match axis {
        Axis::Cols => area.w,
        Axis::Rows => area.h,
    });
    let (mut acc, mut used) = (0u64, 0u64);
    for child in children {
        acc += u64::from(child.weight.max(MIN_WEIGHT));
        let end = extent * acc / total;
        // `used` and `end` are bounded by `extent`, itself a u16.
        #[allow(clippy::cast_possible_truncation)]
        let (off, len) = (used as u16, (end - used) as u16);
        out.push(match axis {
            Axis::Cols => Rect::new(area.x.saturating_add(off), area.y, len, area.h),
            Axis::Rows => Rect::new(area.x, area.y.saturating_add(off), area.w, len),
        });
        used = end;
    }
    out
}

/// A split's total weight, floored per child exactly as the layout floors it.
fn total_weight(children: &[Child]) -> u64 {
    children.iter().map(|c| u64::from(c.weight.max(MIN_WEIGHT))).sum()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Child {
    pub tree: LayoutTree,
    pub weight: u16,
}

/// A tiling of panes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LayoutTree {
    Leaf(PaneId),
    Split { axis: Axis, children: Vec<Child> },
}

impl LayoutTree {
    #[must_use]
    pub const fn leaf(pane: PaneId) -> Self {
        Self::Leaf(pane)
    }

    /// Every pane, in layout order.
    pub fn panes(&self) -> Vec<PaneId> {
        let mut out = Vec::new();
        self.collect_panes(&mut out);
        out
    }

    fn collect_panes(&self, out: &mut Vec<PaneId>) {
        match self {
            Self::Leaf(p) => out.push(*p),
            Self::Split { children, .. } => {
                for c in children {
                    c.tree.collect_panes(out);
                }
            }
        }
    }

    #[must_use]
    pub fn len(&self) -> usize {
        match self {
            Self::Leaf(_) => 1,
            Self::Split { children, .. } => children.iter().map(|c| c.tree.len()).sum(),
        }
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        false
    }

    #[must_use]
    pub fn contains(&self, pane: PaneId) -> bool {
        match self {
            Self::Leaf(p) => *p == pane,
            Self::Split { children, .. } => children.iter().any(|c| c.tree.contains(pane)),
        }
    }

    /// Assign a rect to every pane.
    ///
    /// Sizes are computed from *cumulative* weights rather than per-child
    /// rounding, which is what guarantees the children end exactly on the parent's
    /// edge instead of drifting by a pixel per split.
    pub fn compute(&self, area: Rect, out: &mut Vec<(PaneId, Rect)>) {
        match self {
            Self::Leaf(p) => out.push((*p, area)),
            Self::Split { axis, children } => {
                for (child, sub) in children.iter().zip(child_areas(*axis, children, area)) {
                    child.tree.compute(sub, out);
                }
            }
        }
    }

    /// Convenience wrapper around [`Self::compute`].
    #[must_use]
    pub fn rects(&self, area: Rect) -> Vec<(PaneId, Rect)> {
        let mut v = Vec::new();
        self.compute(area, &mut v);
        v
    }

    #[must_use]
    pub fn rect_of(&self, area: Rect, pane: PaneId) -> Option<Rect> {
        self.rects(area).into_iter().find(|(p, _)| *p == pane).map(|(_, r)| r)
    }

    /// Split `target`, inserting `new` after it.
    ///
    /// When the enclosing split already runs along the requested axis, `new`
    /// becomes a sibling rather than nesting another split. That keeps a row of
    /// four panes a four-child split instead of three levels of binary nesting,
    /// which matters for how resize and `=` behave.
    pub fn split(&mut self, target: PaneId, axis: Axis, new: PaneId) -> bool {
        if let Self::Split { axis: my_axis, children } = self {
            if *my_axis == axis
                && let Some(i) = children.iter().position(|c| c.tree == Self::Leaf(target))
            {
                // Halve the target's weight and give the other half to `new`,
                // so the rest of the row keeps its proportions.
                let w = children[i].weight.max(2);
                let half = w / 2;
                children[i].weight = w - half;
                children
                    .insert(i + 1, Child { tree: Self::Leaf(new), weight: half.max(MIN_WEIGHT) });
                return true;
            }
            return children.iter_mut().any(|c| c.tree.split(target, axis, new));
        }
        if *self == Self::Leaf(target) {
            *self = Self::Split {
                axis,
                children: vec![
                    Child { tree: Self::Leaf(target), weight: UNIT_WEIGHT / 2 },
                    Child { tree: Self::Leaf(new), weight: UNIT_WEIGHT / 2 },
                ],
            };
            return true;
        }
        false
    }

    /// Remove a pane, collapsing any split left with a single child.
    ///
    /// Returns `false` if the pane is not present, or if it is the only pane — a
    /// session always has at least one.
    pub fn close(&mut self, pane: PaneId) -> bool {
        if !self.contains(pane) || self.len() == 1 {
            return false;
        }
        self.close_inner(pane);
        self.collapse();
        true
    }

    fn close_inner(&mut self, pane: PaneId) {
        if let Self::Split { children, .. } = self {
            if let Some(i) = children.iter().position(|c| c.tree == Self::Leaf(pane)) {
                let removed = children.remove(i);
                // Give the removed pane's space to a neighbour instead of letting
                // the total weight shrink, which would change everyone's share.
                let recipient = i.min(children.len().saturating_sub(1));
                if let Some(c) = children.get_mut(recipient) {
                    c.weight = c.weight.saturating_add(removed.weight);
                }
                return;
            }
            for c in children.iter_mut() {
                if c.tree.contains(pane) {
                    c.tree.close_inner(pane);
                }
            }
        }
    }

    /// Replace single-child splits with their child, recursively.
    fn collapse(&mut self) {
        if let Self::Split { children, .. } = self {
            for c in children.iter_mut() {
                c.tree.collapse();
            }
            if children.len() == 1 {
                let only = children.remove(0);
                *self = only.tree;
            }
        }
    }

    /// Flatten nested splits that share their parent's axis.
    ///
    /// Not required for correctness, but it keeps trees shallow after a long
    /// sequence of splits and closes, which makes resize behave predictably.
    pub fn normalize(&mut self) {
        if let Self::Split { axis, children } = self {
            let my_axis = *axis;
            for c in children.iter_mut() {
                c.tree.normalize();
            }
            let mut flat: Vec<Child> = Vec::with_capacity(children.len());
            for child in children.drain(..) {
                match child.tree {
                    Self::Split { axis: inner_axis, children: inner } if inner_axis == my_axis => {
                        let inner_total: u32 =
                            inner.iter().map(|c| u32::from(c.weight.max(MIN_WEIGHT))).sum();
                        for ic in inner {
                            // Rescale so the subtree keeps its overall share.
                            let scaled = u32::from(child.weight)
                                * u32::from(ic.weight.max(MIN_WEIGHT))
                                / inner_total.max(1);
                            flat.push(Child {
                                tree: ic.tree,
                                weight: u16::try_from(scaled.max(u32::from(MIN_WEIGHT)))
                                    .unwrap_or(u16::MAX),
                            });
                        }
                    }
                    other => flat.push(Child { tree: other, weight: child.weight }),
                }
            }
            *children = flat;
        }
        self.collapse();
    }

    /// The pane adjacent to `pane` in `dir`, decided geometrically.
    ///
    /// Geometric rather than tree-structural because that is what matches
    /// intuition: pressing `l` should move to whatever is visually to the right,
    /// regardless of how the tree happens to be nested.
    #[must_use]
    pub fn neighbor(&self, area: Rect, pane: PaneId, dir: Dir) -> Option<PaneId> {
        neighbor_in(&self.rects(area), pane, dir)
    }
}

/// The pane adjacent to `pane` in `dir`, decided from rects alone.
///
/// Split out of [`LayoutTree::neighbor`] because the **client** needs the same
/// answer and has no tree: `artm`'s attach loop knows a session's panes only as
/// the rects its last `Attached` carried, and it has to resolve a neighbour to
/// turn `H`/`J`/`K`/`L` into a `LayoutOp::Swap` — artm-proto's, named rather
/// than linked, because this crate does not depend on it — which
/// names two panes and no direction. Two implementations of "what is to the
/// right of this" would be two chances to disagree with the screen.
#[must_use]
pub fn neighbor_in(rects: &[(PaneId, Rect)], pane: PaneId, dir: Dir) -> Option<PaneId> {
    {
        /// Edges as `(near, far, perp_near, perp_far)` along the axis of travel.
        fn edges(r: Rect, dir: Dir) -> (u32, u32, u32, u32) {
            let (x, y, right, bottom) = (u32::from(r.x), u32::from(r.y), r.right(), r.bottom());
            match dir {
                Dir::Left | Dir::Right => (x, right, y, bottom),
                Dir::Up | Dir::Down => (y, bottom, x, right),
            }
        }

        let from = rects.iter().find(|(p, _)| *p == pane).map(|(_, r)| *r)?;
        let (from_near, from_far, from_perp_near, from_perp_far) = edges(from, dir);

        let mut best: Option<(PaneId, u32, u32)> = None;
        for &(p, r) in rects {
            if p == pane || r.is_empty() {
                continue;
            }
            let (near, far, perp_near, perp_far) = edges(r, dir);

            // The candidate must overlap us perpendicular to the travel axis,
            // otherwise it is diagonally placed and not a neighbour at all.
            if perp_near >= from_perp_far || from_perp_near >= perp_far {
                continue;
            }

            // Distance across the boundary, in the direction of travel.
            let distance = match dir {
                Dir::Left | Dir::Up => from_near.checked_sub(far),
                Dir::Right | Dir::Down => near.checked_sub(from_far),
            };
            let Some(distance) = distance else { continue };

            // Tie-break on perpendicular alignment, so moving right out of a tall
            // pane lands on the candidate that lines up best.
            let skew = perp_near.abs_diff(from_perp_near);
            if best.is_none_or(|(_, d, sk)| (distance, skew) < (d, sk)) {
                best = Some((p, distance, skew));
            }
        }
        best.map(|(p, _, _)| p)
    }
}

impl LayoutTree {
    /// Move `delta` units of weight across the boundary on `dir`'s axis.
    ///
    /// Operates on the nearest enclosing split whose axis matches, which is what
    /// makes `<C-w>>` behave the same whether the pane is nested or not.
    pub fn resize(&mut self, pane: PaneId, dir: Dir, delta: i16) -> bool {
        let axis = Axis::of(dir);
        let grow = matches!(dir, Dir::Right | Dir::Down) == (delta > 0);
        let amount = delta.unsigned_abs();
        if amount == 0 {
            return false;
        }
        self.resize_inner(pane, axis, grow, amount)
    }

    fn resize_inner(&mut self, pane: PaneId, axis: Axis, grow: bool, amount: u16) -> bool {
        if let Self::Split { axis: my_axis, children } = self {
            // Try deeper first, so the innermost matching split wins.
            for c in children.iter_mut() {
                if c.tree.contains(pane) && c.tree.resize_inner(pane, axis, grow, amount) {
                    return true;
                }
            }
            if *my_axis == axis && children.len() >= 2 {
                let Some(i) = children.iter().position(|c| c.tree.contains(pane)) else {
                    return false;
                };
                // Trade with the next sibling, or the previous one at the end.
                let j = if i + 1 < children.len() { i + 1 } else { i - 1 };
                let (from, to) = if grow { (j, i) } else { (i, j) };
                let available = children[from].weight.saturating_sub(MIN_WEIGHT);
                let moved = amount.min(available);
                if moved == 0 {
                    return false;
                }
                children[from].weight -= moved;
                children[to].weight = children[to].weight.saturating_add(moved);
                return true;
            }
        }
        false
    }

    /// Move the divider beside `pane` by `delta` **cells** in `dir`.
    ///
    /// The unit is the difference between this and [`Self::resize`]. Weight is
    /// the tree's own currency and means nothing to a user or to a keymap: a
    /// count of one is one column, and only the area the tree is laid out in can
    /// say how much weight a column is worth. So this takes the area, finds the
    /// divider by the same cumulative arithmetic [`Self::compute`] lays out
    /// with, moves it, and converts back — which is what makes `delta` cells
    /// actually `delta` cells wherever the split is nested.
    ///
    /// The sign convention is [`Self::resize`]'s: a positive delta towards
    /// `dir`'s edge grows `pane`, a negative one shrinks it. The innermost
    /// enclosing split whose axis matches wins, so a nested pane moves its own
    /// divider rather than the outer one.
    ///
    /// Bounds: neither side of the divider may be left narrower than one cell
    /// (`MIN_CELLS`, whose own comment argues the floor) — the pane itself when it is a leaf, and the whole subtree
    /// on the other side, which is the only promise the one divider being moved
    /// can make. (A subtree given one cell and holding four panes still has
    /// three panes computing to zero; that is an area smaller than its pane
    /// count, which no resize can fix and this one did not cause.) A request
    /// past the floor is clamped to it
    /// rather than refused — a user holding a key down means "as far as it
    /// goes" — but a request that cannot move the divider at all returns
    /// `false`: a zero delta, an area with no room for the floor on both sides,
    /// a pane that is the only one in the tree, and an axis this split does not
    /// divide.
    pub fn resize_cells(&mut self, area: Rect, pane: PaneId, dir: Dir, delta: i16) -> bool {
        if delta == 0 {
            return false;
        }
        let axis = Axis::of(dir);
        let grow = matches!(dir, Dir::Right | Dir::Down) == (delta > 0);
        self.resize_cells_inner(area, pane, axis, grow, u64::from(delta.unsigned_abs()))
    }

    fn resize_cells_inner(
        &mut self,
        area: Rect,
        pane: PaneId,
        axis: Axis,
        grow: bool,
        cells: u64,
    ) -> bool {
        let Self::Split { axis: my_axis, children } = self else { return false };
        let my_axis = *my_axis;
        // Deeper first, so the innermost matching split serves the move.
        let subs = child_areas(my_axis, children, area);
        for (c, sub) in children.iter_mut().zip(subs) {
            if c.tree.contains(pane) && c.tree.resize_cells_inner(sub, pane, axis, grow, cells) {
                return true;
            }
        }
        if my_axis != axis || children.len() < 2 {
            return false;
        }
        let Some(i) = children.iter().position(|c| c.tree.contains(pane)) else {
            return false;
        };
        // Trade with the next sibling, or the previous one at the end.
        let j = if i + 1 < children.len() { i + 1 } else { i - 1 };
        // One divider moves: the one between children `b` and `b + 1`. Every
        // other cumulative sum is untouched, which is why a resize cannot
        // disturb a pane it was not aimed at.
        let b = i.min(j);
        let extent = u64::from(match axis {
            Axis::Cols => area.w,
            Axis::Rows => area.h,
        });
        let total = total_weight(children);
        if extent == 0 || total == 0 {
            return false;
        }
        let weight_upto = |n: usize| -> u64 { total_weight(&children[..n]) };
        let (before, at, after) = (weight_upto(b), weight_upto(b + 1), weight_upto(b + 2));
        // The two panes' outer edges, which the move may not cross, and the
        // divider's own position — all in cells from the node's origin.
        let (start, divider, end) =
            (extent * before / total, extent * at / total, extent * after / total);
        if end < start + 2 * MIN_CELLS {
            // Not enough cells for both panes to keep the floor; this is the
            // area being too small rather than the request being wrong.
            return false;
        }
        let (lo, hi) = (start + MIN_CELLS, end - MIN_CELLS);
        let want = if (i == b) == grow { divider + cells } else { divider.saturating_sub(cells) };
        let target = want.clamp(lo, hi);
        // Back to weight: the cumulative weights whose floor lands on each end
        // of the permitted range, so the floor is enforced in the unit the
        // layout is actually computed in and not only in the one asked for.
        let acc_lo = (lo * total).div_ceil(extent).max(before + u64::from(MIN_WEIGHT));
        let acc_hi = (((hi + 1) * total - 1) / extent).min(after - u64::from(MIN_WEIGHT));
        if acc_lo > acc_hi {
            return false;
        }
        let new_at = (target * total).div_ceil(extent).clamp(acc_lo, acc_hi);
        if new_at == at {
            return false;
        }
        children[b].weight = u16::try_from(new_at - before).unwrap_or(u16::MAX);
        children[b + 1].weight = u16::try_from(after - new_at).unwrap_or(u16::MAX);
        true
    }

    /// Give every child of every split an equal share.
    pub fn equalize(&mut self) {
        if let Self::Split { children, .. } = self {
            let n = u16::try_from(children.len()).unwrap_or(1).max(1);
            let each = (UNIT_WEIGHT / n).max(MIN_WEIGHT);
            for c in children.iter_mut() {
                c.weight = each;
                c.tree.equalize();
            }
        }
    }

    /// Exchange two panes' positions, keeping both weights where they are.
    pub fn swap(&mut self, a: PaneId, b: PaneId) -> bool {
        if a == b || !self.contains(a) || !self.contains(b) {
            return false;
        }
        self.replace_leaf(a, b);
        true
    }

    /// Put `new` where `old` is, keeping the slot's weight. `new` must not
    /// already be in the tree: a pane in two places is not a layout.
    pub fn replace(&mut self, old: PaneId, new: PaneId) -> bool {
        if old == new || !self.contains(old) || self.contains(new) {
            return false;
        }
        self.replace_leaf(old, new);
        true
    }

    /// Swap the identities of two leaves.
    fn replace_leaf(&mut self, a: PaneId, b: PaneId) {
        match self {
            Self::Leaf(p) if *p == a => *p = b,
            Self::Leaf(p) if *p == b => *p = a,
            Self::Leaf(_) => {}
            Self::Split { children, .. } => {
                for c in children.iter_mut() {
                    c.tree.replace_leaf(a, b);
                }
            }
        }
    }

    /// Panes in order, as a `SmallVec` to avoid an allocation for small layouts.
    #[must_use]
    pub fn pane_order(&self) -> SmallVec<[PaneId; 8]> {
        let mut v = SmallVec::new();
        for p in self.panes() {
            v.push(p);
        }
        v
    }

    /// The pane after `pane` in layout order, wrapping.
    #[must_use]
    pub fn next_pane(&self, pane: PaneId) -> Option<PaneId> {
        let panes = self.panes();
        let i = panes.iter().position(|p| *p == pane)?;
        panes.get((i + 1) % panes.len()).copied()
    }

    /// The pane before `pane` in layout order, wrapping.
    #[must_use]
    pub fn prev_pane(&self, pane: PaneId) -> Option<PaneId> {
        let panes = self.panes();
        let i = panes.iter().position(|p| *p == pane)?;
        panes.get((i + panes.len() - 1) % panes.len()).copied()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use artm_core::Key;

    fn pane(n: u32) -> PaneId {
        PaneId::from_parts(n, 1)
    }

    fn area() -> Rect {
        Rect::new(0, 0, 120, 40)
    }

    /// The invariant everything else depends on.
    fn assert_tiles(tree: &LayoutTree, area: Rect) {
        let rects = tree.rects(area);
        assert_eq!(rects.len(), tree.len(), "every pane must get exactly one rect");

        // No overlaps.
        for (i, &(pa, ra)) in rects.iter().enumerate() {
            for &(pb, rb) in &rects[i + 1..] {
                assert!(
                    !ra.intersects(rb),
                    "panes {pa} {ra:?} and {pb} {rb:?} overlap in {area:?}"
                );
            }
        }

        // Inside the area.
        for &(p, r) in &rects {
            assert!(
                r.x >= area.x
                    && r.y >= area.y
                    && r.right() <= area.right()
                    && r.bottom() <= area.bottom(),
                "pane {p} rect {r:?} escapes {area:?}"
            );
        }

        // No gaps: the areas must sum exactly.
        let covered: u32 = rects.iter().map(|(_, r)| u32::from(r.w) * u32::from(r.h)).sum();
        let total = u32::from(area.w) * u32::from(area.h);
        assert_eq!(covered, total, "rects must tile {area:?} exactly, got {rects:?}");
    }

    #[test]
    fn a_single_leaf_fills_the_area() {
        let t = LayoutTree::leaf(pane(1));
        assert_eq!(t.rects(area()), vec![(pane(1), area())]);
        assert_tiles(&t, area());
    }

    #[test]
    fn a_two_way_split_divides_the_area_exactly() {
        let mut t = LayoutTree::leaf(pane(1));
        assert!(t.split(pane(1), Axis::Cols, pane(2)));
        let rects = t.rects(area());
        assert_eq!(rects.len(), 2);
        assert_eq!(rects[0].1.w + rects[1].1.w, 120);
        assert_tiles(&t, area());
    }

    /// Odd sizes are where naive per-child rounding leaves a gap.
    #[test]
    fn odd_sizes_still_tile_exactly() {
        for w in [1u16, 2, 3, 7, 13, 99, 101] {
            for n in 1..6u32 {
                let mut t = LayoutTree::leaf(pane(0));
                for i in 1..n {
                    t.split(pane(i - 1), Axis::Cols, pane(i));
                }
                assert_tiles(&t, Rect::new(0, 0, w, 10));
            }
        }
    }

    #[test]
    fn same_axis_splits_become_siblings_not_nested() {
        let mut t = LayoutTree::leaf(pane(1));
        t.split(pane(1), Axis::Cols, pane(2));
        t.split(pane(2), Axis::Cols, pane(3));
        match &t {
            LayoutTree::Split { axis: Axis::Cols, children } => {
                assert_eq!(children.len(), 3, "a row of three should be one 3-child split");
                assert!(children.iter().all(|c| matches!(c.tree, LayoutTree::Leaf(_))));
            }
            other => panic!("expected a flat 3-way split, got {other:?}"),
        }
        assert_tiles(&t, area());
    }

    #[test]
    fn a_cross_axis_split_nests() {
        let mut t = LayoutTree::leaf(pane(1));
        t.split(pane(1), Axis::Cols, pane(2));
        t.split(pane(2), Axis::Rows, pane(3));
        assert_eq!(t.len(), 3);
        let rects = t.rects(area());
        let r2 = rects.iter().find(|(p, _)| *p == pane(2)).unwrap().1;
        let r3 = rects.iter().find(|(p, _)| *p == pane(3)).unwrap().1;
        assert_eq!(r2.x, r3.x, "a row split keeps the column position");
        assert_ne!(r2.y, r3.y);
        assert_tiles(&t, area());
    }

    #[test]
    fn closing_collapses_single_child_splits() {
        let mut t = LayoutTree::leaf(pane(1));
        t.split(pane(1), Axis::Cols, pane(2));
        assert!(t.close(pane(2)));
        assert_eq!(t, LayoutTree::Leaf(pane(1)), "a lone survivor should not stay wrapped");
    }

    #[test]
    fn closing_the_last_pane_is_refused() {
        let mut t = LayoutTree::leaf(pane(1));
        assert!(!t.close(pane(1)), "a session always has at least one pane");
        assert!(!t.close(pane(99)), "closing an absent pane is not an error");
    }

    #[test]
    fn closing_reassigns_the_space_rather_than_shrinking_the_total() {
        let mut t = LayoutTree::leaf(pane(1));
        t.split(pane(1), Axis::Cols, pane(2));
        t.split(pane(2), Axis::Cols, pane(3));
        t.close(pane(2));
        assert_tiles(&t, area());
        assert_eq!(t.len(), 2);
    }

    #[test]
    fn neighbors_follow_geometry_in_each_direction() {
        // Two columns; the right column split into two rows.
        let mut t = LayoutTree::leaf(pane(1));
        t.split(pane(1), Axis::Cols, pane(2));
        t.split(pane(2), Axis::Rows, pane(3));
        let a = area();

        assert_eq!(t.neighbor(a, pane(1), Dir::Right), Some(pane(2)), "right of left column");
        assert_eq!(t.neighbor(a, pane(2), Dir::Left), Some(pane(1)));
        assert_eq!(t.neighbor(a, pane(3), Dir::Left), Some(pane(1)));
        assert_eq!(t.neighbor(a, pane(2), Dir::Down), Some(pane(3)));
        assert_eq!(t.neighbor(a, pane(3), Dir::Up), Some(pane(2)));
        assert_eq!(t.neighbor(a, pane(1), Dir::Left), None, "nothing to the left of the edge");
        assert_eq!(t.neighbor(a, pane(1), Dir::Up), None);
    }

    #[test]
    fn neighbor_of_an_absent_pane_is_none() {
        let t = LayoutTree::leaf(pane(1));
        assert_eq!(t.neighbor(area(), pane(9), Dir::Right), None);
    }

    #[test]
    fn resize_moves_weight_and_keeps_the_tiling() {
        let mut t = LayoutTree::leaf(pane(1));
        t.split(pane(1), Axis::Cols, pane(2));
        let before = t.rect_of(area(), pane(1)).unwrap().w;
        assert!(t.resize(pane(1), Dir::Right, 100));
        let after = t.rect_of(area(), pane(1)).unwrap().w;
        assert!(after > before, "growing right should widen the pane: {before} -> {after}");
        assert_tiles(&t, area());

        assert!(t.resize(pane(1), Dir::Right, -100));
        assert_tiles(&t, area());
    }

    #[test]
    fn resize_cannot_starve_a_pane_to_nothing() {
        let mut t = LayoutTree::leaf(pane(1));
        t.split(pane(1), Axis::Cols, pane(2));
        for _ in 0..50 {
            t.resize(pane(1), Dir::Right, i16::MAX);
        }
        let r2 = t.rect_of(Rect::new(0, 0, 1000, 10), pane(2)).unwrap();
        assert!(r2.w >= 1, "a pane must keep at least one column, got {r2:?}");
        assert_tiles(&t, Rect::new(0, 0, 1000, 10));
    }

    #[test]
    fn resize_along_the_wrong_axis_does_nothing() {
        let mut t = LayoutTree::leaf(pane(1));
        t.split(pane(1), Axis::Cols, pane(2));
        assert!(!t.resize(pane(1), Dir::Down, 10), "a column split cannot resize vertically");
        assert!(!t.resize(pane(1), Dir::Right, 0), "a zero delta is a no-op");
    }

    #[test]
    fn equalize_gives_equal_shares() {
        let mut t = LayoutTree::leaf(pane(1));
        t.split(pane(1), Axis::Cols, pane(2));
        t.split(pane(2), Axis::Cols, pane(3));
        t.resize(pane(1), Dir::Right, 300);
        t.equalize();
        let rects = t.rects(Rect::new(0, 0, 90, 10));
        let widths: Vec<u16> = rects.iter().map(|(_, r)| r.w).collect();
        assert_eq!(widths, vec![30, 30, 30]);
    }

    /// The unit is the point of `resize_cells`: a count of one from a keymap
    /// must be one column, whatever the weights happen to be.
    #[test]
    fn resizing_in_cells_moves_the_divider_by_that_many_cells() {
        let a = Rect::new(0, 0, 100, 40);
        for delta in [1i16, 2, 7, 13] {
            let mut t = LayoutTree::leaf(pane(1));
            t.split(pane(1), Axis::Cols, pane(2));
            let before = t.rect_of(a, pane(1)).unwrap().w;
            assert!(t.resize_cells(a, pane(1), Dir::Right, delta));
            assert_eq!(
                t.rect_of(a, pane(1)).unwrap().w,
                before + u16::try_from(delta).unwrap(),
                "growing right by {delta} must widen the pane by {delta}"
            );
            assert!(t.resize_cells(a, pane(1), Dir::Right, -delta), "and back again");
            assert_eq!(t.rect_of(a, pane(1)).unwrap().w, before);
            assert_tiles(&t, a);
        }
    }

    /// The sign convention, which is the part a client gets wrong. It is
    /// [`LayoutTree::resize`]'s, unchanged: `dir` picks the axis, and whether
    /// the *named pane* grows is `(dir is Right or Down) == (delta > 0)`. So
    /// `Left, +1` narrows the pane and `Left, -1` widens it, whichever side of
    /// its divider the pane happens to be on.
    #[test]
    fn resizing_in_cells_keeps_the_sign_convention_resize_already_had() {
        let a = Rect::new(0, 0, 100, 40);
        let mut t = LayoutTree::leaf(pane(1));
        t.split(pane(1), Axis::Cols, pane(2));
        let w = |t: &LayoutTree| t.rect_of(a, pane(1)).unwrap().w;
        let start = w(&t);
        for (dir, delta, want) in
            [(Dir::Right, 5i16, 5i16), (Dir::Right, -5, -5), (Dir::Left, 5, -5), (Dir::Left, -5, 5)]
        {
            let mut t = t.clone();
            assert!(t.resize_cells(a, pane(1), dir, delta));
            assert_eq!(
                i32::from(w(&t)) - i32::from(start),
                i32::from(want),
                "{dir:?} by {delta} should change the pane's width by {want}"
            );
            assert_tiles(&t, a);
        }
        // The same convention for the last child of a split, where the only
        // divider is the one before it: the pane still grows or shrinks by the
        // flag, not by which way the divider moves.
        assert!(t.resize_cells(a, pane(2), Dir::Right, 5));
        assert_eq!(w(&t), start - 5, "pane 2 grew, so the divider went left");
        assert!(t.resize_cells(a, pane(2), Dir::Right, -5));
        assert_eq!(w(&t), start);
    }

    /// The floor. A pane that computes to zero cells gets no winsize and no
    /// cursor position, so a resize clamps at one cell instead of arriving
    /// there.
    #[test]
    fn resizing_in_cells_clamps_at_the_floor_rather_than_emptying_a_pane() {
        for a in [Rect::new(0, 0, 100, 40), Rect::new(0, 0, 7, 3)] {
            let mut t = LayoutTree::leaf(pane(1));
            t.split(pane(1), Axis::Cols, pane(2));
            t.split(pane(2), Axis::Cols, pane(3));
            for _ in 0..40 {
                t.resize_cells(a, pane(1), Dir::Right, i16::MAX);
                assert_tiles(&t, a);
                for p in [pane(1), pane(2), pane(3)] {
                    assert!(
                        t.rect_of(a, p).unwrap().w >= 1,
                        "pane {p} vanished in {a:?}: {:?}",
                        t.rects(a)
                    );
                }
            }
            assert!(
                !t.resize_cells(a, pane(1), Dir::Right, 1),
                "at the floor the request stops applying rather than looking applied"
            );
        }
    }

    /// An area with no room for a floor on both sides is the area being too
    /// small, not the request being wrong — and it must not be served by
    /// breaking the tiling.
    #[test]
    fn resizing_in_cells_in_an_area_too_small_for_two_panes_is_refused() {
        let a = Rect::new(0, 0, 1, 1);
        let mut t = LayoutTree::leaf(pane(1));
        t.split(pane(1), Axis::Cols, pane(2));
        assert!(!t.resize_cells(a, pane(1), Dir::Right, 1));
        assert_tiles(&t, a);
    }

    #[test]
    fn resizing_in_cells_refuses_what_it_cannot_move() {
        let a = area();
        let mut lone = LayoutTree::leaf(pane(1));
        assert!(!lone.resize_cells(a, pane(1), Dir::Right, 5), "the only pane has no divider");
        let mut t = LayoutTree::leaf(pane(1));
        t.split(pane(1), Axis::Cols, pane(2));
        assert!(!t.resize_cells(a, pane(1), Dir::Down, 5), "a column split divides no rows");
        assert!(!t.resize_cells(a, pane(1), Dir::Right, 0), "a zero delta is a no-op");
        assert!(!t.resize_cells(a, pane(99), Dir::Right, 5), "an absent pane names no divider");
    }

    /// The innermost matching split wins, so a nested pane moves the divider it
    /// is actually beside rather than the outer column boundary.
    #[test]
    fn resizing_in_cells_moves_the_innermost_divider() {
        let a = Rect::new(0, 0, 100, 40);
        let mut t = LayoutTree::leaf(pane(1));
        t.split(pane(1), Axis::Cols, pane(2));
        t.split(pane(2), Axis::Rows, pane(3));
        let left = t.rect_of(a, pane(1)).unwrap();
        assert!(t.resize_cells(a, pane(2), Dir::Down, 4));
        assert_eq!(t.rect_of(a, pane(1)).unwrap(), left, "the column boundary must not have moved");
        assert_eq!(t.rect_of(a, pane(2)).unwrap().h, 20 + 4);
        assert_tiles(&t, a);
    }

    #[test]
    fn swap_exchanges_positions() {
        let mut t = LayoutTree::leaf(pane(1));
        t.split(pane(1), Axis::Cols, pane(2));
        let left_before = t.rects(area())[0].0;
        assert!(t.swap(pane(1), pane(2)));
        assert_ne!(t.rects(area())[0].0, left_before);
        assert!(!t.swap(pane(1), pane(1)), "swapping a pane with itself is a no-op");
        assert!(!t.swap(pane(1), pane(99)));
    }

    #[test]
    fn replace_gives_a_new_pane_the_old_ones_slot() {
        let mut t = LayoutTree::leaf(pane(1));
        t.split(pane(1), Axis::Cols, pane(2));
        let before = t.rect_of(area(), pane(1)).unwrap();
        assert!(t.replace(pane(1), pane(3)));
        assert!(!t.contains(pane(1)), "the old pane has left the layout");
        assert_eq!(t.rect_of(area(), pane(3)).unwrap(), before);
        assert!(!t.replace(pane(3), pane(2)), "a pane already in the tree cannot be put twice");
        assert!(!t.replace(pane(99), pane(4)), "nothing to replace");
        assert_tiles(&t, area());
    }

    #[test]
    fn pane_cycling_wraps_in_both_directions() {
        let mut t = LayoutTree::leaf(pane(1));
        t.split(pane(1), Axis::Cols, pane(2));
        t.split(pane(2), Axis::Cols, pane(3));
        assert_eq!(t.next_pane(pane(1)), Some(pane(2)));
        assert_eq!(t.next_pane(pane(3)), Some(pane(1)), "next wraps");
        assert_eq!(t.prev_pane(pane(1)), Some(pane(3)), "prev wraps");
        assert_eq!(t.next_pane(pane(99)), None);
    }

    #[test]
    fn normalize_flattens_nesting_without_breaking_the_tiling() {
        let mut t = LayoutTree::leaf(pane(0));
        for i in 1..6u32 {
            t.split(pane(i - 1), Axis::Cols, pane(i));
        }
        let before = t.panes();
        t.normalize();
        assert_eq!(t.panes(), before, "normalize must not reorder panes");
        assert_tiles(&t, area());
    }

    /// The property test. Random split, close, resize, cell-resize, swap and
    /// equalize sequences must never break the tiling invariant, lose a pane,
    /// duplicate one, or leave the focused pane naming something absent.
    ///
    /// This is the crate where an arithmetic invariant belongs under a property
    /// test rather than three examples: every one of these operations is
    /// integer division with a remainder to place, and the cases that go wrong
    /// are the ones nobody would write down — an area narrower than the pane
    /// count, a split whose weights have drifted over forty operations, a
    /// divider already at its floor.
    #[test]
    fn random_operation_sequences_always_tile_exactly() {
        // A small deterministic PRNG, so any failure is reproducible from the seed
        // printed in the panic message.
        for seed in 0..60u32 {
            let mut state = seed.wrapping_mul(2_654_435_761).wrapping_add(1);
            let mut next = move || {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                state
            };

            let mut tree = LayoutTree::leaf(pane(0));
            let mut live = vec![pane(0)];
            let mut counter = 1u32;
            // Focus is the client's and not the tree's, but every operation
            // here can move or remove the pane it names, so the tree is where
            // the invariant is cheapest to check.
            let mut focus = pane(0);
            // Several awkward geometries, including ones smaller than the pane
            // count. The first is the one a cell resize is computed against.
            let areas = [
                Rect::new(0, 0, 120, 40),
                Rect::new(3, 5, 81, 23),
                Rect::new(0, 0, 7, 3),
                Rect::new(0, 0, 1, 1),
            ];

            for step in 0..40 {
                let r = next();
                let target = live[(r as usize) % live.len()];
                match r % 12 {
                    0..=4 => {
                        let axis = if r % 2 == 0 { Axis::Cols } else { Axis::Rows };
                        let fresh = pane(counter);
                        counter += 1;
                        if tree.split(target, axis, fresh) {
                            live.push(fresh);
                            focus = fresh;
                        }
                    }
                    5..=6 => {
                        if live.len() > 1 && tree.close(target) {
                            live.retain(|p| *p != target);
                            if focus == target {
                                focus = live[0];
                            }
                        }
                    }
                    7 => {
                        let dir = match r % 4 {
                            0 => Dir::Left,
                            1 => Dir::Right,
                            2 => Dir::Up,
                            _ => Dir::Down,
                        };
                        #[allow(clippy::cast_possible_truncation)]
                        let delta = (r % 400) as i16 - 200;
                        tree.resize(target, dir, delta);
                    }
                    8 => {
                        let other = live[(next() as usize) % live.len()];
                        // A swap keeps every rect and only moves the panes
                        // between them, so the rects as a set are untouched.
                        let before: Vec<Rect> =
                            tree.rects(areas[0]).into_iter().map(|(_, r)| r).collect();
                        if tree.swap(target, other) {
                            let after: Vec<Rect> =
                                tree.rects(areas[0]).into_iter().map(|(_, r)| r).collect();
                            assert_eq!(
                                before, after,
                                "seed {seed} step {step}: a swap moved a rect"
                            );
                        }
                    }
                    9 => {
                        let dir = match r % 4 {
                            0 => Dir::Left,
                            1 => Dir::Right,
                            2 => Dir::Up,
                            _ => Dir::Down,
                        };
                        #[allow(clippy::cast_possible_truncation)]
                        let delta = (r % 80) as i16 - 40;
                        tree.resize_cells(areas[0], target, dir, delta);
                    }
                    10 => tree.equalize(),
                    _ => tree.normalize(),
                }

                assert_eq!(
                    tree.len(),
                    live.len(),
                    "seed {seed} step {step}: tree has {} panes, expected {}",
                    tree.len(),
                    live.len()
                );
                let mut found = tree.panes();
                found.sort_unstable();
                let mut want = live.clone();
                want.sort_unstable();
                assert_eq!(
                    found, want,
                    "seed {seed} step {step}: the panes in the tree are not the live ones"
                );
                assert!(
                    tree.contains(focus),
                    "seed {seed} step {step}: focus {focus} names a pane that is not there"
                );
                for a in areas {
                    assert_tiles(&tree, a);
                }
            }
        }
    }
}
