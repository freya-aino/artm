//! From mirrored grids to render ops.
//!
//! This is the second of ADR-0013's two diff stages, and the first time
//! anything in the workspace has driven it from the wire. [`crate::mirror`]
//! answers "what changed in the model"; [`Compositor`] answers "what does
//! *this* terminal need written to it"; and this module is the ten lines in
//! between that nobody had written, plus the decisions those ten lines force.
//!
//! The decisions:
//!
//! - **A stale pane is drawn as stale.** A mirror waiting for a snapshot has a
//!   grid whose contents are known not to match the daemon's, and compositing
//!   it would put a plausible screen in front of the user. [`Painter`] draws a
//!   placeholder instead. This is the whole reason
//!   [`PaneMirror::is_primed`](crate::mirror::PaneMirror::is_primed) exists.
//! - **The locally composed panes write their own cells.** They used to go
//!   through a local `Grid` each: a pane's worth of text was rendered by
//!   feeding a private terminal emulator cursor-addressing sequences, the same
//!   path the daemon's panes take, at the cost of an emulator per text pane.
//!   That cost was never the worst of it. A `Grid` is reached through bytes,
//!   and bytes are the one thing a roster line may not carry, because its label
//!   came from a model — so `sanitize` stripped every control character on the
//!   way in and artm's *own* styling, which would have had to travel as the
//!   same bytes, was excluded along with the attacker's. A row therefore had no
//!   style channel at all, and `crate::status::RowStatus::colour` was a
//!   normative table nothing could draw.
//!
//!   The seam `Compositor::patch` offers — a caller's own cells written into a
//!   rect — is taken here instead. A locally composed pane arrives as
//!   [`StyledLine`]s, each a sequence of [`Span`]s, and this module turns them
//!   into cells directly. Sanitising did not go away and must not: it moved to
//!   the one place where a span's *text* becomes glyphs. What changed is that
//!   artm's styling is now a field beside that text rather than an escape
//!   sequence inside it, which is what made the two mutually exclusive.
//! - **A highlight is a restyle, not a redraw.** A selection has to be visible
//!   over whatever the program in the pane chose to look like, so
//!   `Compositor::restyle` flips `REVERSE` on the cells already composed rather
//!   than writing new ones. The glyphs and the colours survive, which is what
//!   makes a highlight over coloured `ls` output readable instead of a block of
//!   one colour. The regions arrive in the pane's own coordinates and are
//!   clipped to it here, by `clip_into`, so a drag past the pane's edge
//!   cannot restyle its neighbour.
//! - **Text from a label is sanitized before it is fed.** A run's label comes
//!   from a model or a user, and a label containing `\x1b[2J` must not be able
//!   to drive the local emulator. Control bytes are stripped rather than
//!   escaped, because there is no legitimate reason for one to be in a roster
//!   line.
//! - **A frame that changed nothing is not presented.** `Compositor::diff`
//!   already returns an empty op list in that case, and this module honours it
//!   by skipping `begin_frame`/`end_frame` entirely, because a backend's
//!   `end_frame` is a write and a write to a terminal sixty times a second for
//!   no reason is the thing the frame budget exists to avoid.
//! - **The cursor is placed last and only for the focused pane.** artm-term's
//!   compositor appends the cursor op after the cell ops for exactly this
//!   reason, and a client that set a cursor per pane would leave it wherever
//!   the last pane's grid happened to point.

use artm_core::{PaneId, Pos, Rect, Result, Size};
use artm_grid::{Cell, CursorShape, Grid};
use artm_term::compositor::Chrome;
use artm_term::{Compositor, Frame, RenderBackend, RenderOp, TermCaps, Weight};

use crate::help::Panel;
use crate::mirror::Mirror;
use crate::tree::AgentTree;
use crate::workbench::{PaneRole, Workbench};

/// A run of text drawn in one style, and a line of them.
///
/// **Both moved to [`artm_term::line`]** and are re-exported here so that every
/// `crate::paint::Span` in the client keeps meaning what it meant. They moved
/// because `artm-agent` needed the same thing, and a second definition of "a
/// line with colours in it" is how two interfaces of one product start looking
/// like two products. The reasoning that used to live here — why the style is a
/// field beside the text rather than escape bytes inside it, and why the colour
/// is an SGR index rather than a hue — is in that module, unchanged.
pub use artm_term::line::{Span, StyledLine};

/// A pane's content as the painter needs it.
#[derive(Debug)]
pub enum PaneContent<'a> {
    /// A mirrored grid, fresh enough to draw.
    Grid(&'a Grid),
    /// Locally composed lines, each a sequence of styled spans.
    Lines(Vec<StyledLine>),
    /// Known stale: a placeholder, not a guess.
    ///
    /// The string says *why*, because "waiting for the daemon" and "the
    /// protocol refused a delta" are different things to a user trying to work
    /// out whether artm or the network is broken.
    Waiting(String),
}

/// Composes the panes and diffs them against the screen.
#[derive(Debug)]
pub struct Painter {
    compositor: Compositor,
    /// Cached so a resize can be detected rather than announced.
    size: Size,
    /// The which-key panel, drawn over everything when one is open.
    ///
    /// State on the painter rather than an eighth argument to [`Painter::paint`],
    /// which is already at the number of arguments clippy stops counting as
    /// reasonable. It is set every frame by the caller that owns the decision,
    /// so it is a value passed in rather than a mode the painter keeps: see
    /// [`Painter::set_panel`].
    panel: Option<Panel>,
    /// What the view's frame is titled: the agent or shell it shows. `None`
    /// keeps the plain `view`. See [`Painter::set_view_title`].
    view_title: Option<String>,
    /// What the sidebar's frame says after the wordmark: how many projects.
    /// See [`Painter::set_sidebar_title`].
    sidebar_title: Option<String>,
    /// What just happened, as a toast at the top right of the view. See
    /// [`Painter::set_toast`].
    toast: Option<String>,
    /// artm's own colours for this terminal: the frames, the panel's outline.
    /// See [`Painter::set_appearance`].
    brand: artm_term::Brand,
}

/// The sidebar frame's title: the wordmark, then the count when both fit.
///
/// The compositor clips a title to `width - 4` columns, which at 80 columns
/// cut `▌artm · 2 projects` to `▌artm · 2 projec`, and a word broken mid-way
/// reads as a bug. The count is the part worth losing, so it goes whole and
/// the mark stands alone.
fn sidebar_frame_title(mark: &str, count: &str, width: u16) -> String {
    let full = format!("{mark} · {count}");
    if full.chars().count() <= usize::from(width.saturating_sub(4)) {
        full
    } else {
        mark.to_owned()
    }
}

/// The edge a panel's current row is marked with, over the box's left side:
/// the sidebar's own selection edge, so a selection looks the same in every
/// list.
const PANEL_EDGE: char = '▌';

/// [`PANEL_EDGE`] where the terminal cannot draw it.
const PANEL_EDGE_ASCII: char = '>';

/// The style the status overlay uses.
fn plain() -> Cell {
    Cell::BLANK
}

/// Write `text` into `row` as cells, one per grapheme cluster, and say how many
/// **columns** were used.
///
/// A double-width cluster takes two cells: the cluster itself carrying
/// [`artm_grid::Attrs::WIDE`], and a [`artm_grid::CellText::SPACER`] beside it.
/// That is exactly what `Grid::print` writes for a pane's own content and what
/// `artm_term::ansi` already advances by, so the client's chrome and the grid
/// under it now agree about what a column is. A wide cluster with one column
/// left is dropped rather than halved, for the reason [`fit`] gives.
fn write_clusters(row: &mut [Cell], text: &str, style: impl Fn(&mut Cell, char)) -> usize {
    use unicode_segmentation::UnicodeSegmentation as _;
    let mut col = 0usize;
    for g in text.graphemes(true) {
        let cw = cluster_width(g);
        if cw == 0 {
            // A combining mark belongs to the cluster before it, which
            // `graphemes` has already attached; a lone one at the start of a
            // span has nothing to combine with and is dropped rather than given
            // a cell of its own.
            continue;
        }
        if col + cw > row.len() {
            break;
        }
        let mut cell = Cell::BLANK;
        cell.text = match g.chars().next() {
            Some(c) if g.chars().count() == 1 => artm_grid::CellText::from_char(c),
            // A multi-codepoint cluster has nowhere to live in a `Cell` without
            // the grid's intern table, which this patch path has no handle on.
            // The base codepoint is what gets drawn; the marks are lost, which
            // is a cosmetic loss in a panel and not a column one -- the width
            // is still the cluster's.
            Some(c) => artm_grid::CellText::from_char(c),
            None => continue,
        };
        if cw == 2 {
            cell.attrs |= artm_grid::Attrs::WIDE;
        }
        if let Some(c) = g.chars().next() {
            style(&mut cell, c);
        }
        row[col] = cell;
        if cw == 2 {
            row[col + 1] = Cell { text: artm_grid::CellText::SPACER, ..Cell::BLANK };
        }
        col += cw;
    }
    col
}

/// Strip anything that could steer the local emulator.
///
/// A roster line is assembled from a label the model or the user chose, so this
/// is not paranoia about artm's own strings: it is the boundary where untrusted
/// text stops being data and starts being bytes an emulator will obey.
///
/// Public because the CLI's plain output is the same boundary: `artm agent ls`
/// prints a label an agent chose onto the user's terminal. Every C0 and C1
/// control goes, tab and newline included, so a field can neither carry an
/// escape sequence nor forge a column or a line.
#[must_use]
pub fn sanitize(line: &str) -> String {
    line.chars().filter(|c| !c.is_control() && !is_bidi_control(*c)).collect()
}

