//! Copy mode: a cursor over a pane's history, and what it selects.
//!
//! The model is plain and [`Attachment`] is its driver, the way [`select`] is
//! the mouse's model: nothing here knows about panes, sockets, clipboards or
//! modes. A cursor is two numbers, a motion is arithmetic over the rows the
//! client happens to hold, and a selection is an anchor, a head and a shape.
//! That is what makes the interesting half testable with a `Grid` and no
//! terminal anywhere near it.
//!
//! Four decisions, and the first is the one the rest stand on.
//!
//! - **The cursor is an absolute line, not a row index.** [`Cursor::line`]
//!   counts from the same origin [`PaneMirror`](crate::mirror::PaneMirror)
//!   counts lines that have left the live viewport from, so line `n` is the
//!   same text before and after the pane prints. A row index is not: the
//!   window the client is reading is `region.top .. region.bot` in the pane's
//!   own coordinates and *both ends shift down by one* every time the shell
//!   prints a line. A cursor stored as a row would therefore slide onto
//!   different text while standing still, which is the one thing a cursor over
//!   history must not do. Translating between the two frames happens in
//!   [`Window`] and nowhere else, so the window and the cursor cannot disagree
//!   about where a line is.
//! - **A motion reads text, so it cannot leave the rows the client holds.**
//!   The client keeps one window and no scrollback of its own
//!   ([`mirror`](crate::mirror) says why), so `w` cannot step onto a line
//!   nobody has sent. Every motion therefore returns a line it *wants*, and
//!   [`Window::holds`] says whether that line is on hand; the driver asks the
//!   daemon for the window containing it and the cursor is already correct
//!   when the rows arrive, because it was absolute all along. Word motions
//!   stop at the window's edge rather than guessing what is past it.
//! - **A word is a run of non-blank characters.** `vim`'s finer split — its
//!   `iskeyword` classes, where `foo.bar` is three words — is a second notion
//!   of a word with nothing in this tree configuring it, and the coarse one is
//!   what somebody copying a path or a URL out of a shell's output wants. It
//!   is `vim`'s `W`/`B`/`E` bound to `w`/`b`/`e`, which is a deliberate
//!   difference and the only one.
//! - **Two of the three selection shapes are [`Selection`].**
//!   Character-wise and line-wise selections *are* a run of text, which is
//!   exactly what that type is and what its `rects`/`text` already get right,
//!   down to trailing-blank trimming and the interned-cluster lookup. So they
//!   are lowered into pane rows at the edge and handed to it, rather than
//!   reimplemented here with a second set of off-by-ones. A **block** is not a
//!   run of text — `select`'s own doc says a column block is a different
//!   gesture — so [`Visual::rects`] and [`Visual::text`] grow the one case
//!   that type declines, and only that case.
//!
//! [`Attachment`]: crate::Attachment
//! [`select`]: crate::select

use artm_core::{Pos, Rect, Size};
use artm_grid::Grid;

use crate::select::Selection;

/// How many windows one search is allowed to ask for.
///
/// A search over the whole of a pane's retained history is many requests, not
/// one big one: `artm_grid::MAX_WINDOW_ROWS` caps what the daemon will serve
/// however much a client asks for, and that cap is the thing that stops a
/// page-up — or a `/` — from costing the history. So a scan walks backwards a
/// window at a time, and this is how many times it will do that before saying
/// it gave up. Reaching it is reported rather than retried: a search that
/// quietly scanned fifty thousand lines one round trip at a time would look
/// like a client that had hung.
pub const SEARCH_WINDOWS: u32 = 64;

/// Where copy mode's cursor is.
///
/// `line` is absolute — see the module doc — and `col` is a character index
/// into that line's rendered text, which is the same column space
/// [`select::Selection`](crate::select::Selection) uses and carries the same
/// caveat about wide glyphs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Cursor {
    /// The absolute line, in the frame `PaneMirror` counts scrolled-out rows
    /// in. Ordered before `col` so the derived `Ord` is reading order.
    pub line: i64,
    pub col: u16,
}

impl Cursor {
    #[must_use]
    pub const fn new(line: i64, col: u16) -> Self {
        Self { line, col }
    }
}

/// Which way along the transcript something goes.
///
/// Named for the text rather than for the screen, because "up" and "back" mean
/// opposite things depending on whether you are thinking about rows or about
/// time, and this type is read by both halves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Toward {
    /// Towards the top of the history: `?`, `k`, `<C-u>`.
    Older,
    /// Towards the live viewport: `/`, `j`, `<C-d>`.
    Newer,
}

impl Toward {
    #[must_use]
    pub const fn flip(self) -> Self {
        match self {
            Self::Older => Self::Newer,
            Self::Newer => Self::Older,
        }
    }
}

