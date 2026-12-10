//! Rows, run-length runs, and per-row damage.

use serde::{Deserialize, Serialize};

use crate::cell::Cell;

/// `len` copies of `cell`.
///
/// Runs are the unit of both scrollback compression and delta transport. Agent
/// output compresses well into them: long same-attribute stretches and
/// mostly-blank right margins.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Run {
    pub len: u16,
    pub cell: Cell,
}

impl Run {
    #[must_use]
    pub const fn new(len: u16, cell: Cell) -> Self {
        Self { len, cell }
    }
}

/// Which columns of a row changed since the last delta was taken.
///
/// A column span rather than a bitmap: two `min`/`max` updates per write keeps
/// `Perform::print` cheap, while still letting a one-character edit produce a
/// one-cell patch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RowDamage {
    dirty: bool,
    /// Inclusive.
    lo: u16,
    /// Exclusive.
    hi: u16,
}

impl RowDamage {
    #[must_use]
    pub const fn clean() -> Self {
        Self { dirty: false, lo: 0, hi: 0 }
    }

    #[must_use]
    pub const fn is_dirty(self) -> bool {
        self.dirty
    }

    /// The damaged span as `(lo_inclusive, hi_exclusive)`, or `None` if clean.
    #[must_use]
    pub const fn span(self) -> Option<(u16, u16)> {
        if self.dirty { Some((self.lo, self.hi)) } else { None }
    }

    /// Mark columns `[lo, hi)` damaged.
    pub fn touch(&mut self, lo: u16, hi: u16) {
        if hi <= lo {
            return;
        }
        if self.dirty {
            self.lo = self.lo.min(lo);
            self.hi = self.hi.max(hi);
        } else {
            self.dirty = true;
            self.lo = lo;
            self.hi = hi;
        }
    }

    pub fn touch_cell(&mut self, col: u16) {
        self.touch(col, col.saturating_add(1));
    }

    pub fn touch_all(&mut self, cols: u16) {
        self.touch(0, cols);
    }

    pub fn reset(&mut self) {
        *self = Self::clean();
    }
}

/// One row of the live viewport.
#[derive(Debug, Clone)]
pub struct Row {
    cells: Vec<Cell>,
    /// True when the line continues onto the next row because text wrapped rather
    /// than because a newline was written.
    ///
    /// Stored from the very first commit even though reflow is not implemented,
    /// because adding it later would be an on-disk and on-wire format change.
    pub wrapped: bool,
    pub damage: RowDamage,
}

impl Row {
    #[must_use]
    pub fn new(cols: u16) -> Self {
        Self {
            cells: vec![Cell::BLANK; cols as usize],
            wrapped: false,
            damage: RowDamage::clean(),
        }
    }

    #[must_use]
    pub fn cols(&self) -> u16 {
        // A row never exceeds u16 columns because it is built from a Size.
        u16::try_from(self.cells.len()).unwrap_or(u16::MAX)
    }

    #[must_use]
    pub fn cells(&self) -> &[Cell] {
        &self.cells
    }

    #[must_use]
    pub fn get(&self, col: u16) -> Option<Cell> {
        self.cells.get(col as usize).copied()
    }

    /// Write one cell and record the damage.
    pub fn set(&mut self, col: u16, cell: Cell) {
        if let Some(slot) = self.cells.get_mut(col as usize) {
            *slot = cell;
            self.damage.touch_cell(col);
        }
    }

    /// Overwrite `[from, to)` with `cell`.
    pub fn fill(&mut self, from: u16, to: u16, cell: Cell) {
        let lo = from as usize;
        let hi = (to as usize).min(self.cells.len());
        if lo >= hi {
            return;
        }
        self.cells[lo..hi].fill(cell);
        // `hi` fits in u16 because it is bounded by the row length.
        self.damage.touch(from, u16::try_from(hi).unwrap_or(u16::MAX));
    }

