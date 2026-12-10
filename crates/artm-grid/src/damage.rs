//! Grid-level damage accumulation.
//!
//! Per-row column spans live on the rows themselves ([`crate::row::RowDamage`]).
//! This tracks the whole-grid facts, and in particular records a scroll as a
//! *region shift* rather than marking every row dirty — which is what keeps a
//! streaming agent cheap end to end.

/// A scroll of rows `[top, bot)` by `n` lines, positive meaning upward.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScrollDelta {
    pub top: u16,
    pub bot: u16,
    pub n: i32,
}

#[derive(Debug, Clone, Default)]
pub struct Damage {
    /// The viewport was wiped; the delta degrades to a full repaint.
    pub cleared: bool,
    pub cursor_moved: bool,
    pub modes_changed: bool,
    pub title_changed: bool,
    pub bell: bool,
    pub resized: bool,
    /// The single coalesced scroll for this batch.
    scroll: Option<ScrollDelta>,
    /// Two different regions scrolled in one batch, so a single `ScrollRegion` op
    /// cannot describe it. Falls back to a full repaint rather than guessing.
    conflict: bool,
}

impl Damage {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Record a scroll, coalescing with any previous scroll of the same region.
    ///
    /// Repeated single-line scrolls of one region — exactly what a streaming
    /// agent produces — collapse into one op with a summed `n`.
    pub fn scroll(&mut self, top: u16, bot: u16, n: i32) {
        if n == 0 {
            return;
        }
        match self.scroll {
            None => self.scroll = Some(ScrollDelta { top, bot, n }),
            Some(prev) if prev.top == top && prev.bot == bot => {
                self.scroll = Some(ScrollDelta { top, bot, n: prev.n.saturating_add(n) });
            }
            Some(_) => {
                self.conflict = true;
            }
        }
    }

    /// The coalesced scroll, if it can be expressed as one op.
    #[must_use]
    pub fn coalesced_scroll(&self) -> Option<ScrollDelta> {
        if self.conflict { None } else { self.scroll }
    }

    /// True when the batch cannot be described incrementally.
    #[must_use]
    pub fn needs_full_repaint(&self) -> bool {
        self.cleared || self.resized || self.conflict
    }

    /// True when nothing at all happened.
    #[must_use]
    pub fn is_quiet(&self) -> bool {
        !self.cleared
            && !self.cursor_moved
            && !self.modes_changed
            && !self.title_changed
            && !self.bell
            && !self.resized
            && !self.conflict
            && self.scroll.is_none()
    }

    pub fn reset(&mut self) {
        *self = Self::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeated_scrolls_of_one_region_coalesce() {
        let mut d = Damage::new();
        for _ in 0..1000 {
            d.scroll(0, 24, 1);
        }
        let s = d.coalesced_scroll().expect("should coalesce");
        assert_eq!(s.n, 1000, "a thousand line feeds are one op");
        assert!(!d.needs_full_repaint());
    }

    #[test]
    fn opposing_scrolls_of_one_region_cancel_out() {
        let mut d = Damage::new();
        d.scroll(0, 24, 5);
        d.scroll(0, 24, -5);
        assert_eq!(d.coalesced_scroll().unwrap().n, 0);
    }

    #[test]
    fn two_different_regions_force_a_full_repaint() {
        let mut d = Damage::new();
        d.scroll(0, 24, 1);
        d.scroll(5, 10, 1);
        assert_eq!(d.coalesced_scroll(), None);
        assert!(d.needs_full_repaint(), "a conflict must not be guessed at");
    }

    #[test]
    fn zero_scroll_is_not_recorded() {
        let mut d = Damage::new();
        d.scroll(0, 24, 0);
        assert!(d.is_quiet());
    }

    #[test]
    fn reset_returns_to_quiet() {
        let mut d = Damage::new();
        d.bell = true;
        d.scroll(0, 10, 3);
        assert!(!d.is_quiet());
        d.reset();
        assert!(d.is_quiet());
    }
}