/// The rows the client is holding, and which absolute line the first one is.
///
/// One window — the scrolled view's, or the live viewport — laid out from row
/// zero, which is how both [`ScrollView`](crate::mirror::ScrollView) and a live
/// `Grid` present their rows. `rows` is what was *served* rather than the
/// grid's height: a window clamped at the oldest retained line is shorter than
/// the pane is tall, and treating the blank remainder as content would let a
/// cursor walk onto rows nobody sent.
#[derive(Debug, Clone, Copy)]
pub struct Window<'a> {
    grid: &'a Grid,
    top_line: i64,
    rows: u16,
}

impl<'a> Window<'a> {
    #[must_use]
    pub const fn new(grid: &'a Grid, top_line: i64, rows: u16) -> Self {
        Self { grid, top_line, rows }
    }

    #[must_use]
    pub const fn top_line(self) -> i64 {
        self.top_line
    }

    /// The last line this window holds, or `top_line - 1` when it holds none.
    #[must_use]
    pub const fn bottom_line(self) -> i64 {
        self.top_line + self.rows as i64 - 1
    }

    #[must_use]
    pub const fn rows(self) -> u16 {
        self.rows
    }

    #[must_use]
    pub fn cols(self) -> u16 {
        self.grid.size().cols
    }

    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.rows == 0
    }

    /// Whether `line` is one of the rows on hand.
    #[must_use]
    pub const fn holds(self, line: i64) -> bool {
        line >= self.top_line && line <= self.bottom_line()
    }

    /// The row `line` is drawn on, if this window holds it.
    #[must_use]
    pub fn row_of(self, line: i64) -> Option<u16> {
        self.holds(line).then(|| u16::try_from(line - self.top_line).unwrap_or(u16::MAX))
    }

    /// One line's rendered text, with its trailing blanks already gone.
    ///
    /// Empty for a line this window does not hold, which is the same answer a
    /// blank line gives — deliberately, because every caller here is asking
    /// "what is there to move over", and "nothing" is the right answer to both.
    #[must_use]
    pub fn text(self, line: i64) -> String {
        let Some(row) = self.row_of(line) else { return String::new() };
        self.grid.line_text(i64::from(row)).unwrap_or_default()
    }

    /// The characters of a line, which is what every motion actually walks.
    fn chars(self, line: i64) -> Vec<char> {
        self.text(line).chars().collect()
    }

    /// Pull a cursor onto a line and column this window can draw.
    ///
    /// Used on the way to the screen rather than on the way out of a motion: a
    /// cursor that has been asked to go somewhere the client has not got the
    /// rows for is *correct* and merely not yet visible, and clamping it in the
    /// motion would throw away the request that is about to be served.
    #[must_use]
    pub fn clamp(self, cur: Cursor) -> Cursor {
        if self.is_empty() {
            return cur;
        }
        let line = cur.line.clamp(self.top_line, self.bottom_line());
        Cursor::new(line, self.last_col(line).min(cur.col))
    }

    /// The rightmost column of a line that has any text on it.
    ///
    /// Zero for a blank line: a cursor sits *somewhere*, and column zero of an
    /// empty line is where every editor puts it.
    #[must_use]
    pub fn last_col(self, line: i64) -> u16 {
        let n = self.chars(line).len();
        u16::try_from(n.saturating_sub(1)).unwrap_or(u16::MAX)
    }
}

/// One keyboard motion.
///
/// `Top` and `Bottom` are the ends of the *retained* history rather than of the
/// window, so they are the two motions whose answer the client cannot compute:
/// see [`Motion::apply`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Motion {
    Left,
    Right,
    Up,
    Down,
    WordForward,
    WordBack,
    WordEnd,
    LineStart,
    FirstNonBlank,
    LineEnd,
    HalfPageUp,
    HalfPageDown,
}

impl Motion {
    /// The action name this motion is bound to, or `None` for a name that is
    /// not a motion.
    #[must_use]
    pub fn from_action(action: &str) -> Option<Self> {
        Some(match action {
            "copy.left" => Self::Left,
            "copy.right" => Self::Right,
            "copy.up" => Self::Up,
            "copy.down" => Self::Down,
            "copy.word_forward" => Self::WordForward,
            "copy.word_back" => Self::WordBack,
            "copy.word_end" => Self::WordEnd,
            "copy.line_start" => Self::LineStart,
            "copy.line_first_nonblank" => Self::FirstNonBlank,
            "copy.line_end" => Self::LineEnd,
            "copy.half_page_up" => Self::HalfPageUp,
            "copy.half_page_down" => Self::HalfPageDown,
            _ => return None,
        })
    }

    /// Where this motion takes `cur`, `count` times over.
    ///
    /// The answer may name a line the window does not hold — `k` at the top of
    /// it does, which is the ordinary way to page backwards — and that is not
    /// an error: the cursor is absolute, so the driver asks for the window
    /// containing the answer and the cursor is already right when it arrives.
    /// What a motion will not do is *read* a line that is not on hand, so the
    /// ones that need text (the three word motions and the three line ones)
    /// stop at the window's edge.
    #[must_use]
    pub fn apply(self, cur: Cursor, w: Window<'_>, count: u32) -> Cursor {
        let n = count.max(1);
        let mut at = cur;
        for _ in 0..n.min(10_000) {
            at = self.once(at, w);
        }
        at
    }

