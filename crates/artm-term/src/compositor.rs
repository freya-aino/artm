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

    /// Restore the wide-cell invariant on one row: every `WIDE` cell is
    /// followed by a spacer, and every spacer follows a `WIDE` cell.
    ///
    /// Overwriting one half of a double-width glyph -- a border drawn over a
    /// pane's last column, a status overlay ending mid-glyph, a pane clipped
    /// through one -- leaves the other half alone. A lone `WIDE` is still
    /// drawn two columns wide by the terminal and pushes the rest of the row
    /// one column right; a lone spacer draws nothing and pulls it one left.
    /// The orphaned half becomes a blank in its own style, which is what a
    /// terminal shows when one half of a wide glyph is overwritten.
    ///
    /// One left-to-right pass over a fixed range: each step looks only at its
    /// neighbours and writes only its own cell.
    pub fn repair_wide_row(&mut self, row: u16) {
        if row >= self.size.rows {
            return;
        }
        let w = self.size.cols as usize;
        let start = row as usize * w;
        let Some(cells) = self.cells.get_mut(start..start + w) else { return };
        for i in 0..w {
            let cell = cells[i];
            let orphan = if cell.text.is_spacer() {
                i == 0 || !cells[i - 1].attrs.contains(artm_grid::Attrs::WIDE)
            } else if cell.attrs.contains(artm_grid::Attrs::WIDE) {
                cells.get(i + 1).is_none_or(|next| !next.text.is_spacer())
            } else {
                false
            };
            if orphan {
                cells[i] = blank_like(cell);
            }
        }
    }

    /// [`Self::repair_wide_row`] for every row.
    pub fn repair_wide(&mut self) {
        for row in 0..self.size.rows {
            self.repair_wide_row(row);
        }
    }

    /// Write a string at a position with a given style, clipped to the screen.
    ///
    /// **By grapheme cluster, and two columns for a double-width one**, which
    /// is what [`artm_grid::Grid::print`] does for a pane's own content and
    /// what [`crate::ansi`] already advances by. This counted `char`s and
    /// advanced one column each, so a status row containing a CJK session name
    /// or an emoji in an agent label was one column out from that point on --
    /// and the glyph it wrote was then re-encoded as two columns by the
    /// backend, overwriting the cell after it on the real terminal.
    ///
    /// A wide cluster with one column left at the right edge is dropped rather
    /// than halved: half a double-width glyph is not a glyph.
    pub fn write_str(&mut self, col: u16, row: u16, text: &str, style: Cell) {
        use unicode_segmentation::UnicodeSegmentation as _;
        use unicode_width::UnicodeWidthChar as _;
        let mut c = col;
        for g in text.graphemes(true) {
            let Some(base) = g.chars().find(|ch| ch.width().unwrap_or(0) > 0) else { continue };
            // Variation selectors decide the presentation and therefore the
            // width; see `artm::paint::cluster_width`, which this mirrors.
            let w = if g.contains('\u{fe0f}') {
                2
            } else if g.contains('\u{fe0e}') {
                1
            } else {
                base.width().unwrap_or(0)
            };
            if c.saturating_add(u16::try_from(w).unwrap_or(1)) > self.size.cols {
                break;
            }
            let mut cell = style;
            cell.text = artm_grid::CellText::from_char(base);
            if w == 2 {
                cell.attrs |= artm_grid::Attrs::WIDE;
            }
            self.set(c, row, cell);
            if w == 2 {
                self.set(
                    c.saturating_add(1),
                    row,
                    Cell { text: artm_grid::CellText::SPACER, ..style },
                );
            }
            c = c.saturating_add(u16::try_from(w).unwrap_or(1));
        }
        // The first and last cells written may have landed on half of a wide
        // glyph that was already here.
        self.repair_wide_row(row);
    }
}

/// A single-width blank carrying `cell`'s colours and attributes, for the half
/// of a wide glyph whose other half is gone.
fn blank_like(cell: Cell) -> Cell {
    let mut attrs = cell.attrs;
    attrs.remove(artm_grid::Attrs::WIDE);
    Cell { text: artm_grid::CellText::BLANK, attrs, ..cell }
}

/// A change to the styling of cells that are already composed.
///
/// Why a restyle rather than a cell write: a selection highlight has to keep
/// the glyphs *and* keep whatever colours the program in the pane chose for
/// them, because a highlight that repainted the text in one colour would erase
/// the syntax colouring of the thing being selected. So this says what to
/// change and leaves the rest alone.
///
/// `flip` is XORed into each cell's own attributes, which is what makes
/// [`Self::reverse`] theme-independent: it swaps whatever foreground and
/// background the cell already had instead of naming colours artm would have
/// to guess. It also composes correctly over a cell that is *already* reversed
/// — a selected cursor line comes back to normal video, which is what a
/// terminal's own selection does there too.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Restyle {
    /// Attributes to XOR into each cell's.
    pub flip: artm_grid::Attrs,
    /// A foreground to force, where the caller has one in mind.
    pub fg: Option<artm_grid::Color>,
    /// A background to force.
    pub bg: Option<artm_grid::Color>,
}

impl Restyle {
    /// Swap foreground and background: the selection highlight.
    #[must_use]
    pub const fn reverse() -> Self {
        Self { flip: artm_grid::Attrs::REVERSE, fg: None, bg: None }
    }

    /// Apply this to one cell.
    #[must_use]
    pub fn applied_to(self, mut cell: Cell) -> Cell {
        cell.attrs ^= self.flip;
        if let Some(fg) = self.fg {
            cell.fg = fg;
        }
        if let Some(bg) = self.bg {
            cell.bg = bg;
        }
        cell
    }
}

/// How heavy a frame's lines are drawn.
///
/// A *weight*, not a focus flag. The caller knows what focus means on its own
/// screen; this crate knows what a heavy line looks like. Handing it a `bool`
/// called `focused` would have put the first question in the second place, and
/// the next caller with two reasons to draw a heavy frame — a frame around the
/// pane an agent is waiting in, say — would have had to lie about focus to get
/// one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Weight {
    /// U+2500's set, in [`FrameStyle`]'s quiet colour.
    #[default]
    Light,
    /// U+2501's set, in its bright one.
    Heavy,
}

/// The colours frames are drawn in, one per [`Weight`].
///
/// Colour reinforces the weight rather than carrying the distinction alone:
/// the light and heavy sets differ in shape, so a frame still reads as focused
/// on a terminal whose palette has been recoloured into indistinguishability,
/// and the colour makes it read at a glance on one that has not.
///
/// The caller's choice rather than this crate's, because which hue a frame
/// should be is a question about the product drawing it. The default is the
/// terminal's own grey and blue; artm's screens use [`Self::branded`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameStyle {
    pub light: artm_grid::Color,
    pub light_attrs: artm_grid::Attrs,
    pub heavy: artm_grid::Color,
    pub heavy_attrs: artm_grid::Attrs,
}

impl Default for FrameStyle {
    fn default() -> Self {
        Self {
            light: artm_grid::Color::indexed(8),
            light_attrs: artm_grid::Attrs::empty(),
            heavy: artm_grid::Color::indexed(4),
            heavy_attrs: artm_grid::Attrs::empty(),
        }
    }
}

