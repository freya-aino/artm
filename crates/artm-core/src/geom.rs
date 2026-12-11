//! Terminal geometry. Columns and rows are `u16` because no terminal is bigger
//! than that and the saving matters in `Cell`-adjacent structures.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct Size {
    pub cols: u16,
    pub rows: u16,
}

impl Size {
    #[must_use]
    pub const fn new(cols: u16, rows: u16) -> Self {
        Self { cols, rows }
    }

    /// Cell count, widened so a 65535x65535 size cannot overflow.
    #[must_use]
    pub const fn area(self) -> usize {
        self.cols as usize * self.rows as usize
    }

    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.cols == 0 || self.rows == 0
    }
}

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, Default, PartialOrd, Ord, Serialize, Deserialize,
)]
pub struct Pos {
    pub row: u16,
    pub col: u16,
}

impl Pos {
    #[must_use]
    pub const fn new(col: u16, row: u16) -> Self {
        Self { row, col }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct Rect {
    pub x: u16,
    pub y: u16,
    pub w: u16,
    pub h: u16,
}

impl Rect {
    #[must_use]
    pub const fn new(x: u16, y: u16, w: u16, h: u16) -> Self {
        Self { x, y, w, h }
    }

    #[must_use]
    pub const fn size(self) -> Size {
        Size::new(self.w, self.h)
    }

    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.w == 0 || self.h == 0
    }

    /// Exclusive right edge.
    #[must_use]
    pub const fn right(self) -> u32 {
        self.x as u32 + self.w as u32
    }

    /// Exclusive bottom edge.
    #[must_use]
    pub const fn bottom(self) -> u32 {
        self.y as u32 + self.h as u32
    }

    #[must_use]
    pub const fn contains(self, p: Pos) -> bool {
        (p.col as u32) >= self.x as u32
            && (p.col as u32) < self.right()
            && (p.row as u32) >= self.y as u32
            && (p.row as u32) < self.bottom()
    }

    #[must_use]
    pub fn intersects(self, other: Self) -> bool {
        !self.is_empty()
            && !other.is_empty()
            && u32::from(self.x) < other.right()
            && u32::from(other.x) < self.right()
            && u32::from(self.y) < other.bottom()
            && u32::from(other.y) < self.bottom()
    }

    /// Split off `at` columns from the left, returning `(left, right)`.
    ///
    /// `at` is clamped to the rect's width, so this cannot produce a rect that
    /// escapes `self`.
    #[must_use]
    pub fn split_h(self, at: u16) -> (Self, Self) {
        let at = at.min(self.w);
        (
            Self::new(self.x, self.y, at, self.h),
            Self::new(self.x.saturating_add(at), self.y, self.w - at, self.h),
        )
    }

    /// Split off `at` rows from the top, returning `(top, bottom)`.
    #[must_use]
    pub fn split_v(self, at: u16) -> (Self, Self) {
        let at = at.min(self.h);
        (
            Self::new(self.x, self.y, self.w, at),
            Self::new(self.x, self.y.saturating_add(at), self.w, self.h - at),
        )
    }
}

/// A row range within a grid, where negative rows index scrollback.
///
/// `top` is inclusive, `bot` exclusive. Row 0 is the first row of the viewport,
/// so `-1` is the most recently scrolled-out line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Region {
    pub top: i64,
    pub bot: i64,
    pub left: u16,
    pub right: u16,
}

impl Region {
    #[must_use]
    pub const fn viewport(size: Size) -> Self {
        Self { top: 0, bot: size.rows as i64, left: 0, right: size.cols }
    }

    #[must_use]
    pub const fn rows(self) -> i64 {
        self.bot - self.top
    }

    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.bot <= self.top || self.right <= self.left
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Dir {
    Left,
    Right,
    Up,
    Down,
}

impl Dir {
    #[must_use]
    pub const fn is_horizontal(self) -> bool {
        matches!(self, Self::Left | Self::Right)
    }

    #[must_use]
    pub const fn opposite(self) -> Self {
        match self {
            Self::Left => Self::Right,
            Self::Right => Self::Left,
            Self::Up => Self::Down,
            Self::Down => Self::Up,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_tile_exactly_and_stay_inside() {
        let r = Rect::new(3, 4, 20, 10);
        let (a, b) = r.split_h(7);
        assert_eq!(a.w + b.w, r.w);
        assert_eq!(b.x, 10);
        assert_eq!(b.right(), r.right());
        assert!(!a.intersects(b));

        let (t, bot) = r.split_v(3);
        assert_eq!(t.h + bot.h, r.h);
        assert_eq!(bot.bottom(), r.bottom());
        assert!(!t.intersects(bot));
    }

    #[test]
    fn oversized_split_clamps_rather_than_overflowing() {
        let r = Rect::new(0, 0, 5, 5);
        let (a, b) = r.split_h(99);
        assert_eq!(a.w, 5);
        assert_eq!(b.w, 0);
        assert!(b.is_empty());
    }

    #[test]
    fn edges_do_not_overflow_at_u16_max() {
        let r = Rect::new(u16::MAX, u16::MAX, u16::MAX, u16::MAX);
        assert_eq!(r.right(), 2 * u32::from(u16::MAX));
        assert_eq!(r.bottom(), 2 * u32::from(u16::MAX));
    }

    #[test]
    fn empty_rects_never_intersect() {
        let a = Rect::new(0, 0, 0, 10);
        let b = Rect::new(0, 0, 10, 10);
        assert!(!a.intersects(b));
        assert!(!b.intersects(a));
    }
}