    /// Reset the row to blanks and clear the wrap flag.
    pub fn clear(&mut self, cell: Cell) {
        let cols = self.cols();
        self.cells.fill(cell);
        self.wrapped = false;
        self.damage.touch_all(cols);
    }

    /// Insert `n` blank cells at `col`, shifting the rest right and dropping what
    /// falls off the end. This is CSI ICH.
    pub fn insert_cells(&mut self, col: u16, n: u16, cell: Cell) {
        let len = self.cells.len();
        let at = (col as usize).min(len);
        let n = (n as usize).min(len - at);
        if n == 0 {
            return;
        }
        self.cells[at..].rotate_right(n);
        self.cells[at..at + n].fill(cell);
        self.damage.touch(col, self.cols());
    }

    /// Delete `n` cells at `col`, shifting the rest left and blanking the tail.
    /// This is CSI DCH.
    pub fn delete_cells(&mut self, col: u16, n: u16, cell: Cell) {
        let len = self.cells.len();
        let at = (col as usize).min(len);
        let n = (n as usize).min(len - at);
        if n == 0 {
            return;
        }
        self.cells[at..].rotate_left(n);
        self.cells[len - n..].fill(cell);
        self.damage.touch(col, self.cols());
    }

    /// Grow or shrink to `cols`, padding with blanks.
    ///
    /// This is the `Reflow::Truncate` policy: content beyond the new width is
    /// discarded rather than rewrapped.
    pub fn resize(&mut self, cols: u16) {
        self.cells.resize(cols as usize, Cell::BLANK);
        self.damage.touch_all(cols);
    }

    /// Length after dropping trailing default-blank cells.
    ///
    /// This is what makes run-length encoding of agent output pay: terminal rows
    /// are mostly empty on the right.
    #[must_use]
    pub fn trimmed_len(&self) -> u16 {
        let n = self.cells.iter().rposition(|c| !c.is_default_blank()).map_or(0, |i| i + 1);
        u16::try_from(n).unwrap_or(u16::MAX)
    }

    /// Run-length encode `[from, to)`, trimming nothing.
    #[must_use]
    pub fn encode_runs(&self, from: u16, to: u16) -> Vec<Run> {
        let lo = from as usize;
        let hi = (to as usize).min(self.cells.len());
        let mut runs: Vec<Run> = Vec::new();
        for &cell in &self.cells[lo.min(hi)..hi] {
            match runs.last_mut() {
                Some(last) if last.cell == cell && last.len < u16::MAX => last.len += 1,
                _ => runs.push(Run::new(1, cell)),
            }
        }
        runs
    }

    /// Run-length encode the row up to [`Self::trimmed_len`].
    #[must_use]
    pub fn encode_trimmed(&self) -> Vec<Run> {
        self.encode_runs(0, self.trimmed_len())
    }

    /// Write decoded runs starting at `col`. Extra runs beyond the row are
    /// ignored rather than being an error, so a delta from a wider grid degrades
    /// instead of failing.
    pub fn apply_runs(&mut self, col: u16, runs: &[Run]) {
        let mut at = col;
        for run in runs {
            for _ in 0..run.len {
                if at as usize >= self.cells.len() {
                    return;
                }
                self.cells[at as usize] = run.cell;
                at = at.saturating_add(1);
            }
        }
        self.damage.touch(col, at);
    }