impl FrameStyle {
    /// Frames in artm's own colours: focus in the accent, the rest in the
    /// accent's muted family.
    #[must_use]
    pub const fn branded(brand: crate::Brand) -> Self {
        Self {
            light: brand.chrome,
            light_attrs: brand.chrome_attrs,
            heavy: brand.accent,
            heavy_attrs: artm_grid::Attrs::empty(),
        }
    }

    /// A blank cell styled as a line of this weight.
    #[must_use]
    pub fn cell(self, weight: Weight) -> Cell {
        let (fg, attrs) = match weight {
            Weight::Light => (self.light, self.light_attrs),
            Weight::Heavy => (self.heavy, self.heavy_attrs),
        };
        Cell { fg, attrs, ..Cell::BLANK }
    }
}

/// One outlined pane: where it is, how heavy its lines are, what it is called.
#[derive(Debug, Clone, Default)]
pub struct Frame {
    /// The frame's own rect — the outline, not the content inside it. Two
    /// frames that share a column overlap here by exactly that column, and
    /// their lines join rather than doubling.
    pub rect: Rect,
    pub weight: Weight,
    /// A label for the top edge, if there is one.
    pub title: Option<String>,
}

impl Frame {
    /// A frame of this rect and weight, with no title.
    #[must_use]
    pub const fn new(rect: Rect, weight: Weight) -> Self {
        Self { rect, weight, title: None }
    }

    /// The same frame, titled.
    #[must_use]
    pub fn titled(mut self, title: impl Into<String>) -> Self {
        self.title = Some(title.into());
        self
    }

    /// The part of the rect the pane's own content gets: the inside.
    ///
    /// A rect too small to hold an outline keeps all of it, because such a
    /// rect is drawn *without* a frame rather than with half of one.
    #[must_use]
    pub const fn content_of(rect: Rect) -> Rect {
        if rect.w < 2 || rect.h < 2 {
            return rect;
        }
        Rect::new(rect.x + 1, rect.y + 1, rect.w - 2, rect.h - 2)
    }
}

/// Which way the line through a border cell continues.
///
/// This is the whole of how three panes meeting a divider come out right. Each
/// frame records, for each cell of its own outline, the directions its line
/// leaves that cell in; the records are OR-ed together across every frame; and
/// the glyph is chosen from the four booleans **at the end**. A T-junction is
/// then not a case anybody wrote down — it is what `up | down | right` spells.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct Arms {
    up: bool,
    down: bool,
    left: bool,
    right: bool,
    /// Set by any frame meeting this cell that asked for [`Weight::Heavy`].
    /// A junction between a focused frame and an unfocused one is drawn heavy:
    /// the alternative is a focused frame with a light notch in it.
    heavy: bool,
}

impl Arms {
    const fn weight(self) -> Weight {
        if self.heavy { Weight::Heavy } else { Weight::Light }
    }

    /// The box-drawing glyph for this set of arms.
    ///
    /// One table, read twice: each arm pattern names its light glyph and its
    /// heavy one, and the weight picks a side. Two tables would be two places
    /// to get U+2534 wrong.
    ///
    /// The light and heavy sets are laid out identically in the Unicode
    /// box-drawing block — `─ │ ┌ ┐ └ ┘ ├ ┤ ┬ ┴ ┼` and their doubled-stroke
    /// twins — and the one-armed stubs live together at U+2574. A single arm
    /// is a real case here and not a defensive one: it is what a frame drawn
    /// beside the screen's own edge leaves behind.
    /// The same junction in ASCII, for a terminal that cannot draw the box
    /// drawing block.
    ///
    /// **Three characters for sixteen junctions**, and that is the honest
    /// answer rather than a poor one: `-`, `|` and `+` is what every ASCII box
    /// has ever been drawn with, the weight distinction goes (there is no bold
    /// `-`), and a reader gets a frame instead of a row of replacement boxes.
    /// Focus is still carried, by colour, which `Arms::weight` already decides.
    const fn ascii_glyph(self) -> char {
        match (self.up, self.down, self.left, self.right) {
            (false, false, false, false) => ' ',
            // A vertical run, and a stub of one.
            (true, true, false, false)
            | (true, false, false, false)
            | (false, true, false, false) => '|',
            // A horizontal run, and a stub of one.
            (false, false, true, true)
            | (false, false, true, false)
            | (false, false, false, true) => '-',
            // Everything that turns or meets.
            _ => '+',
        }
    }

    const fn glyph(self) -> char {
        let (light, heavy) = match (self.up, self.down, self.left, self.right) {
            (false, false, false, false) => (' ', ' '),
            // Stubs: one arm only.
            (true, false, false, false) => ('\u{2575}', '\u{2579}'),
            (false, true, false, false) => ('\u{2577}', '\u{257b}'),
            (false, false, true, false) => ('\u{2574}', '\u{2578}'),
            (false, false, false, true) => ('\u{2576}', '\u{257a}'),
            // Straights.
            (true, true, false, false) => ('\u{2502}', '\u{2503}'),
            (false, false, true, true) => ('\u{2500}', '\u{2501}'),
            // Corners.
            (false, true, false, true) => ('\u{250c}', '\u{250f}'),
            (false, true, true, false) => ('\u{2510}', '\u{2513}'),
            (true, false, false, true) => ('\u{2514}', '\u{2517}'),
            (true, false, true, false) => ('\u{2518}', '\u{251b}'),
            // Tees.
            (true, true, false, true) => ('\u{251c}', '\u{2523}'),
            (true, true, true, false) => ('\u{2524}', '\u{252b}'),
            (false, true, true, true) => ('\u{252c}', '\u{2533}'),
            (true, false, true, true) => ('\u{2534}', '\u{253b}'),
            // And the cross.
            (true, true, true, true) => ('\u{253c}', '\u{254b}'),
        };
        match self.weight() {
            Weight::Light => light,
            Weight::Heavy => heavy,
        }
    }
}

/// Decoration drawn around and over the panes.
#[derive(Debug, Clone, Default)]
pub struct Chrome {
    /// `(row, text, style)` lines drawn last, such as the status bar.
    pub overlays: Vec<(u16, String, Cell)>,
    /// The panes' own outlines. Adjacent frames share a column and join.
    pub borders: Vec<Frame>,
}

/// What one call to [`Compositor::encode`] cost.
///
/// Three of the four numbers in [`crate::render_prof`]; the fourth, bytes
/// emitted, belongs to the backend because only the backend knows it. Public so
/// a test can assert the figures the profiler reports are the figures the diff
/// actually produced, rather than reading them back out of a log.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FrameStats {
    /// Cells the diff looked at. The screen's area, on any frame that was not
    /// short-circuited.
    pub scanned_cells: u64,
    /// Cells the diff decided to write, including the short matching runs it
    /// bridged rather than paying a cursor move to skip.
    pub changed_cells: u64,
    /// Run-length runs those cells compressed into. The fragmentation: forty
    /// single-cell changes and one forty-cell change have the same
    /// `changed_cells` and nothing like the same cost.
    pub changed_runs: u64,
}

impl FrameStats {
    /// Hand these to the profiler.
    ///
    /// A no-op when it is off — see [`crate::render_prof::count`] — so this is
    /// called unconditionally rather than behind a test the caller has to
    /// remember.
    pub fn report(self) {
        use crate::render_prof::{CHANGED_CELLS, CHANGED_RUNS, SCANNED_CELLS, count};
        count(SCANNED_CELLS, self.scanned_cells);
        count(CHANGED_CELLS, self.changed_cells);
        count(CHANGED_RUNS, self.changed_runs);
    }
}

