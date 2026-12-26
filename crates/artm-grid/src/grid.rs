//! The terminal grid: emulation state, damage accumulation, deltas and snapshots.

use std::collections::HashMap;

use artm_core::{Error, Pos, Region, Result, Size};
use unicode_width::UnicodeWidthChar;

use crate::cell::{Attrs, Cell, CellText, GraphemeArena};
use crate::damage::Damage;
use crate::delta::{Cursor, GridDelta, GridOp, ModeFlags, Snapshot, SnapshotRow};
use crate::perform::{GridPerform, OscGuard, OscStep, Unhandled};
use crate::row::Row;
use crate::scrollback::{Limits, Scrollback};

/// The longest window title kept, in UTF-8 bytes.
///
/// A title travels in every snapshot, so an unbounded one could push a pane's
/// snapshot past the wire's payload cap and leave it unable to resync. Longer
/// titles are cut at the last character boundary at or below this.
pub const MAX_TITLE_BYTES: usize = 4096;

/// Arena entries below which the grid never bothers compacting the arena.
const ARENA_COMPACT_MIN: usize = 4096;

/// Cut `t` to at most [`MAX_TITLE_BYTES`], on a character boundary.
fn clamp_title(mut t: String) -> String {
    if t.len() > MAX_TITLE_BYTES {
        let mut end = MAX_TITLE_BYTES;
        while !t.is_char_boundary(end) {
            end -= 1;
        }
        t.truncate(end);
    }
    t
}

/// The most rows one [`Grid::snapshot_window`] may ever carry.
///
/// This crate's own bound rather than a caller's, so no request can turn a
/// page-up into a copy of the history: fifty thousand retained lines are fifty
/// thousand lines whoever asks. It is set well above any plausible pane height
/// so that a viewport-sized window — which is what a scroll asks for — is never
/// truncated by it; a caller that wants less passes a smaller `max_rows`.
pub const MAX_WINDOW_ROWS: u16 = 1024;

/// What to do with content when the grid gets narrower.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Reflow {
    /// Discard content beyond the new width.
    ///
    /// The only policy implemented. Rewrap is the canonical multiplexer bug farm,
    /// so it is deferred — but every row carries its `wrapped` flag from the first
    /// commit so adding it later is not a format change.
    #[default]
    Truncate,
    /// Re-wrap logical lines to the new width. Not implemented.
    Rewrap,
}

/// Saved cursor state for DECSC/DECRC.
#[derive(Debug, Clone, Copy)]
struct SavedCursor {
    cursor: Cursor,
    pen: Cell,
    origin: bool,
}

/// A terminal screen with scrollback.
///
/// The same type is used on both sides of the wire: the daemon mutates it by
/// feeding PTY bytes, the client mutates it by applying deltas. Because both
/// paths end in the same primitives, the two grids cannot disagree about what a
/// delta means.
pub struct Grid {
    size: Size,
    rows: Vec<Row>,
    scrollback: Scrollback,
    cursor: Cursor,
    saved: Option<SavedCursor>,
    /// The current SGR state, held as a template cell.
    pen: Cell,
    /// Inclusive top of the DECSTBM scroll region.
    scroll_top: u16,
    /// Exclusive bottom of the DECSTBM scroll region.
    scroll_bot: u16,
    modes: ModeFlags,
    title: String,
    arena: GraphemeArena,
    /// Arena length at which the next compaction runs; see `compact_arena`.
    arena_compact_at: usize,
    damage: Damage,
    /// Taken out during `feed` so the performer can borrow the rest; see `feed`.
    parser: vte::Parser,
    /// Shadow of the parser's OSC state, which bounds an OSC string's length.
    osc_guard: OscGuard,
    /// Set while the grid aborts an overlong OSC, so the truncated dispatch it
    /// provokes is discarded rather than acted on.
    pub(crate) osc_aborted: bool,
    seq: u64,
    /// Deferred wrap: a glyph was written in the last column but the cursor has
    /// not moved yet. Real terminals defer so that writing exactly to the margin
    /// does not scroll.
    pending_wrap: bool,
    unhandled: Unhandled,
}

/// Hand-written because `vte::Parser` is not `Debug`, and because dumping ten
/// thousand cells into a log line would be useless anyway.
impl std::fmt::Debug for Grid {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Grid")
            .field("size", &self.size)
            .field("cursor", &self.cursor)
            .field("scroll_region", &(self.scroll_top, self.scroll_bot))
            .field("modes", &self.modes)
            .field("title", &self.title)
            .field("scrollback_rows", &self.scrollback.len())
            .field("seq", &self.seq)
            .field("unhandled", &self.unhandled.total())
            .finish_non_exhaustive()
    }
}

impl Grid {
    #[must_use]
    pub fn new(size: Size, limits: Limits) -> Self {
        let size = Size::new(size.cols.max(1), size.rows.max(1));
        Self {
            rows: (0..size.rows).map(|_| Row::new(size.cols)).collect(),
            scrollback: Scrollback::new(limits),
            cursor: Cursor::default(),
            saved: None,
            pen: Cell::BLANK,
            scroll_top: 0,
            scroll_bot: size.rows,
            modes: ModeFlags::initial(),
            title: String::new(),
            arena: GraphemeArena::new(),
            arena_compact_at: ARENA_COMPACT_MIN,
            damage: Damage::new(),
            parser: vte::Parser::new(),
            osc_guard: OscGuard::default(),
            osc_aborted: false,
            seq: 0,
            pending_wrap: false,
            unhandled: Unhandled::default(),
            size,
        }
    }

    #[must_use]
    pub fn with_size(size: Size) -> Self {
        Self::new(size, Limits::default())
    }

    // ---- accessors ----

    #[must_use]
    pub const fn size(&self) -> Size {
        self.size
    }

    #[must_use]
    pub const fn cursor(&self) -> Cursor {
        self.cursor
    }

    #[must_use]
    pub const fn modes(&self) -> ModeFlags {
        self.modes
    }

    #[must_use]
    pub fn title(&self) -> &str {
        &self.title
    }

    #[must_use]
    pub const fn seq(&self) -> u64 {
        self.seq
    }

    #[must_use]
    pub const fn scrollback(&self) -> &Scrollback {
        &self.scrollback
    }

    #[must_use]
    pub const fn damage(&self) -> &Damage {
        &self.damage
    }

    /// Counts of escape sequences recognised but not implemented.
    ///
    /// Exposed rather than hidden so `artm debug grid` can report what a pane
    /// needed that we do not yet do — a to-do list written by real workloads
    /// rather than guesswork.
    #[must_use]
    pub const fn unhandled(&self) -> &Unhandled {
        &self.unhandled
    }

    #[must_use]
    pub fn row(&self, idx: i64) -> Option<&Row> {
        if idx < 0 {
            return None;
        }
        self.rows.get(usize::try_from(idx).ok()?)
    }

    /// Text of one line, where negative indices reach into scrollback.
    #[must_use]
    pub fn line_text(&self, idx: i64) -> Option<String> {
        let lookup = |i: u32| self.arena.get(i).map(ToOwned::to_owned);
        if idx >= 0 {
            let row = self.rows.get(usize::try_from(idx).ok()?)?;
            Some(row.text(lookup))
        } else {
            let back = usize::try_from(-idx - 1).ok()?;
            let sr = self.scrollback.row_from_end(back)?;
            Some(sr.to_row(self.size.cols).text(lookup))
        }
    }

    /// The rendered text of a region, newline separated.
    ///
    /// This is what the agentic layer's classifiers read. They match on rendered
    /// text rather than raw bytes so spinner redraws and ANSI noise do not defeat
    /// them.
    #[must_use]
    pub fn text_region(&self, r: Region) -> String {
        let mut out = String::new();
        for idx in r.top..r.bot {
            if let Some(line) = self.line_text(idx) {
                out.push_str(&line);
            }
            if idx + 1 < r.bot {
                out.push('\n');
            }
        }
        out
    }

    /// The last `n` lines of the viewport plus scrollback, oldest first.
    ///
    /// Trailing blank lines are skipped so "the tail" means the tail of the
    /// *content*, not of the geometry — which matters because a prompt sitting at
    /// row 3 of a 50-row pane is still the last thing on screen.
    #[must_use]
    pub fn tail_lines(&self, n: usize) -> Vec<String> {
        let last = (0..i64::from(self.size.rows))
            .rev()
            .find(|&i| self.line_text(i).is_some_and(|l| !l.trim().is_empty()));
        let end = last.map_or(0, |i| i + 1);
        let start =
            end - i64::try_from(n).unwrap_or(i64::MAX).min(end + self.scrollback.len() as i64);
        (start..end).filter_map(|i| self.line_text(i)).collect()
    }