    /// The row's text, with spacers skipped and interned clusters resolved through
    /// `lookup`. Trailing blanks are trimmed.
    pub fn text(&self, mut lookup: impl FnMut(u32) -> Option<String>) -> String {
        let mut s = String::new();
        for &cell in &self.cells[..self.trimmed_len() as usize] {
            if cell.text.is_spacer() {
                continue;
            }
            if let Some(i) = cell.text.intern_index() {
                if let Some(t) = lookup(i) {
                    s.push_str(&t);
                }
            } else if let Some(c) = cell.text.as_char() {
                s.push(c);
            }
        }
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cell::CellText;

    fn cell(c: char) -> Cell {
        Cell { text: CellText::from_char(c), ..Cell::BLANK }
    }

    #[test]
    fn damage_accumulates_into_a_span() {
        let mut d = RowDamage::clean();
        assert_eq!(d.span(), None);
        d.touch_cell(5);
        assert_eq!(d.span(), Some((5, 6)));
        d.touch_cell(2);
        assert_eq!(d.span(), Some((2, 6)));
        d.touch(10, 12);
        assert_eq!(d.span(), Some((2, 12)));
        d.reset();
        assert_eq!(d.span(), None);
    }

    #[test]
    fn empty_damage_span_is_ignored() {
        let mut d = RowDamage::clean();
        d.touch(4, 4);
        assert!(!d.is_dirty(), "a zero-width span is not damage");
    }

    #[test]
    fn single_write_damages_one_cell_only() {
        let mut r = Row::new(80);
        r.damage.reset();
        r.set(40, cell('x'));
        assert_eq!(r.damage.span(), Some((40, 41)), "a one-char edit is a one-cell patch");
    }

    #[test]
    fn trimmed_len_ignores_trailing_blanks() {
        let mut r = Row::new(20);
        assert_eq!(r.trimmed_len(), 0);
        r.set(0, cell('h'));
        r.set(1, cell('i'));
        assert_eq!(r.trimmed_len(), 2);
        r.set(10, cell('!'));
        assert_eq!(r.trimmed_len(), 11);
    }

    #[test]
    fn runs_roundtrip_through_encode_and_apply() {
        let mut r = Row::new(40);
        for (i, c) in "hello world".chars().enumerate() {
            r.set(u16::try_from(i).unwrap(), cell(c));
        }
        let runs = r.encode_trimmed();
        let mut other = Row::new(40);
        other.apply_runs(0, &runs);
        assert_eq!(other.cells(), r.cells());
        assert_eq!(other.text(|_| None), "hello world");
    }

    #[test]
    fn encoding_coalesces_repeats() {
        let mut r = Row::new(100);
        r.fill(0, 50, cell('='));
        let runs = r.encode_trimmed();
        assert_eq!(runs.len(), 1, "fifty identical cells are one run");
        assert_eq!(runs[0].len, 50);
    }

    #[test]
    fn insert_and_delete_cells_shift_correctly() {
        let mut r = Row::new(6);
        for (i, c) in "abcdef".chars().enumerate() {
            r.set(u16::try_from(i).unwrap(), cell(c));
        }
        r.insert_cells(1, 2, Cell::BLANK);
        assert_eq!(r.text(|_| None), "a  bcd", "tail falls off the end");

        let mut r2 = Row::new(6);
        for (i, c) in "abcdef".chars().enumerate() {
            r2.set(u16::try_from(i).unwrap(), cell(c));
        }
        r2.delete_cells(1, 2, Cell::BLANK);
        assert_eq!(r2.text(|_| None), "adef", "tail is blanked and trimmed");
    }

    #[test]
    fn apply_runs_from_a_wider_grid_is_clipped_not_fatal() {
        let mut r = Row::new(4);
        r.apply_runs(0, &[Run::new(100, cell('z'))]);
        assert_eq!(r.text(|_| None), "zzzz");
    }

    #[test]
    fn text_resolves_interned_clusters_and_skips_spacers() {
        let mut r = Row::new(6);
        r.set(0, Cell { text: CellText::interned(0), ..Cell::BLANK });
        r.set(1, cell('X'));
        r.set(2, Cell { text: CellText::SPACER, ..Cell::BLANK });
        r.set(3, cell('Y'));
        let s = r.text(|i| if i == 0 { Some("e\u{301}".to_owned()) } else { None });
        assert_eq!(s, "e\u{301}XY");
    }
}