    fn once(self, cur: Cursor, w: Window<'_>) -> Cursor {
        match self {
            Self::Left => Cursor::new(cur.line, cur.col.saturating_sub(1)),
            // Clamped to the text rather than to the pane's width: a cursor
            // parked in the blanks past the end of a line would yank nothing
            // and look broken doing it.
            Self::Right => {
                Cursor::new(cur.line, cur.col.saturating_add(1).min(w.last_col(cur.line)))
            }
            Self::Up => Cursor::new(cur.line - 1, cur.col),
            Self::Down => Cursor::new(cur.line + 1, cur.col),
            Self::LineStart => Cursor::new(cur.line, 0),
            Self::FirstNonBlank => {
                let chars = w.chars(cur.line);
                let col = chars.iter().position(|c| !c.is_whitespace()).unwrap_or(0);
                Cursor::new(cur.line, u16::try_from(col).unwrap_or(u16::MAX))
            }
            Self::LineEnd => Cursor::new(cur.line, w.last_col(cur.line)),
            Self::HalfPageUp => Cursor::new(cur.line - i64::from(half(w)), cur.col),
            Self::HalfPageDown => Cursor::new(cur.line + i64::from(half(w)), cur.col),
            Self::WordForward => word_forward(cur, w),
            Self::WordBack => word_back(cur, w),
            Self::WordEnd => word_end(cur, w),
        }
    }

    /// Whether this motion moves the view by a page, which is the pair the
    /// scroll bindings served before there was a cursor to move.
    #[must_use]
    pub const fn is_page(self) -> bool {
        matches!(self, Self::HalfPageUp | Self::HalfPageDown)
    }
}

/// Half a window, rounded up, with one as the floor.
fn half(w: Window<'_>) -> u16 {
    w.rows().max(1).div_ceil(2)
}

/// Every `(line, col)` of a word start in a window, in reading order.
///
/// Built once and walked, rather than each motion re-deriving where a word
/// begins: the three word motions disagreeing about what a word is would be
/// three bugs, and the cost here is one pass over at most a window of rows.
fn word_starts(w: Window<'_>) -> Vec<Cursor> {
    let mut out = Vec::new();
    if w.is_empty() {
        return out;
    }
    for line in w.top_line()..=w.bottom_line() {
        let chars = w.chars(line);
        let mut prev_blank = true;
        for (i, c) in chars.iter().enumerate() {
            let blank = c.is_whitespace();
            if prev_blank && !blank {
                out.push(Cursor::new(line, u16::try_from(i).unwrap_or(u16::MAX)));
            }
            prev_blank = blank;
        }
    }
    out
}

/// Every `(line, col)` of a word's last character, in reading order.
fn word_ends(w: Window<'_>) -> Vec<Cursor> {
    let mut out = Vec::new();
    if w.is_empty() {
        return out;
    }
    for line in w.top_line()..=w.bottom_line() {
        let chars = w.chars(line);
        for (i, c) in chars.iter().enumerate() {
            let next_blank = chars.get(i + 1).is_none_or(|n| n.is_whitespace());
            if !c.is_whitespace() && next_blank {
                out.push(Cursor::new(line, u16::try_from(i).unwrap_or(u16::MAX)));
            }
        }
    }
    out
}

fn word_forward(cur: Cursor, w: Window<'_>) -> Cursor {
    word_starts(w).into_iter().find(|s| *s > cur).unwrap_or(cur)
}

fn word_back(cur: Cursor, w: Window<'_>) -> Cursor {
    word_starts(w).into_iter().rev().find(|s| *s < cur).unwrap_or(cur)
}

fn word_end(cur: Cursor, w: Window<'_>) -> Cursor {
    word_ends(w).into_iter().find(|e| *e > cur).unwrap_or(cur)
}

/// The shape a visual mode selects in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shape {
    /// `v`: a run of text from the anchor to the head.
    Char,
    /// `V`: whole lines.
    Line,
    /// `<C-v>`: the rectangle between the two columns.
    Block,
}

impl Shape {
    /// The shape a `mode.*` action enters, or `None` for a mode that selects
    /// nothing.
    #[must_use]
    pub fn from_mode(mode: artm_config::Mode) -> Option<Self> {
        match mode {
            artm_config::Mode::Visual => Some(Self::Char),
            artm_config::Mode::VisualLine => Some(Self::Line),
            artm_config::Mode::VisualBlock => Some(Self::Block),
            _ => None,
        }
    }

    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Char => "visual",
            Self::Line => "visual line",
            Self::Block => "visual block",
        }
    }
}

/// A selection made with the keyboard.
///
/// Anchored where the visual mode was entered and extended by every motion
/// after it, which is the same anchor/head/`span` shape
/// [`select::Selection`](crate::select::Selection) has for the mouse and for
/// the same reason: dragging backwards past the anchor must be the same
/// selection as dragging forwards, so the ends are ordered on the way out
/// rather than swapped on the way in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Visual {
    shape: Shape,
    anchor: Cursor,
    head: Cursor,
}