    // ---- feeding ----

    /// Parse `bytes` and mutate the grid.
    ///
    /// The parser is moved out for the duration so the performer can hold `&mut
    /// self`. It is put back before returning, so escape-sequence state survives
    /// across calls — which it must, since a sequence can straddle a read
    /// boundary.
    ///
    /// The bytes pass through an [`OscGuard`] first, because `vte` buffers an
    /// OSC string without limit. Past
    /// [`MAX_OSC_BYTES`](crate::perform::MAX_OSC_BYTES) the grid hands the
    /// parser a CAN, which ends the string, discards the truncated dispatch that
    /// provokes, and drops the rest of the string up to its terminator unparsed.
    pub fn feed(&mut self, bytes: &[u8]) {
        let mut parser = std::mem::take(&mut self.parser);
        let mut rest = bytes;
        while !rest.is_empty() {
            match self.osc_guard.step(rest) {
                OscStep::Feed(n) => {
                    parser.advance(&mut GridPerform::new(self), &rest[..n]);
                    rest = &rest[n..];
                }
                OscStep::Skip(n) => rest = &rest[n..],
                OscStep::Abort(n) => {
                    parser.advance(&mut GridPerform::new(self), &rest[..n]);
                    self.osc_aborted = true;
                    parser.advance(&mut GridPerform::new(self), b"\x18");
                    self.osc_aborted = false;
                    rest = &rest[n..];
                }
            }
        }
        self.parser = parser;
    }

    // ---- mutation primitives, used by the performer ----

    pub(crate) fn pen_mut(&mut self) -> &mut Cell {
        &mut self.pen
    }

    /// The current SGR state, exposed for `artm debug grid`.
    #[must_use]
    pub const fn pen(&self) -> Cell {
        self.pen
    }

    pub(crate) fn unhandled_mut(&mut self) -> &mut Unhandled {
        &mut self.unhandled
    }

    /// A cell for erasing: blank glyph carrying the current background, as real
    /// terminals do, but no other attributes.
    pub(crate) fn erase_cell(&self) -> Cell {
        Cell { text: CellText::BLANK, bg: self.pen.bg, ..Cell::BLANK }
    }

    /// Set the window title, clamped to [`MAX_TITLE_BYTES`].
    pub(crate) fn set_title(&mut self, t: String) {
        let t = clamp_title(t);
        if self.title != t {
            self.title = t;
            self.damage.title_changed = true;
        }
    }

    pub(crate) fn bell(&mut self) {
        self.damage.bell = true;
    }

    pub(crate) fn set_mode(&mut self, m: ModeFlags, on: bool) {
        let next = if on { self.modes | m } else { self.modes & !m };
        if next != self.modes {
            self.modes = next;
            self.damage.modes_changed = true;
        }
    }

    pub(crate) fn set_cursor_shape(&mut self, shape: crate::delta::CursorShape) {
        if self.cursor.shape != shape {
            self.cursor.shape = shape;
            self.damage.cursor_moved = true;
        }
    }

    pub(crate) fn set_cursor_visible(&mut self, visible: bool) {
        if self.cursor.visible != visible {
            self.cursor.visible = visible;
            self.damage.cursor_moved = true;
        }
    }

    /// Move the cursor, clamped to the grid, cancelling any deferred wrap.
    pub(crate) fn move_to(&mut self, col: u16, row: u16) {
        let col = col.min(self.size.cols.saturating_sub(1));
        let row = row.min(self.size.rows.saturating_sub(1));
        if self.cursor.pos != Pos::new(col, row) {
            self.damage.cursor_moved = true;
        }
        self.cursor.pos = Pos::new(col, row);
        self.pending_wrap = false;
    }

    pub(crate) fn move_col(&mut self, col: u16) {
        let row = self.cursor.pos.row;
        self.move_to(col, row);
    }

    pub(crate) fn move_row(&mut self, row: u16) {
        let col = self.cursor.pos.col;
        self.move_to(col, row);
    }

    pub(crate) fn move_by(&mut self, dcol: i32, drow: i32) {
        let col = i64::from(self.cursor.pos.col) + i64::from(dcol);
        let row = i64::from(self.cursor.pos.row) + i64::from(drow);
        let col = col.clamp(0, i64::from(self.size.cols.saturating_sub(1)));
        let row = row.clamp(0, i64::from(self.size.rows.saturating_sub(1)));
        // Both are clamped into u16 range above.
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        self.move_to(col as u16, row as u16);
    }

    pub(crate) fn save_cursor(&mut self) {
        self.saved = Some(SavedCursor {
            cursor: self.cursor,
            pen: self.pen,
            origin: self.modes.contains(ModeFlags::ORIGIN),
        });
    }

    pub(crate) fn restore_cursor(&mut self) {
        if let Some(s) = self.saved {
            self.pen = s.pen;
            self.set_mode(ModeFlags::ORIGIN, s.origin);
            self.move_to(s.cursor.pos.col, s.cursor.pos.row);
            self.cursor.shape = s.cursor.shape;
        }
    }

    pub(crate) fn set_scroll_region(&mut self, top: u16, bot: u16) {
        let bot = bot.min(self.size.rows);
        if top.saturating_add(1) < bot {
            self.scroll_top = top;
            self.scroll_bot = bot;
        } else {
            self.scroll_top = 0;
            self.scroll_bot = self.size.rows;
        }
        self.move_to(0, self.scroll_top);
    }

    /// The active DECSTBM region as `(top_inclusive, bot_exclusive)`.
    #[must_use]
    pub const fn scroll_region(&self) -> (u16, u16) {
        (self.scroll_top, self.scroll_bot)
    }

    /// Print one character at the cursor, handling width and deferred wrap.
    pub(crate) fn print(&mut self, c: char) {
        let width = c.width().unwrap_or(0);

        if width == 0 {
            self.combine(c);
            return;
        }

        if self.pending_wrap && self.modes.contains(ModeFlags::AUTOWRAP) {
            self.pending_wrap = false;
            self.cursor.pos.col = 0;
            self.line_feed();
        }

        // A double-width glyph will not fit against the right margin: wrap first.
        if width == 2 && self.cursor.pos.col.saturating_add(1) >= self.size.cols {
            if self.modes.contains(ModeFlags::AUTOWRAP) {
                self.cursor.pos.col = 0;
                self.line_feed();
            } else {
                return;
            }
        }

        let row_idx = self.cursor.pos.row;
        let col = self.cursor.pos.col;
        let mut cell = self.pen;
        cell.text = CellText::from_char(c);
        if width == 2 {
            cell.attrs |= Attrs::WIDE;
        }

        let cols = self.size.cols;
        if let Some(row) = self.rows.get_mut(row_idx as usize) {
            row.set(col, cell);
            if width == 2 {
                let spacer = Cell { text: CellText::SPACER, ..self.pen };
                row.set(col.saturating_add(1), spacer);
            }
        }

        // u16 arithmetic is safe: width is 1 or 2 and col < cols <= u16::MAX.
        let advance = u16::try_from(width).unwrap_or(1);
        let next = col.saturating_add(advance);
        if next >= cols {
            // Sit on the last column and defer the wrap.
            self.cursor.pos.col = cols.saturating_sub(1);
            self.pending_wrap = true;
        } else {
            self.cursor.pos.col = next;
        }
        self.damage.cursor_moved = true;
    }

    /// Attach a zero-width character to the cell before the cursor.
    fn combine(&mut self, c: char) {
        let Some((row_idx, col)) = self.prev_cell() else { return };
        // Before reading the base cell: compaction may renumber its index.
        if self.arena.len() >= self.arena_compact_at {
            self.compact_arena();
        }
        let lookup = {
            let Some(row) = self.rows.get(row_idx as usize) else { return };
            let Some(base) = row.get(col) else { return };
            base
        };
        let mut existing = match lookup.text.intern_index() {
            Some(i) => self.arena.get(i).unwrap_or_default().to_owned(),
            None => lookup.text.as_char().map(String::from).unwrap_or_default(),
        };
        existing.push(c);
        // If the cluster is at its cap or the arena is full we drop the mark
        // rather than corrupt the cell.
        let Some(idx) = self.arena.intern(&existing) else {
            self.unhandled.arena_full += 1;
            return;
        };
        if let Some(row) = self.rows.get_mut(row_idx as usize) {
            let mut cell = lookup;
            cell.text = CellText::interned(idx);
            row.set(col, cell);
        }
    }

