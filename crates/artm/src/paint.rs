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

/// A run of text drawn in one style.
///
/// The style is one optional SGR colour index and nothing else, which is the
/// whole of what a locally composed pane has ever wanted: `crate::status`'s
/// table is indices, so the terminal's theme supplies the hues. `None` is the
/// terminal's own foreground rather than a neutral grey — see
/// [`crate::status::RowStatus::colour`] for why that is a palette decision and
/// not an omission.
///
/// The text is **not** sanitized here. It is sanitized where it becomes cells,
/// so that there is one boundary rather than one per constructor, and so that
/// a span cannot be built by a path that forgot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Span {
    pub text: String,
    pub fg: Option<u8>,
}

impl Span {
    /// A span in the terminal's own foreground.
    pub fn plain(text: impl Into<String>) -> Self {
        Self { text: text.into(), fg: None }
    }

    /// A span in one SGR colour index.
    pub fn fg(text: impl Into<String>, fg: u8) -> Self {
        Self { text: text.into(), fg: Some(fg) }
    }

    /// A span in a colour that may be the terminal's own.
    pub fn maybe(text: impl Into<String>, fg: Option<u8>) -> Self {
        Self { text: text.into(), fg }
    }
}

/// One line of a locally composed pane.
///
/// The type that replaced a `String` on the way to the screen, and the reason
/// the sidebar has colour: see this module's docs.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StyledLine {
    spans: Vec<Span>,
}

impl StyledLine {
    #[must_use]
    pub const fn new(spans: Vec<Span>) -> Self {
        Self { spans }
    }

    /// A whole line in the terminal's own foreground.
    ///
    /// For the lines artm composes that have no state to reinforce — a
    /// placeholder, a "no projects" — so that a caller with nothing to say
    /// about style does not have to say anything.
    pub fn plain(text: impl Into<String>) -> Self {
        Self { spans: vec![Span::plain(text)] }
    }

    #[must_use]
    pub fn spans(&self) -> &[Span] {
        &self.spans
    }

    /// The line as text, before sanitising and before the pane's width.
    ///
    /// The inverse of what the styling bought: a caller that only wants to know
    /// what the line says can ask without reassembling it.
    #[must_use]
    pub fn text(&self) -> String {
        self.spans.iter().map(|s| s.text.as_str()).collect()
    }
}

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
}

/// The style the status overlay uses.
fn plain() -> Cell {
    Cell::BLANK
}

/// Strip anything that could steer the local emulator.
///
/// A roster line is assembled from a label the model or the user chose, so this
/// is not paranoia about artm's own strings: it is the boundary where untrusted
/// text stops being data and starts being bytes an emulator will obey.
fn sanitize(line: &str) -> String {
    line.chars().filter(|c| !c.is_control()).collect()
}