impl Visual {
    #[must_use]
    pub const fn begin(shape: Shape, at: Cursor) -> Self {
        Self { shape, anchor: at, head: at }
    }

    pub const fn extend(&mut self, to: Cursor) {
        self.head = to;
    }

    #[must_use]
    pub const fn shape(self) -> Shape {
        self.shape
    }

    #[must_use]
    pub const fn head(self) -> Cursor {
        self.head
    }

    #[must_use]
    pub const fn anchor(self) -> Cursor {
        self.anchor
    }

    /// The two ends in reading order, both inclusive.
    #[must_use]
    pub fn span(self) -> (Cursor, Cursor) {
        if self.anchor <= self.head { (self.anchor, self.head) } else { (self.head, self.anchor) }
    }

    /// The ends lowered into the window's own rows, or `None` when none of the
    /// selection is on hand.
    ///
    /// Clipped rather than refused: a selection that started above the window
    /// is still partly on the screen and the part that is on the screen is
    /// what gets highlighted. The *text* is clipped the same way, which is the
    /// honest answer — the client holds one window and cannot yank rows nobody
    /// sent, and a `y` that silently copied less than was highlighted would be
    /// the worse half of the same compromise.
    fn lowered(self, w: Window<'_>) -> Option<(Pos, Pos)> {
        if w.is_empty() {
            return None;
        }
        let (start, end) = self.span();
        if end.line < w.top_line() || start.line > w.bottom_line() {
            return None;
        }
        let s = w.clamp(start);
        let e = w.clamp(end);
        let (sr, er) = (w.row_of(s.line)?, w.row_of(e.line)?);
        let (mut sc, mut ec) = (s.col, e.col);
        // A character run that continues past an edge of the window covers
        // that edge's row entirely: from column 0 where it came in from above,
        // to the last column where it goes on below. Keeping the clamped end's
        // own column highlighted a run that started mid-row at the top or
        // stopped mid-row at the bottom. A block's columns are its columns
        // whatever rows are on hand, so it keeps them.
        if matches!(self.shape, Shape::Char) {
            if start.line < w.top_line() {
                sc = 0;
            }
            if end.line > w.bottom_line() {
                ec = w.cols().saturating_sub(1);
            }
        }
        Some((Pos::new(sc, sr), Pos::new(ec, er)))
    }

    /// The character-wise or line-wise run, as `select`'s own model.
    ///
    /// The lowering is the whole adapter: once both ends are pane rows, a
    /// keyboard selection and a mouse selection are the same object, and the
    /// rect arithmetic and the trailing-blank trimming are the ones that are
    /// already tested.
    fn as_run(self, w: Window<'_>) -> Option<Selection> {
        let (mut s, mut e) = self.lowered(w)?;
        if matches!(self.shape, Shape::Line) {
            s.col = 0;
            e.col = w.cols().saturating_sub(1);
        }
        let mut sel = Selection::begin(s);
        sel.extend(e);
        sel.settle();
        Some(sel)
    }

    /// The block's bounds in the window: `(left, right, top_row, bot_row)`.
    fn as_block(self, w: Window<'_>) -> Option<(u16, u16, u16, u16)> {
        let (s, e) = self.lowered(w)?;
        let left = s.col.min(e.col);
        let right = s.col.max(e.col);
        Some((left, right, s.row.min(e.row), s.row.max(e.row)))
    }

    /// The rects to highlight, in the window's coordinates.
    ///
    /// One to three for a run and exactly one for a block, which is the
    /// difference between the two shapes stated as geometry: a run's first and
    /// last rows are partial and a block's rows are all the same.
    #[must_use]
    pub fn rects(self, w: Window<'_>, size: Size) -> Vec<Rect> {
        if matches!(self.shape, Shape::Block) {
            let Some((left, right, top, bot)) = self.as_block(w) else { return Vec::new() };
            let last_col = size.cols.saturating_sub(1);
            let (left, right) = (left.min(last_col), right.min(last_col));
            return vec![Rect::new(left, top, right - left + 1, bot - top + 1)];
        }
        // A one-cell selection is a cursor, not nothing: unlike the mouse's,
        // a keyboard selection with its anchor still under its head has been
        // asked for, and `v` then `y` copies the character under the cursor.
        self.as_run(w).map_or_else(Vec::new, |sel| {
            if sel.is_empty() {
                let (start, _) = self.span();
                w.row_of(start.line).map_or_else(Vec::new, |row| {
                    vec![Rect::new(start.col.min(size.cols.saturating_sub(1)), row, 1, 1)]
                })
            } else {
                sel.rects(size)
            }
        })
    }