/// Composes frames and diffs them.
#[derive(Debug)]
pub struct Compositor {
    /// What the terminal is currently showing.
    front: Screen,
    /// What it should show.
    back: Screen,
    caps: TermCaps,
    /// Repaint every cell on the next diff, because what the front buffer says
    /// is on the screen cannot be relied on.
    repaint: bool,
    /// Erase the screen before that repaint. Strictly stronger than
    /// [`Self::repaint`] and strictly rarer: see [`Compositor::invalidate`].
    clear: bool,
    cursor: Option<(Pos, artm_grid::CursorShape, bool)>,
    /// The cursor the terminal was last told about, as of the last
    /// [`Compositor::commit`]. A frame that draws no cells and leaves the
    /// cursor as it was says nothing, so an idle tick costs no write.
    shown_cursor: Option<(Pos, artm_grid::CursorShape, bool)>,
    /// What colour the frames are drawn in. See [`FrameStyle`].
    frames: FrameStyle,
}

impl Compositor {
    #[must_use]
    pub fn new(size: Size, caps: TermCaps) -> Self {
        Self {
            front: Screen::new(size),
            back: Screen::new(size),
            caps,
            repaint: true,
            clear: true,
            cursor: None,
            shown_cursor: None,
            frames: FrameStyle::default(),
        }
    }

    /// What the terminal can do, as this compositor was told.
    #[must_use]
    pub const fn caps(&self) -> TermCaps {
        self.caps
    }

    /// Draw frames in these colours from the next `compose` on.
    ///
    /// A setting rather than a field of [`Chrome`], because it changes when
    /// the terminal's appearance does and not with every frame.
    pub fn set_frame_style(&mut self, style: FrameStyle) {
        self.frames = style;
    }

    #[must_use]
    pub const fn size(&self) -> Size {
        self.back.size()
    }

    /// Take a new size, and repaint at it **without clearing**.
    ///
    /// A resize is the one case where artm knows exactly what it is about to
    /// put on every cell of the screen, because every cell is about to be
    /// written: the front buffer is a different shape, so nothing in it matches
    /// and the repaint is total. An erase before a total repaint adds nothing
    /// except the one frame in which the screen is blank — which, on a terminal
    /// being dragged by its corner, is the flicker. A resize repaints; it does
    /// not blank.
    pub fn resize(&mut self, size: Size) {
        self.front.resize(size);
        self.back.resize(size);
        self.repaint = true;
    }

    /// Force the next diff to erase the screen and repaint everything.
    ///
    /// The honest answer whenever something **other than artm** may have
    /// written to this terminal: a reattach, or a resync following dropped
    /// deltas. The erase is what distinguishes it from [`Self::resize`] — a
    /// repaint covers every cell artm believes it owns, and only an erase
    /// covers what somebody else left there.
    pub fn invalidate(&mut self) {
        self.repaint = true;
        self.clear = true;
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

        self.draw_frames(&chrome.borders);

        // Overlays last, so the status bar is never covered by a pane.
        for (row, text, style) in &chrome.overlays {
            self.back.write_str(0, *row, text, *style);
        }
        // A pane clipped through a wide glyph, or a border drawn over half of
        // one, leaves the other half orphaned.
        self.back.repair_wide();
    }

    /// Draw every frame as one set of lines.
    ///
    /// In three passes, and the order is the whole argument:
    ///
    /// 1. **Map.** Every frame records which way its line continues out of each
    ///    of its own border cells. Records from different frames are OR-ed
    ///    together, so the column two side-by-side panes share collects arms
    ///    from both.
    /// 2. **Resolve.** Each mapped cell's four booleans choose a glyph. This is
    ///    where a junction stops being a special case: the cell where a divider
    ///    meets the top edge of three panes has `left | right | down` and comes
    ///    out as a tee because that is what the table says, not because
    ///    anything here noticed three panes.
    /// 3. **Title.** The labels go on last, each clipped to its own frame's
    ///    budget first, so a long title can never push a corner off the end of
    ///    the edge it rides.
    ///
    /// A frame whose rect cannot hold an outline — fewer than two columns or
    /// two rows — contributes nothing at all. Half a frame is worse than none:
    /// a lone `│` in a one-column rect reads as a divider that is not there.
    fn draw_frames(&mut self, frames: &[Frame]) {
        let mut arms: std::collections::BTreeMap<(u16, u16), Arms> =
            std::collections::BTreeMap::new();
        for frame in frames {
            Self::map_frame(frame, &mut arms);
        }
        let unicode = self.caps.unicode;
        for ((col, row), a) in &arms {
            let mut cell = Cell::BLANK;
            // ASCII where the terminal cannot draw the other one: the frame is
            // the second thing after the status glyphs that degrades to
            // replacement boxes on a Linux VT. See `TermCaps::unicode`.
            cell.text =
                artm_grid::CellText::from_char(if unicode { a.glyph() } else { a.ascii_glyph() });
            let styled = self.frames.cell(a.weight());
            cell.fg = styled.fg;
            cell.attrs = styled.attrs;
            self.back.set(*col, *row, cell);
        }
        for frame in frames {
            self.draw_title(frame);
        }
    }

    /// Record one frame's arms into the shared map.
    fn map_frame(frame: &Frame, arms: &mut std::collections::BTreeMap<(u16, u16), Arms>) {
        let rect = frame.rect;
        if rect.w < 2 || rect.h < 2 {
            return;
        }
        let right = rect.x + rect.w - 1;
        let bottom = rect.y + rect.h - 1;
        let heavy = matches!(frame.weight, Weight::Heavy);
        // A horizontal run continues sideways towards the next cell of the same
        // edge; a vertical one continues up and down its own side. A corner is
        // the cell that is on both, which is why nothing here draws one.
        for col in rect.x..=right {
            for row in [rect.y, bottom] {
                let a = arms.entry((col, row)).or_default();
                a.left |= col > rect.x;
                a.right |= col < right;
                a.heavy |= heavy;
            }
        }
        for row in rect.y..=bottom {
            for col in [rect.x, right] {
                let a = arms.entry((col, row)).or_default();
                a.up |= row > rect.y;
                a.down |= row < bottom;
                a.heavy |= heavy;
            }
        }
    }

    /// Write one frame's title along its top edge.
    ///
    /// Padded as `" {} "`, so the rule never touches the text and the title
    /// reads as a label on the line rather than as part of it. The text is
    /// budgeted at `width - 4` columns — the two pad spaces and the two corners
    /// — and **clipped to that budget before anything is drawn**, so the clip
    /// is a decision about the title rather than a corner the title happened to
    /// survive. Below five columns there is no budget left and the title is
    /// dropped entirely: one letter between two spaces says less than the line
    /// it would break.
    ///
    /// Drawn in the frame's own colour, because a title is part of the frame.
    /// A pane whose outline is heavy and whose name is dim would be saying two
    /// things about the same pane.
    fn draw_title(&mut self, frame: &Frame) {
        let rect = frame.rect;
        let Some(title) = frame.title.as_deref() else { return };
        if rect.w < 5 || rect.h < 2 || title.is_empty() {
            return;
        }
        let budget = usize::from(rect.w - 4);
        let clipped: String = title.chars().take(budget).collect();
        let style = self.frames.cell(frame.weight);
        self.back.write_str(rect.x + 1, rect.y, &format!(" {clipped} "), style);
    }