/// Whether `c` reorders the text around it.
///
/// **Not a control character**, which is why `sanitize` let them through for as
/// long as it did: `char::is_control` is about the C0/C1 sets and these are
/// ordinary printable codepoints with a layout side effect. A label containing
/// U+202E (RIGHT-TO-LEFT OVERRIDE) reverses the rest of the row it lands in --
/// and labels are chosen by the user or by a model, which is precisely the text
/// this crate does not control.
///
/// The two blocks are the explicit directional formatting codes (U+202A-U+202E)
/// and the isolates (U+2066-U+2069). Implicit marks (U+200E, U+200F) are left
/// alone: they affect a run's resolved direction without overriding it, they
/// are zero-width, and stripping them would break legitimate bidirectional
/// text, which artm has no reason to refuse to display.
const fn is_bidi_control(c: char) -> bool {
    matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

/// How many terminal columns `s` occupies.
///
/// Per **grapheme cluster**, not per codepoint: `e` + U+0301 is one cluster one
/// column wide, and measuring its two `char`s separately is how a row comes up
/// a column short. The cluster's width is the width of its first non-zero-width
/// codepoint, which is what a terminal does with it.
#[must_use]
pub fn width_of(s: &str) -> usize {
    use unicode_segmentation::UnicodeSegmentation as _;
    s.graphemes(true).map(cluster_width).sum()
}

/// One cluster's column count, as a terminal would give it.
///
/// **Variation selectors are the trap worth naming.** U+FE0F (VS16) asks for
/// the emoji presentation, which is two columns wide, and U+FE0E (VS15) asks
/// for the text presentation, which is one -- and `unicode_width` scores the
/// selector itself as zero either way, so a naive sum reports `☀️` as one
/// column where a terminal draws two. The selector is therefore read here
/// rather than summed, and the cluster is scored by what it will be *drawn* as.
///
/// Ambiguous-width characters (U+2460 and friends) take the **`wcwidth`**
/// answer, which is one column, rather than the East Asian "wide in a CJK
/// context" answer. Said out loud because the two tables genuinely disagree and
/// a silent choice is one nobody can audit: artm cannot know whether the
/// terminal is in a CJK locale, the narrow answer is what every non-CJK
/// terminal uses, and being one column short is a cosmetic gap where being one
/// column long overruns the rect.
fn cluster_width(g: &str) -> usize {
    use unicode_width::UnicodeWidthChar as _;
    if g.contains('\u{fe0f}') {
        return 2;
    }
    if g.contains('\u{fe0e}') {
        return 1;
    }
    // The base is the first codepoint with a width; everything after it is a
    // combining mark riding on top of it and adds nothing.
    g.chars()
        .find_map(|c| match c.width() {
            Some(0) | None => None,
            Some(w) => Some(w),
        })
        .unwrap_or(0)
}

/// Clip `s` to at most `cols` display columns and pad it to exactly `cols`.
///
/// **The one place this crate turns text into a row of a known width.** Every
/// truncation in the client used to be `chars().take(width)` beside a
/// `" ".repeat(width - chars().count())`, which is three separate bugs wearing
/// one idiom:
///
/// - **A wide character overran its rect.** `rect.w` *chars* written into a
///   `rect.w`-*column* rect pushes every later column right, so a CJK pane
///   title or an emoji in an agent label put the sidebar's rows over the view
///   pane and the frame's right border off the screen.
/// - **A combining mark under-filled it.** Two `char`s and one column meant the
///   pad was computed one too short, and a picker's reverse-video highlight
///   stopped before the row ended.
/// - **An emoji was cut in half.** `chars().take(n)` splits a ZWJ sequence or a
///   flag between its scalars, which renders as garbage or as a different
///   glyph entirely.
///
/// **Short rather than split.** A wide cluster straddling the boundary is
/// dropped and the row is padded instead, because half a double-width glyph is
/// not a glyph -- a terminal draws the first column of one as a space or as
/// something arbitrary, and either way the row is a column out from then on.
///
/// Sanitizing is a separate concern and stays with the callers that write
/// cells; this is measurement and padding only.
#[must_use]
pub fn fit(s: &str, cols: usize) -> String {
    use unicode_segmentation::UnicodeSegmentation as _;
    let mut out = String::new();
    let mut used = 0usize;
    for g in s.graphemes(true) {
        let w = cluster_width(g);
        if used + w > cols {
            // Not `break`: a zero-width cluster still fits, and a two-column
            // one being dropped must not take a following one-column one with
            // it when there is room for it.
            if w == 0 {
                out.push_str(g);
            }
            if used >= cols {
                break;
            }
            continue;
        }
        out.push_str(g);
        used += w;
    }
    for _ in used..cols {
        out.push(' ');
    }
    out
}

impl Painter {
    #[must_use]
    pub fn new(size: Size, caps: TermCaps) -> Self {
        let mut painter = Self {
            compositor: Compositor::new(size, caps),
            size,
            panel: None,
            view_title: None,
            sidebar_title: None,
            toast: None,
            brand: artm_term::Brand::default(),
        };
        painter.set_appearance(artm_term::Appearance::Unknown);
        painter
    }

    /// Adopt the terminal's appearance: artm's frames are drawn in the brand
    /// chosen for it, the same teal artm-agent draws its wordmark in, so the
    /// multiplexer and the agent read as one product. A terminal that has said
    /// nothing, or cannot draw a triple, gets its own cyan for focus and a
    /// dimmed foreground for the rest.
    pub fn set_appearance(&mut self, appearance: artm_term::Appearance) {
        self.brand = artm_term::Brand::new(appearance, self.compositor.caps().truecolor);
        self.compositor.set_frame_style(artm_term::FrameStyle::branded(self.brand));
    }

    #[must_use]
    pub const fn size(&self) -> Size {
        self.size
    }

    /// What the next frame draws over the panes, if anything.
    ///
    /// Passed every frame rather than toggled, so the painter never holds an
    /// opinion about whether the panel is open: the attach loop does, and a
    /// panel that outlived its own state would be a second place to close it.
    pub fn set_panel(&mut self, panel: Option<Panel>) {
        self.panel = panel;
    }

    /// Title the view's frame after what it shows.
    ///
    /// A value the caller passes each frame, as the panel is, because what the
    /// view shows is the attach loop's to know: a frame titled `view` named
    /// the pane's role, which the layout already makes obvious, rather than
    /// its content, which it does not.
    pub fn set_view_title(&mut self, title: Option<String>) {
        self.view_title = title;
    }

    /// What the sidebar's frame says after the `▌artm` wordmark.
    ///
    /// On the frame and not on a row of its own: the header the mock-up drew
    /// above the projects would cost a row of the pane on every screen for a
    /// count, and the frame's top edge has the room already.
    pub fn set_sidebar_title(&mut self, title: Option<String>) {
        self.sidebar_title = title;
    }

    /// What the attach loop has just said, drawn as a toast over the top
    /// right of the view; `None` for nothing.
    ///
    /// **A note was the status row's last segment, and lost every fight for
    /// its width.** The row's standing facts -- the mode, what is waiting, the
    /// place -- and the sentence about the key just pressed were one line, so
    /// on a narrow terminal the newest thing said was the first thing cut.
    /// A toast is where the eye already is, it is short-lived by the note's own
    /// clock, and it costs the row nothing. Passed every frame, like the panel.
    pub fn set_toast(&mut self, text: Option<String>) {
        self.toast = text;
    }

    /// Force a full repaint.
    ///
    /// The honest answer whenever artm cannot know what is on the screen: after
    /// a reattach, a resync, or anything that wrote to the tty behind its back.
    pub fn invalidate(&mut self) {
        self.compositor.invalidate();
    }

    pub fn resize(&mut self, size: Size) {
        self.size = size;
        self.compositor.resize(size);
    }

    /// The screen as presented, for tests and for `artm debug tap`.
    ///
    /// The *front* buffer: `Compositor::diff` adopts the frame it composed as
    /// the front one, so after a `paint` the back buffer holds the frame before
    /// last and reading it would report that nothing had been drawn.
    #[must_use]
    pub const fn screen(&self) -> &artm_term::Screen {
        self.compositor.front_buffer()
    }

    /// What one row of the composed screen reads as.
    ///
    /// Exists so a test can assert on the screen a user would see rather than
    /// on an op list, which is the difference between a test that catches a
    /// layout bug and one that restates the code.
    #[must_use]
    pub fn row_text(&self, row: u16) -> String {
        let size = self.screen().size();
        (0..size.cols)
            .map(|col| self.screen().get(col, row).and_then(|c| c.text.as_char()).unwrap_or(' '))
            .collect::<String>()
            .trim_end()
            .to_owned()
    }

    /// What one row of the composed screen reads as, **and in what colour**.
    ///
    /// The styled equivalent of [`Self::row_text`], and it exists for the same
    /// reason: a test about colour that asserted on the op list would restate
    /// the encoder rather than check the screen. One entry per column, each the
    /// glyph and its SGR index, with `None` for the terminal's own foreground —
    /// which is a real value in `crate::status`'s table and not just the
    /// absence of one.
    ///
    /// Trailing blanks are kept rather than trimmed, unlike `row_text`: a
    /// column's colour is only meaningful next to its column number, so a test
    /// indexes this and cannot have the indices shift.
    #[must_use]
    pub fn row_styled(&self, row: u16) -> Vec<(char, Option<u8>)> {
        let size = self.screen().size();
        (0..size.cols)
            .map(|col| {
                self.screen()
                    .get(col, row)
                    .map_or((' ', None), |c| (c.text.as_char().unwrap_or(' '), c.fg.as_indexed()))
            })
            .collect()
    }

    /// Compose one frame and present the difference.
    ///
    /// Returns the ops presented, which is empty when nothing changed. A caller
    /// that wants to know whether it drew anything checks `is_empty()` rather
    /// than counting backend writes.
    /// `highlight` is regions to draw in reverse video, each a rect in its
    /// pane's *own* coordinate space — so a caller with a selection does not
    /// have to know where the pane ended up, and a rect that hangs off the pane
    /// is clipped here rather than smeared across the pane beside it.
    pub fn paint<B: RenderBackend>(
        &mut self,
        backend: &mut B,
        bench: &Workbench,
        content: &[(PaneRole, PaneContent<'_>)],
        status: &str,
        cursor: Option<(PaneRole, Pos, CursorShape, bool)>,
        highlight: &[(PaneRole, Rect)],
    ) -> Result<Vec<RenderOp>> {
        let status =
            if status.is_empty() { StyledLine::default() } else { StyledLine::plain(status) };
        self.paint_line(backend, bench, content, &status, cursor, highlight)
    }

    /// [`Self::paint`], with a status row in colour.
    pub fn paint_line<B: RenderBackend>(
        &mut self,
        backend: &mut B,
        bench: &Workbench,
        content: &[(PaneRole, PaneContent<'_>)],
        status: &StyledLine,
        cursor: Option<(PaneRole, Pos, CursorShape, bool)>,
        highlight: &[(PaneRole, Rect)],
    ) -> Result<Vec<RenderOp>> {
        let (_, status_row) = Workbench::split_status(self.size)?;
        // Content rects, not pane rects: the outside of every pane is its
        // frame, and a pane composed into those cells would be overwritten one
        // frame and bleed through the next.
        let rects = bench.content_rects(self.size)?;

        // Only the mirrored panes are grids now. The locally composed ones are
        // patched in after `compose`, because `compose` clears the back buffer
        // and would wipe anything written before it.
        let mut grids: Vec<(Rect, &Grid)> = Vec::new();
        for (role, rect) in &rects {
            if let Some((_, PaneContent::Grid(g))) = content.iter().find(|(r, _)| r == role) {
                grids.push((*rect, g));
            }
        }

        let mut chrome = Chrome::default();
        // The frames go in as chrome rather than being patched over the panes
        // afterwards, which is what lets the compositor see all of them at once
        // and join the column two adjacent panes share. Patching them one at a
        // time would be two half-drawn dividers in the same column, and
        // whichever went second would win.
        //
        // The weight is this module's decision and the glyphs are the
        // compositor's: focus is the heavy set because focus is where typing
        // goes, and artm-term is not told what `focused` means.
        let mut wordmark = None;
        for (role, rect) in bench.frames(self.size)? {
            let weight = if bench.focus() == role { Weight::Heavy } else { Weight::Light };
            let mark = role.frame_title(self.compositor.caps().unicode);
            let title = match (role, &self.view_title, &self.sidebar_title) {
                (PaneRole::View, Some(t), _) => sanitize(t),
                (PaneRole::Tree, _, Some(t)) => sidebar_frame_title(mark, &sanitize(t), rect.w),
                _ => mark.to_owned(),
            };
            if role == PaneRole::Tree {
                wordmark = Some((rect, weight, mark.chars().count()));
            }
            chrome.borders.push(Frame::new(rect, weight).titled(title));
        }
        self.compositor.compose(&grids, &chrome);
        // **The wordmark is the brand, not the frame, so it does not fade with
        // focus.** The compositor draws a title in its frame's colour, which
        // put `▌artm` in the muted chrome whenever the view had focus -- that
        // is, nearly always. Focus is already said by the frame's weight and
        // colour; the count after the mark stays in the frame's colour and
        // fades with it.
        if let Some((rect, weight, width)) = wordmark
            && rect.w >= 5
            && rect.h >= 2
        {
            let width = u16::try_from(width).unwrap_or(u16::MAX).min(rect.w - 4);
            let flip = match weight {
                Weight::Light => self.brand.chrome_attrs,
                Weight::Heavy => artm_grid::Attrs::empty(),
            };
            let edit = artm_term::Restyle { flip, fg: Some(self.brand.accent), bg: None };
            self.compositor.restyle(Rect::new(rect.x + 2, rect.y, width, 1), edit);
        }
        // The status row, patched in like a locally composed pane: it is one
        // now, with spans in colour, and `cells_of` is where a span's text is
        // sanitized on its way to the screen.
        if !status.spans().is_empty() {
            let row = Rect::new(0, status_row, self.size.cols, 1);
            self.compositor.patch(row, &cells_of(row, std::slice::from_ref(status)));
        }

        // The locally composed panes, straight into the frame `compose` just
        // laid out. After it because it clears; before the highlight because
        // `patch` writes whole cells and would undo a restyle.
        for (role, rect) in &rects {
            let lines = match content.iter().find(|(r, _)| r == role) {
                Some((_, PaneContent::Lines(lines))) => std::borrow::Cow::Borrowed(&lines[..]),
                // A placeholder is artm's own words about artm's own state, so
                // it has no span structure worth keeping: one plain line.
                Some((_, PaneContent::Waiting(why))) => {
                    std::borrow::Cow::Owned(vec![StyledLine::plain(format!("… {why}"))])
                }
                _ => continue,
            };
            self.compositor.patch(*rect, &cells_of(*rect, &lines));
            // The selected row's band: across the pane's whole width, past the
            // end of the text, which is what makes it read as a row rather
            // than as highlighted words. Only where the brand has a colour it
            // is sure of; elsewhere the row's own edge marks it alone.
            if let Some(bg) = self.brand.band {
                let band = artm_term::Restyle { bg: Some(bg), ..artm_term::Restyle::default() };
                for (i, line) in lines.iter().enumerate() {
                    let Ok(dy) = u16::try_from(i) else { break };
                    if dy >= rect.h {
                        break;
                    }
                    if line.is_banded() {
                        self.compositor.restyle(Rect::new(rect.x, rect.y + dy, rect.w, 1), band);
                    }
                }
            }
        }

        // After the panes and before the diff, which is the contract
        // `Compositor::restyle` states: `compose` cleared the buffer these are
        // applied to and `diff` is about to adopt it.
        for (role, local) in highlight {
            if let Some((_, rect)) = rects.iter().find(|(r, _)| r == role)
                && let Some(area) = clip_into(*rect, *local)
            {
                self.compositor.restyle(area, artm_term::Restyle::reverse());
            }
        }

        // Over the panes, the rules and the highlight both, because the point
        // of the panel is that it is readable: a selection's reverse video
        // under its rows would make half of them unreadable, and a rule drawn
        // through it would look like a pane boundary that is not there.
        if let Some(panel) = self.panel.as_ref() {
            Self::draw_panel(&mut self.compositor, panel, self.brand);
        }
        // Last of all, over a panel too: the toast is the answer to the key
        // just pressed, and a panel open under it is usually what was pressed.
        if let Some(text) = self.toast.as_deref() {
            let area = rects
                .iter()
                .find(|(r, _)| *r == PaneRole::View)
                .map_or(Rect::new(0, 0, self.size.cols, status_row), |(_, r)| *r);
            Self::draw_toast(&mut self.compositor, area, text, self.brand);
        }

        // A panel with a cursor of its own takes the cursor, and that is the
        // whole difference between the which-key panel and a prompt: the first
        // is to be read, so the cursor is hidden, and the second is where the
        // typing is going, so the cursor has to be in it. A pane's own cursor
        // is not an alternative here — it would be blinking in a pane the panel
        // is covering.
        if let Some((rect, pos)) = self.panel.as_ref().and_then(|p| p.cursor.map(|c| (p.rect, c))) {
            let at = Pos::new(
                rect.x.saturating_add(pos.col).min(self.size.cols.saturating_sub(1)),
                rect.y.saturating_add(pos.row).min(status_row.saturating_sub(1)),
            );
            self.compositor.set_cursor(at, CursorShape::Bar, true);
        } else if let Some((role, pos, shape, visible)) = cursor
            && let Some((_, rect)) = rects.iter().find(|(r, _)| *r == role)
        {
            let at = Pos::new(
                rect.x.saturating_add(pos.col).min(self.size.cols.saturating_sub(1)),
                rect.y.saturating_add(pos.row).min(status_row.saturating_sub(1)),
            );
            // A cursor under the panel is a cursor in a pane the user cannot
            // see, blinking through the thing they asked to read.
            self.compositor.set_cursor(at, shape, visible && self.panel.is_none());
        } else {
            // **No cursor is an answer too, and it has to be said.** With the
            // sidebar focused, a pane not primed yet, or history on screen,
            // there is nowhere honest to put one, and saying nothing left the
            // terminal's cursor wherever the last frame put it: a block in
            // the middle of the view while the sidebar had focus, through the
            // key menu, and a bar where a closed prompt's input used to be.
            // Hidden, the way `paint_too_small` hides it.
            self.compositor.set_cursor(Pos::new(0, 0), CursorShape::Bar, false);
        }

        // Encode, write, *then* commit. The compositor's baseline must not
        // move until the bytes have landed: a frame adopted and then not
        // written leaves a screen permanently missing exactly those cells,
        // because the next diff compares against a screen that was never drawn
        // and finds nothing to say about them. A write that fails returns here
        // with the baseline intact, so the same frame is re-encoded next tick.
        let ops = self.compositor.encode();
        if ops.is_empty() {
            return Ok(ops);
        }
        backend.begin_frame()?;
        backend.present(&ops)?;
        backend.end_frame()?;
        self.compositor.commit();
        Ok(ops)
    }

    /// Draw the one line a terminal too small for the layout can hold.
    ///
    /// **The frame a refusal still owes the user.** [`Self::paint`] cannot run
    /// at this size: `split_status` and `content_rects` both refuse, which is
    /// the correct answer to "lay out a workbench in 40x12" and no answer at all
    /// to the person looking at the screen. Leaving the previous frame up and
    /// setting a note was worse than it sounds -- the note is rendered by the
    /// status row, the status row is part of the frame that is not being drawn,
    /// and so the sentence explaining the freeze was written only to a screen
    /// nobody was going to see. What the user got was a stale, now-misaligned
    /// frame and no evidence that artm was alive, aware, or wanting anything.
    ///
    /// Reached by dragging a window edge, splitting in an outer multiplexer, or
    /// opening artm in a side panel, so it is a common state rather than an
    /// exotic one.
    ///
    /// One row, at the top, clipped by the compositor like any overlay. The
    /// screen is at least 1x1 by construction, so there is no second failure
    /// mode here to decide about: `compose` clears the buffer and writes what
    /// fits, and a terminal one column wide shows one column of it.
    pub fn paint_too_small<B: RenderBackend>(
        &mut self,
        backend: &mut B,
        text: &str,
    ) -> Result<Vec<RenderOp>> {
        let chrome = Chrome { overlays: vec![(0, sanitize(text), plain())], borders: Vec::new() };
        self.compositor.compose(&[], &chrome);
        // Hidden rather than parked: there is nothing to type into, and a
        // cursor blinking at the end of a refusal is an invitation to answer it.
        self.compositor.set_cursor(Pos::new(0, 0), CursorShape::Bar, false);
        let ops = self.compositor.encode();
        if ops.is_empty() {
            return Ok(ops);
        }
        backend.begin_frame()?;
        backend.present(&ops)?;
        backend.end_frame()?;
        self.compositor.commit();
        Ok(ops)
    }

    /// Write the which-key panel's cells into the frame just composed.
    ///
    /// Opaque: every cell of the rect is written, including the blanks, so
    /// whatever the pane underneath was showing is covered rather than showing
    /// through the gaps between words. The frame is dimmed rather than
    /// coloured, and the frame is found by looking at the characters instead of
    /// by being told where the edges are — [`crate::help`] drew the box, and a
    /// second opinion here about which rows are border is a second thing to
    /// keep in step with it.
    /// A toast: `text` wrapped to at most three lines in a box at the top
    /// right of `area`, edged in the accent.
    ///
    /// Right-aligned, a column in from the edge, on the area's first row: out
    /// of the way of where a shell prints and a prompt sits, and where the
    /// peers put theirs. Opaque, so the text under it does not read through.
    fn draw_toast(compositor: &mut Compositor, area: Rect, text: &str, brand: artm_term::Brand) {
        const MOST_WIDE: usize = 56;
        const MOST_LINES: usize = 3;
        let unicode = compositor.caps().unicode;
        let room = usize::from(area.w).saturating_sub(6).min(MOST_WIDE);
        if room < 8 || area.h < 3 {
            return;
        }
        let mut lines = toast_lines(&sanitize(text), room);
        if lines.len() > MOST_LINES {
            lines.truncate(MOST_LINES);
            let last = &mut lines[MOST_LINES - 1];
            // Room for the mark, then the mark: a line already as wide as the
            // box would otherwise lose it off the end.
            let kept = fit(last, room.saturating_sub(2)).trim_end().to_owned();
            *last = format!("{kept} \u{2026}");
        }
        let inner = lines.iter().map(|l| width_of(l)).max().unwrap_or(0);
        let w = inner + 4;
        let h = (lines.len() + 2).min(usize::from(area.h));
        let (Ok(w16), Ok(h16)) = (u16::try_from(w), u16::try_from(h)) else { return };
        let x = area.x + area.w.saturating_sub(w16 + 1);
        let rect = Rect::new(x, area.y, w16, h16);
        let (tl, tr, bl, br, hz, vt) = if unicode {
            ('\u{250c}', '\u{2510}', '\u{2514}', '\u{2518}', '\u{2500}', '\u{2502}')
        } else {
            ('+', '+', '+', '+', '-', '|')
        };
        let mut rows: Vec<String> = Vec::with_capacity(h);
        rows.push(format!("{tl}{}{tr}", hz.to_string().repeat(w - 2)));
        for line in &lines {
            let pad = inner - width_of(line);
            rows.push(format!("{vt} {line}{} {vt}", " ".repeat(pad)));
        }
        rows.push(format!("{bl}{}{br}", hz.to_string().repeat(w - 2)));
        let mut cells = vec![Cell::BLANK; w * h];
        for (r, row) in rows.iter().take(h).enumerate() {
            let edge = r == 0 || r + 1 == h;
            write_clusters(&mut cells[r * w..(r + 1) * w], row, |cell, c| {
                if edge || c == vt {
                    cell.fg = brand.accent;
                }
            });
            // The side edges of a text row: the first and last cells.
            if !edge {
                cells[r * w].fg = brand.accent;
                cells[r * w + w - 1].fg = brand.accent;
            }
        }
        compositor.patch(rect, &cells);
    }

    fn draw_panel(compositor: &mut Compositor, panel: &Panel, brand: artm_term::Brand) {
        let rect = panel.rect;
        if rect.is_empty() {
            return;
        }
        let w = usize::from(rect.w);
        let mut cells = vec![Cell::BLANK; w * usize::from(rect.h)];
        for (row, line) in panel.lines.iter().take(usize::from(rect.h)).enumerate() {
            write_clusters(&mut cells[row * w..(row + 1) * w], &sanitize(line), |cell, c| {
                if crate::help::is_frame(c) {
                    cell.fg = brand.chrome;
                    cell.attrs = brand.chrome_attrs;
                }
            });
        }
        compositor.patch(rect, &cells);
        // After the patch, because `patch` writes whole cells and would undo a
        // restyle applied before it.
        //
        // **A picker's current row is drawn the way the sidebar's is**: a band
        // behind it, bold, and a coloured edge where the box's left side runs
        // past it. It was a whole row in reverse video, the loudest thing on
        // the screen, out-shouting the amber that means something waits on
        // you, and a third look for "selected" beside the sidebar's. The edge
        // takes the border's cell rather than a column of every row. Where the
        // brand has no band it is never guessed, as in the sidebar: the edge
        // and the weight mark the row alone.
        if let Some(local) = panel.highlight
            && let Some(area) = clip_into(rect, local)
        {
            let band =
                artm_term::Restyle { flip: artm_grid::Attrs::BOLD, fg: None, bg: brand.band };
            compositor.restyle(area, band);
            if area.x > rect.x {
                let unicode = compositor.caps().unicode;
                let edge = Cell {
                    text: artm_grid::CellText::from_char(if unicode {
                        PANEL_EDGE
                    } else {
                        PANEL_EDGE_ASCII
                    }),
                    fg: brand.accent,
                    ..Cell::BLANK
                };
                compositor.patch(Rect::new(rect.x, area.y, 1, 1), &[edge]);
            }
        }
        // Keys in the accent, so the eye runs down a column of them rather
        // than reading every row to find one; headings in it and bold.
        for (local, accent) in &panel.accents {
            if let Some(area) = clip_into(rect, *local) {
                let (flip, fg) = match accent {
                    crate::help::Accent::Key => (artm_grid::Attrs::empty(), brand.accent),
                    crate::help::Accent::Heading => (artm_grid::Attrs::BOLD, brand.accent),
                    crate::help::Accent::Fg(c) => (artm_grid::Attrs::empty(), *c),
                };
                compositor.restyle(area, artm_term::Restyle { flip, fg: Some(fg), bg: None });
            }
        }
    }
}

/// `text` word-wrapped to `room` columns, a word too long for a line cut to
/// fit it.
fn toast_lines(text: &str, room: usize) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut line = String::new();
    for word in text.split_whitespace() {
        let next = if line.is_empty() { word.to_owned() } else { format!("{line} {word}") };
        if width_of(&next) <= room {
            line = next;
        } else {
            if !line.is_empty() {
                out.push(std::mem::take(&mut line));
            }
            // `fit` pads to the width; a line still being built must not be.
            line = fit(word, room).trim_end().to_owned();
        }
    }
    if !line.is_empty() {
        out.push(line);
    }
    out
}

/// One locally composed pane's cells, in the layout [`Compositor::patch`] reads.
///
/// `rect.w * rect.h` cells always, blanks included, so the pane is opaque: a
/// shorter list would leave whatever the frame held under the rows the content
/// does not reach, and `patch` stops at the first index it cannot find.
///
/// **This is where a span's text stops being data and becomes glyphs, so this
/// is where it is sanitized.** A row carries a label a model or a user chose,
/// and a label containing `\x1b[2J` must not be able to steer anything.
/// Stripping rather than escaping, as before: there is no legitimate reason for
/// a control byte to be in a roster line. The styling is not in this text —
/// that is the point of [`Span::fg`] — so stripping costs artm nothing it used
/// to be able to say.
///
/// **One cell per grapheme cluster, and two columns for a wide one**, which is
/// what [`fit`] measures in and what `artm_grid::Grid::print` already does for
/// the cells a *pane* holds. It used to be one cell per `char` into consecutive
/// columns, on the argument that the sidebar's own width policy counted `char`s
/// too -- which was true, and made both of them wrong together: a CJK pane
/// title or an emoji in a label pushed every later column of the row right and
/// out of its rect. Agreeing with the grid underneath is the only version of
/// this that is right, so both ends moved.
fn cells_of(rect: Rect, lines: &[StyledLine]) -> Vec<Cell> {
    let (w, h) = (usize::from(rect.w), usize::from(rect.h));
    let mut cells = vec![Cell::BLANK; w * h];
    for (row, line) in lines.iter().take(h).enumerate() {
        let mut col = 0usize;
        for span in line.spans() {
            if col >= w {
                break;
            }
            let (fg, attrs) = (span.fg, span.attrs);
            col += write_clusters(
                &mut cells[row * w + col..(row + 1) * w],
                &sanitize(&span.text),
                |cell, _| {
                    if !fg.is_default() {
                        cell.fg = fg;
                    }
                    // The weight too, which this used to drop: a dimmed branch
                    // and a bold name reached the screen as plain text, and the
                    // one distinction meant to carry what colour does not —
                    // `Span::attrs` says so — never arrived.
                    cell.attrs |= attrs;
                },
            );
        }
    }
    cells
}

/// A rect given in a pane's coordinates, placed on the screen and clipped to
/// that pane.
///
/// `None` when nothing of it is inside, which is the honest answer for a
/// highlight whose pane has since shrunk out from under it. Clipping rather
/// than refusing the whole rect is what lets a selection dragged past the
/// pane's last row highlight everything up to that row.
fn clip_into(pane: Rect, local: Rect) -> Option<Rect> {
    if pane.is_empty() || local.is_empty() || local.x >= pane.w || local.y >= pane.h {
        return None;
    }
    let w = local.w.min(pane.w - local.x);
    let h = local.h.min(pane.h - local.y);
    Some(Rect::new(pane.x.saturating_add(local.x), pane.y.saturating_add(local.y), w, h))
}

/// Assemble the panes' content from the client's state.
///
/// A free function rather than a method so the decision of *what* each pane
/// shows is testable without a backend: the interesting cases are a stale view,
/// a cursor on a project and an empty daemon, and none of them needs a
/// terminal.
///
/// The screen size rather than a pane size, because the sidebar is text and
/// needs its *own* rect to decide how many lines to compose.
#[must_use]
pub fn compose_panes<'a>(
    bench: &Workbench,
    mirror: &'a Mirror,
    tree: &AgentTree,
    view: &crate::tree::View<'_>,
    screen: Size,
) -> Vec<(PaneRole, PaneContent<'a>)> {
    // Content rects: the lines are composed to the width they will be drawn
    // at, which is the inside of the pane's frame. Composing them to the pane
    // width instead cost the last character of every line that filled one.
    let rects = bench.content_rects(screen).unwrap_or_default();
    let size_of = |role: PaneRole| {
        rects
            .iter()
            .find(|(r, _)| *r == role)
            .map_or(Size::new(0, 0), |(_, rect)| Size::new(rect.w, rect.h))
    };
    let sidebar = size_of(PaneRole::Tree);
    vec![
        (
            PaneRole::Tree,
            // The full height of the content rect: the row that used to go on
            // the pane's own title is inside the frame's top edge now, so the
            // tree gets it back.
            PaneContent::Lines(tree.styled(view, sidebar.cols, sidebar.rows)),
        ),
        (
            PaneRole::View,
            mirrored(mirror, bench.view_pane(), || {
                // A pane the view is bound to but the mirror has never heard of
                // is a pane of a session this client is not attached to: the
                // daemon sends a snapshot per pane of the session it attached
                // you to, and nothing for any other.
                if bench.view_pane().is_some() {
                    PaneContent::Waiting(UNATTACHED.to_owned())
                } else {
                    unbound(tree, view)
                }
            }),
        ),
    ]
}

/// What the view says when it is bound to nothing, which depends on why.
///
/// Three different situations, and a user can act on each of them differently:
/// there is nothing to look at, the cursor is on a project rather than on
/// something with a screen, or the thing the cursor is on lives in a project
/// this client is not attached to. One message for all three would make the
/// commonest state of the pane — "I am on a project row" — read like a fault.
fn unbound(tree: &AgentTree, view: &crate::tree::View<'_>) -> PaneContent<'static> {
    let why = match tree.cursor() {
        None => nothing_selected(view.keys),
        Some(crate::tree::Node::Project(session)) => {
            if view.attached == Some(session) {
                "a project — pick an agent or a terminal under it".to_owned()
            } else {
                "another project — <CR> attaches to it".to_owned()
            }
        }
        Some(crate::tree::Node::Elsewhere) => nothing_selected(view.keys),
        Some(_) => match tree.selected_project(view) {
            Some(session) if view.attached != Some(session) => {
                let entry = tree.selected_agent().and_then(|r| view.roster.get(r));
                return PaneContent::Lines(elsewhere(entry, view.roster));
            }
            _ => UNATTACHED.to_owned(),
        },
    };
    PaneContent::Waiting(why)
}

/// What the view says about an agent in a project this client is not in.
///
/// **The moment the cursor is here is the moment you are deciding whether to
/// switch**, so an empty screen with one sentence on it was the wrong answer
/// even though the sentence was true. The agent's screen is not this client's
/// to draw — the daemon serves a pane only to a client attached to its session
/// — but the roster already holds what the sidebar row is made of, and the
/// view has the room to say it whole: what the agent last said, the branch it
/// is working on, and what it has spent. Each only when the roster has it; an
/// absent fact is a missing line, never a placeholder. The state and its age
/// are on the frame's title, as they are for an agent in this project.
fn elsewhere(
    entry: Option<&crate::status::RosterEntry>,
    roster: &crate::status::Roster,
) -> Vec<StyledLine> {
    let mut out =
        vec![StyledLine::plain("… this agent is in another project — <CR> attaches to it")];
    let Some(e) = entry else { return out };
    let mut facts = Vec::new();
    if let Some(note) = e.note.as_deref().filter(|n| !n.trim().is_empty()) {
        facts.push(StyledLine::plain(note));
    }
    if let Some(work) = roster.work_of(e) {
        facts.push(StyledLine::new(vec![Span::dim(work)]));
    }
    if let Some(t) = e.tokens {
        let spent = format!(
            "{} in {} out",
            crate::views::compact(t.input),
            crate::views::compact(t.output)
        );
        facts.push(StyledLine::new(vec![Span::dim(spent)]));
    }
    if !facts.is_empty() {
        out.push(StyledLine::default());
        out.extend(facts);
    }
    out
}

/// What the view says with no cursor anywhere, with the key it names resolved.
///
/// **The first sentence a new user reads, and it used to name a key by a name
/// only the configuration uses.** `<leader>` is what the keymap calls it; the
/// user has a keyboard. The chord comes from the live keymap for the reason
/// `crate::help`'s panel does -- a rebound leader must move it -- and a user who
/// unbound the action gets a sentence that stops promising a key rather than
/// one that names a dead one.
fn nothing_selected(keys: &artm_config::Keymap) -> String {
    match keys.chord_for(artm_config::Mode::Normal, "agent.focus_next_awaiting") {
        Some(chord) => {
            format!("select an agent on the left — {chord} jumps to one that is waiting")
        }
        None => "select an agent on the left".to_owned(),
    }
}

/// What the view says before the daemon has told it which pane it is.
const UNATTACHED: &str = "not attached";

/// One mirrored pane's content, or the reason it has none.
///
/// The three refusals are distinct on purpose: "not bound", "no snapshot yet"
/// and "a delta was lost" are different facts to a user working out whether
/// artm, the daemon or the network is the problem.
fn mirrored<'a>(
    mirror: &'a Mirror,
    pane: Option<PaneId>,
    unbound: impl FnOnce() -> PaneContent<'a>,
) -> PaneContent<'a> {
    match pane.and_then(|p| mirror.get(p)) {
        None => unbound(),
        // A scrolled view is drawn before the live checks, and ahead of
        // staleness: it is a snapshot in its own right, and it was true when it
        // was served. A dropped delta is a fact about the *live* rows, so
        // blanking a page of history over it would hide the thing the user
        // scrolled back to read for a reason that does not apply to it.
        Some(m) if m.is_scrolled() => PaneContent::Grid(m.visible_grid()),
        Some(m) if !m.is_primed() => {
            PaneContent::Waiting("waiting for the first snapshot".to_owned())
        }
        Some(m) if m.is_stale() => {
            PaneContent::Waiting("a delta was lost; waiting for a resync".to_owned())
        }
        Some(m) => PaneContent::Grid(m.grid()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spaces::Spaces;
    use crate::status::Roster;
    use crate::workbench::LeaseView;
    use artm_core::{Key, PaneId, Region};
    use artm_grid::Limits;
    use artm_term::{Appearance, NullBackend};

    const SCREEN: Size = Size::new(120, 24);

    fn caps() -> TermCaps {
        TermCaps { truecolor: true, ..TermCaps::minimal() }
    }

    fn pane(n: u32) -> PaneId {
        PaneId::from_parts(n, 1)
    }

    fn run() -> artm_core::RunId {
        artm_core::RunId::from_parts(1, 1)
    }

    /// What one row of a pane reads as, counted in columns.
    ///
    /// Byte slicing a row is a trap these tests fell into: a waiting pane's
    /// placeholder starts with `…`, so a row's byte offsets and its columns
    /// stop agreeing the moment anything non-ASCII is on screen, and
    /// `row[rect.x..]` then reads from the middle of a character or panics.
    fn pane_row(painter: &Painter, rect: Rect, row: u16) -> String {
        painter
            .row_text(rect.y.saturating_add(row))
            .chars()
            .skip(usize::from(rect.x))
            .take(usize::from(rect.w))
            .collect::<String>()
            .trim_end()
            .to_owned()
    }

    /// Compose with an empty sidebar, which is what most of these tests want:
    /// they are about the mirrored pane, the diff and the rules.
    fn compose<'a>(
        bench: &Workbench,
        mirror: &'a Mirror,
        screen: Size,
    ) -> Vec<(PaneRole, PaneContent<'a>)> {
        let spaces = Spaces::new();
        let roster = Roster::new();
        let view = crate::tree::View {
            spaces: &spaces,
            roster: &roster,
            panes: &[],
            attached: None,
            active_window: None,
            appearance: Appearance::Unknown,
            keys: crate::tree::tests::default_keys(),
            unicode: caps().unicode,
            now_ms: None,
        };
        compose_panes(bench, mirror, &AgentTree::new(), &view, screen)
    }

    fn producer(size: Size, text: &[u8]) -> Grid {
        let mut g = Grid::new(size, Limits::tiny());
        g.feed(text);
        g
    }

    /// The end-to-end path this crate exists to close: a producer grid, a
    /// delta, a mirror, a compositor, and ops on a backend.
    #[test]
    fn a_delta_arriving_on_the_wire_turns_into_render_ops() {
        let bench = {
            let mut b = Workbench::new();
            b.bind_view(pane(1));
            b
        };
        let view_size = bench.view_size(SCREEN).unwrap();

        let mut daemon = producer(view_size, b"");
        let mut mirror = Mirror::new();
        mirror.ensure(pane(1), view_size);
        mirror.apply_snapshot(pane(1), &daemon.snapshot(Region::viewport(view_size))).unwrap();

        let mut painter = Painter::new(SCREEN, caps());
        let mut backend = NullBackend::with_caps(SCREEN, caps());

        // First frame: everything is new, so it repaints.
        let panes = compose(&bench, &mirror, SCREEN);
        let ops = painter.paint(&mut backend, &bench, &panes, "status", None, &[]).unwrap();
        assert!(!ops.is_empty(), "the first frame must draw");
        assert!(matches!(ops[0], RenderOp::ClearScreen), "a first frame is a full repaint");
        assert_eq!(backend.frames, 1);

        // Now the daemon says something.
        daemon.feed(b"$ cargo test");
        let delta = daemon.take_delta();
        let verdicts = mirror.apply_frame(0, &[(pane(1), delta)], pane(1)).unwrap();
        assert_eq!(verdicts[0].1, crate::Applied::Ok);

        let panes = compose(&bench, &mirror, SCREEN);
        let ops = painter.paint(&mut backend, &bench, &panes, "status", None, &[]).unwrap();
        assert!(!ops.is_empty(), "a delta that changed the grid must change the screen");
        assert_eq!(backend.frames, 2);

        // And the text is where the shell pane is.
        let shell_rect = bench.content_rect(SCREEN, PaneRole::View).unwrap();
        let row = pane_row(&painter, shell_rect, 0);
        assert!(
            row.starts_with("$ cargo test"),
            "the shell's output must land in the shell pane: {row:?}"
        );
    }

    /// The op budget is the reason deltas exist at all, so a tick with nothing
    /// new must cost nothing.
    #[test]
    fn a_frame_with_nothing_new_presents_no_ops_and_no_write() {
        let mut bench = Workbench::new();
        bench.bind_view(pane(1));
        let view_size = bench.view_size(SCREEN).unwrap();
        let daemon = producer(view_size, b"steady");
        let mut mirror = Mirror::new();
        mirror.apply_snapshot(pane(1), &daemon.snapshot(Region::viewport(view_size))).unwrap();

        let mut painter = Painter::new(SCREEN, caps());
        let mut backend = NullBackend::with_caps(SCREEN, caps());
        let panes = compose(&bench, &mirror, SCREEN);
        painter.paint(&mut backend, &bench, &panes, "s", None, &[]).unwrap();
        let after_first = backend.frames;

        let panes = compose(&bench, &mirror, SCREEN);
        let ops = painter.paint(&mut backend, &bench, &panes, "s", None, &[]).unwrap();
        assert!(ops.is_empty(), "an idle tick must produce no ops: {ops:?}");
        assert_eq!(backend.frames, after_first, "an idle tick must not even start a frame");
    }

    /// A pane known to be out of date must not be drawn as though it were
    /// current. A plausible wrong screen is the worst outcome available here.
    #[test]
    fn a_stale_pane_is_drawn_as_waiting_rather_than_with_its_old_contents() {
        let mut bench = Workbench::new();
        bench.bind_view(pane(1));
        let view_size = bench.view_size(SCREEN).unwrap();

        let mut daemon = producer(view_size, b"old contents");
        let mut mirror = Mirror::new();
        mirror.apply_snapshot(pane(1), &daemon.snapshot(Region::viewport(view_size))).unwrap();
        // A lost delta.
        daemon.feed(b"lost");
        let _ = daemon.take_delta();
        daemon.feed(b"arrived");
        mirror.apply_frame(0, &[(pane(1), daemon.take_delta())], pane(1)).unwrap();
        assert!(mirror.get(pane(1)).unwrap().is_stale());

        let panes = compose(&bench, &mirror, SCREEN);
        let shell = panes.iter().find(|(r, _)| *r == PaneRole::View).unwrap();
        match &shell.1 {
            PaneContent::Waiting(why) => assert!(why.contains("resync"), "{why}"),
            other => panic!("a stale pane must not be composed as a grid: {other:?}"),
        }

        let mut painter = Painter::new(SCREEN, caps());
        let mut backend = NullBackend::with_caps(SCREEN, caps());
        painter.paint(&mut backend, &bench, &panes, "", None, &[]).unwrap();
        let shell_rect = bench.content_rect(SCREEN, PaneRole::View).unwrap();
        assert!(
            (0..shell_rect.h).all(|r| !painter.row_text(r).contains("old contents")),
            "the old contents must not be anywhere on screen"
        );
        // The placeholder is on the first row of the content, which is the row
        // the pane's own title used to take.
        let drawn = pane_row(&painter, shell_rect, 0);
        assert!(drawn.contains("resync"), "{drawn:?}");
    }

    #[test]
    fn a_view_bound_to_a_pane_the_mirror_has_never_heard_of_says_so() {
        use artm_core::Key as _;
        let mut bench = Workbench::new();
        // Bound, which only happens once a snapshot named the pane — so a
        // mirror with nothing in it means the client is not attached to the
        // session that pane is in.
        bench.bind_view(artm_core::PaneId::from_parts(4, 1));
        let empty = Mirror::new();
        let panes = compose(&bench, &empty, SCREEN);
        match &panes.iter().find(|(r, _)| *r == PaneRole::View).unwrap().1 {
            PaneContent::Waiting(why) => assert!(why.contains("not attached"), "{why}"),
            other => panic!("expected a placeholder, got {other:?}"),
        }
    }

    #[test]
    fn an_attached_but_unsnapshotted_pane_waits_for_its_snapshot() {
        let mut bench = Workbench::new();
        bench.bind_view(pane(1));
        let mut mirror = Mirror::new();
        mirror.ensure(pane(1), Size::new(60, 20));
        let panes = compose(&bench, &mirror, SCREEN);
        match &panes.iter().find(|(r, _)| *r == PaneRole::View).unwrap().1 {
            PaneContent::Waiting(why) => assert!(why.contains("first snapshot"), "{why}"),
            other => panic!("expected a placeholder, got {other:?}"),
        }
    }

    #[test]
    fn the_status_bar_is_drawn_on_the_reserved_row_and_over_nothing_else() {
        let mut bench = Workbench::new();
        bench.bind_view(pane(1));
        bench.set_lease(LeaseView::Blocked);
        let view_size = bench.view_size(SCREEN).unwrap();
        let mut daemon = producer(view_size, b"");
        for i in 0..40 {
            daemon.feed(format!("line {i}\r\n").as_bytes());
        }
        let mut mirror = Mirror::new();
        mirror.apply_snapshot(pane(1), &daemon.snapshot(Region::viewport(view_size))).unwrap();

        let mut painter = Painter::new(SCREEN, caps());
        let mut backend = NullBackend::with_caps(SCREEN, caps());
        let panes = compose(&bench, &mirror, SCREEN);
        painter.paint(&mut backend, &bench, &panes, "INSERT  waiting on you", None, &[]).unwrap();

        let (_, status_row) = Workbench::split_status(SCREEN).unwrap();
        assert_eq!(painter.row_text(status_row), "INSERT  waiting on you");
        assert!(
            !painter.row_text(status_row - 1).contains("INSERT"),
            "the status bar must not be drawn twice"
        );
    }

    /// The sidebar's lines reach the screen in the sidebar's own columns —
    /// which is what `compose_panes` taking the screen rather than one pane's
    /// size is for. *What* those lines say is `tree.rs`'s business and is
    /// tested there.
    #[test]
    fn the_sidebar_draws_its_projects_and_agents_in_its_own_column() {
        use artm_core::{Confidence, Key as _, RunId, SessionId, TaskState, Urgency, WorkspaceId};
        use artm_proto::{Event, Payload, Reason, RunEvent};

        let mut spaces = Spaces::new();
        spaces.adopt(&[artm_proto::SessionSummary {
            id: SessionId::from_parts(1, 1),
            name: "topic-branch".to_owned(),
            workspace: WorkspaceId::from_parts(1, 1),
            worktree: None,
            panes: 1,
            windows: 1,
            attached: 1,
            run_states: Vec::new(),
            created_ms: 0,
            last_activity_ms: 0,
            memory_bytes: 0,
        }]);
        spaces.set_current(SessionId::from_parts(1, 1));

        let mut roster = Roster::new();
        roster.apply(&Event {
            seq: 1,
            ts_ms: 0,
            payload: Payload::Run(RunEvent::Started {
                run: RunId::from_parts(1, 1),
                pane: pane(9),
                label: Some("review".into()),
                worktree: None,
            }),
        });
        roster.apply(&Event {
            seq: 2,
            ts_ms: 0,
            payload: Payload::Run(RunEvent::StateChanged {
                run: RunId::from_parts(1, 1),
                from: TaskState::Working,
                to: TaskState::AwaitingInput,
                confidence: Confidence::Certain,
                reason: Reason::Starting,
                duration_in_prev_ms: 0,
                urgency: Urgency::High,
            }),
        });
        roster.adopt_agents(&[artm_proto::AgentSummary {
            session: SessionId::from_parts(1, 1),
            pane: pane(9),
            run: RunId::from_parts(1, 1),
            label: None,
            harness: Some("claude".to_owned()),
            state: TaskState::AwaitingInput,
            confidence: Confidence::Certain,
            exit_code: None,
            worktree: None,
        }]);

        let bench = Workbench::new();
        let mut painter = Painter::new(SCREEN, caps());
        let mut backend = NullBackend::with_caps(SCREEN, caps());
        let rect = bench.content_rect(SCREEN, PaneRole::Tree).unwrap();
        let empty = Mirror::new();
        let view = crate::tree::View {
            spaces: &spaces,
            roster: &roster,
            panes: &[],
            attached: Some(SessionId::from_parts(1, 1)),
            active_window: None,
            appearance: Appearance::Unknown,
            keys: crate::tree::tests::default_keys(),
            unicode: caps().unicode,
            now_ms: None,
        };
        let panes = compose_panes(&bench, &empty, &AgentTree::new(), &view, SCREEN);
        painter.paint(&mut backend, &bench, &panes, "", None, &[]).unwrap();

        // The sidebar carries artm's wordmark on its frame's top edge, which is
        // the row above its content — so every row of the content is content.
        let frame = bench.frames(SCREEN).unwrap();
        let frame = frame.iter().find(|(r, _)| *r == PaneRole::Tree).unwrap().1;
        assert!(
            painter.row_text(frame.y).starts_with("\u{250c} \u{258c}artm "),
            "the pane names itself on its frame: {:?}",
            painter.row_text(frame.y)
        );
        let rows: Vec<String> = (0..rect.h).map(|r| pane_row(&painter, rect, r)).collect();
        assert!(!rows[0].is_empty(), "and the row the title used to cost is content: {rows:?}");
        assert!(rows.iter().any(|l| l.contains("topic")), "the project: {rows:?}");
        assert!(
            rows.iter().any(|l| l.contains("review")),
            "and the agent waiting in it, in the sidebar's own columns: {rows:?}"
        );
    }

    #[test]
    fn the_cursor_is_placed_inside_the_focused_panes_rect() {
        let mut bench = Workbench::new();
        bench.bind_view(pane(1));
        let view_size = bench.view_size(SCREEN).unwrap();
        let daemon = producer(view_size, b"$ ");
        let mut mirror = Mirror::new();
        mirror.apply_snapshot(pane(1), &daemon.snapshot(Region::viewport(view_size))).unwrap();

        let mut painter = Painter::new(SCREEN, caps());
        let mut backend = NullBackend::with_caps(SCREEN, caps());
        let panes = compose(&bench, &mirror, SCREEN);
        let ops = painter
            .paint(
                &mut backend,
                &bench,
                &panes,
                "",
                Some((PaneRole::View, Pos::new(2, 0), CursorShape::Bar, true)),
                &[],
            )
            .unwrap();

        let shell_rect = bench.content_rect(SCREEN, PaneRole::View).unwrap();
        let cursor = ops
            .iter()
            .rev()
            .find_map(|o| match o {
                RenderOp::Cursor { pos, .. } => Some(*pos),
                _ => None,
            })
            .expect("a focused pane must place the cursor");
        assert_eq!(cursor, Pos::new(shell_rect.x + 2, shell_rect.y));
        assert!(
            matches!(ops.last(), Some(RenderOp::Cursor { .. })),
            "the cursor op comes last so it is not moved again: {:?}",
            ops.last()
        );
    }

    #[test]
    fn a_resize_repaints_every_row_rather_than_blanking_the_screen() {
        let bench = Workbench::new();
        let mut painter = Painter::new(SCREEN, caps());
        let mut backend = NullBackend::with_caps(SCREEN, caps());
        let empty = Mirror::new();
        let panes = compose(&bench, &empty, SCREEN);
        painter.paint(&mut backend, &bench, &panes, "", None, &[]).unwrap();

        painter.resize(Size::new(100, 30));
        backend.resize(Size::new(100, 30));
        assert_eq!(painter.size(), Size::new(100, 30));
        let empty = Mirror::new();
        let panes = compose(&bench, &empty, Size::new(100, 30));
        let ops = painter.paint(&mut backend, &bench, &panes, "", None, &[]).unwrap();
        assert!(
            !ops.iter().any(|o| matches!(o, RenderOp::ClearScreen)),
            "clearing is the flicker: a resize repaints, it does not blank: {ops:?}"
        );
        assert!(
            ops.iter().any(|o| matches!(o, RenderOp::MoveTo(Pos { row: 28, .. }))),
            "but it must write every row, including ones the old screen never had: {ops:?}"
        );
    }

    /// The *layout* is refused at this size, which is correct. What the user
    /// sees instead is [`Painter::paint_too_small`]'s one line -- see the test
    /// below, and `Attachment::paint`, which is the caller that chooses.
    #[test]
    fn painting_a_terminal_too_small_for_the_layout_is_refused_not_drawn() {
        let bench = Workbench::new();
        let mut painter = Painter::new(Size::new(30, 10), caps());
        let mut backend = NullBackend::with_caps(Size::new(30, 10), caps());
        let err = painter.paint(&mut backend, &bench, &[], "", None, &[]).unwrap_err();
        assert!(matches!(err, artm_core::Error::Unsupported(_)), "{err:?}");
        assert_eq!(backend.frames, 0, "nothing may be drawn on a screen that cannot hold it");
    }

    /// A screen too small for the workbench still gets a sentence, and it gets
    /// it even when the screen is far narrower than the sentence.
    #[test]
    fn a_screen_too_small_for_the_layout_still_gets_one_line() {
        for size in [Size::new(30, 10), Size::new(8, 2), Size::new(1, 1)] {
            let mut painter = Painter::new(size, caps());
            let mut backend = NullBackend::with_caps(size, caps());
            let ops = painter
                .paint_too_small(&mut backend, "artm needs 62x10 (now 30x10)")
                .expect("one clipped line fits any screen at all");
            assert_eq!(backend.frames, 1, "exactly one frame at {size:?}: {ops:?}");
            let drawn: String = ops
                .iter()
                .filter_map(|op| match op {
                    RenderOp::Cells(runs) => Some(runs),
                    _ => None,
                })
                .flatten()
                .flat_map(|r| {
                    std::iter::repeat_n(r.cell.text.as_char().unwrap_or(' '), usize::from(r.len))
                })
                .collect();
            assert!(
                drawn
                    .trim_end()
                    .starts_with(&"artm needs 62x10 (now 30x10)"[..drawn.trim_end().len().min(28)]),
                "clipped from the left, never scrambled, at {size:?}: {drawn:?}"
            );
            assert!(
                ops.iter().any(|op| matches!(op, RenderOp::Cursor { visible: false, .. })),
                "and the cursor is hidden: there is nothing to answer"
            );
        }
    }

    /// Synchronized output is what keeps a fast agent from tearing, and it is
    /// a per-client capability, so the ops must carry it when the client has it
    /// and not when it does not.
    #[test]
    fn a_client_with_synchronized_output_gets_its_frames_wrapped() {
        let bench = Workbench::new();
        let sync = TermCaps { sync_output: true, ..TermCaps::minimal() };
        let mut painter = Painter::new(SCREEN, sync);
        let mut backend = NullBackend::with_caps(SCREEN, sync);
        let empty = Mirror::new();
        let panes = compose(&bench, &empty, SCREEN);
        let ops = painter.paint(&mut backend, &bench, &panes, "x", None, &[]).unwrap();
        assert!(matches!(ops.first(), Some(RenderOp::SyncBegin)), "{:?}", ops.first());
        assert!(matches!(ops.last(), Some(RenderOp::SyncEnd)), "{:?}", ops.last());

        let mut painter = Painter::new(SCREEN, caps());
        let ops = painter.paint(&mut backend, &bench, &panes, "x", None, &[]).unwrap();
        assert!(!ops.iter().any(|o| matches!(o, RenderOp::SyncBegin)));
    }

    /// A pane wider than the terminal gets clipped rather than bleeding into
    /// the pane beside it, which is what the degrade-rather-than-fail rule
    /// amounts to once there is a layout.
    #[test]
    fn a_grid_larger_than_its_pane_is_clipped_to_the_pane() {
        let mut bench = Workbench::new();
        bench.bind_view(pane(1));
        let view_rect = bench.content_rect(SCREEN, PaneRole::View).unwrap();
        let oversized = Size::new(view_rect.w * 2, view_rect.h);

        let daemon = producer(oversized, &b"x".repeat(usize::from(oversized.cols)));
        let mut mirror = Mirror::new();
        mirror.apply_snapshot(pane(1), &daemon.snapshot(Region::viewport(oversized))).unwrap();

        let mut painter = Painter::new(SCREEN, caps());
        let mut backend = NullBackend::with_caps(SCREEN, caps());
        let panes = compose(&bench, &mirror, SCREEN);
        painter.paint(&mut backend, &bench, &panes, "", None, &[]).unwrap();

        let tree_rect = bench.content_rect(SCREEN, PaneRole::Tree).unwrap();
        let sidebar = pane_row(&painter, tree_rect, 0);
        assert!(
            !sidebar.contains('x'),
            "the oversized grid reached backwards into the sidebar: {sidebar:?}"
        );
        let view = pane_row(&painter, view_rect, 0);
        assert_eq!(
            view.chars().count(),
            usize::from(view_rect.w),
            "the grid must fill its own pane and stop: {view:?}"
        );
    }

    /// The view draws the grid of whichever pane it is bound to, and rebinding
    /// it draws the other one: that is the whole of what selection does.
    #[test]
    fn the_view_draws_the_grid_of_the_pane_it_is_bound_to() {
        let mut bench = Workbench::new();
        bench.bind_view(pane(1));
        let view_size = bench.view_size(SCREEN).unwrap();

        let mut mirror = Mirror::new();
        let shell = producer(view_size, b"$ cargo test");
        let agent = producer(view_size, b"> Apply the patch? [y/n]");
        mirror.apply_snapshot(pane(1), &shell.snapshot(Region::viewport(view_size))).unwrap();
        mirror.apply_snapshot(pane(2), &agent.snapshot(Region::viewport(view_size))).unwrap();

        let rect = bench.content_rect(SCREEN, PaneRole::View).unwrap();
        let mut painter = Painter::new(SCREEN, caps());
        let mut backend = NullBackend::with_caps(SCREEN, caps());
        let panes = compose(&bench, &mirror, SCREEN);
        painter.paint(&mut backend, &bench, &panes, "", None, &[]).unwrap();
        assert!(pane_row(&painter, rect, 0).starts_with("$ cargo test"));

        bench.bind_view(pane(2));
        let panes = compose(&bench, &mirror, SCREEN);
        painter.paint(&mut backend, &bench, &panes, "", None, &[]).unwrap();
        assert!(
            pane_row(&painter, rect, 0).starts_with("> Apply the patch?"),
            "the agent's own screen is what the view shows once it is selected: {:?}",
            pane_row(&painter, rect, 0)
        );
    }

    /// With nothing selected, the view names the key that fills it rather than
    /// going blank: three quarters of a screen of nothing is a question the
    /// user should not have to guess the answer to.
    #[test]
    fn an_unbound_view_says_what_to_press() {
        let bench = Workbench::new();
        let empty = Mirror::new();
        let panes = compose(&bench, &empty, SCREEN);
        match &panes.iter().find(|(r, _)| *r == PaneRole::View).unwrap().1 {
            PaneContent::Waiting(why) => {
                assert!(why.contains("select an agent"), "{why}");
                // The *resolved* chord, not the configuration's name for it:
                // `<leader>` is what the keymap calls the key and the user has
                // a keyboard. A rebound leader moves this sentence with it.
                let chord = crate::tree::tests::default_keys()
                    .chord_for(artm_config::Mode::Normal, "agent.focus_next_awaiting")
                    .expect("the default keymap binds it")
                    .to_string();
                assert!(why.contains(&chord), "it must name the key as typed: {why}");
                assert!(!why.contains("<leader>"), "and never as configured: {why}");
            }
            other => panic!("expected a placeholder, got {other:?}"),
        }
    }

    /// And when the cursor *is* on something, the reason the view is empty is
    /// a different one each time — a project has no screen, and a project this
    /// client is not attached to cannot be shown at all.
    #[test]
    fn the_view_says_why_it_is_empty_rather_than_saying_one_thing_for_three_cases() {
        use artm_core::{Key as _, SessionId};

        let bench = Workbench::new();
        let empty = Mirror::new();
        let mut spaces = Spaces::new();
        spaces.adopt(&[
            artm_proto::SessionSummary {
                id: SessionId::from_parts(1, 1),
                name: "here".to_owned(),
                workspace: artm_core::WorkspaceId::from_parts(1, 1),
                worktree: None,
                panes: 1,
                windows: 1,
                attached: 1,
                run_states: Vec::new(),
                created_ms: 0,
                last_activity_ms: 0,
                memory_bytes: 0,
            },
            artm_proto::SessionSummary {
                id: SessionId::from_parts(2, 1),
                name: "there".to_owned(),
                workspace: artm_core::WorkspaceId::from_parts(1, 1),
                worktree: None,
                panes: 1,
                windows: 1,
                attached: 0,
                run_states: Vec::new(),
                created_ms: 0,
                last_activity_ms: 0,
                memory_bytes: 0,
            },
        ]);
        let roster = Roster::new();
        let view = crate::tree::View {
            spaces: &spaces,
            roster: &roster,
            panes: &[],
            attached: Some(SessionId::from_parts(1, 1)),
            active_window: None,
            appearance: Appearance::Unknown,
            keys: crate::tree::tests::default_keys(),
            unicode: caps().unicode,
            now_ms: None,
        };

        let mut tree = AgentTree::new();
        tree.select(crate::tree::Node::Project(SessionId::from_parts(1, 1)));
        let panes = compose_panes(&bench, &empty, &tree, &view, SCREEN);
        let here = match &panes.iter().find(|(r, _)| *r == PaneRole::View).unwrap().1 {
            PaneContent::Waiting(why) => why.clone(),
            other => panic!("{other:?}"),
        };
        assert!(here.contains("pick an agent"), "{here}");

        tree.select(crate::tree::Node::Project(SessionId::from_parts(2, 1)));
        let panes = compose_panes(&bench, &empty, &tree, &view, SCREEN);
        let there = match &panes.iter().find(|(r, _)| *r == PaneRole::View).unwrap().1 {
            PaneContent::Waiting(why) => why.clone(),
            other => panic!("{other:?}"),
        };
        assert!(
            there.contains("<CR>"),
            "another project names the key that gets you there: {there}"
        );
        assert_ne!(here, there, "one message for both would read like a fault");
    }

    // --------------------------------------------------------- the highlight

    /// A selection with no visible highlight is worse than no selection at
    /// all, so this is the property the whole feature stands on: the cells the
    /// caller named come out in reverse video, keeping their glyphs.
    #[test]
    fn a_highlighted_region_is_drawn_in_reverse_video_over_the_panes_own_text() {
        let mut bench = Workbench::new();
        bench.bind_view(pane(1));
        let view_size = bench.view_size(SCREEN).unwrap();
        let daemon = producer(view_size, b"cargo test -p artm");
        let mut mirror = Mirror::new();
        mirror.apply_snapshot(pane(1), &daemon.snapshot(Region::viewport(view_size))).unwrap();

        let mut painter = Painter::new(SCREEN, caps());
        let mut backend = NullBackend::with_caps(SCREEN, caps());
        let panes = compose(&bench, &mirror, SCREEN);
        painter
            .paint(
                &mut backend,
                &bench,
                &panes,
                "",
                None,
                &[(PaneRole::View, Rect::new(0, 0, 5, 1))],
            )
            .unwrap();

        let rect = bench.content_rect(SCREEN, PaneRole::View).unwrap();
        let cell = painter.screen().get(rect.x, rect.y).expect("a cell inside the shell pane");
        assert_eq!(cell.text.as_char(), Some('c'), "the glyph must survive the highlight");
        assert!(
            cell.attrs.contains(artm_grid::Attrs::REVERSE),
            "an invisible selection is worse than none: {cell:?}"
        );
        assert!(
            !painter
                .screen()
                .get(rect.x + 5, rect.y)
                .unwrap()
                .attrs
                .contains(artm_grid::Attrs::REVERSE),
            "and it must stop where the caller said"
        );
    }

    /// The rect is in the pane's coordinates, which is the whole reason a
    /// caller with a selection does not need to know the layout. A highlight
    /// at the pane's origin must not land at the screen's.
    #[test]
    fn a_highlight_is_placed_in_the_panes_coordinates_and_not_the_screens() {
        let mut bench = Workbench::new();
        bench.bind_view(pane(1));
        let view_size = bench.view_size(SCREEN).unwrap();
        let daemon = producer(view_size, b"x");
        let mut mirror = Mirror::new();
        mirror.apply_snapshot(pane(1), &daemon.snapshot(Region::viewport(view_size))).unwrap();

        let mut painter = Painter::new(SCREEN, caps());
        let mut backend = NullBackend::with_caps(SCREEN, caps());
        let panes = compose(&bench, &mirror, SCREEN);
        painter
            .paint(
                &mut backend,
                &bench,
                &panes,
                "",
                None,
                &[(PaneRole::View, Rect::new(0, 0, 1, 1))],
            )
            .unwrap();

        let rect = bench.content_rect(SCREEN, PaneRole::View).unwrap();
        assert!(rect.x > 0 && rect.y > 0, "the view's content starts inside its frame");
        assert!(
            painter.screen().get(rect.x, rect.y).unwrap().attrs.contains(artm_grid::Attrs::REVERSE)
        );
        assert!(
            !painter.screen().get(0, 0).unwrap().attrs.contains(artm_grid::Attrs::REVERSE),
            "the agents list is not where the shell's selection goes"
        );
    }

    /// A drag runs past the pane's edge every time the user's hand does. The
    /// highlight must stop at the pane rather than reaching into its
    /// neighbour, which is the one way this could corrupt an unrelated pane.
    #[test]
    fn a_highlight_larger_than_its_pane_is_clipped_rather_than_bleeding_sideways() {
        let mut bench = Workbench::new();
        bench.bind_view(pane(1));
        let view_size = bench.view_size(SCREEN).unwrap();
        let daemon = producer(view_size, b"content");
        let mut mirror = Mirror::new();
        mirror.apply_snapshot(pane(1), &daemon.snapshot(Region::viewport(view_size))).unwrap();

        let mut painter = Painter::new(SCREEN, caps());
        let mut backend = NullBackend::with_caps(SCREEN, caps());
        let panes = compose(&bench, &mirror, SCREEN);
        painter
            .paint(
                &mut backend,
                &bench,
                &panes,
                "",
                None,
                &[(PaneRole::View, Rect::new(0, 0, 999, 999))],
            )
            .unwrap();

        let shell = bench.rect_of(SCREEN, PaneRole::View).unwrap();
        let sidebar = bench.rect_of(SCREEN, PaneRole::Tree).unwrap();
        assert!(
            !painter
                .screen()
                .get(sidebar.x, sidebar.y)
                .unwrap()
                .attrs
                .contains(artm_grid::Attrs::REVERSE),
            "the sidebar must be untouched"
        );
        let (_, status_row) = Workbench::split_status(SCREEN).unwrap();
        assert!(
            !painter
                .screen()
                .get(shell.x, status_row)
                .unwrap()
                .attrs
                .contains(artm_grid::Attrs::REVERSE),
            "and so must the status row, which is outside every pane's rect"
        );
    }

    /// The unit underneath, in the two cases the arithmetic can get wrong.
    #[test]
    fn a_rect_wholly_outside_its_pane_is_dropped_rather_than_clamped_to_its_edge() {
        let pane = Rect::new(10, 2, 8, 4);
        assert_eq!(clip_into(pane, Rect::new(0, 0, 2, 2)), Some(Rect::new(10, 2, 2, 2)));
        assert_eq!(clip_into(pane, Rect::new(6, 3, 10, 10)), Some(Rect::new(16, 5, 2, 1)));
        assert_eq!(clip_into(pane, Rect::new(8, 0, 1, 1)), None, "past the right edge");
        assert_eq!(clip_into(pane, Rect::new(0, 4, 1, 1)), None, "past the bottom edge");
        assert_eq!(clip_into(pane, Rect::new(0, 0, 0, 0)), None);
    }

    /// The which-key panel reaches the screen, covers the pane under it, and
    /// takes the cursor out of the frame while it is up.
    #[test]
    fn the_which_key_panel_is_drawn_over_the_panes() {
        let bench = {
            let mut b = Workbench::new();
            b.bind_view(pane(1));
            b
        };
        let view_size = bench.view_size(SCREEN).unwrap();
        let mut mirror = Mirror::new();
        mirror.ensure(pane(1), view_size);
        let mut daemon = producer(view_size, b"");
        // Every row full, so a hole in the panel would read as shell output.
        for _ in 0..view_size.rows {
            daemon.feed(b"xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx\r\n");
        }
        mirror.apply_snapshot(pane(1), &daemon.snapshot(Region::viewport(view_size))).unwrap();

        let keymap =
            artm_config::Keymap::resolve(&artm_config::schema::KeymapConfig::default()).unwrap();
        let (area, _) = Workbench::split_status(SCREEN).unwrap();
        let panel = crate::help::Panel::for_mode(
            &keymap,
            artm_config::Mode::Normal,
            area,
            artm_config::Focus::View,
        )
        .expect("120x24 holds a panel");

        let mut painter = Painter::new(SCREEN, caps());
        let mut backend = NullBackend::with_caps(SCREEN, caps());
        let panes = compose(&bench, &mirror, SCREEN);
        painter.set_panel(Some(panel.clone()));
        let cursor = Some((PaneRole::View, Pos::new(0, 0), CursorShape::Block, true));
        let ops = painter.paint(&mut backend, &bench, &panes, "status", cursor, &[]).unwrap();

        for (i, line) in panel.lines.iter().enumerate() {
            let row = painter.row_text(panel.rect.y + u16::try_from(i).unwrap());
            let drawn: String = row
                .chars()
                .skip(usize::from(panel.rect.x))
                .take(usize::from(panel.rect.w))
                .collect();
            assert_eq!(drawn.trim_end(), line.trim_end(), "row {i} of the panel");
        }

        assert!(
            ops.iter().any(|op| matches!(op, RenderOp::Cursor { visible: false, .. })),
            "a cursor under the panel blinks through what the user asked to read: {ops:?}"
        );

        // And it goes away when nothing is open.
        painter.set_panel(None);
        painter.paint(&mut backend, &bench, &panes, "status", cursor, &[]).unwrap();
        let row = painter.row_text(panel.rect.y);
        let drawn: String =
            row.chars().skip(usize::from(panel.rect.x)).take(usize::from(panel.rect.w)).collect();
        // The box's own corner, not any frame character: the pane rule between
        // the sidebar and the view crosses this row and is drawn with `│` too.
        assert!(
            !drawn.contains('\u{250c}'),
            "nothing of the box survives a frame with no panel: {drawn:?}"
        );
        assert!(drawn.contains("xxxx"), "the pane is back under it: {drawn:?}");
    }

    /// A note is a toast at the top right of the view: wrapped, boxed,
    /// inside the view's frame, and gone the frame after it is cleared.
    #[test]
    fn a_toast_sits_at_the_top_right_of_the_view_and_goes_when_cleared() {
        let bench = {
            let mut b = Workbench::new();
            b.bind_view(pane(1));
            b
        };
        let mut mirror = Mirror::new();
        mirror.ensure(pane(1), bench.view_size(SCREEN).unwrap());
        let panes = compose(&bench, &mirror, SCREEN);
        let mut painter = Painter::new(SCREEN, caps());
        let mut backend = NullBackend::with_caps(SCREEN, caps());
        let view = bench
            .content_rects(SCREEN)
            .unwrap()
            .into_iter()
            .find(|(r, _)| *r == PaneRole::View)
            .map(|(_, r)| r)
            .unwrap();
        let words = "nothing selected; drag across a pane to choose what to copy ".repeat(3);
        painter.set_toast(Some(words));
        painter.paint(&mut backend, &bench, &panes, "status", None, &[]).unwrap();

        let top = painter.row_text(view.y);
        let corner = top.find('\u{250c}').expect("the toast's corner on the view's first row");
        let corner = top[..corner].chars().count();
        assert!(corner > usize::from(view.x), "inside the view, not over the sidebar: {top:?}");
        let end = top.chars().position(|c| c == '\u{2510}').unwrap();
        assert!(end < usize::from(view.x + view.w), "inside the view's frame: {top:?}");
        assert!(end > usize::from(view.x + view.w / 2), "on the right: {top:?}");
        let text: Vec<String> = (1..=3).map(|r| painter.row_text(view.y + r)).collect();
        assert!(text[0].contains("nothing selected"), "{text:?}");
        assert!(text[2].contains('\u{2026}'), "three lines at most, and says it cut: {text:?}");
        assert!(painter.row_text(view.y + 4).contains('\u{2514}'), "then the box closes");
        let status = painter.row_text(SCREEN.rows - 1);
        assert!(!status.contains("nothing selected"), "not on the status row too: {status:?}");

        painter.set_toast(None);
        painter.paint(&mut backend, &bench, &panes, "status", None, &[]).unwrap();
        assert!(!painter.row_text(view.y).contains('\u{250c}'), "gone when cleared");
    }

    /// A word wraps to the next line rather than being cut, and a line is
    /// never padded while it is being built.
    #[test]
    fn a_toast_wraps_at_words() {
        assert_eq!(
            toast_lines("no agent is working in a worktree", 16),
            ["no agent is", "working in a", "worktree"]
        );
        assert_eq!(toast_lines("abcdefghijklmnopqrstuvwxyz", 10).len(), 1, "a long word is cut");
    }

    /// A frame with nowhere to put a cursor hides it, rather than leaving the
    /// last frame's where it was.
    ///
    /// The second visual review found a block in the middle of the view while
    /// the sidebar had focus, through the key menu, and a bar where a closed
    /// prompt's input had been: each was the previous frame's cursor, kept
    /// because the frame after it said nothing about the cursor at all.
    #[test]
    fn a_frame_with_no_cursor_hides_the_last_one() {
        let mut bench = Workbench::new();
        bench.bind_view(pane(1));
        let mirror = Mirror::new();
        let mut painter = Painter::new(SCREEN, caps());
        let mut backend = NullBackend::with_caps(SCREEN, caps());
        let panes = compose(&bench, &mirror, SCREEN);
        let shown = Some((PaneRole::View, Pos::new(3, 2), CursorShape::Block, true));
        let ops = painter.paint(&mut backend, &bench, &panes, "", shown, &[]).unwrap();
        assert!(
            ops.iter().any(|op| matches!(op, RenderOp::Cursor { visible: true, .. })),
            "the pane's cursor is shown first: {ops:?}"
        );
        let ops = painter.paint(&mut backend, &bench, &panes, "", None, &[]).unwrap();
        let last = ops.iter().rev().find(|op| matches!(op, RenderOp::Cursor { .. }));
        assert!(
            matches!(last, Some(RenderOp::Cursor { visible: false, .. })),
            "and hidden once nothing claims it: {ops:?}"
        );
    }

    /// A panel with a cursor of its own takes the cursor, and a panel with a
    /// highlight gets it in reverse video over the box's own cells.
    ///
    /// The two things that tell a prompt and a picker apart from the which-key
    /// panel on screen. If the first regresses, a line editor is a box with no
    /// sign that it is listening; if the second does, a picker is a list with
    /// nothing marked on it.
    #[test]
    fn a_panel_can_carry_its_own_cursor_and_its_own_highlighted_row() {
        let mut bench = Workbench::new();
        bench.bind_view(pane(1));
        let mirror = Mirror::new();
        let mut painter = Painter::new(SCREEN, caps());
        let mut backend = NullBackend::with_caps(SCREEN, caps());
        let panes = compose(&bench, &mirror, SCREEN);
        let (area, _) = Workbench::split_status(SCREEN).unwrap();

        let prompt = crate::prompt::Prompt::new("label").with_text("fix");
        let panel = prompt.panel(area).expect("120x24 holds a prompt");
        let at = panel.cursor.expect("a prompt carries a cursor");
        painter.set_panel(Some(panel.clone()));
        // The pane's own cursor is hidden and somewhere else entirely, so a
        // visible one in the box can only have come from the panel.
        let pane_cursor = Some((PaneRole::View, Pos::new(0, 0), CursorShape::Block, false));
        let ops = painter.paint(&mut backend, &bench, &panes, "", pane_cursor, &[]).unwrap();
        let want = Pos::new(panel.rect.x + at.col, panel.rect.y + at.row);
        assert!(
            ops.iter().any(|op| matches!(op, RenderOp::Cursor { pos, visible: true, .. }
                if *pos == want)),
            "the cursor belongs in the field: {ops:?}"
        );

        let picker = crate::picker::Picker::new(
            "agents",
            vec![
                crate::picker::Row::new("one", crate::picker::Choice::Agent(run())),
                crate::picker::Row::new("two", crate::picker::Choice::Agent(run())),
            ],
        );
        let panel = picker.panel(area).expect("and a picker");
        let hl = panel.highlight.expect("a row is current");
        painter.set_panel(Some(panel.clone()));
        painter.paint(&mut backend, &bench, &panes, "", None, &[]).unwrap();
        let row = panel.rect.y + hl.y;
        let cell =
            painter.screen().get(panel.rect.x + hl.x, row).expect("a cell on the current row");
        assert!(cell.attrs.contains(artm_grid::Attrs::BOLD), "the current row is marked: {cell:?}");
        let edge = painter.screen().get(panel.rect.x, row).expect("the box's side");
        assert_eq!(edge.text.as_char(), Some(PANEL_EDGE), "and edged: {edge:?}");
        let below = painter.screen().get(panel.rect.x + hl.x, row + 1).expect("the row under it");
        assert!(!below.attrs.contains(artm_grid::Attrs::BOLD), "and only that row: {below:?}");
        // The panel's own right-hand edge, not the last character of the row:
        // the row now ends in the view pane's frame, which is heavy when the
        // view has focus and would answer for the box.
        assert_eq!(
            painter
                .screen()
                .get(panel.rect.x + panel.rect.w - 1, row)
                .and_then(|c| c.text.as_char()),
            Some('\u{2502}'),
            "the box is still a box"
        );
    }

    /// One project with one agent in a given state, painted, with the sidebar's
    /// content rect.
    ///
    /// A whole frame rather than a call to `tree.styled`, because the thing
    /// under test is that a colour *survives the journey* — spans, cells,
    /// `patch`, the compositor's buffer — and every one of those is a place the
    /// style used to be dropped on the floor.
    fn sidebar(
        state: artm_core::TaskState,
        seen: bool,
        label: &str,
        appearance: Appearance,
    ) -> (Painter, Rect) {
        use artm_core::{Confidence, RunId, SessionId, TaskState, Urgency, WorkspaceId};
        use artm_proto::{Event, Payload, Reason, RunEvent};

        let sid = SessionId::from_parts(1, 1);
        let rid = RunId::from_parts(1, 1);
        let mut spaces = Spaces::new();
        spaces.adopt(&[artm_proto::SessionSummary {
            id: sid,
            name: "topic".to_owned(),
            workspace: WorkspaceId::from_parts(1, 1),
            worktree: None,
            panes: 1,
            windows: 1,
            attached: 1,
            run_states: Vec::new(),
            created_ms: 0,
            last_activity_ms: 0,
            memory_bytes: 0,
        }]);
        spaces.set_current(sid);

        let mut roster = Roster::new();
        roster.apply_all(&[
            Event {
                seq: 1,
                ts_ms: 0,
                payload: Payload::Run(RunEvent::Started {
                    run: rid,
                    pane: pane(9),
                    label: Some(label.to_owned()),
                    worktree: None,
                }),
            },
            Event {
                seq: 2,
                ts_ms: 0,
                payload: Payload::Run(RunEvent::StateChanged {
                    run: rid,
                    from: TaskState::Working,
                    to: state,
                    confidence: Confidence::Certain,
                    reason: Reason::Starting,
                    duration_in_prev_ms: 0,
                    urgency: Urgency::Low,
                }),
            },
        ]);
        roster.adopt_agents(&[artm_proto::AgentSummary {
            session: sid,
            pane: pane(9),
            run: rid,
            label: None,
            harness: None,
            state,
            confidence: Confidence::Certain,
            exit_code: None,
            worktree: None,
        }]);
        if seen {
            roster.mark_seen(rid);
        }

        let bench = Workbench::new();
        let mut painter = Painter::new(SCREEN, caps());
        let mut backend = NullBackend::with_caps(SCREEN, caps());
        let rect = bench.content_rect(SCREEN, PaneRole::Tree).unwrap();
        let empty = Mirror::new();
        let view = crate::tree::View {
            spaces: &spaces,
            roster: &roster,
            panes: &[],
            attached: Some(sid),
            active_window: None,
            appearance,
            keys: crate::tree::tests::default_keys(),
            unicode: caps().unicode,
            now_ms: None,
        };
        let panes = compose_panes(&bench, &empty, &AgentTree::new(), &view, SCREEN);
        painter.paint(&mut backend, &bench, &panes, "", None, &[]).unwrap();
        (painter, rect)
    }

    /// The row an agent is drawn on, as (glyph, colour) per column of the
    /// sidebar's content.
    fn agent_row(painter: &Painter, rect: Rect, label: &str) -> Vec<(char, Option<u8>)> {
        for r in 0..rect.h {
            let row = rect.y.saturating_add(r);
            let styled: Vec<(char, Option<u8>)> = painter
                .row_styled(row)
                .into_iter()
                .skip(usize::from(rect.x))
                .take(usize::from(rect.w))
                .collect();
            if styled.iter().map(|(c, _)| *c).collect::<String>().contains(label) {
                return styled;
            }
        }
        panic!("no row of the sidebar carries {label:?}");
    }

    /// Where a glyph sits in a row, and in what colour.
    fn glyph_at(row: &[(char, Option<u8>)], glyph: char) -> Option<u8> {
        let at = row.iter().position(|(c, _)| *c == glyph).unwrap_or_else(|| {
            let text: String = row.iter().map(|(c, _)| *c).collect();
            panic!("no {glyph:?} in {text:?}")
        });
        row[at].1
    }

    /// The whole point of the style channel, and the thing two passes could not
    /// join: `RowStatus::colour` reaches the screen. If this regresses the
    /// table is normative and undrawn again, which is where this started.
    ///
    /// **And the name does not take it.** A row whose label were drawn in the
    /// state's colour would be telling the eye that the name is the signal, and
    /// would make an agent called `review` in a failed run look like part of
    /// the failure.
    #[test]
    fn a_rows_glyph_carries_its_states_colour_and_its_name_does_not() {
        use crate::status::RowStatus;
        let (painter, rect) =
            sidebar(artm_core::TaskState::AwaitingInput, false, "review", Appearance::Dark);
        let row = agent_row(&painter, rect, "review");
        let text: String = row.iter().map(|(c, _)| *c).collect();

        assert_eq!(
            glyph_at(&row, RowStatus::Awaiting.glyph()),
            RowStatus::Awaiting.colour(Appearance::Dark),
            "the glyph is drawn in the state's colour: {text:?}"
        );

        let name = text.find("review").expect("the label");
        for (i, (c, fg)) in row.iter().enumerate().skip(name).take("review".len()) {
            assert_eq!(*fg, None, "column {i} ({c:?}) of the name took the state's colour");
        }
    }

    /// Colour is reinforcement and never the only carrier, asserted as a
    /// property over every `RowStatus` rather than as ten assertions: strip the
    /// colour off every row and they must still be ten different rows. A
    /// distinction that existed only in colour would be invisible to a reader
    /// who cannot tell green from red, and this is the test that forbids
    /// introducing one along with the palette that made it possible.
    #[test]
    fn every_row_status_is_still_distinct_with_its_colour_stripped() {
        use crate::status::RowStatus;
        let mut seen: Vec<(RowStatus, String)> = Vec::new();
        for state in crate::status::ALL_STATES {
            for was_seen in [true, false] {
                let status = RowStatus::of(state, was_seen);
                if seen.iter().any(|(s, _)| *s == status) {
                    continue;
                }
                let (painter, rect) = sidebar(state, was_seen, "review", Appearance::Dark);
                let row = agent_row(&painter, rect, "review");
                assert_eq!(
                    glyph_at(&row, status.glyph()),
                    status.colour(Appearance::Dark),
                    "{status:?} is not drawn in the colour its own table gives it"
                );
                // The glyphs alone: the row as a reader with no colour sees it.
                seen.push((status, row.iter().map(|(c, _)| *c).collect()));
            }
        }
        assert_eq!(seen.len(), RowStatus::ALL.len(), "every status was drawn: {seen:?}");
        for (i, (a, ta)) in seen.iter().enumerate() {
            for (b, tb) in seen.iter().skip(i + 1) {
                assert_ne!(ta, tb, "{a:?} and {b:?} differ only in colour");
            }
        }
    }

    /// The palette is a function of the appearance because two indices do not
    /// survive both backgrounds. If `Dark` and `Light` ever agree about the
    /// attention colour again, a user in a light terminal has lost the one
    /// signal the product exists to deliver — and lost it invisibly, because
    /// the row still draws.
    #[test]
    fn the_attention_colour_on_the_screen_follows_the_terminals_appearance() {
        use crate::status::RowStatus;
        let colour = |appearance| {
            let (painter, rect) =
                sidebar(artm_core::TaskState::AwaitingInput, false, "review", appearance);
            let row = agent_row(&painter, rect, "review");
            glyph_at(&row, RowStatus::Awaiting.glyph())
        };
        let dark = colour(Appearance::Dark);
        let light = colour(Appearance::Light);
        assert_ne!(dark, light, "bright yellow on white is unreadable; the two must differ");
        assert_eq!(dark, Some(11));
        // A terminal that would not say still gets a legible row, and gets it
        // from the column that reads on both rather than from a guess.
        assert_eq!(colour(Appearance::Unknown), light);
    }

    /// Sanitising is what the style channel had to keep. A label is chosen by a
    /// model, and one containing an escape sequence reaches the sidebar as
    /// text — so it must arrive as inert characters or as nothing, never as
    /// bytes a terminal would obey. The difference from before is only that
    /// artm's own styling no longer travels this way.
    #[test]
    fn a_label_carrying_control_bytes_arrives_inert() {
        let (painter, rect) =
            sidebar(artm_core::TaskState::Working, false, "ev\x1b[2Jil\u{7}", Appearance::Dark);
        let row = agent_row(&painter, rect, "ev");
        let text: String = row.iter().map(|(c, _)| *c).collect();
        assert!(text.contains("ev[2Jil"), "the printable characters survive: {text:?}");
        assert!(
            !row.iter().any(|(c, _)| c.is_control()),
            "not one control character reached a cell: {text:?}"
        );
    }

    // ------------------------------------------------ columns, not characters

    /// `fit` is the whole of this crate's width policy, so these are the cases
    /// it exists for -- each one a way the `chars().take(n)` idiom it replaced
    /// was wrong.
    #[test]
    fn fit_measures_display_columns_and_pads_to_exactly_that_many() {
        // Plain ASCII, which is the case that always worked.
        assert_eq!(fit("abc", 5), "abc  ");
        assert_eq!(fit("abcdef", 3), "abc");
        assert_eq!(fit("", 3), "   ");
        assert_eq!(fit("abc", 0), "");

        // **A wide character is two columns.** `chars().take(3)` gave three CJK
        // characters six columns of row, which is how the sidebar overran its
        // frame into the pane beside it.
        assert_eq!(width_of("日本語"), 6);
        assert_eq!(fit("日本語", 6), "日本語");
        assert_eq!(width_of(&fit("日本語", 6)), 6);

        // **Short rather than split.** Half a double-width glyph is not a
        // glyph, so the cluster that straddles the boundary is dropped and the
        // row is padded instead.
        assert_eq!(fit("日本語", 5), "日本 ", "the third is dropped, not halved");
        assert_eq!(width_of(&fit("日本語", 5)), 5);
        assert_eq!(fit("日abc", 3), "日a");

        // **A combining mark is zero columns**, so a name using one no longer
        // under-fills its row and leaves the highlight short.
        assert_eq!(width_of("e\u{301}clair"), 6);
        assert_eq!(width_of(&fit("e\u{301}clair", 10)), 10);
        assert_eq!(width_of(&fit("e\u{301}clair", 3)), 3);

        // Every width, for every one of these, is exactly the width asked for.
        for s in ["abc", "日本語", "e\u{301}clair", "", "a日b", "🙂"] {
            for cols in 0..12usize {
                assert_eq!(
                    width_of(&fit(s, cols)),
                    cols,
                    "fit({s:?}, {cols}) must occupy exactly {cols} columns"
                );
            }
        }
    }

    /// `chars().take(n)` would happily cut a flag or a family emoji between its
    /// scalars, which renders as garbage or as a different glyph entirely.
    #[test]
    fn fit_never_splits_a_grapheme_cluster() {
        let family = "\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}";
        let flag = "\u{1f1ef}\u{1f1f5}";
        for cluster in [family, flag] {
            let w = width_of(cluster);
            assert!(w > 0, "{cluster:?} must measure as something");
            // Narrower than the cluster: it goes entirely, never partly.
            let clipped = fit(cluster, w - 1);
            assert!(
                !clipped.contains('\u{200d}') && clipped.trim().is_empty(),
                "a cluster that does not fit is dropped whole: {clipped:?}"
            );
            // Exactly as wide: it survives intact, every scalar of it.
            assert_eq!(fit(cluster, w), cluster);
        }
    }

    /// Variation selectors decide the presentation and therefore the width, and
    /// width tables score the selector itself as zero either way.
    #[test]
    fn a_variation_selector_decides_how_wide_its_cluster_is() {
        assert_eq!(width_of("\u{2600}\u{fe0f}"), 2, "VS16 asks for the emoji presentation");
        assert_eq!(width_of("\u{2600}\u{fe0e}"), 1, "VS15 asks for the text presentation");
        assert_eq!(width_of(&fit("\u{2600}\u{fe0f}", 2)), 2);
        assert_eq!(width_of(&fit("\u{2600}\u{fe0f}", 1)), 1, "and one column is not enough for it");
    }

    /// Ambiguous-width characters take the `wcwidth` answer, which is narrow.
    /// Said out loud in a test because the two tables genuinely disagree and a
    /// silent choice is one nobody can audit.
    #[test]
    fn ambiguous_width_characters_take_the_narrow_answer() {
        assert_eq!(width_of("\u{2460}"), 1, "U+2460 CIRCLED DIGIT ONE");
        assert_eq!(width_of("\u{00a1}"), 1, "U+00A1 INVERTED EXCLAMATION MARK");
    }

    /// A label is chosen by a user or by a model, and U+202E reverses the rest
    /// of the row it lands in. It is not a control character, which is why
    /// `sanitize` passed it through for as long as it did.
    #[test]
    fn sanitize_strips_the_bidi_overrides_as_well_as_the_control_bytes() {
        let nasty = "fix-\u{202e}parser\u{2066}-tests\u{2069}\u{202c}";
        let clean = sanitize(nasty);
        assert_eq!(clean, "fix-parser-tests", "every override and isolate goes: {clean:?}");
        // The implicit marks stay: they resolve a run's direction without
        // overriding it, they are zero-width, and stripping them would break
        // legitimate bidirectional text.
        assert_eq!(sanitize("a\u{200e}b"), "a\u{200e}b", "LRM is not an override");
    }

    /// **The companion to `every_row_status_draws_a_glyph_no_other_status_draws`.**
    /// That test asserts the sidebar survives colour being stripped; this one
    /// asserts it survives a label with a wide character in it, which is the
    /// other way a row stops being readable.
    #[test]
    fn a_wide_character_in_a_label_stays_inside_its_rect() {
        let rect = Rect::new(0, 0, 12, 3);
        for label in ["日本語のブランチ", "e\u{301}clair-fix", "🙂-run", "plain"] {
            let lines = vec![
                StyledLine::plain(format!("◐ {label}")),
                StyledLine::new(vec![Span::plain("◐ "), Span::fg(label, 3)]),
            ];
            let cells = cells_of(rect, &lines);
            assert_eq!(
                cells.len(),
                usize::from(rect.w) * usize::from(rect.h),
                "the pane stays opaque for {label:?}"
            );
            // The row never spills past its own width: a wide cluster occupies
            // two cells here exactly as it occupies two columns on screen, so
            // nothing after it is pushed out of the rect.
            for row in 0..usize::from(rect.h) {
                let used = cells[row * usize::from(rect.w)..(row + 1) * usize::from(rect.w)]
                    .iter()
                    .filter(|c| !c.text.is_blank())
                    .count();
                assert!(used <= usize::from(rect.w), "{label:?} row {row} overran its rect");
            }
        }
    }

    /// A double-width cluster takes two cells, the second a spacer, which is
    /// what the grid writes for a pane's own content and what the ANSI encoder
    /// already advances by.
    #[test]
    fn a_wide_cluster_is_written_as_a_cell_and_a_spacer() {
        let rect = Rect::new(0, 0, 6, 1);
        let cells = cells_of(rect, &[StyledLine::plain("日x")]);
        assert!(
            cells[0].attrs.contains(artm_grid::Attrs::WIDE),
            "the cluster carries the flag the encoder reads"
        );
        assert!(cells[1].text.is_spacer(), "and the column beside it is its continuation");
        assert_eq!(cells[2].text.as_char(), Some('x'), "so the next glyph lands at column 2");
    }

    /// Paint one empty frame and return the painter, the frames' rects, and
    /// which role has focus.
    fn painted(caps: TermCaps, appearance: Option<Appearance>) -> (Painter, Vec<(PaneRole, Rect)>) {
        let mut bench = Workbench::new();
        bench.focus_role(PaneRole::View);
        let mut painter = Painter::new(SCREEN, caps);
        if let Some(a) = appearance {
            painter.set_appearance(a);
        }
        let mut backend = NullBackend::with_caps(SCREEN, caps);
        painter.paint(&mut backend, &bench, &[], "", None, &[]).unwrap();
        (painter, bench.frames(SCREEN).unwrap())
    }

    /// The top-edge cell one column right of a frame's title, which is plain rule.
    fn rule_cell(painter: &Painter, rect: Rect) -> Cell {
        painter.screen().get(rect.x + rect.w - 2, rect.y).expect("on screen")
    }

    /// The multiplexer's frames are drawn in artm's brand, the teal
    /// artm-agent draws its wordmark in, rather than the terminal's blue and
    /// grey, so the two halves of artm read as one product.
    #[test]
    fn frames_are_drawn_in_artms_brand_once_the_terminal_says_how_dark_it_is() {
        let brand = artm_term::Brand::new(Appearance::Dark, true);
        let (painter, frames) = painted(caps(), Some(Appearance::Dark));
        for (role, rect) in frames {
            let cell = rule_cell(&painter, rect);
            match role {
                PaneRole::View => assert_eq!(cell.fg, brand.accent, "focus is the accent"),
                PaneRole::Tree => assert_eq!(cell.fg, brand.chrome, "the rest is its muted family"),
            }
        }
    }

    /// A span's weight reaches its cells, as its colour does.
    #[test]
    fn a_spans_weight_reaches_the_screen() {
        let rect = Rect::new(0, 0, 10, 1);
        let bold = Span {
            text: "ab".into(),
            fg: artm_grid::Color::DEFAULT,
            attrs: artm_grid::Attrs::BOLD,
        };
        let dim =
            Span { text: "c".into(), fg: artm_grid::Color::DEFAULT, attrs: artm_grid::Attrs::DIM };
        let cells = cells_of(rect, &[StyledLine::new(vec![bold, dim])]);
        assert!(cells[0].attrs.contains(artm_grid::Attrs::BOLD), "{:?}", cells[0]);
        assert!(cells[1].attrs.contains(artm_grid::Attrs::BOLD));
        assert!(cells[2].attrs.contains(artm_grid::Attrs::DIM), "{:?}", cells[2]);
        assert!(cells[3].attrs.is_empty(), "and nothing past the text: {:?}", cells[3]);
    }

    /// A banded line is drawn on the brand's band across the pane's whole
    /// width, past the end of its text, which is what makes a selection read
    /// as a row. Where the brand has no band, nothing is painted behind it.
    #[test]
    fn a_selected_row_is_a_band_across_the_sidebar_where_the_brand_has_one() {
        let lines = vec![StyledLine::plain("koki"), StyledLine::plain("review").banded(true)];
        for (appearance, band) in
            [(Some(Appearance::Dark), Some(artm_term::brand::BAND_ON_DARK)), (None, None)]
        {
            let bench = Workbench::new();
            let mut painter = Painter::new(SCREEN, caps());
            if let Some(a) = appearance {
                painter.set_appearance(a);
            }
            let mut backend = NullBackend::with_caps(SCREEN, caps());
            let content = vec![(PaneRole::Tree, PaneContent::Lines(lines.clone()))];
            painter.paint(&mut backend, &bench, &content, "", None, &[]).unwrap();
            let rect = bench
                .content_rects(SCREEN)
                .unwrap()
                .into_iter()
                .find(|(r, _)| *r == PaneRole::Tree)
                .map(|(_, r)| r)
                .expect("a sidebar");
            let bg = |x: u16, y: u16| painter.screen().get(x, y).expect("on screen").bg;
            let want = band.unwrap_or(artm_grid::Color::DEFAULT);
            for x in rect.x..rect.x + rect.w {
                assert_eq!(bg(x, rect.y + 1), want, "the band at column {x}");
                assert_eq!(bg(x, rect.y), artm_grid::Color::DEFAULT, "and not the row above");
            }
        }
    }

    /// Until the terminal has answered, or where it cannot draw a triple, the
    /// frames fall back to the terminal's own cyan and a dimmed foreground: a
    /// guessed teal on an unknown background is the failure the brand's
    /// appearance probe exists to avoid.
    #[test]
    fn a_terminal_that_has_said_nothing_gets_its_own_cyan_and_a_dim_rule() {
        let no_truecolor = TermCaps { truecolor: false, ..TermCaps::minimal() };
        for (caps, appearance) in [(caps(), None), (no_truecolor, Some(Appearance::Dark))] {
            let (painter, frames) = painted(caps, appearance);
            for (role, rect) in frames {
                let cell = rule_cell(&painter, rect);
                match role {
                    PaneRole::View => assert_eq!(cell.fg, artm_grid::Color::indexed(6)),
                    PaneRole::Tree => {
                        assert_eq!(cell.fg, artm_grid::Color::DEFAULT);
                        assert!(cell.attrs.contains(artm_grid::Attrs::DIM));
                    }
                }
            }
        }
    }

    /// The sidebar's frame carries the wordmark, so the multiplexer says what
    /// program you are in. ASCII terminals get it without the bar.
    #[test]
    fn the_sidebar_is_titled_with_the_wordmark() {
        let ascii = TermCaps { unicode: false, ..caps() };
        for (caps, mark) in [(caps(), "\u{258c}artm"), (ascii, "artm")] {
            let (painter, frames) = painted(caps, Some(Appearance::Dark));
            let (_, tree) = frames.iter().find(|(r, _)| *r == PaneRole::Tree).unwrap();
            let top = painter.row_text(tree.y);
            assert!(top.contains(&format!(" {mark} ")), "{top:?}");
            assert!(!top.contains("agents"), "{top:?}");
        }
    }

    /// A picker's current row looks like the sidebar's: the brand's band
    /// behind the whole row, an accent edge over the box's left side, and no
    /// reverse video, on dark terminals and light ones alike.
    #[test]
    fn a_pickers_current_row_is_a_band_with_an_edge_not_reverse_video() {
        for (appearance, band) in [
            (Appearance::Dark, artm_term::brand::BAND_ON_DARK),
            (Appearance::Light, artm_term::brand::BAND_ON_LIGHT),
        ] {
            let brand = artm_term::Brand::new(appearance, true);
            let bench = Workbench::new();
            let mut painter = Painter::new(SCREEN, caps());
            painter.set_appearance(appearance);
            let mut backend = NullBackend::with_caps(SCREEN, caps());
            let (area, _) = Workbench::split_status(SCREEN).unwrap();
            let picker = crate::picker::Picker::new(
                "agents",
                vec![
                    crate::picker::Row::new("one", crate::picker::Choice::Agent(run())),
                    crate::picker::Row::new("two", crate::picker::Choice::Agent(run())),
                ],
            );
            let panel = picker.panel(area).expect("a picker");
            let hl = panel.highlight.expect("a row is current");
            painter.set_panel(Some(panel.clone()));
            painter.paint(&mut backend, &bench, &[], "", None, &[]).unwrap();
            let row = panel.rect.y + hl.y;
            let at = |x: u16, y: u16| painter.screen().get(x, y).expect("on screen");
            for x in panel.rect.x + hl.x..panel.rect.x + hl.x + hl.w {
                let cell = at(x, row);
                assert_eq!(cell.bg, band, "{appearance:?} the band at column {x}");
                assert!(!cell.attrs.contains(artm_grid::Attrs::REVERSE), "{cell:?}");
            }
            let edge = at(panel.rect.x, row);
            assert_eq!(edge.text.as_char(), Some(PANEL_EDGE), "{edge:?}");
            assert_eq!(edge.fg, brand.accent, "{edge:?}");
            let side = at(panel.rect.x, row + 1);
            assert_eq!(side.text.as_char(), Some('\u{2502}'), "the side elsewhere: {side:?}");
            assert_eq!(at(panel.rect.x + 1, row + 1).bg, artm_grid::Color::DEFAULT);
        }
    }

    /// The wordmark is the brand and stays in the accent whichever pane has
    /// focus; only the frame and the count after it fade.
    #[test]
    fn the_wordmark_keeps_the_accent_when_the_sidebar_is_not_focused() {
        for appearance in [Some(Appearance::Dark), None] {
            let brand = artm_term::Brand::new(appearance.unwrap_or(Appearance::Unknown), true);
            for focus in [PaneRole::View, PaneRole::Tree] {
                let mut bench = Workbench::new();
                bench.focus_role(focus);
                let mut painter = Painter::new(SCREEN, caps());
                if let Some(a) = appearance {
                    painter.set_appearance(a);
                }
                painter.set_sidebar_title(Some("2 projects".into()));
                let mut backend = NullBackend::with_caps(SCREEN, caps());
                painter.paint(&mut backend, &bench, &[], "", None, &[]).unwrap();
                let frames = bench.frames(SCREEN).unwrap();
                let (_, tree) = frames.iter().find(|(r, _)| *r == PaneRole::Tree).unwrap();
                let cell = |dx: u16| painter.screen().get(tree.x + dx, tree.y).expect("on screen");
                // ` ▌artm · 2 projects `: the mark is columns 2..=6.
                for dx in 2..=6 {
                    assert_eq!(cell(dx).fg, brand.accent, "{focus:?} {appearance:?} col {dx}");
                    assert!(!cell(dx).attrs.contains(artm_grid::Attrs::DIM), "{:?}", cell(dx));
                }
                let count = cell(10);
                assert_eq!(count.text.as_char(), Some('2'));
                let frame = if focus == PaneRole::Tree { brand.accent } else { brand.chrome };
                assert_eq!(count.fg, frame, "the count is the frame's: {focus:?} {appearance:?}");
            }
        }
    }

    /// At 80 columns the sidebar's frame has no room for the count, and the
    /// title drops it whole rather than cutting `projects` mid-word.
    #[test]
    fn a_sidebar_title_too_long_for_its_frame_drops_the_count_whole() {
        let narrow = Size::new(80, 24);
        for (size, want) in
            [(narrow, " \u{258c}artm \u{2500}"), (SCREEN, " \u{258c}artm \u{b7} 2 projects ")]
        {
            let mut bench = Workbench::new();
            bench.focus_role(PaneRole::View);
            let mut painter = Painter::new(size, caps());
            painter.set_sidebar_title(Some("2 projects".into()));
            let mut backend = NullBackend::with_caps(size, caps());
            painter.paint(&mut backend, &bench, &[], "", None, &[]).unwrap();
            let frames = bench.frames(size).unwrap();
            let (_, tree) = frames.iter().find(|(r, _)| *r == PaneRole::Tree).unwrap();
            let top = painter.row_text(tree.y);
            assert!(top.contains(want), "at {} columns: {top:?}", size.cols);
            assert!(!top.contains("projec ") && !top.contains("projec\u{2500}"), "{top:?}");
        }
    }
}