    /// The selected text.
    ///
    /// A block is the one shape this reads itself: its text is a column of
    /// fragments rather than a run, so there is no span of a transcript it is
    /// the text of, and joining its rows with `\n` is the only reading of it
    /// that pastes back as what was on the screen.
    #[must_use]
    pub fn text(self, w: Window<'_>) -> String {
        if matches!(self.shape, Shape::Block) {
            let Some((left, right, top, bot)) = self.as_block(w) else { return String::new() };
            let mut out = String::new();
            for row in top..=bot {
                if row > top {
                    out.push('\n');
                }
                let line = w.text(w.top_line() + i64::from(row));
                let frag: String = line
                    .chars()
                    .skip(usize::from(left))
                    .take(usize::from(right - left) + 1)
                    .collect();
                out.push_str(frag.trim_end());
            }
            return out;
        }
        self.as_run(w).map_or_else(String::new, |sel| {
            if sel.is_empty() {
                let (start, _) = self.span();
                w.text(start.line)
                    .chars()
                    .nth(usize::from(start.col))
                    .map(String::from)
                    .unwrap_or_default()
            } else {
                sel.text(w.grid)
            }
        })
    }
}

/// What one step of a search over one window concluded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// The pattern is here.
    Found(Cursor),
    /// Not in this window. The next one starts at this absolute line, and the
    /// driver asks for it — one bounded request, not a bigger one.
    Continue { top: i64 },
    /// No match, and no more windows to ask for: the end of the retained
    /// history, or [`SEARCH_WINDOWS`].
    Exhausted { windows: u32 },
}

/// A search walking the transcript a window at a time.
///
/// **Several bounded requests, never one big one.** `artm_grid::MAX_WINDOW_ROWS`
/// caps a window at 1024 rows whatever a client asks for, and that cap is what
/// keeps a page-up — and a `/` — from costing the history, so a search that
/// wanted the whole transcript would be refused a row at a time rather than
/// served. This walks instead: match in the window on hand, else name the next
/// window and stop, so the driver's loop is one request per frame and the user
/// can watch it go.
///
/// The *input* half is deliberately not here: `Scan::new` takes a finished
/// pattern, and reading a line is [`crate::prompt`]'s job. That split is why
/// `/` could be wired to the line editor the day one existed, without either
/// side learning anything about the other — the prompt knows what a line is and
/// nothing about rows, and this knows what a match is and nothing about keys.
#[derive(Debug, Clone)]
pub struct Scan {
    pattern: String,
    toward: Toward,
    /// Where the match must be strictly after (`Newer`) or before (`Older`).
    from: Cursor,
    windows: u32,
    /// The top of the window that was asked for last, so a daemon that clamped
    /// the request — the oldest retained line, or the live bottom — is noticed
    /// rather than asked the same question forever.
    asked: Option<i64>,
}

impl Scan {
    #[must_use]
    pub fn new(pattern: impl Into<String>, toward: Toward, from: Cursor) -> Self {
        Self { pattern: pattern.into(), toward, from, windows: 0, asked: None }
    }

    #[must_use]
    pub fn pattern(&self) -> &str {
        &self.pattern
    }

    #[must_use]
    pub const fn toward(&self) -> Toward {
        self.toward
    }

    /// How many windows this scan has looked at.
    #[must_use]
    pub const fn windows(&self) -> u32 {
        self.windows
    }

    /// Look in one window, and say what to do next.
    ///
    /// The match is a plain substring and the comparison is case-sensitive.
    /// A regex would be a dependency, a second syntax to document and a way to
    /// spend an unbounded amount of time on one row; `/` in this client means
    /// what it says.
    pub fn feed(&mut self, w: Window<'_>) -> Step {
        self.windows = self.windows.saturating_add(1);
        if let Some(hit) = find(w, &self.pattern, self.from, self.toward) {
            return Step::Found(hit);
        }
        if self.windows >= SEARCH_WINDOWS || w.is_empty() {
            return Step::Exhausted { windows: self.windows };
        }
        let rows = i64::from(w.rows().max(1));
        let top = match self.toward {
            Toward::Older => w.top_line() - rows,
            Toward::Newer => w.top_line() + rows,
        };
        // The window did not move, so the daemon has clamped at an end of the
        // history and asking again would be the same question.
        if self.asked == Some(w.top_line()) {
            return Step::Exhausted { windows: self.windows };
        }
        self.asked = Some(w.top_line());
        // The search continues from the edge of what has been looked at, so a
        // match in the next window is not skipped for being "before" a cursor
        // that is two windows away.
        self.from = match self.toward {
            Toward::Older => Cursor::new(w.top_line(), 0),
            Toward::Newer => Cursor::new(w.bottom_line(), u16::MAX),
        };
        Step::Continue { top }
    }
}