    /// Write a caller's own cells into a rect of the frame just composed.
    ///
    /// `cells` is row-major and `rect.w * rect.h` long; a short slice draws as
    /// far as it reaches, and anything past the screen's edge or the rect's own
    /// is dropped rather than wrapping.
    ///
    /// This and [`Self::restyle`] are the seam this compositor did not have.
    /// Everything it drew used to come from a `Grid`, which left a caller with
    /// text of its own two options: `Chrome::overlays`, which writes at column
    /// zero and is therefore no use to a pane starting at column 24, or a whole
    /// terminal emulator per text pane — which is what
    /// `crates/artm/src/paint.rs` does, and says so, and names this as the
    /// change that would delete it.
    ///
    /// Call it **after** `compose` and **before** `diff`: `compose` clears the
    /// back buffer, and `diff` adopts it. That ordering is the whole contract,
    /// and it is why these are methods rather than more fields on [`Chrome`] —
    /// a caller that wants its cells under the status bar composes first, and
    /// one that wants them over a border patches after. Nothing here guesses.
    pub fn patch(&mut self, rect: Rect, cells: &[Cell]) {
        for row in 0..rect.h {
            for col in 0..rect.w {
                let i = usize::from(row) * usize::from(rect.w) + usize::from(col);
                let Some(cell) = cells.get(i) else { break };
                self.back.set(rect.x.saturating_add(col), rect.y.saturating_add(row), *cell);
            }
        }
        // A patch can begin or end on half of a wide glyph, either its own or
        // one already composed there, and can be clipped through one.
        for row in rect.y..rect.y.saturating_add(rect.h) {
            self.back.repair_wide_row(row);
        }
    }

    /// Draw one styled line into the frame just composed.
    ///
    /// The seam for an interface that composes its own screen rather than
    /// mirroring a pane's grid — `artm-agent`'s chat, the client's sidebar.
    /// `Chrome::overlays` already does this for a whole row in **one** style,
    /// which is enough for a status bar and not enough for anything with
    /// structure in it: a row whose marker is coloured and whose text is not is
    /// two styles, and a row of output behind a dim rail is two more.
    ///
    /// Called after [`Self::compose`], because that clears the back buffer.
    pub fn draw_line(&mut self, col: u16, row: u16, line: &crate::line::StyledLine) {
        line.write_into(&mut self.back, col, row);
    }

    /// Restyle every cell in a rect of the frame just composed.
    ///
    /// The glyphs are kept; see [`Restyle`] for why that is the point. Out-of
    /// -bounds columns and rows are skipped, so a caller may hand over a rect
    /// that hangs off the screen — which a selection dragged past the last row
    /// routinely does — without clipping it first.
    ///
    /// A region of any shape is a set of rects, which is how a text selection's
    /// three parts (the tail of its first row, the block between, the head of
    /// its last) reach this: as three calls. That keeps the shape of a
    /// *selection* in the client that has one and out of a compositor that
    /// should not need to know what text selection means.
    pub fn restyle(&mut self, rect: Rect, edit: Restyle) {
        for row in rect.y..rect.y.saturating_add(rect.h) {
            for col in rect.x..rect.x.saturating_add(rect.w) {
                if let Some(cell) = self.back.get(col, row) {
                    self.back.set(col, row, edit.applied_to(cell));
                }
            }
        }
    }

    /// Where the cursor should end up.
    pub fn set_cursor(&mut self, pos: Pos, shape: artm_grid::CursorShape, visible: bool) {
        self.cursor = Some((pos, shape, visible));
    }

    /// Produce the minimal ops to turn the front buffer into the back buffer, and
    /// adopt the back buffer as the new front.
    ///
    /// [`Self::encode`] then [`Self::commit`]. A caller that writes the ops to
    /// something that can fail should call the two itself, in that order, with
    /// the write in between — see `encode`'s own note for why.
    pub fn diff(&mut self) -> Vec<RenderOp> {
        let ops = self.encode();
        if !ops.is_empty() {
            self.commit();
        }
        ops
    }

    /// The ops that would bring the screen up to date, **changing nothing**.
    ///
    /// Split from [`Self::commit`] because the baseline must not move until the
    /// bytes have landed. A single `diff` adopted the composed frame as the new
    /// front buffer and then handed its caller the ops; if the write then
    /// failed — a full pipe, an ssh link that went away mid-frame — artm had
    /// recorded a screen that was never drawn, and every later frame diffed
    /// against it. The visible result is a screen missing exactly the cells of
    /// the frame that failed, forever, because nothing will ever ask for them
    /// again. Encoding is idempotent, so a caller that fails to write may
    /// simply not commit and try the same frame again.
    #[must_use]
    pub fn encode(&self) -> Vec<RenderOp> {
        let _timer = crate::render_prof::timer(crate::render_prof::ENCODE);
        let (ops, stats) = self.encode_with_stats();
        stats.report();
        ops
    }

    /// [`Self::encode`], and what the diff cost to produce.
    ///
    /// The numbers behind
    /// [`render_prof`](crate::render_prof) in a form a test can assert on
    /// directly, because a profiler whose figures are only ever read out of a
    /// log is a profiler nobody can check. They are gathered unconditionally:
    /// see that module for why none of them needs a per-cell counter and why a
    /// branch in the inner loop would cost more than it saved.
    #[must_use]
    pub fn encode_with_stats(&self) -> (Vec<RenderOp>, FrameStats) {
        let mut stats = FrameStats::default();
        let mut ops = Vec::new();
        if self.caps.sync_output {
            ops.push(RenderOp::SyncBegin);
        }
        if self.clear {
            ops.push(RenderOp::ClearScreen);
        }

        let size = self.back.size();
        for row in 0..size.rows {
            let back = self.back.row(row);
            // A repaint writes every cell of every row, blanks included,
            // because what is on the screen is not known: after a resize the
            // terminal has reflowed or truncated whatever was there, and a
            // repaint that skipped the cells artm wants *empty* would leave
            // that wreckage showing. Writing the blanks is what makes this a
            // repaint rather than an erase — the cells are covered, and never
            // uncovered first.
            if self.repaint {
                let runs = Self::runs_of(back);
                stats.scanned_cells += back.len() as u64;
                stats.changed_cells += back.len() as u64;
                stats.changed_runs += runs.len() as u64;
                ops.push(RenderOp::MoveTo(Pos::new(0, row)));
                ops.push(RenderOp::Cells(runs));
                continue;
            }
            stats.scanned_cells += back.len() as u64;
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
                // Never split a wide glyph across a span boundary. A span that
                // starts on a spacer would move the cursor to it and draw
                // nothing there, so the next cell landed one column left; one
                // that ends on a wide cell is fine only if its spacer is not
                // also new. Widen by one either way: `start` only ever moves
                // back and `end` only forward, so `col = end` still advances.
                let start =
                    if start > 0 && back[start].text.is_spacer() { start - 1 } else { start };
                let end = if end < back.len()
                    && back[end - 1].attrs.contains(artm_grid::Attrs::WIDE)
                    && back[end].text.is_spacer()
                {
                    end + 1
                } else {
                    end
                };

                let Ok(start_col) = u16::try_from(start) else { break };
                let runs = Self::runs_of(&back[start..end]);
                // One add per span, not per cell: a quiet frame has no spans
                // and a busy one has a few dozen.
                stats.changed_cells += (end - start) as u64;
                stats.changed_runs += runs.len() as u64;
                ops.push(RenderOp::MoveTo(Pos::new(start_col, row)));
                ops.push(RenderOp::Cells(runs));
                col = end;
            }
        }