impl Painter {
    #[must_use]
    pub fn new(size: Size, caps: TermCaps) -> Self {
        Self { compositor: Compositor::new(size, caps), size, panel: None }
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
        if !status.is_empty() {
            chrome.overlays.push((status_row, sanitize(status), plain()));
        }
        // The frames go in as chrome rather than being patched over the panes
        // afterwards, which is what lets the compositor see all of them at once
        // and join the column two adjacent panes share. Patching them one at a
        // time would be two half-drawn dividers in the same column, and
        // whichever went second would win.
        //
        // The weight is this module's decision and the glyphs are the
        // compositor's: focus is the heavy set because focus is where typing
        // goes, and artm-term is not told what `focused` means.
        for (role, rect) in bench.frames(self.size)? {
            let weight = if bench.focus() == role { Weight::Heavy } else { Weight::Light };
            chrome.borders.push(Frame::new(rect, weight).titled(role.title()));
        }
        self.compositor.compose(&grids, &chrome);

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
            Self::draw_panel(&mut self.compositor, panel);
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

    /// Write the which-key panel's cells into the frame just composed.
    ///
    /// Opaque: every cell of the rect is written, including the blanks, so
    /// whatever the pane underneath was showing is covered rather than showing
    /// through the gaps between words. The frame is dimmed rather than
    /// coloured, and the frame is found by looking at the characters instead of
    /// by being told where the edges are — [`crate::help`] drew the box, and a
    /// second opinion here about which rows are border is a second thing to
    /// keep in step with it.
    fn draw_panel(compositor: &mut Compositor, panel: &Panel) {
        let rect = panel.rect;
        if rect.is_empty() {
            return;
        }
        let mut cells = vec![Cell::BLANK; usize::from(rect.w) * usize::from(rect.h)];
        for (row, line) in panel.lines.iter().take(usize::from(rect.h)).enumerate() {
            for (col, c) in sanitize(line).chars().take(usize::from(rect.w)).enumerate() {
                let mut cell = Cell::BLANK;
                cell.text = artm_grid::CellText::from_char(c);
                if crate::help::is_frame(c) {
                    cell.fg = artm_grid::Color::indexed(8);
                }
                cells[row * usize::from(rect.w) + col] = cell;
            }
        }
        compositor.patch(rect, &cells);
        // After the patch, because `patch` writes whole cells and would undo a
        // restyle applied before it. A picker's current row is the one thing in
        // a panel that is not spelled with characters: a marker column would
        // cost a column of every row to say what reverse video says about the
        // whole row at once.
        if let Some(local) = panel.highlight
            && let Some(area) = clip_into(rect, local)
        {
            compositor.restyle(area, artm_term::Restyle::reverse());
        }
    }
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
/// One cell per `char`, which is also what `crate::tree`'s width policy counts
/// in: a double-width glyph therefore occupies one column here rather than the
/// two a terminal would give it. That is the arithmetic the sidebar has always
/// used — `Line::fit` has counted `chars` since it was written — and making
/// this function disagree with it would put the clip in a different place from
/// the layout. A pane is never overrun either way: the row is cut at `rect.w`.
fn cells_of(rect: Rect, lines: &[StyledLine]) -> Vec<Cell> {
    let (w, h) = (usize::from(rect.w), usize::from(rect.h));
    let mut cells = vec![Cell::BLANK; w * h];
    for (row, line) in lines.iter().take(h).enumerate() {
        let mut col = 0usize;
        for span in line.spans() {
            if col >= w {
                break;
            }
            for c in sanitize(&span.text).chars() {
                if col >= w {
                    break;
                }
                let mut cell = Cell::BLANK;
                cell.text = artm_grid::CellText::from_char(c);
                if let Some(i) = span.fg {
                    cell.fg = artm_grid::Color::indexed(i);
                }
                cells[row * w + col] = cell;
                col += 1;
            }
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
                    UNATTACHED.to_owned()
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
fn unbound(tree: &AgentTree, view: &crate::tree::View<'_>) -> String {
    match tree.cursor() {
        None => NOTHING_SELECTED.to_owned(),
        Some(crate::tree::Node::Project(session)) => {
            if view.attached == Some(session) {
                "a project — pick an agent or a terminal under it".to_owned()
            } else {
                "another project — <CR> attaches to it".to_owned()
            }
        }
        Some(crate::tree::Node::Elsewhere) => NOTHING_SELECTED.to_owned(),
        Some(_) => match tree.selected_project(view) {
            Some(session) if view.attached != Some(session) => {
                "this agent is in another project — <CR> attaches to it".to_owned()
            }
            _ => UNATTACHED.to_owned(),
        },
    }
}

/// What the view says with no cursor anywhere.
const NOTHING_SELECTED: &str =
    "select an agent on the left — <leader> n jumps to one that is waiting";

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
    unbound: impl FnOnce() -> String,
) -> PaneContent<'a> {
    match pane.and_then(|p| mirror.get(p)) {
        None => PaneContent::Waiting(unbound()),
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
        };
        let panes = compose_panes(&bench, &empty, &AgentTree::new(), &view, SCREEN);
        painter.paint(&mut backend, &bench, &panes, "", None, &[]).unwrap();

        // The pane names itself on its frame's top edge, which is the row above
        // its content — so every row of the content is content.
        let frame = bench.frames(SCREEN).unwrap();
        let frame = frame.iter().find(|(r, _)| *r == PaneRole::Tree).unwrap().1;
        assert!(
            painter.row_text(frame.y).starts_with("\u{250c} agents "),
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

    #[test]
    fn painting_a_terminal_too_small_for_the_layout_is_refused_not_drawn() {
        let bench = Workbench::new();
        let mut painter = Painter::new(Size::new(30, 10), caps());
        let mut backend = NullBackend::with_caps(Size::new(30, 10), caps());
        let err = painter.paint(&mut backend, &bench, &[], "", None, &[]).unwrap_err();
        assert!(matches!(err, artm_core::Error::Unsupported(_)), "{err:?}");
        assert_eq!(backend.frames, 0, "nothing may be drawn on a screen that cannot hold it");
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
                assert!(why.contains("<leader> n"), "it must name the key: {why}");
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
        assert!(
            cell.attrs.contains(artm_grid::Attrs::REVERSE),
            "the current row is marked: {cell:?}"
        );
        let below = painter.screen().get(panel.rect.x + hl.x, row + 1).expect("the row under it");
        assert!(!below.attrs.contains(artm_grid::Attrs::REVERSE), "and only that row: {below:?}");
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
}
