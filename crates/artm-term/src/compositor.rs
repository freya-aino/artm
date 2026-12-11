//! Composing panes into a screen, and diffing that against what is on it.
//!
//! This is the *second* of artm's two diff stages, and the split is deliberate
//! rather than redundant. The daemon's [`artm_grid::GridDelta`] answers "what
//! changed in the model"; this answers "what does *this* terminal need written to
//! it". They diverge on resize, on reattach, after a dropped-delta resync, and
//! whenever a foreign program scribbles on the tty — and only this stage knows
//! whether this particular client has truecolor or synchronized output.

use artm_core::{Pos, Rect, Size};
use artm_grid::{Cell, Grid, Run};

use crate::render::{RenderOp, TermCaps};

/// A flat screen of cells.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Screen {
    size: Size,
    cells: Vec<Cell>,
}

impl Screen {
    #[must_use]
    pub fn new(size: Size) -> Self {
        Self { size, cells: vec![Cell::BLANK; size.area()] }
    }

    #[must_use]
    pub const fn size(&self) -> Size {
        self.size
    }

    pub fn resize(&mut self, size: Size) {
        self.size = size;
        self.cells.clear();
        self.cells.resize(size.area(), Cell::BLANK);
    }

    pub fn clear(&mut self) {
        self.cells.fill(Cell::BLANK);
    }

    #[must_use]
    pub fn get(&self, col: u16, row: u16) -> Option<Cell> {
        if col >= self.size.cols || row >= self.size.rows {
            return None;
        }
        self.cells.get(row as usize * self.size.cols as usize + col as usize).copied()
    }

    pub fn set(&mut self, col: u16, row: u16, cell: Cell) {
        if col >= self.size.cols || row >= self.size.rows {
            return;
        }
        let i = row as usize * self.size.cols as usize + col as usize;
        if let Some(slot) = self.cells.get_mut(i) {
            *slot = cell;
        }
    }

    fn row(&self, row: u16) -> &[Cell] {
        let w = self.size.cols as usize;
        let start = row as usize * w;
        &self.cells[start..(start + w).min(self.cells.len())]
    }

    /// Write a string at a position with a given style, clipped to the screen.
    pub fn write_str(&mut self, col: u16, row: u16, text: &str, style: Cell) {
        let mut c = col;
        for ch in text.chars() {
            if c >= self.size.cols {
                break;
            }
            let mut cell = style;
            cell.text = artm_grid::CellText::from_char(ch);
            self.set(c, row, cell);
            c = c.saturating_add(1);
        }
    }
}

/// Decoration drawn around and over the panes.
#[derive(Debug, Clone, Default)]
pub struct Chrome {
    /// `(row, text, style)` lines drawn last, such as the status bar.
    pub overlays: Vec<(u16, String, Cell)>,
    /// Pane borders to draw, as `(rect, focused)`.
    pub borders: Vec<(Rect, bool)>,
}

/// Composes frames and diffs them.
#[derive(Debug)]
pub struct Compositor {
    /// What the terminal is currently showing.
    front: Screen,
    /// What it should show.
    back: Screen,
    caps: TermCaps,
    /// Force a full repaint on the next diff.
    invalid: bool,
    cursor: Option<(Pos, artm_grid::CursorShape, bool)>,
}

impl Compositor {
    #[must_use]
    pub fn new(size: Size, caps: TermCaps) -> Self {
        Self {
            front: Screen::new(size),
            back: Screen::new(size),
            caps,
            invalid: true,
            cursor: None,
        }
    }

    #[must_use]
    pub const fn size(&self) -> Size {
        self.back.size()
    }

    pub fn resize(&mut self, size: Size) {
        self.front.resize(size);
        self.back.resize(size);
        self.invalidate();
    }

    /// Force the next diff to repaint everything.
    ///
    /// The honest answer whenever artm cannot know what is on the screen: after a
    /// resize, a reattach, or a resync following dropped deltas.
    pub fn invalidate(&mut self) {
        self.invalid = true;
    }