    /// Rebuild the grapheme arena from the indices still referenced, and remap
    /// every cell that names one.
    ///
    /// The arena cannot drop an entry when its last cell goes — nothing counts
    /// references — so entries named only by overwritten cells, evicted
    /// scrollback, or a screen cleared by ED or RIS linger until this runs. It
    /// walks the viewport and every retained scrollback run, so it is scheduled
    /// to amortise: the next run waits until the arena has grown to twice what
    /// survived, and to at least an eighth of the runs walked, which bounds both
    /// the garbage (a fixed fraction of what the scrollback budget already
    /// charges for) and the cost per interned cluster (constant).
    ///
    /// A remapped viewport cell is written through [`Row::set`], so it is
    /// damaged and the next delta carries its new index. An index that names
    /// no entry (a cell restored from a snapshot, say) is left as it is.
    fn compact_arena(&mut self) {
        let old = std::mem::take(&mut self.arena);
        let mut fresh = GraphemeArena::new();
        let mut remap: HashMap<u32, Option<u32>> = HashMap::new();
        let mut fix = |cell: &mut Cell| -> bool {
            let Some(i) = cell.text.intern_index() else { return false };
            let new = *remap.entry(i).or_insert_with(|| old.get(i).and_then(|s| fresh.intern(s)));
            match new {
                Some(n) if n != i => {
                    cell.text = CellText::interned(n);
                    true
                }
                _ => false,
            }
        };
        let mut walked = 0usize;
        for row in &mut self.rows {
            for col in 0..row.cols() {
                let Some(mut cell) = row.get(col) else { continue };
                walked += 1;
                if fix(&mut cell) {
                    row.set(col, cell);
                }
            }
        }
        walked += self.scrollback.for_each_cell_mut(|cell| {
            fix(cell);
        });
        tracing::debug!(
            before = old.len(),
            after = fresh.len(),
            walked,
            "compacted grapheme arena"
        );
        self.arena_compact_at =
            ARENA_COMPACT_MIN.max(fresh.len().saturating_mul(2)).max(walked / 8);
        self.arena = fresh;
    }

    /// Position of the cell a combining mark should attach to.
    fn prev_cell(&self) -> Option<(u16, u16)> {
        let row_idx = self.cursor.pos.row;
        let row = self.rows.get(row_idx as usize)?;
        // With a deferred wrap the cursor still sits on the glyph it wrote.
        let col = if self.pending_wrap {
            self.cursor.pos.col
        } else {
            self.cursor.pos.col.checked_sub(1)?
        };
        // Step back over the right half of a wide glyph.
        if row.get(col).is_some_and(|c| c.text.is_spacer()) {
            Some((row_idx, col.checked_sub(1)?))
        } else {
            Some((row_idx, col))
        }
    }

    /// Move down one line, scrolling the region if already at its bottom.
    pub(crate) fn line_feed(&mut self) {
        self.pending_wrap = false;
        if self.cursor.pos.row.saturating_add(1) >= self.scroll_bot {
            if self.cursor.pos.row < self.scroll_bot {
                self.scroll_up(1);
            } else if self.cursor.pos.row.saturating_add(1) < self.size.rows {
                self.cursor.pos.row += 1;
            }
        } else {
            self.cursor.pos.row += 1;
        }
        self.damage.cursor_moved = true;
    }

    /// Move up one line, scrolling the region down if at its top. CSI RI.
    pub(crate) fn reverse_index(&mut self) {
        self.pending_wrap = false;
        if self.cursor.pos.row <= self.scroll_top {
            self.scroll_down(1);
        } else {
            self.cursor.pos.row -= 1;
        }
        self.damage.cursor_moved = true;
    }

    pub(crate) fn carriage_return(&mut self) {
        self.pending_wrap = false;
        if self.cursor.pos.col != 0 {
            self.cursor.pos.col = 0;
            self.damage.cursor_moved = true;
        }
    }

    pub(crate) fn backspace(&mut self) {
        self.pending_wrap = false;
        if self.cursor.pos.col > 0 {
            self.cursor.pos.col -= 1;
            self.damage.cursor_moved = true;
        }
    }

    /// Advance to the next multiple-of-8 tab stop.
    pub(crate) fn tab(&mut self) {
        // Saturating: on a grid 65 535 columns wide the next stop past the last
        // multiple of eight is not representable in u16.
        let next = (self.cursor.pos.col / 8 + 1).saturating_mul(8);
        self.move_col(next.min(self.size.cols.saturating_sub(1)));
    }

    /// Scroll the region up by `n`, pushing lines into scrollback when the region
    /// starts at the top of a non-alternate screen.
    pub(crate) fn scroll_up(&mut self, n: u16) {
        let top = self.scroll_top as usize;
        let bot = (self.scroll_bot as usize).min(self.rows.len());
        if top >= bot {
            return;
        }
        let n = (n as usize).min(bot - top);
        if n == 0 {
            return;
        }
        let archive = self.scroll_top == 0 && !self.modes.contains(ModeFlags::ALT_SCREEN);
        if archive {
            for i in top..top + n {
                let row = self.rows[i].clone();
                self.scrollback.push(&row);
            }
        }
        self.rows[top..bot].rotate_left(n);
        let blank = self.erase_cell();
        for row in &mut self.rows[bot - n..bot] {
            row.clear(blank);
        }
        // `n` is bounded by the region height, so the cast cannot lose data.
        self.damage.scroll(self.scroll_top, self.scroll_bot, i32::try_from(n).unwrap_or(i32::MAX));
    }

    /// Scroll the region down by `n`. Never archives: these lines are not leaving
    /// the screen upward.
    pub(crate) fn scroll_down(&mut self, n: u16) {
        let top = self.scroll_top as usize;
        let bot = (self.scroll_bot as usize).min(self.rows.len());
        if top >= bot {
            return;
        }
        let n = (n as usize).min(bot - top);
        if n == 0 {
            return;
        }
        self.rows[top..bot].rotate_right(n);
        let blank = self.erase_cell();
        for row in &mut self.rows[top..top + n] {
            row.clear(blank);
        }
        self.damage.scroll(self.scroll_top, self.scroll_bot, -i32::try_from(n).unwrap_or(i32::MAX));
    }

    pub(crate) fn erase_in_line(&mut self, mode: u16) {
        let blank = self.erase_cell();
        let col = self.cursor.pos.col;
        let cols = self.size.cols;
        let Some(row) = self.rows.get_mut(self.cursor.pos.row as usize) else { return };
        match mode {
            0 => row.fill(col, cols, blank),
            1 => row.fill(0, col.saturating_add(1), blank),
            2 => row.fill(0, cols, blank),
            _ => {}
        }
    }

    pub(crate) fn erase_in_display(&mut self, mode: u16) {
        let blank = self.erase_cell();
        let cols = self.size.cols;
        let cur_row = self.cursor.pos.row;
        let cur_col = self.cursor.pos.col;
        match mode {
            // Cursor to end of screen.
            0 => {
                if let Some(row) = self.rows.get_mut(cur_row as usize) {
                    row.fill(cur_col, cols, blank);
                }
                for row in self.rows.iter_mut().skip(cur_row as usize + 1) {
                    row.clear(blank);
                }
            }
            // Start of screen to cursor.
            1 => {
                for row in self.rows.iter_mut().take(cur_row as usize) {
                    row.clear(blank);
                }
                if let Some(row) = self.rows.get_mut(cur_row as usize) {
                    row.fill(0, cur_col.saturating_add(1), blank);
                }
            }
            // Whole screen. Mode 3 also clears scrollback.
            2 | 3 => {
                for row in &mut self.rows {
                    row.clear(blank);
                }
                if mode == 3 {
                    self.scrollback.clear();
                }
                self.damage.cleared = true;
            }
            _ => {}
        }
    }

    pub(crate) fn insert_lines(&mut self, n: u16) {
        let row = self.cursor.pos.row;
        if row < self.scroll_top || row >= self.scroll_bot {
            return;
        }
        // Scrolling down within [cursor, scroll_bot) is how IL is defined.
        let saved = self.scroll_top;
        self.scroll_top = row;
        self.scroll_down(n);
        self.scroll_top = saved;
    }

    pub(crate) fn delete_lines(&mut self, n: u16) {
        let row = self.cursor.pos.row;
        if row < self.scroll_top || row >= self.scroll_bot {
            return;
        }
        let saved = self.scroll_top;
        self.scroll_top = row;
        self.scroll_up(n);
        self.scroll_top = saved;
    }

    pub(crate) fn insert_cells(&mut self, n: u16) {
        let blank = self.erase_cell();
        let col = self.cursor.pos.col;
        if let Some(row) = self.rows.get_mut(self.cursor.pos.row as usize) {
            row.insert_cells(col, n, blank);
        }
    }

