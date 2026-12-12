//! A selection in the shell pane, and the text under it.
//!
//! The model is plain and the loop is its driver: [`Attachment`] turns mouse
//! reports into [`Selection::begin`], [`Selection::extend`] and
//! [`Selection::settle`] and asks for [`Selection::rects`] and
//! [`Selection::text`], and nothing here knows about panes, sockets, backends
//! or clipboards. That is what makes the interesting parts testable without a
//! terminal: a selection is anchor, head and a phase, and the questions worth
//! asking of it are arithmetic.
//!
//! Four decisions:
//!
//! - **Coordinates are the pane's, not the screen's.** The caller subtracts the
//!   shell pane's rect once, on the way in. A selection stored in screen
//!   coordinates would be silently wrong after a resize moved the pane, and a
//!   selection stored in grid coordinates would need the grid in order to be
//!   drawn. Pane coordinates are the only frame in which both the highlight and
//!   the text are a direct lookup.
//! - **Dragging backwards is the same selection as dragging forwards.** The
//!   anchor stays where the button went down and the head follows the pointer,
//!   so [`Selection::span`] orders them on the way out rather than the model
//!   reordering them on the way in. A drag that crosses back over its own
//!   anchor must not leave a stuck selection behind, which is what reordering
//!   in `extend` would do.
//! - **A selection is a run of text, not a block.** Its shape is the tail of
//!   its first row, the whole of the rows between, and the head of its last,
//!   which is what a terminal does and what a user who selects two lines of a
//!   command expects to paste. A column-block selection is a different gesture
//!   (`vim`'s `C-v`) and would need a modifier to ask for; nothing binds one.
//! - **An empty selection is a real state and it copies nothing.** A single
//!   click is a focus gesture, and the clipboard the user filled a minute ago
//!   must survive it. See [`Selection::is_empty`].
//!
//! [`Attachment`]: crate::Attachment

use artm_core::{Pos, Rect, Size};
use artm_grid::Grid;

/// Where a selection is in its life.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    /// The button is still down: the head follows the pointer.
    Dragging,
    /// The button came up. The selection is final, highlighted, and copied.
    Settled,
}

/// A run of selected text in one pane.
///
/// Both ends are inclusive cell positions in the pane's own coordinate space.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Selection {
    /// Where the button went down. Fixed for the life of the selection.
    anchor: Pos,
    /// Where the pointer is now.
    head: Pos,
    phase: Phase,
}

impl Selection {
    /// Anchor a new selection at a press.
    #[must_use]
    pub const fn begin(at: Pos) -> Self {
        Self { anchor: at, head: at, phase: Phase::Dragging }
    }

    /// Follow the pointer.
    ///
    /// A drag on a settled selection is ignored rather than reviving it: the
    /// button is up, so whatever produced the report is not this gesture.
    pub const fn extend(&mut self, to: Pos) {
        if matches!(self.phase, Phase::Dragging) {
            self.head = to;
        }
    }

    /// The button came up.
    pub const fn settle(&mut self) {
        self.phase = Phase::Settled;
    }

    #[must_use]
    pub const fn phase(self) -> Phase {
        self.phase
    }

    #[must_use]
    pub const fn anchor(self) -> Pos {
        self.anchor
    }

    #[must_use]
    pub const fn head(self) -> Pos {
        self.head
    }

    /// The two ends in reading order: `(start, end)`, both inclusive.
    #[must_use]
    pub fn span(self) -> (Pos, Pos) {
        // `Pos` orders by row and then column, which is reading order, and is
        // derived rather than written here — so this cannot disagree with it.
        if self.anchor <= self.head { (self.anchor, self.head) } else { (self.head, self.anchor) }
    }

    /// Whether this selection covers no text at all.
    ///
    /// True of a plain click, which is a focus gesture. Copy-on-select must not
    /// treat one as a request to put an empty string on the clipboard: a
    /// terminal that honoured that would erase what the user copied earlier,
    /// for a click they made to put the cursor somewhere.
    #[must_use]
    pub fn is_empty(self) -> bool {
        self.anchor == self.head
    }

    /// The rects to highlight, in the pane's coordinate space.
    ///
    /// One to three of them: the tail of the first row, the block of whole rows
    /// between, and the head of the last. `cols` clips them to the pane's
    /// width, because a drag past the right edge means "to the end of the line"
    /// and not "off the pane".
    ///
    /// The highlight covers one cell more than the span's end column, because
    /// both ends are inclusive and a rect's width is not.
    #[must_use]
    pub fn rects(self, size: Size) -> Vec<Rect> {
        if self.is_empty() || size.is_empty() {
            return Vec::new();
        }
        let (start, end) = self.span();
        let last_col = size.cols.saturating_sub(1);
        let last_row = size.rows.saturating_sub(1);
        let (sr, er) = (start.row.min(last_row), end.row.min(last_row));
        let sc = start.col.min(last_col);
        let ec = end.col.min(last_col);

        if sr == er {
            return vec![Rect::new(sc, sr, ec.saturating_sub(sc).saturating_add(1), 1)];
        }
        let mut out = vec![Rect::new(sc, sr, size.cols.saturating_sub(sc), 1)];
        if er > sr + 1 {
            out.push(Rect::new(0, sr + 1, size.cols, er - sr - 1));
        }
        out.push(Rect::new(0, er, ec.saturating_add(1), 1));
        out
    }

