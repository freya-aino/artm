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
                if children.is_empty() {
                    return;
                }
                let total: u32 = children.iter().map(|c| u32::from(c.weight.max(MIN_WEIGHT))).sum();
                let extent = u32::from(match axis {
                    Axis::Cols => area.w,
                    Axis::Rows => area.h,
                });
                let mut acc = 0u32;
                let mut used = 0u32;
                for child in children {
                    acc += u32::from(child.weight.max(MIN_WEIGHT));
                    // Cumulative division: the final child's end is exactly
                    // `extent`, so the tiling closes.
                    let end = extent * acc / total;
                    let size = end - used;
                    // `used` and `size` are bounded by `extent`, itself a u16.
                    #[allow(clippy::cast_possible_truncation)]
                    let (off, len) = (used as u16, size as u16);
                    let sub = match axis {
                        Axis::Cols => Rect::new(area.x.saturating_add(off), area.y, len, area.h),
                        Axis::Rows => Rect::new(area.x, area.y.saturating_add(off), area.w, len),
                    };
                    child.tree.compute(sub, out);
                    used = end;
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
        /// Edges as `(near, far, perp_near, perp_far)` along the axis of travel.
        fn edges(r: Rect, dir: Dir) -> (u32, u32, u32, u32) {
            let (x, y, right, bottom) = (u32::from(r.x), u32::from(r.y), r.right(), r.bottom());
            match dir {
                Dir::Left | Dir::Right => (x, right, y, bottom),
                Dir::Up | Dir::Down => (y, bottom, x, right),
            }
        }

        let rects = self.rects(area);
        let from = rects.iter().find(|(p, _)| *p == pane).map(|(_, r)| *r)?;
        let (from_near, from_far, from_perp_near, from_perp_far) = edges(from, dir);

        let mut best: Option<(PaneId, u32, u32)> = None;
        for &(p, r) in &rects {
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

    /// The property test. Random split, close, resize and swap sequences must
    /// never break the tiling invariant.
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

            for step in 0..40 {
                let r = next();
                let target = live[(r as usize) % live.len()];
                match r % 10 {
                    0..=4 => {
                        let axis = if r % 2 == 0 { Axis::Cols } else { Axis::Rows };
                        let fresh = pane(counter);
                        counter += 1;
                        if tree.split(target, axis, fresh) {
                            live.push(fresh);
                        }
                    }
                    5..=6 => {
                        if live.len() > 1 && tree.close(target) {
                            live.retain(|p| *p != target);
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
                        tree.swap(target, other);
                    }
                    _ => tree.normalize(),
                }

                assert_eq!(
                    tree.len(),
                    live.len(),
                    "seed {seed} step {step}: tree has {} panes, expected {}",
                    tree.len(),
                    live.len()
                );
                // Several awkward geometries, including ones smaller than the
                // pane count.
                for a in [
                    Rect::new(0, 0, 120, 40),
                    Rect::new(3, 5, 81, 23),
                    Rect::new(0, 0, 7, 3),
                    Rect::new(0, 0, 1, 1),
                ] {
                    assert_tiles(&tree, a);
                }
            }
        }
    }
}