    pub(crate) fn delete_cells(&mut self, n: u16) {
        let blank = self.erase_cell();
        let col = self.cursor.pos.col;
        if let Some(row) = self.rows.get_mut(self.cursor.pos.row as usize) {
            row.delete_cells(col, n, blank);
        }
    }

    /// Overwrite `n` cells with blanks without moving the cursor. CSI ECH.
    pub(crate) fn erase_cells(&mut self, n: u16) {
        let blank = self.erase_cell();
        let col = self.cursor.pos.col;
        if let Some(row) = self.rows.get_mut(self.cursor.pos.row as usize) {
            row.fill(col, col.saturating_add(n), blank);
        }
    }

    /// Full reset. RIS.
    ///
    /// Scrollback survives, as it does in xterm (whose RIS leaves the saved
    /// lines alone; ED 3 is what clears them). So the grapheme arena survives
    /// too: retained scrollback rows still name entries in it, and clearing it
    /// here used to hand those indices to whatever was interned next, so copied
    /// history came back with the wrong characters. Entries only the cleared
    /// screen named are reclaimed by the next compaction instead.
    pub(crate) fn reset(&mut self) {
        let blank = Cell::BLANK;
        for row in &mut self.rows {
            row.clear(blank);
        }
        self.cursor = Cursor::default();
        self.saved = None;
        self.pen = Cell::BLANK;
        self.scroll_top = 0;
        self.scroll_bot = self.size.rows;
        self.modes = ModeFlags::initial();
        self.pending_wrap = false;
        self.damage.cleared = true;
        self.damage.modes_changed = true;
        self.damage.cursor_moved = true;
    }

    // ---- resize ----

    /// Resize, clamping the cursor and the scroll region.
    ///
    /// Returns `Unsupported` for [`Reflow::Rewrap`] rather than silently doing
    /// something else.
    pub fn resize(&mut self, size: Size, policy: Reflow) -> Result<()> {
        if policy == Reflow::Rewrap {
            return Err(Error::Unsupported("Reflow::Rewrap is not implemented".into()));
        }
        let size = Size::new(size.cols.max(1), size.rows.max(1));
        if size == self.size {
            return Ok(());
        }

        for row in &mut self.rows {
            row.resize(size.cols);
        }
        if size.rows < self.size.rows {
            // Shrink from the bottom; rows below the fold are discarded under the
            // Truncate policy.
            self.rows.truncate(size.rows as usize);
        } else {
            for _ in self.size.rows..size.rows {
                self.rows.push(Row::new(size.cols));
            }
        }

        self.size = size;
        // Both edges reset, as xterm does on a resize: keeping the old top with
        // a bottom at the new last row makes a region nobody asked for.
        self.scroll_top = 0;
        self.scroll_bot = size.rows;
        self.cursor.pos.col = self.cursor.pos.col.min(size.cols.saturating_sub(1));
        self.cursor.pos.row = self.cursor.pos.row.min(size.rows.saturating_sub(1));
        self.pending_wrap = false;
        self.damage.resized = true;
        Ok(())
    }

    // ---- deltas ----

    /// Drain accumulated damage into a delta and bump the sequence number.
    ///
    /// Returns an empty delta when nothing changed, which is the common case on a
    /// frame tick with idle panes.
    pub fn take_delta(&mut self) -> GridDelta {
        let base_seq = self.seq;
        let mut ops = Vec::new();

        if self.damage.resized {
            ops.push(GridOp::Resize(self.size));
        }

        if self.damage.needs_full_repaint() {
            ops.push(GridOp::ClearAll);
            for (i, row) in self.rows.iter().enumerate() {
                let trimmed = row.trimmed_len();
                if trimmed > 0 {
                    let Ok(r) = u16::try_from(i) else { break };
                    ops.push(GridOp::Row { row: r, col: 0, runs: row.encode_runs(0, trimmed) });
                }
            }
        } else {
            if let Some(s) = self.damage.coalesced_scroll()
                && s.n != 0
            {
                // The accumulated n is bounded by the number of line feeds in
                // one batch; saturate rather than wrap if that is absurd.
                let n = i16::try_from(s.n).unwrap_or(if s.n > 0 { i16::MAX } else { i16::MIN });
                ops.push(GridOp::ScrollRegion { top: s.top, bot: s.bot, n });
            }
            for (i, row) in self.rows.iter().enumerate() {
                if let Some((lo, hi)) = row.damage.span() {
                    let Ok(r) = u16::try_from(i) else { break };
                    ops.push(GridOp::Row { row: r, col: lo, runs: row.encode_runs(lo, hi) });
                }
            }
        }

        if self.damage.title_changed {
            ops.push(GridOp::Title(self.title.clone()));
        }
        if self.damage.modes_changed {
            ops.push(GridOp::Modes(self.modes));
        }
        if self.damage.cursor_moved || !ops.is_empty() {
            ops.push(GridOp::Cursor(self.cursor));
        }
        if self.damage.bell {
            ops.push(GridOp::Bell);
        }

        for row in &mut self.rows {
            row.damage.reset();
        }
        self.damage.reset();
        if !ops.is_empty() {
            self.seq += 1;
        }
        GridDelta { base_seq, ops }
    }

    /// Apply a delta produced by another grid.
    ///
    /// Deliberately tolerant: an op naming a row outside this grid is clipped
    /// rather than rejected, because a client may be a different size than the
    /// delta's producer and degrading beats disconnecting.
    pub fn apply(&mut self, delta: &GridDelta) -> Result<()> {
        for op in &delta.ops {
            match op {
                GridOp::Resize(size) => self.resize(*size, Reflow::Truncate)?,
                GridOp::ClearAll => {
                    let blank = Cell::BLANK;
                    for row in &mut self.rows {
                        row.clear(blank);
                    }
                    self.damage.cleared = true;
                }
                GridOp::ScrollRegion { top, bot, n } => {
                    let (saved_top, saved_bot) = (self.scroll_top, self.scroll_bot);
                    self.scroll_top = *top;
                    self.scroll_bot = (*bot).min(self.size.rows);
                    if *n > 0 {
                        self.scroll_up(u16::try_from(*n).unwrap_or(u16::MAX));
                    } else {
                        self.scroll_down(u16::try_from(-i32::from(*n)).unwrap_or(u16::MAX));
                    }
                    self.scroll_top = saved_top;
                    self.scroll_bot = saved_bot;
                }
                GridOp::Row { row, col, runs } => {
                    if let Some(r) = self.rows.get_mut(*row as usize) {
                        r.apply_runs(*col, runs);
                    }
                }
                GridOp::Cursor(c) => {
                    self.cursor = *c;
                    self.cursor.pos.col = self.cursor.pos.col.min(self.size.cols.saturating_sub(1));
                    self.cursor.pos.row = self.cursor.pos.row.min(self.size.rows.saturating_sub(1));
                    self.damage.cursor_moved = true;
                }
                GridOp::Modes(m) => {
                    self.modes = *m;
                    self.damage.modes_changed = true;
                }
                GridOp::Title(t) => self.set_title(t.clone()),
                GridOp::Bell => self.damage.bell = true,
            }
        }
        self.seq = delta.base_seq + 1;
        Ok(())
    }

    // ---- snapshots ----

    /// A complete, self-contained picture of `region`.
    ///
    /// Clamped to the viewport: scrollback is fetched with explicit requests, not
    /// smuggled into a snapshot, so attach cost stays bounded.
    /// [`Grid::snapshot_window`] is that explicit request, and this method's
    /// clamp is deliberately unchanged — every caller that wants the live
    /// viewport keeps getting exactly the live viewport, whatever region it
    /// names.
    #[must_use]
    pub fn snapshot(&self, region: Region) -> Snapshot {
        let top = region.top.max(0);
        let bot = region.bot.min(i64::from(self.size.rows));
        let rows = (top..bot)
            .filter_map(|i| self.rows.get(usize::try_from(i).ok()?))
            .map(|row| SnapshotRow {
                runs: row.encode_runs(0, row.trimmed_len()),
                wrapped: row.wrapped,
            })
            .collect();
        Snapshot {
            size: self.size,
            region: Region { top, bot, left: 0, right: self.size.cols },
            rows,
            cursor: self.cursor,
            modes: self.modes,
            title: self.title.clone(),
            dropped: self.scrollback.dropped(),
            seq: self.seq,
        }
    }