    /// Lay out panes and chrome into the back buffer.
    pub fn compose(&mut self, panes: &[(Rect, &Grid)], chrome: &Chrome) {
        self.back.clear();

        for (rect, grid) in panes {
            let gs = grid.size();
            for row in 0..rect.h.min(gs.rows) {
                let Some(grid_row) = grid.row(i64::from(row)) else { continue };
                for col in 0..rect.w.min(gs.cols) {
                    if let Some(cell) = grid_row.get(col) {
                        self.back.set(rect.x.saturating_add(col), rect.y.saturating_add(row), cell);
                    }
                }
            }
        }

        for (rect, focused) in &chrome.borders {
            self.draw_border(*rect, *focused);
        }

        // Overlays last, so the status bar is never covered by a pane.
        for (row, text, style) in &chrome.overlays {
            self.back.write_str(0, *row, text, *style);
        }
    }

    fn draw_border(&mut self, rect: Rect, focused: bool) {
        let style = Cell {
            fg: if focused { artm_grid::Color::indexed(4) } else { artm_grid::Color::indexed(8) },
            ..Cell::BLANK
        };
        if rect.w < 2 || rect.h < 2 {
            return;
        }
        let right = rect.x + rect.w - 1;
        let bottom = rect.y + rect.h - 1;
        for col in rect.x..=right {
            self.back.write_str(col, rect.y, "\u{2500}", style);
            self.back.write_str(col, bottom, "\u{2500}", style);
        }
        for row in rect.y..=bottom {
            self.back.write_str(rect.x, row, "\u{2502}", style);
            self.back.write_str(right, row, "\u{2502}", style);
        }
        self.back.write_str(rect.x, rect.y, "\u{250C}", style);
        self.back.write_str(right, rect.y, "\u{2510}", style);
        self.back.write_str(rect.x, bottom, "\u{2514}", style);
        self.back.write_str(right, bottom, "\u{2518}", style);
    }

    /// Where the cursor should end up.
    pub fn set_cursor(&mut self, pos: Pos, shape: artm_grid::CursorShape, visible: bool) {
        self.cursor = Some((pos, shape, visible));
    }

    /// Produce the minimal ops to turn the front buffer into the back buffer, and
    /// adopt the back buffer as the new front.
    pub fn diff(&mut self) -> Vec<RenderOp> {
        let mut ops = Vec::new();
        if self.caps.sync_output {
            ops.push(RenderOp::SyncBegin);
        }
        if self.invalid {
            ops.push(RenderOp::ClearScreen);
            self.front.clear();
            self.invalid = false;
        }

        let size = self.back.size();
        for row in 0..size.rows {
            let back = self.back.row(row);
            let front = self.front.row(row);
            let mut col = 0usize;
            while col < back.len() {
                if back.get(col) == front.get(col) {
                    col += 1;
                    continue;
                }
                // Found a difference: extend the span over everything that
                // changed, allowing a short run of matching cells in the middle
                // rather than paying for a cursor move to skip them.
                let start = col;
                // `end` is one past the last cell *known to differ*, so it can
                // never retreat to `start` and `col` below always advances.
                //
                // The previous form walked one cursor forward and subtracted the
                // trailing run of matches at the end. When a changed cell is
                // followed by four equal ones -- the commonest case there is, a
                // single edit on an otherwise blank row -- that subtraction
                // landed exactly on `start`, `col` never moved, and the loop ran
                // forever pushing two ops per turn. It was not a hang: it was
                // unbounded allocation, and on a machine with systemd-oomd and no
                // swap the kernel took the whole cgroup, which is the terminal
                // session that started the test. See README.md.
                let mut end = col + 1;
                let mut probe = col + 1;
                let mut same = 0usize;
                while probe < back.len() {
                    if back.get(probe) == front.get(probe) {
                        same += 1;
                        // Three cells is roughly where a `ESC[{};{}H` stops being
                        // cheaper than just overwriting.
                        if same > 3 {
                            break;
                        }
                    } else {
                        same = 0;
                        end = probe + 1;
                    }
                    probe += 1;
                }
                debug_assert!(end > start, "the span must advance past `start`");

                let Ok(start_col) = u16::try_from(start) else { break };
                ops.push(RenderOp::MoveTo(Pos::new(start_col, row)));
                let mut runs: Vec<Run> = Vec::new();
                for cell in &back[start..end] {
                    match runs.last_mut() {
                        Some(last) if last.cell == *cell && last.len < u16::MAX => last.len += 1,
                        _ => runs.push(Run::new(1, *cell)),
                    }
                }
                ops.push(RenderOp::Cells(runs));
                col = end;
            }
        }

        if let Some((pos, shape, visible)) = self.cursor {
            ops.push(RenderOp::Cursor { pos, shape, visible });
        }
        if self.caps.sync_output {
            ops.push(RenderOp::SyncEnd);
        }

        // Nothing changed: drop the sync wrapper rather than presenting an empty
        // frame, which would still cost a write.
        if ops.iter().all(|o| matches!(o, RenderOp::SyncBegin | RenderOp::SyncEnd)) {
            return Vec::new();
        }

        std::mem::swap(&mut self.front, &mut self.back);
        ops
    }