        // Writing cells moves the terminal's cursor, so after any it is put
        // back; otherwise only a cursor that changed is worth a write. It was
        // sent every frame, which made every idle tick with a cursor on screen
        // a frame — and once a frame with *no* cursor began hiding it (rather
        // than leaving the last one where it was), every idle tick at all.
        let drew = ops.iter().any(|o| !matches!(o, RenderOp::SyncBegin));
        if let Some((pos, shape, visible)) = self.cursor
            && (drew || self.cursor != self.shown_cursor)
        {
            ops.push(RenderOp::Cursor { pos, shape, visible });
        }
        if self.caps.sync_output {
            ops.push(RenderOp::SyncEnd);
        }

        // Nothing changed: drop the sync wrapper rather than presenting an empty
        // frame, which would still cost a write.
        if ops.iter().all(|o| matches!(o, RenderOp::SyncBegin | RenderOp::SyncEnd)) {
            return (Vec::new(), stats);
        }
        (ops, stats)
    }

    /// A span of cells as run-length pairs.
    fn runs_of(cells: &[Cell]) -> Vec<Run> {
        let mut runs: Vec<Run> = Vec::new();
        for cell in cells {
            match runs.last_mut() {
                Some(last) if last.cell == *cell && last.len < u16::MAX => last.len += 1,
                _ => runs.push(Run::new(1, *cell)),
            }
        }
        runs
    }

    /// Adopt the composed frame as what the terminal is showing.
    ///
    /// Called once the ops from [`Self::encode`] have actually been written.
    /// Until it is called the compositor still believes the previous frame is
    /// on screen, which is exactly the belief a failed write leaves true.
    pub fn commit(&mut self) {
        self.repaint = false;
        self.clear = false;
        self.shown_cursor = self.cursor;
        std::mem::swap(&mut self.front, &mut self.back);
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

    /// The four numbers the profiler reports have to be the four numbers the
    /// diff produced, and a figure read back out of a log cannot be checked
    /// against anything. So they are asserted here, against a diff whose answer
    /// is countable by hand.
    ///
    /// The frame: an 80x4 screen showing `"hello world"`, then the same screen
    /// with the word made plural. Four rows of eighty is 320 cells scanned
    /// whichever frame it is, and the three figures either side of that are
    /// what separate a working diff from a broken one.
    #[test]
    fn the_four_counters_report_what_they_claim_for_a_known_diff() {
        /// `changed_cells` and `changed_runs` as the emitted ops say they are,
        /// which is the cross-check: the counters must measure the work rather
        /// than a number that happens to be near it.
        fn from_ops(ops: &[RenderOp]) -> (u64, u64) {
            let mut cells = 0;
            let mut runs = 0;
            for op in ops {
                if let RenderOp::Cells(r) = op {
                    cells += r.iter().map(|run| u64::from(run.len)).sum::<u64>();
                    runs += r.len() as u64;
                }
            }
            (cells, runs)
        }

        let size = Size::new(80, 4);
        let mut c = Compositor::new(size, caps());
        let before = grid_with("hello world", size);
        c.compose(&[(Rect::new(0, 0, 80, 4), &before)], &Chrome::default());

        // The first frame is a repaint, so every cell of every row is written:
        // changed is scanned. The runs are countable by hand — row 0 is
        // `h e ll o ␣ w o r l d` and then one run of 69 blanks, so eleven, and
        // each of the three blank rows below it is one run of eighty.
        let (ops, repaint) = c.encode_with_stats();
        assert_eq!(repaint.scanned_cells, 320);
        assert_eq!(repaint.changed_cells, 320, "a repaint writes the blanks too");
        assert_eq!(repaint.changed_runs, 14, "11 + 1 + 1 + 1");
        assert_eq!(from_ops(&ops), (repaint.changed_cells, repaint.changed_runs));
        c.commit();

        // One cell on one row of four. `end` advances only past a cell known to
        // differ, so the three matching blanks the scan looked at past the `s`
        // are not written: one changed cell, one run.
        let after = grid_with("hello worlds", size);
        c.compose(&[(Rect::new(0, 0, 80, 4), &after)], &Chrome::default());
        let (ops, edit) = c.encode_with_stats();
        assert_eq!(edit, FrameStats { scanned_cells: 320, changed_cells: 1, changed_runs: 1 });
        assert_eq!(from_ops(&ops), (1, 1));
        c.commit();

        // And a still screen: scanned in full, nothing written. That ratio is
        // what the profiler exists to put in front of somebody.
        c.compose(&[(Rect::new(0, 0, 80, 4), &after)], &Chrome::default());
        let (ops, still) = c.encode_with_stats();
        assert!(ops.is_empty());
        assert_eq!(still, FrameStats { scanned_cells: 320, changed_cells: 0, changed_runs: 0 });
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

    fn glyph_at(c: &Compositor, col: u16, row: u16) -> Option<char> {
        c.back_buffer().get(col, row).and_then(|cell| cell.text.as_char())
    }

    #[test]
    fn borders_are_drawn_with_corners() {
        let mut c = Compositor::new(Size::new(10, 4), caps());
        let g = grid_with("", Size::new(10, 4));
        let chrome = Chrome {
            borders: vec![Frame::new(Rect::new(0, 0, 10, 4), Weight::Heavy)],
            ..Chrome::default()
        };
        c.compose(&[(Rect::new(1, 1, 8, 2), &g)], &chrome);
        assert_eq!(glyph_at(&c, 0, 0), Some('\u{250f}'));
        assert_eq!(glyph_at(&c, 9, 0), Some('\u{2513}'));
        assert_eq!(glyph_at(&c, 0, 3), Some('\u{2517}'));
        assert_eq!(glyph_at(&c, 9, 3), Some('\u{251b}'));
    }

    /// Two panes side by side draw **one** edge between them, and the cells
    /// where that edge meets their top and bottom edges are tees. Drawn as two
    /// independent boxes this is `┐┌` on one row, which reads as a gap between
    /// the panes rather than a divider shared by them.
    #[test]
    fn two_frames_sharing_a_column_join_at_their_corners() {
        let mut c = Compositor::new(Size::new(20, 4), caps());
        let chrome = Chrome {
            borders: vec![
                Frame::new(Rect::new(0, 0, 11, 4), Weight::Light),
                // Starts on the left frame's last column: one column, shared.
                Frame::new(Rect::new(10, 0, 10, 4), Weight::Light),
            ],
            ..Chrome::default()
        };
        c.compose(&[], &chrome);
        assert_eq!(glyph_at(&c, 10, 0), Some('\u{252c}'), "the top of the shared divider is a tee");
        assert_eq!(glyph_at(&c, 10, 1), Some('\u{2502}'), "and the divider itself is one line");
        assert_eq!(glyph_at(&c, 10, 3), Some('\u{2534}'), "and the bottom is the other tee");
        assert_eq!(glyph_at(&c, 0, 0), Some('\u{250c}'), "the outer corners are still corners");
        assert_eq!(glyph_at(&c, 19, 3), Some('\u{2518}'));
    }

    /// The case the connectivity map exists for: a full-height pane on the left
    /// and two stacked on the right, all three meeting one divider. Nothing in
    /// this module knows what three panes are — the cell simply collects
    /// `up`, `down` and `right` and the table spells `├`.
    #[test]
    fn three_panes_meeting_a_divider_come_out_as_a_tee_with_no_special_case() {
        let mut c = Compositor::new(Size::new(20, 9), caps());
        let chrome = Chrome {
            borders: vec![
                Frame::new(Rect::new(0, 0, 11, 9), Weight::Light),
                Frame::new(Rect::new(10, 0, 10, 5), Weight::Light),
                // Shares the lower frame's top row with the upper one's bottom.
                Frame::new(Rect::new(10, 4, 10, 5), Weight::Light),
            ],
            ..Chrome::default()
        };
        c.compose(&[], &chrome);
        assert_eq!(
            glyph_at(&c, 10, 4),
            Some('\u{251c}'),
            "left pane's divider, and two right-hand panes meeting it"
        );
        assert_eq!(glyph_at(&c, 19, 4), Some('\u{2524}'), "and the far end is the mirror of it");
        assert_eq!(glyph_at(&c, 15, 4), Some('\u{2500}'), "with one horizontal run between them");
    }

    /// Weight is shape first and colour second, so a focused pane is still
    /// recognisable where the palette is not. A test that only asserted the
    /// colour would pass against a frame drawn in one weight throughout.
    #[test]
    fn focus_changes_the_weight_of_the_line_and_not_only_its_colour() {
        let mut c = Compositor::new(Size::new(12, 3), caps());
        let chrome = Chrome {
            borders: vec![Frame::new(Rect::new(0, 0, 12, 3), Weight::Light)],
            ..Chrome::default()
        };
        c.compose(&[], &chrome);
        assert_eq!(glyph_at(&c, 1, 0), Some('\u{2500}'), "unfocused is the light set");
        assert_eq!(c.back_buffer().get(1, 0).unwrap().fg, artm_grid::Color::indexed(8));

        let chrome = Chrome {
            borders: vec![Frame::new(Rect::new(0, 0, 12, 3), Weight::Heavy)],
            ..Chrome::default()
        };
        c.compose(&[], &chrome);
        assert_eq!(glyph_at(&c, 1, 0), Some('\u{2501}'), "focused is the heavy set");
        assert_eq!(glyph_at(&c, 0, 1), Some('\u{2503}'), "on both axes");
        assert_eq!(c.back_buffer().get(1, 0).unwrap().fg, artm_grid::Color::indexed(4));
    }

    /// A caller's frame style colours the lines and the titles alike, attrs
    /// included: a dimmed fallback that lost its `DIM` would be a quiet frame
    /// drawn at full strength.
    #[test]
    fn a_frame_style_colours_the_lines_and_the_titles() {
        let style = FrameStyle {
            light: artm_grid::Color::DEFAULT,
            light_attrs: artm_grid::Attrs::DIM,
            heavy: artm_grid::Color::rgb(0x45, 0xC3, 0xB0),
            heavy_attrs: artm_grid::Attrs::empty(),
        };
        let mut c = Compositor::new(Size::new(30, 3), caps());
        c.set_frame_style(style);
        let chrome = Chrome {
            borders: vec![
                Frame::new(Rect::new(0, 0, 15, 3), Weight::Light).titled("tree"),
                Frame::new(Rect::new(14, 0, 16, 3), Weight::Heavy).titled("view"),
            ],
            ..Chrome::default()
        };
        c.compose(&[], &chrome);
        let at = |col| c.back_buffer().get(col, 0).unwrap();
        assert!(at(1).attrs.contains(artm_grid::Attrs::DIM), "light rule keeps its DIM");
        assert!(at(3).attrs.contains(artm_grid::Attrs::DIM), "and so does its title");
        assert_eq!(at(17).fg, style.heavy, "the heavy title takes the heavy colour");
        assert_eq!(at(28).fg, style.heavy, "and so does its rule");
    }

    /// A junction between a focused frame and an unfocused one is drawn heavy.
    /// The alternative is a focused frame with a light notch in the middle of
    /// its own edge, which reads as a rendering fault rather than as a
    /// boundary.
    #[test]
    fn a_junction_between_a_focused_frame_and_an_unfocused_one_is_drawn_heavy() {
        let mut c = Compositor::new(Size::new(20, 4), caps());
        let chrome = Chrome {
            borders: vec![
                Frame::new(Rect::new(0, 0, 11, 4), Weight::Light),
                Frame::new(Rect::new(10, 0, 10, 4), Weight::Heavy),
            ],
            ..Chrome::default()
        };
        c.compose(&[], &chrome);
        assert_eq!(glyph_at(&c, 10, 1), Some('\u{2503}'), "the shared column belongs to focus");
        assert_eq!(glyph_at(&c, 1, 1), Some(' '), "and the light frame's inside is empty");
        assert_eq!(glyph_at(&c, 0, 1), Some('\u{2502}'), "its own far side stays light");
    }

    /// A title is a label on the line, not part of it, so the padding is the
    /// point: `─ name ─` rather than `─name─`.
    #[test]
    fn a_title_rides_the_top_edge_with_the_rule_held_off_it() {
        let mut c = Compositor::new(Size::new(20, 3), caps());
        let chrome = Chrome {
            borders: vec![Frame::new(Rect::new(0, 0, 20, 3), Weight::Light).titled("agents")],
            ..Chrome::default()
        };
        c.compose(&[], &chrome);
        assert_eq!(
            text_at(&c, 0),
            "\u{250c} agents \u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2510}"
        );
        assert_eq!(
            c.back_buffer().get(2, 0).unwrap().fg,
            artm_grid::Color::indexed(8),
            "a title is part of the frame and is drawn in its colour"
        );
    }

    /// A title longer than its edge must lose its own tail rather than a
    /// corner: a frame with one end missing reads as a broken pane, where a
    /// shortened name reads as a shortened name.
    #[test]
    fn a_title_is_clipped_to_four_columns_short_of_the_frame_and_dropped_below_five() {
        let mut c = Compositor::new(Size::new(20, 3), caps());
        let chrome = Chrome {
            borders: vec![
                Frame::new(Rect::new(0, 0, 9, 3), Weight::Light).titled("a very long pane name"),
            ],
            ..Chrome::default()
        };
        c.compose(&[], &chrome);
        assert_eq!(text_at(&c, 0), "\u{250c} a ver \u{2510}", "nine columns budgets five");
        assert_eq!(glyph_at(&c, 8, 0), Some('\u{2510}'), "the corner survives the title");

        for w in 2..5u16 {
            let mut c = Compositor::new(Size::new(20, 3), caps());
            let chrome = Chrome {
                borders: vec![Frame::new(Rect::new(0, 0, w, 3), Weight::Light).titled("name")],
                ..Chrome::default()
            };
            c.compose(&[], &chrome);
            let row = text_at(&c, 0);
            assert!(
                !row.contains('n') && !row.contains('a'),
                "below five columns the title is dropped entirely, not shortened to nothing: \
                 {row:?} at {w} columns"
            );
        }
    }

    /// Half a frame is worse than none: a lone `│` in a one-column rect reads
    /// as a divider between panes that are not there.
    #[test]
    fn a_rect_too_small_for_a_frame_is_drawn_without_one() {
        for rect in [Rect::new(0, 0, 1, 4), Rect::new(0, 0, 10, 1), Rect::new(0, 0, 1, 1)] {
            let mut c = Compositor::new(Size::new(10, 4), caps());
            let chrome = Chrome {
                borders: vec![Frame::new(rect, Weight::Heavy).titled("view")],
                ..Chrome::default()
            };
            c.compose(&[], &chrome);
            for row in 0..4 {
                assert_eq!(text_at(&c, row), "", "{rect:?} drew something on row {row}");
            }
        }
    }

    /// Clearing is the flicker. A resize repaints every cell by definition —
    /// the front buffer is a different shape, so nothing in it matches — and an
    /// erase in front of a total repaint buys one blank frame and nothing else.
    #[test]
    fn resizing_repaints_without_blanking_the_screen() {
        let mut c = Compositor::new(Size::new(20, 5), caps());
        let g = grid_with("x", Size::new(20, 5));
        c.compose(&[(Rect::new(0, 0, 20, 5), &g)], &Chrome::default());
        c.diff();

        c.resize(Size::new(40, 10));
        assert_eq!(c.size(), Size::new(40, 10));
        let g2 = grid_with("y", Size::new(40, 10));
        c.compose(&[(Rect::new(0, 0, 40, 10), &g2)], &Chrome::default());
        let ops = c.diff();
        assert!(
            !ops.iter().any(|o| matches!(o, RenderOp::ClearScreen)),
            "a resize must not blank the screen on the way to redrawing it: {ops:?}"
        );
        assert_eq!(c.front_buffer().get(0, 0).unwrap().text.as_char(), Some('y'));
        assert!(
            ops.iter().any(|o| matches!(o, RenderOp::MoveTo(Pos { row: 9, .. }))),
            "but it must repaint the rows the old screen never had: {ops:?}"
        );
    }

    /// The baseline must not move until the bytes have landed. A frame that was
    /// encoded, not written, and committed anyway is a screen permanently
    /// missing exactly those cells, because nothing will ask for them again.
    #[test]
    fn encoding_a_frame_without_committing_it_leaves_the_baseline_alone() {
        let mut c = Compositor::new(Size::new(20, 2), caps());
        let g = grid_with("hello", Size::new(20, 2));
        c.compose(&[(Rect::new(0, 0, 20, 2), &g)], &Chrome::default());

        let first = c.encode();
        assert!(!first.is_empty());
        let again = c.encode();
        assert_eq!(first, again, "encoding is idempotent, so a failed write can be retried");

        c.commit();
        assert_eq!(c.front_buffer().get(0, 0).unwrap().text.as_char(), Some('h'));
        c.compose(&[(Rect::new(0, 0, 20, 2), &g)], &Chrome::default());
        assert!(c.encode().is_empty(), "and once committed the same frame costs nothing");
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

    /// An idle frame with the same cursor costs nothing; a cursor that only
    /// changed (hidden, moved) is still sent, on its own.
    #[test]
    fn the_cursor_is_sent_when_it_changed_or_cells_moved_it() {
        let mut c = Compositor::new(Size::new(20, 5), caps());
        let g = grid_with("hi", Size::new(20, 5));
        c.compose(&[(Rect::new(0, 0, 20, 5), &g)], &Chrome::default());
        c.set_cursor(Pos::new(2, 0), artm_grid::CursorShape::Block, true);
        assert!(!c.diff().is_empty());

        c.compose(&[(Rect::new(0, 0, 20, 5), &g)], &Chrome::default());
        c.set_cursor(Pos::new(2, 0), artm_grid::CursorShape::Block, true);
        assert_eq!(c.diff(), Vec::new(), "nothing new, nothing written");

        c.compose(&[(Rect::new(0, 0, 20, 5), &g)], &Chrome::default());
        c.set_cursor(Pos::new(0, 0), artm_grid::CursorShape::Bar, false);
        let ops = c.diff();
        assert!(
            matches!(ops.as_slice(), [RenderOp::Cursor { visible: false, .. }]),
            "hiding it is a change on its own: {ops:?}"
        );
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

    // -------------------------------------------- writing and restyling a rect

    /// The seam: cells written where a caller wants them, not at column zero.
    #[test]
    fn a_caller_can_write_its_own_cells_into_a_rect_of_the_frame() {
        let mut c = Compositor::new(Size::new(30, 5), caps());
        let g = grid_with("pane", Size::new(30, 5));
        c.compose(&[(Rect::new(0, 0, 30, 5), &g)], &Chrome::default());
        let cells: Vec<Cell> = "hi"
            .chars()
            .map(|ch| Cell { text: artm_grid::CellText::from_char(ch), ..Cell::BLANK })
            .collect();
        c.patch(Rect::new(24, 2, 2, 1), &cells);
        assert_eq!(c.back_buffer().get(24, 2).unwrap().text.as_char(), Some('h'));
        assert_eq!(c.back_buffer().get(25, 2).unwrap().text.as_char(), Some('i'));
        assert_eq!(
            c.back_buffer().get(23, 2).unwrap().text.as_char(),
            Some(' '),
            "a patch must not bleed to the left of its rect"
        );
    }

    /// A patch that would run off the screen is clipped rather than wrapping on
    /// to the next row, which is the failure mode of writing into a flat buffer
    /// by index.
    #[test]
    fn a_patch_is_clipped_to_the_screen_rather_than_wrapping() {
        let mut c = Compositor::new(Size::new(6, 3), caps());
        c.compose(&[], &Chrome::default());
        let cells = vec![Cell { text: artm_grid::CellText::from_char('x'), ..Cell::BLANK }; 8];
        c.patch(Rect::new(4, 0, 4, 1), &cells);
        assert_eq!(c.back_buffer().get(5, 0).unwrap().text.as_char(), Some('x'));
        assert_eq!(
            c.back_buffer().get(0, 1).unwrap().text.as_char(),
            Some(' '),
            "the overflow must be dropped, not wrapped on to row 1"
        );
    }

    /// A highlight keeps the glyphs and the pane's own colours and changes only
    /// the video, because repainting selected text in one colour would erase
    /// the colouring of the thing being selected.
    #[test]
    fn restyling_a_region_keeps_its_glyphs_and_flips_its_video() {
        let mut c = Compositor::new(Size::new(20, 3), caps());
        let g = grid_with("\x1b[31mred text", Size::new(20, 3));
        c.compose(&[(Rect::new(0, 0, 20, 3), &g)], &Chrome::default());
        let before = c.back_buffer().get(1, 0).unwrap();
        c.restyle(Rect::new(0, 0, 3, 1), Restyle::reverse());
        let after = c.back_buffer().get(1, 0).unwrap();
        assert_eq!(after.text.as_char(), before.text.as_char(), "the glyph must survive");
        assert_eq!(after.fg, before.fg, "and so must the colour the program chose");
        assert!(after.attrs.contains(artm_grid::Attrs::REVERSE));
        assert!(
            !c.back_buffer().get(3, 0).unwrap().attrs.contains(artm_grid::Attrs::REVERSE),
            "and the cell past the region must be untouched"
        );
    }

    /// XOR rather than set, so a highlight over already-reversed text is
    /// visible instead of invisible. A cursor line in `vim` is exactly that.
    #[test]
    fn a_highlight_over_already_reversed_text_comes_back_to_normal_video() {
        let mut c = Compositor::new(Size::new(10, 2), caps());
        let g = grid_with("\x1b[7mrev", Size::new(10, 2));
        c.compose(&[(Rect::new(0, 0, 10, 2), &g)], &Chrome::default());
        assert!(c.back_buffer().get(0, 0).unwrap().attrs.contains(artm_grid::Attrs::REVERSE));
        c.restyle(Rect::new(0, 0, 3, 1), Restyle::reverse());
        assert!(
            !c.back_buffer().get(0, 0).unwrap().attrs.contains(artm_grid::Attrs::REVERSE),
            "two reverses are not more reverse; they are a distinguishable cell"
        );
    }

    /// A selection dragged past the last row hands over a rect that hangs off
    /// the screen every time, so clipping belongs here rather than in each
    /// caller.
    #[test]
    fn restyling_a_region_that_hangs_off_the_screen_is_clipped_not_refused() {
        let mut c = Compositor::new(Size::new(8, 2), caps());
        let g = grid_with("abcd", Size::new(8, 2));
        c.compose(&[(Rect::new(0, 0, 8, 2), &g)], &Chrome::default());
        c.restyle(Rect::new(6, 1, 40, 40), Restyle::reverse());
        assert!(c.back_buffer().get(6, 1).unwrap().attrs.contains(artm_grid::Attrs::REVERSE));
        assert_eq!(c.back_buffer().size(), Size::new(8, 2), "and the screen did not grow");
    }

    /// A restyle is part of the frame, so it has to reach the terminal as ops
    /// like anything else does.
    #[test]
    fn a_restyled_region_is_diffed_onto_the_screen() {
        let mut c = Compositor::new(Size::new(20, 2), caps());
        let g = grid_with("select me", Size::new(20, 2));
        c.compose(&[(Rect::new(0, 0, 20, 2), &g)], &Chrome::default());
        c.diff();

        c.compose(&[(Rect::new(0, 0, 20, 2), &g)], &Chrome::default());
        c.restyle(Rect::new(0, 0, 6, 1), Restyle::reverse());
        let ops = c.diff();
        assert!(!ops.is_empty(), "the same text in different video is a different screen");
        assert!(c.front_buffer().get(0, 0).unwrap().attrs.contains(artm_grid::Attrs::REVERSE));
    }

    #[test]
    fn writing_outside_the_screen_is_ignored() {
        let mut s = Screen::new(Size::new(5, 2));
        s.set(99, 99, Cell::BLANK);
        s.write_str(3, 0, "overflowing", Cell::BLANK);
        assert!(s.get(99, 99).is_none());
        assert_eq!(s.size(), Size::new(5, 2));
    }

    /// No row of `screen` holds half of a double-width glyph.
    fn assert_wide_cells_whole(screen: &Screen) {
        let size = screen.size();
        for row in 0..size.rows {
            for col in 0..size.cols {
                let cell = screen.get(col, row).unwrap();
                if cell.attrs.contains(artm_grid::Attrs::WIDE) {
                    let next = screen.get(col + 1, row);
                    assert!(
                        next.is_some_and(|n| n.text.is_spacer()),
                        "a wide cell at ({col},{row}) has no spacer after it"
                    );
                }
                if cell.text.is_spacer() {
                    assert!(
                        col > 0
                            && screen
                                .get(col - 1, row)
                                .unwrap()
                                .attrs
                                .contains(artm_grid::Attrs::WIDE),
                        "a spacer at ({col},{row}) has no wide cell before it"
                    );
                }
            }
        }
    }

    #[test]
    fn overwriting_either_half_of_a_wide_glyph_blanks_the_other() {
        let mut s = Screen::new(Size::new(6, 1));
        s.write_str(0, 0, "\u{4F60}\u{597D}x", Cell::BLANK);
        // Over the spacer of the first glyph.
        s.write_str(1, 0, "a", Cell::BLANK);
        assert_wide_cells_whole(&s);
        assert_eq!(s.get(0, 0).unwrap().text.as_char(), Some(' '), "its wide half is blanked");
        assert_eq!(s.get(1, 0).unwrap().text.as_char(), Some('a'));
        // Over the wide half of the second.
        s.write_str(2, 0, "b", Cell::BLANK);
        assert_wide_cells_whole(&s);
        assert_eq!(s.get(3, 0).unwrap().text.as_char(), Some(' '), "its spacer is blanked");
        assert_eq!(s.get(4, 0).unwrap().text.as_char(), Some('x'), "nothing else moved");
    }

    #[test]
    fn a_pane_clipped_through_a_wide_glyph_leaves_no_half_on_screen() {
        // The pane is three columns wide and its content is two wide glyphs:
        // the second one's spacer falls outside the rect.
        let g = grid_with("\u{4F60}\u{597D}", Size::new(4, 1));
        let mut c = Compositor::new(Size::new(6, 1), caps());
        c.compose(&[(Rect::new(0, 0, 3, 1), &g)], &Chrome::default());
        assert_wide_cells_whole(c.back_buffer());
        assert_eq!(c.back_buffer().get(2, 0).unwrap().text.as_char(), Some(' '));
    }

    #[test]
    fn a_patch_over_half_of_a_wide_glyph_blanks_the_other_half() {
        let g = grid_with("\u{4F60}\u{597D}", Size::new(4, 1));
        let mut c = Compositor::new(Size::new(6, 1), caps());
        c.compose(&[(Rect::new(0, 0, 4, 1), &g)], &Chrome::default());
        c.patch(Rect::new(1, 0, 2, 1), &[cell_of('p'), cell_of('q')]);
        assert_wide_cells_whole(c.back_buffer());
        assert_eq!(text_at(&c, 0), " pq");
    }

    fn cell_of(ch: char) -> Cell {
        Cell { text: artm_grid::CellText::from_char(ch), ..Cell::BLANK }
    }

    #[test]
    fn a_diff_span_never_starts_on_a_spacer() {
        // Only the spacer's style changes between frames. The span must start
        // at the wide glyph, or the backend moves the cursor to the spacer,
        // draws nothing there, and the cell after lands one column left.
        let mut c = Compositor::new(Size::new(8, 1), caps());
        c.back.write_str(2, 0, "\u{4F60}", Cell::BLANK);
        let _ = c.diff();
        c.back.write_str(2, 0, "\u{4F60}", Cell::BLANK);
        let spacer = c.back.get(3, 0).unwrap();
        c.back.set(3, 0, Cell { attrs: artm_grid::Attrs::BOLD, ..spacer });
        let ops = c.diff();
        let moves: Vec<_> = ops
            .iter()
            .filter_map(|o| match o {
                RenderOp::MoveTo(p) => Some(p.col),
                _ => None,
            })
            .collect();
        assert_eq!(moves, vec![2], "the span starts at the wide half: {ops:?}");
    }
}