    /// The selected text, read out of the pane's grid.
    ///
    /// Rows are joined with `\n` and each row's trailing blanks are dropped,
    /// which is the difference between pasting two lines of a command and
    /// pasting two lines of a command with forty spaces in the middle. A grid
    /// row is padded to the pane's width, so not trimming would make every
    /// multi-row selection useless.
    ///
    /// Read from the *grid* rather than from the composed screen on purpose:
    /// the screen is clipped to the pane and carries artm's own chrome, and the
    /// grid is the authoritative content the daemon sent.
    #[must_use]
    pub fn text(self, grid: &Grid) -> String {
        let size = grid.size();
        if self.is_empty() || size.is_empty() {
            return String::new();
        }
        let (start, end) = self.span();
        let last_col = size.cols.saturating_sub(1);
        let last_row = size.rows.saturating_sub(1);
        let (sr, er) = (start.row.min(last_row), end.row.min(last_row));
        let mut out = String::new();
        for row in sr..=er {
            let from = if row == sr { start.col.min(last_col) } else { 0 };
            let to = if row == er { end.col.min(last_col) } else { last_col };
            if row > sr {
                out.push('\n');
            }
            out.push_str(row_text(grid, row, from, to).trim_end());
        }
        out
    }
}

/// Columns `from..=to` of one grid row, as text.
///
/// A spacer is skipped and an interned cluster is resolved through the grid's
/// own arena, which is why this goes through `Grid::line_text` rather than
/// reading cells: the arena is private to the grid, and a cell holding an index
/// into it reads as nothing at all from outside.
fn row_text(grid: &Grid, row: u16, from: u16, to: u16) -> String {
    let Some(line) = grid.line_text(i64::from(row)) else { return String::new() };
    // `line_text` trims the row's trailing blanks, so a selection reaching past
    // the end of the text is short rather than wrong — and `chars` rather than
    // bytes, because a row of a shell's output is full of characters that are
    // not one byte wide. Wide glyphs occupy two columns and one `char`, so this
    // can still land a column early on a line of CJK; the alternative is a
    // column-to-char map per row, and the error is one glyph on a boundary.
    line.chars()
        .skip(usize::from(from))
        .take(usize::from(to.saturating_sub(from)).saturating_add(1))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use artm_grid::Limits;

    fn grid_of(lines: &[&str], size: Size) -> Grid {
        let mut g = Grid::new(size, Limits::tiny());
        for (i, line) in lines.iter().enumerate() {
            g.feed(format!("\x1b[{};1H{line}", i + 1).as_bytes());
        }
        g
    }

    const PANE: Size = Size::new(20, 5);

    /// The gesture, end to end, in the shape the loop drives it.
    #[test]
    fn a_press_a_drag_and_a_release_select_the_text_between_them() {
        let g = grid_of(&["hello world"], PANE);
        let mut s = Selection::begin(Pos::new(0, 0));
        assert!(s.is_empty(), "a press on its own selects nothing");
        s.extend(Pos::new(4, 0));
        assert_eq!(s.text(&g), "hello");
        s.settle();
        assert_eq!(s.phase(), Phase::Settled);
        assert_eq!(s.text(&g), "hello", "settling must not change what was selected");
    }

    /// Both ends are inclusive, and the rect's width is not. Off by one here is
    /// a highlight that visibly misses the last character the user dragged over.
    #[test]
    fn the_highlight_covers_the_cell_under_the_pointer_and_not_one_short_of_it() {
        let mut s = Selection::begin(Pos::new(2, 1));
        s.extend(Pos::new(5, 1));
        assert_eq!(s.rects(PANE), vec![Rect::new(2, 1, 4, 1)]);
    }

    /// Dragging up and left from the anchor is the same selection as dragging
    /// down and right to it.
    #[test]
    fn dragging_backwards_selects_the_same_text_as_dragging_forwards() {
        let g = grid_of(&["hello world"], PANE);
        let mut forward = Selection::begin(Pos::new(0, 0));
        forward.extend(Pos::new(4, 0));
        let mut backward = Selection::begin(Pos::new(4, 0));
        backward.extend(Pos::new(0, 0));
        assert_eq!(forward.text(&g), backward.text(&g));
        assert_eq!(forward.rects(PANE), backward.rects(PANE));
        assert_eq!(backward.anchor(), Pos::new(4, 0), "the anchor must not move under the drag");
    }

    /// A drag that crosses back over its own anchor collapses to nothing rather
    /// than leaving the cells it passed over stuck in the selection.
    #[test]
    fn a_drag_back_to_its_anchor_leaves_nothing_selected() {
        let mut s = Selection::begin(Pos::new(3, 0));
        s.extend(Pos::new(9, 0));
        assert!(!s.is_empty());
        s.extend(Pos::new(3, 0));
        assert!(s.is_empty(), "the head caught up with the anchor");
        assert!(s.rects(PANE).is_empty(), "and nothing may be highlighted");
    }

    /// Three rows, three rects: the tail of the first, the block between, the
    /// head of the last. The middle rect is what keeps a tall selection from
    /// costing one rect per row.
    #[test]
    fn a_multi_row_selection_is_a_tail_a_block_and_a_head() {
        let mut s = Selection::begin(Pos::new(15, 0));
        s.extend(Pos::new(3, 3));
        assert_eq!(
            s.rects(PANE),
            vec![Rect::new(15, 0, 5, 1), Rect::new(0, 1, 20, 2), Rect::new(0, 3, 4, 1)]
        );
    }

    /// Two adjacent rows have no block between them, and a rect of height zero
    /// would be a highlight the compositor quietly skipped.
    #[test]
    fn two_adjacent_rows_produce_no_empty_block_between_them() {
        let mut s = Selection::begin(Pos::new(10, 1));
        s.extend(Pos::new(2, 2));
        let rects = s.rects(PANE);
        assert_eq!(rects.len(), 2, "{rects:?}");
        assert!(rects.iter().all(|r| !r.is_empty()));
    }

    /// A drag does not stop at the pane's edge; the user's pointer does not
    /// either. The selection clamps rather than disappearing.
    #[test]
    fn a_drag_past_the_panes_edge_is_clamped_to_it() {
        let mut s = Selection::begin(Pos::new(0, 0));
        s.extend(Pos::new(400, 400));
        let rects = s.rects(PANE);
        assert!(
            rects.iter().all(|r| u32::from(r.x) + u32::from(r.w) <= u32::from(PANE.cols)
                && u32::from(r.y) + u32::from(r.h) <= u32::from(PANE.rows)),
            "a highlight must stay inside the pane: {rects:?}"
        );
    }

    /// Rows are padded to the pane's width, so a multi-row selection that kept
    /// the padding would paste a wall of spaces.
    #[test]
    fn each_rows_trailing_blanks_are_dropped_and_the_rows_are_newline_joined() {
        let g = grid_of(&["one", "two", "three"], PANE);
        let mut s = Selection::begin(Pos::new(0, 0));
        s.extend(Pos::new(19, 2));
        assert_eq!(s.text(&g), "one\ntwo\nthree");
    }

    /// A selection of the middle of one row takes exactly that.
    #[test]
    fn a_selection_inside_one_row_takes_only_those_columns() {
        let g = grid_of(&["abcdefghij"], PANE);
        let mut s = Selection::begin(Pos::new(2, 0));
        s.extend(Pos::new(5, 0));
        assert_eq!(s.text(&g), "cdef");
    }

    /// Selecting past the end of a line gives the line, not the line plus
    /// padding: the blanks are the grid's geometry, not the shell's output.
    #[test]
    fn selecting_past_the_end_of_a_line_takes_the_line_and_stops() {
        let g = grid_of(&["short"], PANE);
        let mut s = Selection::begin(Pos::new(0, 0));
        s.extend(Pos::new(19, 0));
        assert_eq!(s.text(&g), "short");
    }

    /// A click is not a selection, and must not be allowed to put an empty
    /// string on a clipboard the user filled earlier.
    #[test]
    fn a_click_that_selects_nothing_yields_no_text_and_no_highlight() {
        let g = grid_of(&["content"], PANE);
        let mut s = Selection::begin(Pos::new(3, 0));
        s.settle();
        assert!(s.is_empty());
        assert_eq!(s.text(&g), "");
        assert!(s.rects(PANE).is_empty());
    }

    /// The button is up; a stray report must not revive the gesture.
    #[test]
    fn a_settled_selection_does_not_follow_the_pointer_any_more() {
        let mut s = Selection::begin(Pos::new(0, 0));
        s.extend(Pos::new(4, 0));
        s.settle();
        s.extend(Pos::new(12, 2));
        assert_eq!(s.head(), Pos::new(4, 0));
    }

    /// Non-ASCII text is the common case in a shell's output, and a selection
    /// that sliced bytes would cut a character in half or panic.
    #[test]
    fn a_selection_over_multibyte_text_takes_whole_characters() {
        let g = grid_of(&["héllo → wörld"], PANE);
        let mut s = Selection::begin(Pos::new(0, 0));
        s.extend(Pos::new(6, 0));
        assert_eq!(s.text(&g), "héllo →");
    }

    /// A pane with no area has no selection in it, and the arithmetic must not
    /// underflow its way to a rect covering the screen.
    #[test]
    fn a_zero_sized_pane_has_nothing_to_select() {
        let mut s = Selection::begin(Pos::new(0, 0));
        s.extend(Pos::new(3, 3));
        assert!(s.rects(Size::new(0, 0)).is_empty());
        assert_eq!(s.text(&Grid::new(Size::new(1, 1), Limits::tiny())), "");
    }
}