    /// The screen just composed, before [`Self::diff`] has been called.
    ///
    /// After a `compose`/`diff` pair this is the *previous* frame: `diff`
    /// adopts the composed back buffer as the new front one and the old front
    /// becomes the scratch side of the pair. A caller that wants to know what
    /// the user is looking at wants [`Self::front_buffer`].
    #[must_use]
    pub const fn back_buffer(&self) -> &Screen {
        &self.back
    }

    /// What the terminal is showing, for tests and for `artm debug tap`.
    ///
    /// The front buffer is by definition the screen the ops have been (or are
    /// about to be) written to bring up to date, so once `diff` has run and
    /// swapped, this is the composed frame. Asserting on this rather than on an
    /// op list is how a test checks the screen a user would see.
    #[must_use]
    pub const fn front_buffer(&self) -> &Screen {
        &self.front
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn grid_with(text: &str, size: Size) -> Grid {
        let mut g = Grid::with_size(size);
        g.feed(text.as_bytes());
        g
    }

    fn caps() -> TermCaps {
        TermCaps { truecolor: true, ..TermCaps::minimal() }
    }

    fn text_at(c: &Compositor, row: u16) -> String {
        let size = c.back_buffer().size();
        (0..size.cols)
            .filter_map(|col| c.back_buffer().get(col, row))
            .filter_map(|cell| cell.text.as_char())
            .collect::<String>()
            .trim_end()
            .to_owned()
    }

    /// The two buffers are not interchangeable and which one a caller wants
    /// depends on whether `diff` has run since the `compose`. This is not
    /// pedantry: the client's painter read `back_buffer` after presenting and
    /// so asserted against the frame *before* the one it had just drawn, which
    /// read as "nothing was painted" on every first frame.
    #[test]
    fn diff_adopts_the_composed_frame_as_the_front_buffer() {
        let mut c = Compositor::new(Size::new(10, 2), caps());
        let g = grid_with("hello", Size::new(10, 2));
        c.compose(&[(Rect::new(0, 0, 10, 2), &g)], &Chrome::default());
        assert_eq!(
            c.back_buffer().get(0, 0).unwrap().text.as_char(),
            Some('h'),
            "before the diff, the composed frame is the back buffer"
        );

        assert!(!c.diff().is_empty());
        assert_eq!(
            c.front_buffer().get(0, 0).unwrap().text.as_char(),
            Some('h'),
            "after the diff, it is the front buffer"
        );
    }

    #[test]
    fn a_single_pane_is_composed_at_its_rect() {
        let mut c = Compositor::new(Size::new(40, 10), caps());
        let g = grid_with("hello", Size::new(40, 10));
        c.compose(&[(Rect::new(0, 0, 40, 10), &g)], &Chrome::default());
        assert_eq!(text_at(&c, 0), "hello");
    }

    #[test]
    fn panes_are_placed_at_their_offsets() {
        let mut c = Compositor::new(Size::new(40, 10), caps());
        let left = grid_with("LEFT", Size::new(20, 10));
        let right = grid_with("RIGHT", Size::new(20, 10));
        c.compose(
            &[(Rect::new(0, 0, 20, 10), &left), (Rect::new(20, 0, 20, 10), &right)],
            &Chrome::default(),
        );
        let row = text_at(&c, 0);
        assert!(row.starts_with("LEFT"), "{row:?}");
        assert!(row.contains("RIGHT"), "{row:?}");
        assert_eq!(c.back_buffer().get(20, 0).unwrap().text.as_char(), Some('R'));
    }

    #[test]
    fn the_first_frame_is_a_full_repaint() {
        let mut c = Compositor::new(Size::new(20, 5), caps());
        let g = grid_with("x", Size::new(20, 5));
        c.compose(&[(Rect::new(0, 0, 20, 5), &g)], &Chrome::default());
        let ops = c.diff();
        assert!(
            ops.iter().any(|o| matches!(o, RenderOp::ClearScreen)),
            "artm cannot know what was on screen before it attached"
        );
    }

    /// The property that makes a fast agent cheap to display.
    #[test]
    fn an_unchanged_frame_produces_no_ops_at_all() {
        let mut c = Compositor::new(Size::new(40, 10), caps());
        let g = grid_with("steady", Size::new(40, 10));
        c.compose(&[(Rect::new(0, 0, 40, 10), &g)], &Chrome::default());
        c.diff();

        c.compose(&[(Rect::new(0, 0, 40, 10), &g)], &Chrome::default());
        let ops = c.diff();
        assert!(ops.is_empty(), "a still screen must cost nothing, got {ops:?}");
    }

    #[test]
    fn a_one_character_change_produces_a_tiny_patch() {
        let mut c = Compositor::new(Size::new(80, 24), caps());
        let before = grid_with("hello world", Size::new(80, 24));
        c.compose(&[(Rect::new(0, 0, 80, 24), &before)], &Chrome::default());
        c.diff();

        let after = grid_with("hello worlds", Size::new(80, 24));
        c.compose(&[(Rect::new(0, 0, 80, 24), &after)], &Chrome::default());
        let ops = c.diff();

        let cells: usize = ops
            .iter()
            .filter_map(|o| match o {
                RenderOp::Cells(runs) => {
                    Some(runs.iter().map(|r| usize::from(r.len)).sum::<usize>())
                }
                _ => None,
            })
            .sum();
        assert!(cells <= 4, "expected a few cells, got {cells}: {ops:?}");
        assert!(!ops.iter().any(|o| matches!(o, RenderOp::ClearScreen)));
    }

    #[test]
    fn short_gaps_between_changes_are_bridged_rather_than_skipped() {
        let mut c = Compositor::new(Size::new(20, 2), caps());
        let before = grid_with("aaaaaaaaaa", Size::new(20, 2));
        c.compose(&[(Rect::new(0, 0, 20, 2), &before)], &Chrome::default());
        c.diff();

        // Change columns 0 and 3, two cells apart.
        let after = grid_with("baabaaaaaa", Size::new(20, 2));
        c.compose(&[(Rect::new(0, 0, 20, 2), &after)], &Chrome::default());
        let ops = c.diff();
        let moves = ops.iter().filter(|o| matches!(o, RenderOp::MoveTo(_))).count();
        assert_eq!(moves, 1, "a two-cell gap is cheaper to overwrite than to seek past: {ops:?}");
    }

    #[test]
    fn long_gaps_are_skipped_with_a_cursor_move() {
        let mut c = Compositor::new(Size::new(60, 2), caps());
        let before = grid_with(&"a".repeat(50), Size::new(60, 2));
        c.compose(&[(Rect::new(0, 0, 60, 2), &before)], &Chrome::default());
        c.diff();

        let mut changed = "b".to_owned();
        changed.push_str(&"a".repeat(40));
        changed.push('b');
        let after = grid_with(&changed, Size::new(60, 2));
        c.compose(&[(Rect::new(0, 0, 60, 2), &after)], &Chrome::default());
        let ops = c.diff();
        let moves = ops.iter().filter(|o| matches!(o, RenderOp::MoveTo(_))).count();
        assert_eq!(moves, 2, "forty unchanged cells are worth a seek: {ops:?}");
    }

    #[test]
    fn overlays_are_drawn_over_the_panes() {
        let mut c = Compositor::new(Size::new(30, 5), caps());
        let g = grid_with("pane content here", Size::new(30, 5));
        let chrome =
            Chrome { overlays: vec![(0, "STATUS".into(), Cell::BLANK)], ..Chrome::default() };
        c.compose(&[(Rect::new(0, 0, 30, 5), &g)], &chrome);
        assert!(
            text_at(&c, 0).starts_with("STATUS"),
            "the status bar must win: {:?}",
            text_at(&c, 0)
        );
    }

    #[test]
    fn borders_are_drawn_with_corners() {
        let mut c = Compositor::new(Size::new(10, 4), caps());
        let g = grid_with("", Size::new(10, 4));
        let chrome = Chrome { borders: vec![(Rect::new(0, 0, 10, 4), true)], ..Chrome::default() };
        c.compose(&[(Rect::new(1, 1, 8, 2), &g)], &chrome);
        assert_eq!(c.back_buffer().get(0, 0).unwrap().text.as_char(), Some('\u{250C}'));
        assert_eq!(c.back_buffer().get(9, 0).unwrap().text.as_char(), Some('\u{2510}'));
        assert_eq!(c.back_buffer().get(0, 3).unwrap().text.as_char(), Some('\u{2514}'));
        assert_eq!(c.back_buffer().get(9, 3).unwrap().text.as_char(), Some('\u{2518}'));
    }

    #[test]
    fn a_degenerate_border_is_skipped_rather_than_drawn_wrong() {
        let mut c = Compositor::new(Size::new(10, 4), caps());
        let g = grid_with("", Size::new(10, 4));
        let chrome = Chrome { borders: vec![(Rect::new(0, 0, 1, 1), true)], ..Chrome::default() };
        c.compose(&[(Rect::new(0, 0, 10, 4), &g)], &chrome);
        // No panic, and no stray corner character.
        assert_eq!(c.back_buffer().get(0, 0).unwrap().text.as_char(), Some(' '));
    }

    #[test]
    fn resizing_forces_a_repaint() {
        let mut c = Compositor::new(Size::new(20, 5), caps());
        let g = grid_with("x", Size::new(20, 5));
        c.compose(&[(Rect::new(0, 0, 20, 5), &g)], &Chrome::default());
        c.diff();

        c.resize(Size::new(40, 10));
        assert_eq!(c.size(), Size::new(40, 10));
        let g2 = grid_with("x", Size::new(40, 10));
        c.compose(&[(Rect::new(0, 0, 40, 10), &g2)], &Chrome::default());
        let ops = c.diff();
        assert!(
            ops.iter().any(|o| matches!(o, RenderOp::ClearScreen)),
            "after a resize artm cannot know what is on screen"
        );
    }

    #[test]
    fn explicit_invalidation_forces_a_repaint() {
        let mut c = Compositor::new(Size::new(20, 5), caps());
        let g = grid_with("x", Size::new(20, 5));
        c.compose(&[(Rect::new(0, 0, 20, 5), &g)], &Chrome::default());
        c.diff();
        c.invalidate();
        c.compose(&[(Rect::new(0, 0, 20, 5), &g)], &Chrome::default());
        assert!(c.diff().iter().any(|o| matches!(o, RenderOp::ClearScreen)));
    }

    #[test]
    fn the_cursor_op_comes_last_so_it_is_not_moved_again() {
        let mut c = Compositor::new(Size::new(20, 5), caps());
        let g = grid_with("hi", Size::new(20, 5));
        c.compose(&[(Rect::new(0, 0, 20, 5), &g)], &Chrome::default());
        c.set_cursor(Pos::new(2, 0), artm_grid::CursorShape::Block, true);
        let ops = c.diff();
        assert!(matches!(ops.last(), Some(RenderOp::Cursor { .. })), "{ops:?}");
    }

    #[test]
    fn synchronized_output_wraps_the_op_list() {
        let caps = TermCaps { sync_output: true, ..TermCaps::minimal() };
        let mut c = Compositor::new(Size::new(20, 5), caps);
        let g = grid_with("hi", Size::new(20, 5));
        c.compose(&[(Rect::new(0, 0, 20, 5), &g)], &Chrome::default());
        let ops = c.diff();
        assert!(matches!(ops.first(), Some(RenderOp::SyncBegin)));
        assert!(matches!(ops.last(), Some(RenderOp::SyncEnd)));
    }

    #[test]
    fn a_pane_larger_than_its_rect_is_clipped() {
        let mut c = Compositor::new(Size::new(10, 3), caps());
        let g = grid_with("0123456789abcdef", Size::new(20, 5));
        c.compose(&[(Rect::new(0, 0, 10, 3), &g)], &Chrome::default());
        let row = text_at(&c, 0);
        assert_eq!(row, "0123456789", "content must not escape the rect");
    }

    #[test]
    fn writing_outside_the_screen_is_ignored() {
        let mut s = Screen::new(Size::new(5, 2));
        s.set(99, 99, Cell::BLANK);
        s.write_str(3, 0, "overflowing", Cell::BLANK);
        assert!(s.get(99, 99).is_none());
        assert_eq!(s.size(), Size::new(5, 2));
    }
}