    /// A snapshot of a bounded window that may reach **above** the viewport.
    ///
    /// The explicit scrollback request [`Grid::snapshot`]'s clamp assumes.
    /// `region.bot` anchors the window and `max_rows` bounds it: the answer is
    /// the last `max_rows` rows ending at `bot`, intersected with what this
    /// grid still retains. Rows below zero come out of the compressed
    /// scrollback; rows at or above zero come out of the live viewport, so one
    /// window can straddle the boundary — which is what a half-page scroll
    /// looks like.
    ///
    /// **The answer says how much there was.** [`Snapshot::region`] is the
    /// window actually served, never the one asked for, so a caller that asked
    /// for a thousand rows of a pane holding ten learns that from the reply
    /// rather than from a count it has to trust. [`Snapshot::dropped`] says how
    /// many rows were evicted below the oldest one served, which is the other
    /// half of the same question.
    ///
    /// Bounded on purpose, twice over: `max_rows` is the caller's bound and
    /// [`MAX_WINDOW_ROWS`] is this crate's, which a caller cannot raise. An
    /// unbounded request is how "attach must not cost the history" would come
    /// back as "one page-up must not cost the history".
    #[must_use]
    pub fn snapshot_window(&self, region: Region, max_rows: u16) -> Snapshot {
        let retained = i64::try_from(self.scrollback.len()).unwrap_or(i64::MAX);
        let cap = i64::from(max_rows.min(MAX_WINDOW_ROWS));
        // The window is anchored at `bot` and grows backwards, so `bot` is
        // clamped first and `top` is then held above both the cap and the
        // oldest line still retained.
        let bot = region.bot.clamp(-retained, i64::from(self.size.rows));
        let top = region.top.max(bot - cap).clamp(-retained, bot);
        let rows = (top..bot).map(|i| self.window_row(i)).collect();
        Snapshot {
            size: self.size,
            region: Region { top, bot, left: 0, right: self.size.cols },
            rows,
            cursor: self.cursor,
            modes: self.modes,
            title: self.title.clone(),
            dropped: self.scrollback.dropped(),
            seq: self.seq,
        }
    }

    /// One row of a window, from scrollback below zero and the viewport above.
    ///
    /// A row the grid does not have encodes as an empty row rather than being
    /// skipped, because a window's rows are positional: dropping one would
    /// shift every row after it up by one and the caller would have no way to
    /// tell.
    fn window_row(&self, idx: i64) -> SnapshotRow {
        if idx >= 0 {
            return match usize::try_from(idx).ok().and_then(|i| self.rows.get(i)) {
                Some(row) => SnapshotRow {
                    runs: row.encode_runs(0, row.trimmed_len()),
                    wrapped: row.wrapped,
                },
                None => SnapshotRow { runs: Vec::new(), wrapped: false },
            };
        }
        // `row_from_end(0)` is the row that left the viewport most recently,
        // which is row -1.
        let back = usize::try_from(-idx - 1).unwrap_or(usize::MAX);
        match self.scrollback.row_from_end(back) {
            Some(sr) => SnapshotRow { runs: sr.runs.to_vec(), wrapped: sr.wrapped },
            None => SnapshotRow { runs: Vec::new(), wrapped: false },
        }
    }

    /// Replace this grid's state with a snapshot's.
    ///
    /// This is the resync path: when deltas have been dropped under backpressure,
    /// the client stops trying to catch up and takes the authoritative picture.
    pub fn restore(&mut self, snap: &Snapshot) -> Result<()> {
        self.resize(snap.size, Reflow::Truncate)?;
        let blank = Cell::BLANK;
        for row in &mut self.rows {
            row.clear(blank);
        }
        let start = usize::try_from(snap.region.top.max(0)).unwrap_or(0);
        for (i, srow) in snap.rows.iter().enumerate() {
            if let Some(row) = self.rows.get_mut(start + i) {
                row.apply_runs(0, &srow.runs);
                row.wrapped = srow.wrapped;
            }
        }
        self.cursor = snap.cursor;
        self.modes = snap.modes;
        self.title = clamp_title(snap.title.clone());
        self.seq = snap.seq;
        self.damage.cleared = true;
        Ok(())
    }