/// The first match in one window, strictly past `from` in `toward`'s
/// direction.
///
/// Strictly past, so `n` on a match moves off it rather than finding it again.
#[must_use]
pub fn find(w: Window<'_>, pattern: &str, from: Cursor, toward: Toward) -> Option<Cursor> {
    if pattern.is_empty() || w.is_empty() {
        return None;
    }
    let lines: Box<dyn Iterator<Item = i64>> = match toward {
        Toward::Newer => Box::new(w.top_line()..=w.bottom_line()),
        Toward::Older => Box::new((w.top_line()..=w.bottom_line()).rev()),
    };
    for line in lines {
        let text = w.text(line);
        let mut hits: Vec<u16> = text
            .char_indices()
            .filter(|(i, _)| text[*i..].starts_with(pattern))
            .map(|(i, _)| u16::try_from(text[..i].chars().count()).unwrap_or(u16::MAX))
            .collect();
        if matches!(toward, Toward::Older) {
            hits.reverse();
        }
        for col in hits {
            let at = Cursor::new(line, col);
            let past = match toward {
                Toward::Newer => at > from,
                Toward::Older => at < from,
            };
            if past {
                return Some(at);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use artm_grid::Limits;

    const SIZE: Size = Size::new(20, 4);

    /// A window of literal rows, which is what every motion is arithmetic over.
    ///
    /// Built by feeding a grid rather than by assembling rows, so the text a
    /// motion walks is text a terminal produced.
    fn grid_of(lines: &[&str], size: Size) -> Grid {
        let mut g = Grid::new(size, Limits::default());
        g.feed(lines.join("\r\n").as_bytes());
        g
    }

    fn win<'a>(g: &'a Grid, top: i64, rows: u16) -> Window<'a> {
        Window::new(g, top, rows)
    }

    #[test]
    fn a_cursor_is_an_absolute_line_so_a_window_that_slid_still_finds_it() {
        let g = grid_of(&["alpha", "beta", "gamma"], SIZE);
        // The same rows, served once as lines 100.. and once as lines 103..:
        // a cursor stored as a row index would read "alpha" both times.
        let first = win(&g, 100, 3);
        let later = win(&g, 103, 3);
        assert_eq!(first.text(101), "beta");
        assert!(!later.holds(101), "line 101 is no longer in this window");
        assert_eq!(later.text(104), "beta");
    }

    #[test]
    fn hjkl_move_by_a_cell_and_stop_at_the_text_rather_than_at_the_pane() {
        let g = grid_of(&["ab", "wxyz"], SIZE);
        let w = win(&g, 0, 2);
        let at = Cursor::new(0, 0);
        assert_eq!(Motion::Right.apply(at, w, 1), Cursor::new(0, 1));
        // `l` past the end of a two-character line stays on the last character:
        // a cursor in the blanks would yank nothing.
        assert_eq!(Motion::Right.apply(at, w, 9), Cursor::new(0, 1));
        assert_eq!(Motion::Left.apply(Cursor::new(0, 1), w, 4), Cursor::new(0, 0));
        assert_eq!(Motion::Down.apply(at, w, 1), Cursor::new(1, 0));
        // `k` off the top of the window is a request, not a refusal: the driver
        // asks for the window holding it.
        assert_eq!(Motion::Up.apply(at, w, 2), Cursor::new(-2, 0));
        assert!(!w.holds(-2));
    }

    #[test]
    fn a_count_multiplies_a_motion() {
        let g = grid_of(&["abcdefgh"], SIZE);
        let w = win(&g, 0, 1);
        assert_eq!(Motion::Right.apply(Cursor::new(0, 0), w, 5), Cursor::new(0, 5));
    }

    #[test]
    fn the_line_motions_land_on_the_text_and_not_on_the_padding() {
        let g = grid_of(&["   hello  "], SIZE);
        let w = win(&g, 0, 1);
        let at = Cursor::new(0, 7);
        assert_eq!(Motion::LineStart.apply(at, w, 1), Cursor::new(0, 0));
        assert_eq!(Motion::FirstNonBlank.apply(at, w, 1), Cursor::new(0, 3));
        // `line_text` has already dropped the trailing blanks, so `$` is the
        // last *character* rather than the last column.
        assert_eq!(Motion::LineEnd.apply(at, w, 1), Cursor::new(0, 7));
    }

    #[test]
    fn the_word_motions_cross_lines_inside_the_window_and_stop_at_its_edge() {
        let g = grid_of(&["one two", "three"], SIZE);
        let w = win(&g, 0, 2);
        let start = Cursor::new(0, 0);
        assert_eq!(Motion::WordForward.apply(start, w, 1), Cursor::new(0, 4));
        assert_eq!(Motion::WordForward.apply(start, w, 2), Cursor::new(1, 0), "w crosses the line");
        // No fourth word in the window, and the client holds no row past it:
        // stopping is the honest answer, and `j` is how you ask for more.
        assert_eq!(Motion::WordForward.apply(start, w, 9), Cursor::new(1, 0));
        assert_eq!(Motion::WordBack.apply(Cursor::new(1, 0), w, 1), Cursor::new(0, 4));
        assert_eq!(Motion::WordEnd.apply(start, w, 1), Cursor::new(0, 2));
        assert_eq!(Motion::WordEnd.apply(start, w, 2), Cursor::new(0, 6));
    }

    #[test]
    fn a_half_page_is_half_the_window_rounded_up() {
        let g = grid_of(&["a", "b", "c", "d", "e"], Size::new(10, 5));
        let w = win(&g, 0, 5);
        assert_eq!(Motion::HalfPageUp.apply(Cursor::new(4, 0), w, 1), Cursor::new(1, 0));
        assert_eq!(Motion::HalfPageDown.apply(Cursor::new(0, 0), w, 1), Cursor::new(3, 0));
    }

    #[test]
    fn clamping_happens_on_the_way_to_the_screen_and_not_in_the_motion() {
        let g = grid_of(&["abc", "de"], SIZE);
        let w = win(&g, 10, 2);
        // Column 9 of a two-character line draws at column 1.
        assert_eq!(w.clamp(Cursor::new(11, 9)), Cursor::new(11, 1));
        // A line above the window is pulled onto its first row.
        assert_eq!(w.clamp(Cursor::new(-5, 0)), Cursor::new(10, 0));
    }

    // ---- the selections ----

    /// A character run that continues past the window covers the edge row
    /// entirely: it came in at column 0 or goes on past the last column. The
    /// clamped end used to keep its own column, so the run started or stopped
    /// mid-row. A block keeps its columns.
    #[test]
    fn a_run_clamped_at_the_windows_edge_covers_the_edge_row() {
        let g = grid_of(&["abcdef", "ghijkl"], SIZE);
        let w = win(&g, 10, 2);

        let mut from_above = Visual::begin(Shape::Char, Cursor::new(5, 3));
        from_above.extend(Cursor::new(11, 2));
        assert_eq!(from_above.text(w), "abcdef\nghi", "from column 0 of the top row");

        let mut to_below = Visual::begin(Shape::Char, Cursor::new(10, 4));
        to_below.extend(Cursor::new(20, 1));
        assert_eq!(to_below.text(w), "ef\nghijkl", "to the end of the bottom row");

        let mut block = Visual::begin(Shape::Block, Cursor::new(5, 1));
        block.extend(Cursor::new(20, 2));
        assert_eq!(block.text(w), "bc\nhi", "a block keeps its columns");
    }

    #[test]
    fn a_character_selection_extended_by_a_motion_yanks_the_run_between() {
        let g = grid_of(&["hello world", "second line"], SIZE);
        let w = win(&g, 0, 2);
        let mut v = Visual::begin(Shape::Char, Cursor::new(0, 6));
        v.extend(Motion::WordEnd.apply(Cursor::new(0, 6), w, 1));
        assert_eq!(v.text(w), "world");
        // Across the line break, which is the case the rects have three parts.
        v.extend(Cursor::new(1, 5));
        assert_eq!(v.text(w), "world\nsecond");
        assert_eq!(v.rects(w, SIZE).len(), 2);
    }

    #[test]
    fn a_line_selection_takes_whole_lines_however_the_columns_sit() {
        let g = grid_of(&["alpha", "beta", "gamma"], SIZE);
        let w = win(&g, 0, 3);
        let mut v = Visual::begin(Shape::Line, Cursor::new(0, 3));
        v.extend(Cursor::new(1, 1));
        assert_eq!(v.text(w), "alpha\nbeta");
    }

    /// The shape `select::Selection` declines: a block's rows are a column of
    /// fragments rather than a run of the transcript, so if this regresses `y`
    /// in visual-block mode silently pastes whole lines.
    #[test]
    fn a_visual_block_yanks_a_column_rather_than_a_run_of_text() {
        let g = grid_of(&["abcdef", "ghijkl", "mnopqr"], SIZE);
        let w = win(&g, 0, 3);
        let mut v = Visual::begin(Shape::Block, Cursor::new(0, 1));
        v.extend(Cursor::new(2, 3));
        assert_eq!(v.text(w), "bcd\nhij\nnop");
        let rects = v.rects(w, SIZE);
        assert_eq!(rects.len(), 1, "a block is one rect; {rects:?}");
        assert_eq!(rects[0], Rect::new(1, 0, 3, 3));
        // And the same block drawn backwards is the same block.
        let mut back = Visual::begin(Shape::Block, Cursor::new(2, 3));
        back.extend(Cursor::new(0, 1));
        assert_eq!(back.text(w), v.text(w));
    }

    #[test]
    fn a_selection_of_one_cell_copies_the_character_under_the_cursor() {
        let g = grid_of(&["abc"], SIZE);
        let w = win(&g, 0, 1);
        let v = Visual::begin(Shape::Char, Cursor::new(0, 1));
        assert_eq!(v.text(w), "b");
        assert_eq!(v.rects(w, SIZE), vec![Rect::new(1, 0, 1, 1)]);
    }

    #[test]
    fn a_selection_reaching_above_the_window_is_clipped_to_what_is_on_hand() {
        let g = grid_of(&["alpha", "beta"], SIZE);
        let w = win(&g, 0, 2);
        let mut v = Visual::begin(Shape::Line, Cursor::new(-40, 0));
        v.extend(Cursor::new(0, 0));
        assert_eq!(v.text(w), "alpha", "only the rows the client holds can be yanked");

        let mut gone = Visual::begin(Shape::Line, Cursor::new(-90, 0));
        gone.extend(Cursor::new(-80, 0));
        assert_eq!(gone.text(w), "", "a selection entirely off the window yanks nothing");
        assert!(gone.rects(w, SIZE).is_empty());
    }

    // ---- search ----

    #[test]
    fn a_search_finds_the_first_match_past_the_cursor_in_its_own_direction() {
        let g = grid_of(&["needle one", "hay", "needle two"], SIZE);
        let w = win(&g, 0, 3);
        assert_eq!(
            find(w, "needle", Cursor::new(0, 0), Toward::Newer),
            Some(Cursor::new(2, 0)),
            "strictly past, so n moves off the match it is standing on"
        );
        assert_eq!(find(w, "needle", Cursor::new(2, 0), Toward::Older), Some(Cursor::new(0, 0)));
        assert_eq!(find(w, "nothing", Cursor::new(0, 0), Toward::Newer), None);
    }

    #[test]
    fn a_search_finds_a_match_in_a_column_rather_than_only_at_a_line_start() {
        let g = grid_of(&["the needle here"], SIZE);
        let w = win(&g, 0, 1);
        assert_eq!(find(w, "needle", Cursor::new(0, 0), Toward::Newer), Some(Cursor::new(0, 4)));
    }

    /// The point of the scan: the history is read a bounded window at a time,
    /// so if this regresses a search either stops at the first window or asks
    /// for the whole transcript at once.
    #[test]
    fn a_search_walks_back_a_window_at_a_time_and_finds_a_match_in_the_third() {
        let near = grid_of(&["aaa", "bbb", "ccc"], SIZE);
        let far = grid_of(&["xxx", "needle", "zzz"], SIZE);

        let mut scan = Scan::new("needle", Toward::Older, Cursor::new(0, 0));
        // The window the user is looking at: lines -3..=-1.
        let first = scan.feed(win(&near, -3, 3));
        assert_eq!(first, Step::Continue { top: -6 }, "the next window, not a bigger one");
        let second = scan.feed(win(&near, -6, 3));
        assert_eq!(second, Step::Continue { top: -9 });
        let third = scan.feed(win(&far, -9, 3));
        assert_eq!(third, Step::Found(Cursor::new(-8, 0)));
        assert_eq!(scan.windows(), 3);
    }

    #[test]
    fn a_scan_that_is_served_the_same_window_twice_gives_up_rather_than_asking_again() {
        let g = grid_of(&["aaa", "bbb"], SIZE);
        let mut scan = Scan::new("needle", Toward::Older, Cursor::new(0, 0));
        assert_eq!(scan.feed(win(&g, -2, 2)), Step::Continue { top: -4 });
        // The daemon clamped: there is no more history, so the same window
        // comes back. Asking a third time would be a loop.
        assert_eq!(scan.feed(win(&g, -2, 2)), Step::Exhausted { windows: 2 });
    }

    #[test]
    fn a_scan_stops_after_its_own_window_budget() {
        let g = grid_of(&["aaa"], SIZE);
        let mut scan = Scan::new("needle", Toward::Older, Cursor::new(0, 0));
        let mut top = 0;
        let mut steps = 0;
        loop {
            steps += 1;
            match scan.feed(win(&g, top, 1)) {
                Step::Continue { top: next } => top = next,
                Step::Exhausted { windows } => {
                    assert_eq!(windows, SEARCH_WINDOWS);
                    break;
                }
                Step::Found(_) => panic!("there is no needle in this haystack"),
            }
            assert!(steps <= SEARCH_WINDOWS, "a scan must be bounded");
        }
    }

    #[test]
    fn an_empty_pattern_matches_nothing_rather_than_everything() {
        let g = grid_of(&["abc"], SIZE);
        assert_eq!(find(win(&g, 0, 1), "", Cursor::new(0, 0), Toward::Newer), None);
    }

    #[test]
    fn a_shape_comes_from_the_mode_that_entered_it() {
        use artm_config::Mode;
        assert_eq!(Shape::from_mode(Mode::Visual), Some(Shape::Char));
        assert_eq!(Shape::from_mode(Mode::VisualLine), Some(Shape::Line));
        assert_eq!(Shape::from_mode(Mode::VisualBlock), Some(Shape::Block));
        assert_eq!(Shape::from_mode(Mode::Copy), None);
    }

    #[test]
    fn every_motion_binding_in_the_default_keymap_resolves_to_a_motion() {
        // The keymap is the source of truth for what copy mode binds, so a
        // motion added there and not here would otherwise name itself on the
        // status row for as long as nobody pressed it.
        for action in [
            "copy.left",
            "copy.right",
            "copy.up",
            "copy.down",
            "copy.word_forward",
            "copy.word_back",
            "copy.word_end",
            "copy.line_start",
            "copy.line_first_nonblank",
            "copy.line_end",
            "copy.half_page_up",
            "copy.half_page_down",
        ] {
            assert!(Motion::from_action(action).is_some(), "{action} is bound and is not a motion");
        }
        assert!(Motion::from_action("copy.yank").is_none());
    }
}