    /// Byte cost of the viewport plus scrollback plus arena, for `artm ls --mem`.
    #[must_use]
    pub fn memory_bytes(&self) -> usize {
        self.size.area() * std::mem::size_of::<Cell>()
            + self.scrollback.bytes()
            + self.arena.bytes()
            + self.title.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn grid(cols: u16, rows: u16) -> Grid {
        Grid::with_size(Size::new(cols, rows))
    }

    /// Dump of everything a client must agree with the daemon about.
    fn observable(g: &Grid) -> (Snapshot, Cursor, String, ModeFlags) {
        (g.snapshot(Region::viewport(g.size())), g.cursor(), g.title().to_owned(), g.modes())
    }

    #[test]
    fn prints_text_and_wraps_lines() {
        let mut g = grid(20, 5);
        g.feed(b"hi\r\nthere");
        assert_eq!(g.line_text(0).unwrap(), "hi");
        assert_eq!(g.line_text(1).unwrap(), "there");
    }

    /// The test the whole rendering architecture rests on.
    #[test]
    fn delta_roundtrip_makes_two_grids_identical() {
        let mut a = grid(40, 10);
        let mut b = grid(40, 10);
        a.feed(b"hi\r\nthere\x1b[31m!");
        let delta = a.take_delta();
        assert!(!delta.is_empty());
        b.apply(&delta).unwrap();
        assert_eq!(observable(&a), observable(&b), "grids diverged after a delta");
    }

    #[test]
    fn delta_roundtrip_survives_many_batches() {
        let mut a = grid(40, 10);
        let mut b = grid(40, 10);
        let feeds: [&[u8]; 6] = [
            b"line one\r\n",
            b"\x1b[1;34mbold blue\x1b[0m\r\n",
            b"\x1b[2J\x1b[H cleared ",
            b"\x1b[5;10Hpositioned",
            b"\x1b]0;my title\x07",
            b"tail\r\n",
        ];
        for f in feeds {
            a.feed(f);
            let d = a.take_delta();
            b.apply(&d).unwrap();
            assert_eq!(observable(&a), observable(&b), "diverged after {f:?}");
        }
    }

    /// The flood case: streaming lines must produce one scroll op, not a repaint.
    #[test]
    fn streaming_output_emits_one_scroll_region_op() {
        let mut g = grid(40, 10);
        g.take_delta();
        let mut payload = Vec::new();
        for i in 0..200 {
            payload.extend_from_slice(format!("line {i}\r\n").as_bytes());
        }
        g.feed(&payload);
        let delta = g.take_delta();

        let scrolls: Vec<_> = delta
            .ops
            .iter()
            .filter_map(|op| match op {
                GridOp::ScrollRegion { n, .. } => Some(*n),
                _ => None,
            })
            .collect();
        assert_eq!(scrolls.len(), 1, "200 line feeds must coalesce into one scroll op");
        assert!(!delta.ops.iter().any(|op| matches!(op, GridOp::ClearAll)), "no full repaint");
        // Only the ten visible rows need patching, not two hundred.
        let row_ops = delta.ops.iter().filter(|op| matches!(op, GridOp::Row { .. })).count();
        assert!(row_ops <= 10, "expected <= 10 row patches, got {row_ops}");
    }

    #[test]
    fn scroll_delta_roundtrips_to_the_same_content() {
        let mut a = grid(20, 5);
        let mut b = grid(20, 5);
        a.take_delta();
        a.feed(b"a\r\nb\r\nc\r\nd\r\ne\r\nf\r\ng\r\n");
        let d = a.take_delta();
        b.apply(&d).unwrap();
        assert_eq!(observable(&a), observable(&b), "scrolled grids must match");
        // The first lines have left the viewport into scrollback.
        assert!(a.scrollback().len() >= 2);
    }

    #[test]
    fn scrolled_lines_land_in_scrollback_and_are_readable() {
        let mut g = grid(20, 3);
        g.feed(b"one\r\ntwo\r\nthree\r\nfour\r\n");
        assert_eq!(g.line_text(-1).unwrap(), "two", "-1 is the newest scrolled-out line");
        assert_eq!(g.line_text(-2).unwrap(), "one");
    }

    #[test]
    fn single_character_edit_patches_a_single_cell() {
        let mut g = grid(80, 24);
        g.feed(b"hello world");
        g.take_delta();
        g.feed(b"\x1b[1;1HH");
        let d = g.take_delta();
        let rows: Vec<_> = d
            .ops
            .iter()
            .filter_map(|op| match op {
                GridOp::Row { row, col, runs } => Some((*row, *col, runs.len())),
                _ => None,
            })
            .collect();
        assert_eq!(rows.len(), 1, "one edit, one row op");
        assert_eq!(rows[0].0, 0);
        let cells = rows[0].2;
        assert!(cells <= 2, "expected a tiny patch, got {cells} runs");
    }

    #[test]
    fn sgr_colors_and_attributes_are_recorded() {
        let mut g = grid(20, 3);
        g.feed(b"\x1b[1;31;44mX\x1b[0mY");
        let row = g.row(0).unwrap();
        let x = row.get(0).unwrap();
        assert!(x.attrs.contains(Attrs::BOLD));
        assert_eq!(x.fg, crate::cell::Color::indexed(1));
        assert_eq!(x.bg, crate::cell::Color::indexed(4));
        let y = row.get(1).unwrap();
        assert!(!y.attrs.contains(Attrs::BOLD), "SGR 0 must reset");
        assert!(y.fg.is_default());
    }

    #[test]
    fn truecolor_sgr_is_parsed_in_both_forms() {
        let mut g = grid(10, 2);
        g.feed(b"\x1b[38;2;10;20;30mA");
        assert_eq!(g.row(0).unwrap().get(0).unwrap().fg, crate::cell::Color::rgb(10, 20, 30));
        let mut h = grid(10, 2);
        h.feed(b"\x1b[38:2::40:50:60mB");
        assert_eq!(h.row(0).unwrap().get(0).unwrap().fg, crate::cell::Color::rgb(40, 50, 60));
    }

    #[test]
    fn wide_glyph_occupies_two_cells_with_a_spacer() {
        let mut g = grid(10, 2);
        g.feed("\u{4F60}\u{597D}".as_bytes());
        let row = g.row(0).unwrap();
        assert!(row.get(0).unwrap().attrs.contains(Attrs::WIDE));
        assert!(row.get(1).unwrap().text.is_spacer());
        assert!(row.get(2).unwrap().attrs.contains(Attrs::WIDE));
        assert_eq!(g.line_text(0).unwrap(), "\u{4F60}\u{597D}", "spacers are skipped in text");
    }

    #[test]
    fn combining_mark_attaches_to_the_preceding_cell() {
        let mut g = grid(10, 2);
        g.feed("e\u{301}x".as_bytes());
        assert_eq!(g.line_text(0).unwrap(), "e\u{301}x");
        assert!(g.row(0).unwrap().get(0).unwrap().text.is_interned());
    }

    #[test]
    fn deferred_wrap_does_not_scroll_until_the_next_glyph() {
        let mut g = grid(4, 3);
        g.feed(b"abcd");
        assert_eq!(g.cursor().pos.row, 0, "writing exactly to the margin must not wrap yet");
        g.feed(b"e");
        assert_eq!(g.cursor().pos.row, 1, "the next glyph performs the wrap");
        assert_eq!(g.line_text(0).unwrap(), "abcd");
        assert_eq!(g.line_text(1).unwrap(), "e");
    }

    #[test]
    fn autowrap_off_overwrites_the_last_column() {
        let mut g = grid(4, 3);
        g.feed(b"\x1b[?7l");
        g.feed(b"abcdefg");
        assert_eq!(g.cursor().pos.row, 0);
        assert_eq!(g.line_text(0).unwrap(), "abcg", "last column is overwritten in place");
    }

    #[test]
    fn cursor_positioning_and_erase_work() {
        let mut g = grid(10, 4);
        g.feed(b"aaaa\r\nbbbb\r\ncccc");
        g.feed(b"\x1b[2;2H");
        assert_eq!(g.cursor().pos, Pos::new(1, 1), "CUP is 1-based");
        g.feed(b"\x1b[K");
        assert_eq!(g.line_text(1).unwrap(), "b", "EL 0 erases to end of line");
        g.feed(b"\x1b[2J");
        assert_eq!(g.line_text(0).unwrap(), "", "ED 2 clears the screen");
    }

    #[test]
    fn scroll_region_confines_line_feeds() {
        let mut g = grid(10, 6);
        g.feed(b"\x1b[2;4r");
        assert_eq!(g.scroll_region(), (1, 4));
        g.feed(b"\x1b[2;1Hx\r\ny\r\nz\r\nw");
        // Row 0 and rows 4..6 are outside the region and must be untouched.
        assert_eq!(g.line_text(0).unwrap(), "");
        assert_eq!(g.line_text(4).unwrap(), "");
    }

    #[test]
    fn save_and_restore_cursor_roundtrip() {
        let mut g = grid(20, 5);
        g.feed(b"\x1b[3;7H\x1b7\x1b[1;1H\x1b8");
        assert_eq!(g.cursor().pos, Pos::new(6, 2), "DECRC returns to the saved position");
    }

    #[test]
    fn title_is_taken_from_osc_zero_and_two() {
        let mut g = grid(10, 2);
        g.feed(b"\x1b]0;first\x07");
        assert_eq!(g.title(), "first");
        g.feed(b"\x1b]2;second\x1b\\");
        assert_eq!(g.title(), "second");
    }

    #[test]
    fn modes_are_tracked_and_reported_in_deltas() {
        let mut g = grid(10, 3);
        g.take_delta();
        g.feed(b"\x1b[?1049h\x1b[?2004h");
        assert!(g.modes().contains(ModeFlags::ALT_SCREEN));
        assert!(g.modes().contains(ModeFlags::BRACKETED_PASTE));
        let d = g.take_delta();
        assert!(d.ops.iter().any(|op| matches!(op, GridOp::Modes(_))));
    }

    #[test]
    fn bell_is_reported_once_per_batch() {
        let mut g = grid(10, 2);
        g.take_delta();
        g.feed(b"\x07\x07");
        let d = g.take_delta();
        assert_eq!(d.ops.iter().filter(|op| matches!(op, GridOp::Bell)).count(), 1);
    }

    #[test]
    fn an_idle_grid_produces_an_empty_delta() {
        let mut g = grid(20, 5);
        g.feed(b"something");
        g.take_delta();
        let d = g.take_delta();
        assert!(d.is_empty(), "no changes must mean no ops on a frame tick");
    }

    #[test]
    fn snapshot_restore_reproduces_the_grid() {
        let mut a = grid(30, 8);
        a.feed(b"\x1b[33mhello\x1b[0m\r\nworld\x1b]0;t\x07");
        let snap = a.snapshot(Region::viewport(a.size()));
        let mut b = grid(10, 2);
        b.restore(&snap).unwrap();
        assert_eq!(observable(&a), observable(&b), "restore must reproduce the source");
    }

    #[test]
    fn resize_truncates_and_clamps_the_cursor() {
        let mut g = grid(20, 6);
        g.feed(b"0123456789abcdefghij\r\nsecond\r\nthird");
        g.feed(b"\x1b[6;20H");
        g.resize(Size::new(10, 3), Reflow::Truncate).unwrap();
        assert_eq!(g.size(), Size::new(10, 3));
        assert_eq!(g.line_text(0).unwrap(), "0123456789", "truncated, not rewrapped");
        assert!(g.cursor().pos.col < 10 && g.cursor().pos.row < 3, "cursor clamped");
    }

    #[test]
    fn rewrap_is_refused_rather_than_approximated() {
        let mut g = grid(20, 5);
        let err = g.resize(Size::new(10, 5), Reflow::Rewrap).unwrap_err();
        assert!(matches!(err, Error::Unsupported(_)));
        assert_eq!(g.size(), Size::new(20, 5), "a refused resize changes nothing");
    }

    #[test]
    fn insert_and_delete_lines_respect_the_region() {
        let mut g = grid(10, 5);
        g.feed(b"a\r\nb\r\nc\r\nd\r\ne");
        g.feed(b"\x1b[2;1H\x1b[L");
        assert_eq!(g.line_text(1).unwrap(), "", "IL opens a blank line");
        assert_eq!(g.line_text(2).unwrap(), "b", "and pushes the rest down");
        g.feed(b"\x1b[2;1H\x1b[M");
        assert_eq!(g.line_text(1).unwrap(), "b", "DL pulls it back");
    }

    #[test]
    fn unhandled_sequences_are_counted_not_fatal() {
        let mut g = grid(10, 3);
        // A DCS string and a deliberately silly CSI.
        g.feed(b"\x1bP1$r0m\x1b\\\x1b[9999Z");
        assert!(g.unhandled().total() > 0, "unknown sequences should be counted");
        assert_eq!(g.line_text(0).unwrap(), "", "and must not corrupt the grid");
    }

    #[test]
    fn escape_sequence_split_across_feeds_is_still_parsed() {
        let mut g = grid(10, 3);
        g.feed(b"\x1b[3");
        g.feed(b"1mZ");
        assert_eq!(g.row(0).unwrap().get(0).unwrap().fg, crate::cell::Color::indexed(1));
    }

    #[test]
    fn tail_lines_returns_content_not_geometry() {
        let mut g = grid(20, 30);
        g.feed(b"alpha\r\nbeta\r\ngamma\r\n");
        let tail = g.tail_lines(2);
        assert_eq!(tail, vec!["beta".to_owned(), "gamma".to_owned()]);
    }

    #[test]
    fn text_region_joins_lines_with_newlines() {
        let mut g = grid(20, 5);
        g.feed(b"one\r\ntwo\r\n");
        let t = g.text_region(Region { top: 0, bot: 2, left: 0, right: 20 });
        assert_eq!(t, "one\ntwo");
    }

    #[test]
    fn memory_accounting_is_reported() {
        let g = grid(200, 50);
        let bytes = g.memory_bytes();
        assert_eq!(bytes, 200 * 50 * 16, "a fresh 200x50 viewport is 160 KiB");
    }

    #[test]
    fn a_one_column_grid_does_not_panic() {
        let mut g = grid(1, 1);
        g.feed(b"abc\r\ndef\x1b[2J\x1b[H\x1b[10;10H");
        let _ = g.take_delta();
        assert_eq!(g.size(), Size::new(1, 1));
    }

    #[test]
    fn zero_size_is_clamped_to_one() {
        let g = Grid::with_size(Size::new(0, 0));
        assert_eq!(g.size(), Size::new(1, 1), "a zero grid would break every index");
    }

    // ---- bounded scrollback windows ----

    /// A grid that has printed `lines` numbered lines, so some of them are in
    /// scrollback and the rest are still on screen.
    fn with_history(cols: u16, rows: u16, lines: usize) -> Grid {
        let mut g = grid(cols, rows);
        for i in 0..lines {
            g.feed(format!("l{i}\r\n").as_bytes());
        }
        g
    }

    fn win(cols: u16, top: i64, bot: i64) -> Region {
        Region { top, bot, left: 0, right: cols }
    }

    /// The text of each row a window served, in the order it served them.
    fn window_text(snap: &Snapshot) -> Vec<String> {
        snap.rows
            .iter()
            .map(|sr| {
                let mut row = Row::new(snap.size.cols);
                row.apply_runs(0, &sr.runs);
                row.text(|_| None)
            })
            .collect()
    }

    /// The whole point of the method: rows the viewport no longer holds.
    ///
    /// If this regresses, a page-up draws the present as the past — the exact
    /// failure the daemon used to refuse a scroll rather than risk.
    #[test]
    fn a_window_above_the_viewport_serves_the_rows_the_grid_retains() {
        let g = with_history(20, 4, 12);
        let snap = g.snapshot_window(win(20, -4, 0), 4);
        assert_eq!(snap.region.top, -4);
        assert_eq!(snap.region.bot, 0);
        assert_eq!(window_text(&snap), vec!["l5", "l6", "l7", "l8"]);
    }

    /// The equivalence that makes a window trustworthy: index `i` of a window
    /// is the line `line_text(i)` names, for every index on both sides of the
    /// viewport boundary. An off-by-one here would show the user somebody
    /// else's line with no way to tell.
    #[test]
    fn every_row_a_window_serves_is_the_line_that_index_names() {
        let g = with_history(20, 5, 40);
        let retained = i64::try_from(g.scrollback().len()).unwrap();
        for bot in -retained..=i64::from(g.size().rows) {
            for len in 0..8 {
                let snap = g.snapshot_window(win(20, bot - len, bot), 64);
                let text = window_text(&snap);
                for (n, idx) in (snap.region.top..snap.region.bot).enumerate() {
                    assert_eq!(
                        text[n],
                        g.line_text(idx).unwrap_or_default(),
                        "row {n} of the window for {:?} should be line {idx}",
                        snap.region
                    );
                }
            }
        }
    }

    /// A window straddles the boundary, because a half-page scroll does: the
    /// top half is history and the bottom half is still live.
    #[test]
    fn a_window_joins_scrollback_to_the_live_viewport_in_one_answer() {
        let g = with_history(20, 4, 12);
        let snap = g.snapshot_window(win(20, -2, 2), 4);
        assert_eq!(window_text(&snap), vec!["l7", "l8", "l9", "l10"]);
    }

    /// A scroll past the oldest retained line is clamped, and the answer says
    /// where it actually starts. Silently returning fewer rows with the asked
    /// region attached would make the client draw them at the wrong offset.
    #[test]
    fn a_window_past_the_oldest_retained_line_is_clamped_and_the_region_says_so() {
        let g = with_history(20, 4, 12);
        let retained = i64::try_from(g.scrollback().len()).unwrap();
        let snap = g.snapshot_window(win(20, -100_000, 0), u16::MAX);
        assert_eq!(snap.region.top, -retained, "no older line exists to serve");
        assert_eq!(snap.rows.len(), usize::try_from(retained).unwrap());
    }

    /// A pane that has never scrolled has no history, and the honest answer is
    /// an empty window rather than the live viewport wearing a negative
    /// region — which is what `snapshot` would have handed back.
    #[test]
    fn a_window_in_a_pane_with_no_scrollback_at_all_is_empty_not_the_viewport() {
        let mut g = grid(20, 4);
        g.feed(b"only this");
        assert!(g.scrollback().is_empty());
        let snap = g.snapshot_window(win(20, -5, 0), 4);
        assert!(snap.region.is_empty(), "{:?}", snap.region);
        assert!(snap.rows.is_empty());
        // The contrast, stated: the viewport-clamped path answers with the
        // present no matter what is asked, which is why it must not be the
        // path a scroll takes.
        assert_eq!(g.snapshot(win(20, -5, 0)).region.top, 0);
    }

    /// The cap is this crate's, not the caller's. If this regresses, one
    /// page-up costs the whole retained history on the socket.
    #[test]
    fn a_window_larger_than_the_cap_is_cut_back_to_it_from_the_anchor() {
        let g = with_history(20, 4, 4_000);
        let snap = g.snapshot_window(win(20, i64::MIN / 2, 0), u16::MAX);
        assert_eq!(snap.rows.len(), usize::from(MAX_WINDOW_ROWS));
        assert_eq!(snap.region.bot, 0, "the anchor is kept and the top is raised");
        assert_eq!(snap.region.top, -i64::from(MAX_WINDOW_ROWS));
        // A caller's own bound is honoured below the crate's.
        assert_eq!(g.snapshot_window(win(20, -10_000, 0), 7).rows.len(), 7);
    }

    /// The arithmetic, over every shape of request: a window is never longer
    /// than it was allowed to be, never reaches past what the grid holds, and
    /// always carries exactly as many rows as its region claims.
    #[test]
    fn a_window_never_exceeds_its_bounds_whatever_it_is_asked_for() {
        let g = with_history(20, 5, 60);
        let retained = i64::try_from(g.scrollback().len()).unwrap();
        let rows = i64::from(g.size().rows);
        for top in [i64::MIN / 2, -1_000, -retained - 1, -3, 0, 2, 9, i64::MAX / 2] {
            for bot in [i64::MIN / 2, -1_000, -2, 0, 3, rows, 99, i64::MAX / 2] {
                for max in [0u16, 1, 4, 64, u16::MAX] {
                    let snap = g.snapshot_window(win(20, top, bot), max);
                    let r = snap.region;
                    assert!(r.top <= r.bot, "inverted {r:?}");
                    assert_eq!(snap.rows.len(), usize::try_from(r.rows()).unwrap(), "{r:?}");
                    assert!(r.rows() <= i64::from(max.min(MAX_WINDOW_ROWS)), "{r:?} for max {max}");
                    assert!(r.top >= -retained, "{r:?} reaches below the oldest line");
                    assert!(r.bot <= rows, "{r:?} reaches past the live bottom");
                    assert_eq!(r.bot, bot.clamp(-retained, rows), "the anchor moves only to fit");
                    assert_eq!(r.left, 0);
                    assert_eq!(r.right, g.size().cols);
                }
            }
        }
    }

    /// Scrollback rows are addressable, so a byte-driven eviction has to leave
    /// the numbering truthful: the oldest row a window can serve must still be
    /// the line `dropped` lines after the first one ever archived. If this
    /// regresses, a page-up draws the wrong history and nothing says so.
    #[test]
    fn dropped_stays_truthful_after_a_byte_driven_eviction() {
        let budget = 16 * 1024;
        let mut g = Grid::new(Size::new(80, 5), Limits { max_rows: usize::MAX, max_bytes: budget });
        for i in 0..600 {
            g.feed(format!("line {i} {}\r\n", "-".repeat(40)).as_bytes());
        }

        let dropped = g.scrollback().dropped();
        let retained = g.scrollback().len();
        assert!(dropped > 0, "the byte budget must have bitten with no row cap at all");
        assert!(g.scrollback().bytes() <= budget, "{} over {budget}", g.scrollback().bytes());

        // Lines leave the viewport oldest first, so line N is the Nth archived.
        let oldest = g.line_text(-i64::try_from(retained).unwrap()).unwrap();
        assert!(
            oldest.starts_with(&format!("line {dropped} ")),
            "oldest retained row is {oldest:?}, but {dropped} dropped says it should be line \
             {dropped}"
        );

        // And the window agrees with the counter it reports alongside.
        let snap = g.snapshot_window(win(80, i64::MIN / 2, 0), MAX_WINDOW_ROWS);
        assert_eq!(snap.dropped, dropped);
        assert!(
            snap.region.top >= -i64::try_from(retained).unwrap(),
            "{:?} reaches below the oldest row that survived eviction",
            snap.region
        );
        assert_eq!(
            window_text(&snap).first().map(String::as_str),
            Some(oldest.as_str()),
            "the first row served is the oldest row retained"
        );
    }

    /// Existing callers must be unaffected: `snapshot` is still the viewport
    /// whatever it is handed, which is what bounds the cost of an attach.
    #[test]
    fn the_viewport_clamp_on_the_old_snapshot_path_is_unchanged() {
        let g = with_history(20, 4, 12);
        let snap = g.snapshot(win(20, -50, 50));
        assert_eq!(snap.region, win(20, 0, 4));
        assert_eq!(snap.rows.len(), 4);
    }

    // ---- memory bounds: grapheme arena, OSC, title ----

    /// `e` and a hundred thousand combining acutes used to intern a fresh copy
    /// of the growing cluster per mark: about 10^10 bytes. The cluster now
    /// stops at its cap and the rest are dropped and counted.
    #[test]
    fn a_flood_of_combining_marks_stays_bounded_and_fast() {
        let mut g = grid(10, 2);
        let mut input = String::from("e");
        input.extend(std::iter::repeat_n('\u{301}', 100_000));
        let started = std::time::Instant::now();
        g.feed(input.as_bytes());
        let elapsed = started.elapsed();
        assert!(elapsed < std::time::Duration::from_secs(10), "took {elapsed:?}");
        let text = g.line_text(0).unwrap();
        assert!(text.len() <= GraphemeArena::MAX_CLUSTER_BYTES, "cluster is {} bytes", text.len());
        assert!(text.starts_with("e\u{301}"));
        assert!(g.arena.len() <= GraphemeArena::MAX_CLUSTER_BYTES, "{} entries", g.arena.len());
        assert!(g.memory_bytes() < 200 * 1024, "{} bytes", g.memory_bytes());
        assert!(g.unhandled().arena_full >= 99_000, "dropped marks are counted");
    }

    #[test]
    fn a_repeated_cluster_is_interned_once() {
        let mut g = grid(80, 2);
        for _ in 0..50 {
            g.feed("e\u{301}".as_bytes());
        }
        assert_eq!(g.arena.len(), 1);
        assert_eq!(g.line_text(0).unwrap(), "e\u{301}".repeat(50));
    }

    /// RIS clears the screen, not the scrollback (as in xterm), so it must not
    /// clear the arena the scrollback's cells index into: the next cluster
    /// interned used to take index 0 and rewrite old history.
    #[test]
    fn ris_keeps_the_clusters_scrollback_still_names() {
        let mut g = grid(10, 2);
        g.feed("e\u{301}\r\nx\r\ny".as_bytes());
        assert_eq!(g.line_text(-1).unwrap(), "e\u{301}", "the cluster is in scrollback");
        g.feed(b"\x1bc");
        g.feed("a\u{308}".as_bytes());
        assert_eq!(g.line_text(0).unwrap(), "a\u{308}");
        assert_eq!(g.line_text(-1).unwrap(), "e\u{301}", "RIS corrupted scrollback text");
        assert_eq!(g.scrollback().len(), 1, "RIS keeps scrollback");
    }

    /// Distinct clusters overwritten in place leave garbage entries behind;
    /// compaction must reclaim them without disturbing a cluster that is still
    /// named, on screen or in scrollback.
    #[test]
    fn compaction_reclaims_dead_clusters_and_keeps_live_ones() {
        let mut g = grid(10, 3);
        g.feed("o\u{308}\r\n".as_bytes());
        g.feed(b"\r\n\r\n");
        assert_eq!(g.line_text(-1).unwrap(), "o\u{308}");
        // Forty thousand distinct clusters: a base letter and two marks.
        let cluster = |i: u32| -> String {
            let base = char::from_u32(u32::from(b'a') + i % 26).unwrap();
            let m1 = char::from_u32(0x300 + (i / 26) % 112).unwrap();
            let m2 = char::from_u32(0x300 + (i / (26 * 112)) % 112).unwrap();
            format!("{base}{m1}{m2}")
        };
        let mut peak = 0;
        for i in 0..40_000u32 {
            g.feed(format!("\r{}", cluster(i)).as_bytes());
            peak = peak.max(g.arena.len());
        }
        assert!(peak <= 2 * ARENA_COMPACT_MIN, "arena peaked at {peak} entries");
        assert_eq!(g.line_text(-1).unwrap(), "o\u{308}", "scrollback cluster survived");
        assert_eq!(g.line_text(2).unwrap(), cluster(39_999));
    }

    #[test]
    fn a_long_title_is_clamped_on_a_char_boundary() {
        let mut g = grid(10, 2);
        let long = "\u{e9}".repeat(3_000);
        g.feed(format!("\x1b]0;{long}\x07").as_bytes());
        assert!(g.title().len() <= MAX_TITLE_BYTES);
        assert!(g.title().len() > MAX_TITLE_BYTES - 4);
        assert!(g.title().chars().all(|c| c == '\u{e9}'));
    }

    /// An OSC past `MAX_OSC_BYTES` is aborted: it is not acted on, its tail is
    /// not printed as text, and the parser is usable afterwards. Fed in pieces,
    /// as a PTY would deliver it.
    #[test]
    fn an_overlong_osc_is_aborted_and_its_tail_skipped() {
        use crate::perform::MAX_OSC_BYTES;
        for terminator in [&b"\x07"[..], b"\x1b\\"] {
            let mut g = grid(20, 2);
            g.feed(b"\x1b]0;");
            let chunk = vec![b'a'; 4096];
            for _ in 0..(4 * MAX_OSC_BYTES / chunk.len()) {
                g.feed(&chunk);
            }
            assert!(matches!(g.osc_guard, OscGuard::Skipping));
            g.feed(terminator);
            g.feed(b"ok");
            assert_eq!(g.title(), "", "a truncated title must not be applied");
            assert_eq!(g.line_text(0).unwrap(), "ok", "the OSC's tail leaked as text");
            g.feed(b"\x1b]2;short\x07");
            assert_eq!(g.title(), "short", "OSC parsing works afterwards");
        }
    }

    #[test]
    fn an_osc_at_the_cap_is_still_honoured() {
        use crate::perform::MAX_OSC_BYTES;
        let mut g = grid(20, 2);
        let title = "t".repeat(MAX_OSC_BYTES - 2);
        g.feed(format!("\x1b]0;{title}\x07").as_bytes());
        assert_eq!(g.title().len(), MAX_TITLE_BYTES, "dispatched, then clamped");
    }

    #[test]
    fn a_tab_on_the_widest_grid_does_not_overflow() {
        let mut g = grid(u16::MAX, 1);
        g.feed(b"\x1b[65535G\t");
        assert_eq!(g.cursor().pos.col, u16::MAX - 1);
        g.feed(b"\x1b[65530G\t");
        assert_eq!(g.cursor().pos.col, u16::MAX - 1);
    }

    #[test]
    fn resize_resets_both_edges_of_the_scroll_region() {
        let mut g = grid(10, 10);
        g.feed(b"\x1b[3;8r");
        assert_eq!(g.scroll_region(), (2, 8));
        g.resize(Size::new(10, 5), Reflow::Truncate).unwrap();
        assert_eq!(g.scroll_region(), (0, 5));
        g.resize(Size::new(10, 12), Reflow::Truncate).unwrap();
        assert_eq!(g.scroll_region(), (0, 12));
    }
}
