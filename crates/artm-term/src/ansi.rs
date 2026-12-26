//! Turning render ops into bytes.
//!
//! Two things make this more than a `write!` loop:
//!
//! - **SGR elision.** The backend tracks the pen it last emitted and only writes
//!   an SGR sequence when something actually changed. A row of identically styled
//!   text costs one SGR, not one per cell.
//! - **One write per frame.** Everything is assembled in a buffer and flushed
//!   once, so a slow terminal or a slow link never shows a half-drawn screen.

use std::io::Write;

use artm_core::{Pos, Result, Size};
use artm_grid::{Attrs, Cell, CellText, Color, CursorShape, ModeFlags, Underline};

use crate::render::{RenderBackend, RenderOp, TermCaps};

/// The SGR state last written to the terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Pen {
    fg: Color,
    bg: Color,
    attrs: Attrs,
}

impl Default for Pen {
    fn default() -> Self {
        Self { fg: Color::DEFAULT, bg: Color::DEFAULT, attrs: Attrs::empty() }
    }
}

/// Writes ANSI to any `Write`.
#[derive(Debug)]
pub struct AnsiBackend<W: Write> {
    out: W,
    buf: Vec<u8>,
    caps: TermCaps,
    size: Size,
    pen: Pen,
    cursor: Pos,
    in_frame: bool,
    /// The input-reporting modes this terminal has been *told*, so
    /// [`Self::set_input_modes`] can write only the difference.
    input_modes: ModeFlags,
    /// The size of the last frame assembled, which is the number
    /// [`crate::render_prof`] calls `render.bytes_emitted`.
    last_frame_bytes: usize,
}

impl<W: Write> AnsiBackend<W> {
    #[must_use]
    pub fn new(out: W, size: Size, caps: TermCaps) -> Self {
        Self {
            out,
            buf: Vec::with_capacity(16 * 1024),
            caps,
            size,
            pen: Pen::default(),
            cursor: Pos::new(0, 0),
            in_frame: false,
            input_modes: ModeFlags::empty(),
            last_frame_bytes: 0,
        }
    }

    /// How many bytes the last frame cost this terminal.
    ///
    /// The figure handed to [`crate::render_prof`], readable whether or not the
    /// profiler is on — so a test can check that the number reported is the
    /// number written, which is the one thing a log cannot tell you.
    #[must_use]
    pub const fn last_frame_bytes(&self) -> usize {
        self.last_frame_bytes
    }

    /// Sequences to put the terminal into the state a client needs.
    ///
    /// **Mouse tracking is deliberately not among them.** It used to be: a
    /// client enabled drag tracking here on every attach and then threw every
    /// drag away, which took the mouse off the user — a terminal whose drags go
    /// to an application stops making its own selection, so select-and-copy
    /// quietly stopped working in exchange for nothing. Tracking is turned on
    /// by [`Self::set_input_modes`] while something actually wants it, and is
    /// off the rest of the time, which is most of the time at a shell prompt.
    ///
    /// It also **asks the terminal whether it is light or dark**, because artm
    /// has a rule about light terminals whose premise it had never once
    /// checked. Both questions go out together — `CSI ? 996 n` and
    /// `OSC 11 ; ?` — rather than the second being held back until the first
    /// times out: one round trip instead of two, and no timer, at the cost of
    /// one short sequence to a terminal that was going to answer the first
    /// properly. [`crate::appearance::AppearanceProbe`] holds which answer
    /// wins. The subscription alongside them, `CSI ? 2031 h`, is the only
    /// reason a terminal going light at dusk is ever noticed; `TtyGuard`'s
    /// leave sequences give it back.
    #[must_use]
    pub fn enter_sequences(&self) -> Vec<u8> {
        let mut v = Vec::new();
        v.extend_from_slice(b"\x1b[?1049h"); // alternate screen
        v.extend_from_slice(b"\x1b[?2004h"); // bracketed paste
        v.extend_from_slice(b"\x1b[?1004h"); // focus reporting
        v.extend_from_slice(crate::appearance::SUBSCRIBE);
        v.extend_from_slice(crate::appearance::QUERY);
        v.extend_from_slice(crate::appearance::BACKGROUND_QUERY);
        v.extend_from_slice(b"\x1b[2J\x1b[H");
        v
    }

    /// The bytes that move this terminal from `have` to `want`.
    ///
    /// Only the four modes a client has any business re-emitting: the three
    /// mouse trackings and the SGR encoding they are reported in. Bracketed
    /// paste and focus events are artm's own — the decoder consumes both and
    /// re-wraps a paste for the pane — so a child turning them off must not
    /// turn them off on the real terminal.
    ///
    /// SGR goes on before tracking and off after it, because a report arriving
    /// in the old encoding while the new one is expected is a report that
    /// decodes to the wrong cell.
    #[must_use]
    pub fn mode_sequences(want: ModeFlags, have: ModeFlags) -> Vec<u8> {
        const TRACKING: [(ModeFlags, &str); 3] = [
            (ModeFlags::MOUSE_CLICK, "1000"),
            (ModeFlags::MOUSE_DRAG, "1002"),
            (ModeFlags::MOUSE_MOTION, "1003"),
        ];
        let mut v = Vec::new();
        if want.contains(ModeFlags::MOUSE_SGR) && !have.contains(ModeFlags::MOUSE_SGR) {
            v.extend_from_slice(b"\x1b[?1006h");
        }
        for (flag, code) in TRACKING {
            match (want.contains(flag), have.contains(flag)) {
                (true, false) => {
                    let _ = write!(v, "\x1b[?{code}h");
                }
                (false, true) => {
                    let _ = write!(v, "\x1b[?{code}l");
                }
                _ => {}
            }
        }
        if !want.contains(ModeFlags::MOUSE_SGR) && have.contains(ModeFlags::MOUSE_SGR) {
            v.extend_from_slice(b"\x1b[?1006l");
        }
        v
    }

    /// Write the enter sequences and flush.
    pub fn enter(&mut self) -> Result<()> {
        let seq = self.enter_sequences();
        self.out.write_all(&seq).map_err(artm_core::Error::Io)?;
        self.out.flush().map_err(artm_core::Error::Io)
    }

    /// Force the next frame to re-emit SGR and cursor position.
    ///
    /// Needed after anything that may have scribbled on the terminal behind
    /// artm's back — a resize, a reattach, a foreign program.
    pub fn invalidate(&mut self) {
        self.pen = Pen::default();
        self.cursor = Pos::new(u16::MAX, u16::MAX);
    }

    fn move_to(&mut self, pos: Pos) {
        if pos == self.cursor {
            return;
        }
        // One-column and one-row moves are cheaper as relative motions, which
        // matters on a slow link.
        if pos.row == self.cursor.row && pos.col == self.cursor.col.saturating_add(1) {
            self.buf.extend_from_slice(b"\x1b[C");
        } else if pos.row == self.cursor.row && pos.col == 0 {
            self.buf.push(b'\r');
        } else {
            let _ = write!(self.buf, "\x1b[{};{}H", pos.row + 1, pos.col + 1);
        }
        self.cursor = pos;
    }

    /// Emit SGR only for what changed.
    fn set_pen(&mut self, cell: Cell) {
        let want = Pen { fg: cell.fg, bg: cell.bg, attrs: cell.attrs };
        if want == self.pen {
            return;
        }

        // Turning an attribute *off* has no single code in general, so when any
        // attribute was removed the cheapest correct thing is a full reset
        // followed by what should be on.
        let removed = self.pen.attrs.difference(want.attrs);
        if !removed.is_empty() {
            self.buf.extend_from_slice(b"\x1b[0m");
            self.pen = Pen::default();
        }

        let added = want.attrs.difference(self.pen.attrs);
        for (flag, code) in [
            (Attrs::BOLD, "1"),
            (Attrs::DIM, "2"),
            (Attrs::ITALIC, "3"),
            (Attrs::BLINK, "5"),
            (Attrs::REVERSE, "7"),
            (Attrs::HIDDEN, "8"),
            (Attrs::STRIKE, "9"),
        ] {
            if added.contains(flag) {
                let _ = write!(self.buf, "\x1b[{code}m");
            }
        }
        if want.attrs.underline() != self.pen.attrs.underline() {
            match want.attrs.underline() {
                Underline::None => self.buf.extend_from_slice(b"\x1b[24m"),
                Underline::Single => self.buf.extend_from_slice(b"\x1b[4m"),
                Underline::Double => self.buf.extend_from_slice(b"\x1b[21m"),
                Underline::Curly => self.buf.extend_from_slice(b"\x1b[4:3m"),
                Underline::Dotted => self.buf.extend_from_slice(b"\x1b[4:4m"),
                Underline::Dashed => self.buf.extend_from_slice(b"\x1b[4:5m"),
            }
        }

        if want.fg != self.pen.fg {
            self.write_color(want.fg, true);
        }
        if want.bg != self.pen.bg {
            self.write_color(want.bg, false);
        }
        self.pen = want;
    }

    fn write_color(&mut self, color: Color, fg: bool) {
        let base = if fg { 3 } else { 4 };
        if color.is_default() {
            let _ = write!(self.buf, "\x1b[{}9m", base);
        } else if let Some(i) = color.as_indexed() {
            // The first sixteen have short forms, which are both smaller and
            // understood by terminals that lack 256-colour support.
            if i < 8 {
                let _ = write!(self.buf, "\x1b[{}{}m", base, i);
            } else if i < 16 {
                let bright = if fg { 90 } else { 100 };
                let _ = write!(self.buf, "\x1b[{}m", bright + u16::from(i - 8));
            } else {
                let _ = write!(self.buf, "\x1b[{}8;5;{}m", base, i);
            }
        } else if let Some((r, g, b)) = color.as_rgb() {
            if self.caps.truecolor {
                let _ = write!(self.buf, "\x1b[{}8;2;{};{};{}m", base, r, g, b);
            } else {
                // Degrade to the 6x6x6 cube rather than dropping the colour.
                let q = |v: u8| u16::from(v) * 5 / 255;
                let idx = 16 + 36 * q(r) + 6 * q(g) + q(b);
                let _ = write!(self.buf, "\x1b[{}8;5;{}m", base, idx);
            }
        }
    }

    fn write_cell(&mut self, cell: Cell) {
        // A spacer carries no glyph of its own; the wide cell before it already
        // advanced the terminal's cursor past this column.
        if cell.text.is_spacer() {
            return;
        }
        self.set_pen(cell);
        match cell.text.as_char() {
            Some(c) => {
                let mut tmp = [0u8; 4];
                self.buf.extend_from_slice(c.encode_utf8(&mut tmp).as_bytes());
            }
            // An interned cluster needs the grid's arena to resolve; without it
            // a space keeps the columns aligned, which matters more than the glyph.
            None if cell.text.is_interned() => self.buf.push(b' '),
            None => self.buf.push(b' '),
        }
        let advance = if cell.attrs.contains(Attrs::WIDE) { 2 } else { 1 };
        self.cursor.col = self.cursor.col.saturating_add(advance);
    }
}

impl<W: Write + std::fmt::Debug> RenderBackend for AnsiBackend<W> {
    fn caps(&self) -> TermCaps {
        self.caps
    }

    fn size(&self) -> Size {
        self.size
    }

    fn resize(&mut self, size: Size) {
        self.size = size;
        self.invalidate();
    }

    fn set_input_modes(&mut self, modes: ModeFlags) -> Result<()> {
        let seq = Self::mode_sequences(modes, self.input_modes);
        self.input_modes = modes;
        if seq.is_empty() {
            return Ok(());
        }
        // Straight out, not into the frame buffer: this is input plumbing
        // rather than part of the picture, and a frame may not be presented
        // for a while on an idle pane.
        self.out.write_all(&seq).map_err(artm_core::Error::Io)?;
        self.out.flush().map_err(artm_core::Error::Io)
    }

    fn set_clipboard(&mut self, text: &str) -> Result<crate::clipboard::Copied> {
        let verdict = crate::clipboard::verdict(text);
        // `osc52` refuses the same payloads `verdict` calls `TooLarge`, so the
        // two cannot disagree about what was written.
        if let Some(seq) = crate::clipboard::osc52(text) {
            // Straight out rather than into the frame buffer: this is not part
            // of the picture, and a pane with nothing happening in it may not
            // present a frame for seconds.
            self.out.write_all(&seq).map_err(artm_core::Error::Io)?;
            self.out.flush().map_err(artm_core::Error::Io)?;
        }
        Ok(verdict)
    }

    fn notify(
        &mut self,
        protocol: crate::notify::Protocol,
        title: &str,
        body: &str,
        bell: bool,
    ) -> Result<crate::notify::Notified> {
        let seq = crate::notify::sequence(protocol, title, body);
        if seq.is_none() && !bell {
            return Ok(match protocol {
                crate::notify::Protocol::None => crate::notify::Notified::Disabled,
                _ => crate::notify::Notified::Nothing,
            });
        }
        // Straight out rather than into the frame buffer, and the bell first:
        // this is not part of the picture, and a pane with nothing happening in
        // it may not present a frame for seconds.
        if bell {
            self.out.write_all(crate::notify::BEL).map_err(artm_core::Error::Io)?;
        }
        if let Some(seq) = &seq {
            self.out.write_all(seq).map_err(artm_core::Error::Io)?;
        }
        self.out.flush().map_err(artm_core::Error::Io)?;
        Ok(match (seq, protocol) {
            (Some(_), p) => crate::notify::Notified::Sent(p),
            (None, crate::notify::Protocol::None) => crate::notify::Notified::Disabled,
            (None, _) => crate::notify::Notified::Nothing,
        })
    }

    fn begin_frame(&mut self) -> Result<()> {
        self.buf.clear();
        self.in_frame = true;
        // Hide the cursor for the duration, so it does not visibly skate around
        // the screen as cells are written.
        self.buf.extend_from_slice(b"\x1b[?25l");
        if self.caps.sync_output {
            self.buf.extend_from_slice(b"\x1b[?2026h");
        }
        Ok(())
    }

    fn present(&mut self, ops: &[RenderOp]) -> Result<()> {
        for op in ops {
            match op {
                RenderOp::MoveTo(pos) => self.move_to(*pos),
                RenderOp::Cells(runs) => {
                    // The cells in order, each with the one after it, so a
                    // half of a wide glyph that arrives without its partner is
                    // caught here too. The compositor keeps its rows whole,
                    // but a backend that trusts that and is wrong shifts the
                    // rest of the row by a column.
                    let mut cells =
                        runs.iter().flat_map(|r| std::iter::repeat_n(r.cell, usize::from(r.len)));
                    let mut next = cells.next();
                    let mut prev_wide = false;
                    while let Some(cell) = next {
                        next = cells.next();
                        let wide = cell.attrs.contains(Attrs::WIDE);
                        let lone_spacer = cell.text.is_spacer() && !prev_wide;
                        let lone_wide = wide && next.is_some_and(|n| !n.text.is_spacer());
                        if lone_spacer || lone_wide {
                            let mut attrs = cell.attrs;
                            attrs.remove(Attrs::WIDE);
                            self.write_cell(Cell { text: CellText::BLANK, attrs, ..cell });
                            prev_wide = false;
                        } else {
                            self.write_cell(cell);
                            prev_wide = wide;
                        }
                    }
                }
                RenderOp::ClearToEol => {
                    // Erase paints with the current background, so reset first or
                    // a coloured pen would smear across the rest of the line.
                    self.set_pen(Cell::BLANK);
                    self.buf.extend_from_slice(b"\x1b[K");
                }
                RenderOp::ClearScreen => {
                    self.set_pen(Cell::BLANK);
                    self.buf.extend_from_slice(b"\x1b[2J\x1b[H");
                    self.cursor = Pos::new(0, 0);
                }
                RenderOp::ScrollRegion { top, bot, n } => {
                    if self.caps.scroll_region && *n != 0 {
                        let _ = write!(self.buf, "\x1b[{};{}r", top + 1, *bot);
                        if *n > 0 {
                            let _ = write!(self.buf, "\x1b[{}S", n);
                        } else {
                            let _ = write!(self.buf, "\x1b[{}T", -*n);
                        }
                        // Reset the region immediately: leaving it set would
                        // confine every later write.
                        let _ = write!(self.buf, "\x1b[r");
                        self.cursor = Pos::new(u16::MAX, u16::MAX);
                    }
                }
                RenderOp::Cursor { pos, shape, visible } => {
                    self.move_to(*pos);
                    let code = match shape {
                        CursorShape::Block => 2,
                        CursorShape::Underline => 4,
                        CursorShape::Bar => 6,
                    };
                    let _ = write!(self.buf, "\x1b[{code} q");
                    if *visible {
                        self.buf.extend_from_slice(b"\x1b[?25h");
                    }
                }
                RenderOp::SyncBegin => {
                    if self.caps.sync_output {
                        self.buf.extend_from_slice(b"\x1b[?2026h");
                    }
                }
                RenderOp::SyncEnd => {
                    if self.caps.sync_output {
                        self.buf.extend_from_slice(b"\x1b[?2026l");
                    }
                }
            }
        }
        Ok(())
    }

    fn end_frame(&mut self) -> Result<()> {
        if self.caps.sync_output {
            self.buf.extend_from_slice(b"\x1b[?2026l");
        }
        self.in_frame = false;
        // The fourth of the profiler's four numbers, and the only one the
        // terminal actually sees: the other three predict it. Recorded before
        // the write rather than after, because a frame that failed to go out
        // still says what the diff decided to spend.
        self.last_frame_bytes = self.buf.len();
        crate::render_prof::count(crate::render_prof::BYTES_EMITTED, self.buf.len() as u64);
        // One write for the whole frame.
        self.out.write_all(&self.buf).map_err(artm_core::Error::Io)?;
        self.out.flush().map_err(artm_core::Error::Io)?;
        self.buf.clear();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    // The backend itself never needs to build a `CellText`; it only reads the
    // ones the grid handed it. The tests do construct cells, so the import lives
    // here rather than at module scope, where it would be an unused import in
    // every non-test build.
    use artm_grid::{CellText, Run};

    // ------------------------------------------------ input reporting modes

    /// The property that lets the client call this every frame: an unchanged
    /// mode set is no bytes at all.
    #[test]
    fn asking_for_the_modes_the_terminal_already_has_writes_nothing() {
        let m = ModeFlags::MOUSE_DRAG | ModeFlags::MOUSE_SGR;
        assert!(AnsiBackend::<Vec<u8>>::mode_sequences(m, m).is_empty());
        assert!(
            AnsiBackend::<Vec<u8>>::mode_sequences(ModeFlags::empty(), ModeFlags::empty())
                .is_empty()
        );
    }

    /// SGR goes on before tracking and off after it: a report arriving in the
    /// old encoding while the new one is expected decodes to the wrong cell.
    #[test]
    fn the_sgr_encoding_is_turned_on_first_and_off_last() {
        let on = AnsiBackend::<Vec<u8>>::mode_sequences(
            ModeFlags::MOUSE_DRAG | ModeFlags::MOUSE_SGR,
            ModeFlags::empty(),
        );
        assert_eq!(
            String::from_utf8_lossy(&on),
            "\x1b[?1006h\x1b[?1002h",
            "encoding, then tracking"
        );

        let off = AnsiBackend::<Vec<u8>>::mode_sequences(
            ModeFlags::empty(),
            ModeFlags::MOUSE_DRAG | ModeFlags::MOUSE_SGR,
        );
        assert_eq!(
            String::from_utf8_lossy(&off),
            "\x1b[?1002l\x1b[?1006l",
            "tracking, then encoding"
        );
    }

    /// Each tracking mode is its own DECSET, and only the difference is sent.
    #[test]
    fn only_the_tracking_modes_that_changed_are_written() {
        let seq = AnsiBackend::<Vec<u8>>::mode_sequences(
            ModeFlags::MOUSE_CLICK | ModeFlags::MOUSE_MOTION,
            ModeFlags::MOUSE_CLICK | ModeFlags::MOUSE_DRAG,
        );
        let text = String::from_utf8_lossy(&seq).into_owned();
        assert!(text.contains("\x1b[?1003h"), "motion goes on: {text:?}");
        assert!(text.contains("\x1b[?1002l"), "drag goes off: {text:?}");
        assert!(!text.contains("1000"), "click was already on: {text:?}");
    }

    /// artm owns bracketed paste and focus reporting: its own decoder consumes
    /// both and re-wraps a paste for the pane, so a child turning them off must
    /// not turn them off on the real terminal.
    #[test]
    fn a_child_cannot_turn_off_the_modes_the_client_owns() {
        let seq = AnsiBackend::<Vec<u8>>::mode_sequences(
            ModeFlags::empty(),
            ModeFlags::BRACKETED_PASTE | ModeFlags::FOCUS_EVENT | ModeFlags::ALT_SCREEN,
        );
        assert!(seq.is_empty(), "{:?}", String::from_utf8_lossy(&seq));
    }

    /// Mouse tracking is not in the enter sequences, and that is the point of
    /// this whole mechanism: a client that grabs the mouse at attach takes
    /// select-and-copy away from the user for as long as it is attached.
    #[test]
    fn entering_does_not_claim_the_mouse() {
        let b = AnsiBackend::new(
            Vec::new(),
            Size::new(80, 24),
            TermCaps { mouse: true, ..TermCaps::minimal() },
        );
        let enter = String::from_utf8_lossy(&b.enter_sequences()).into_owned();
        for code in ["1000", "1002", "1003", "1006"] {
            assert!(!enter.contains(code), "the mouse is not claimed at attach: {enter:?}");
        }
        assert!(enter.contains("\x1b[?1049h"), "the alternate screen still is");
    }

    /// artm states in three SPECs that a user in a light terminal cannot see a
    /// colour, and until this landed it had never asked which kind of terminal
    /// it was in. Both questions go out at attach, and the subscription with
    /// them, or the rule has no premise.
    #[test]
    fn entering_asks_the_terminal_whether_it_is_light_or_dark() {
        let b = AnsiBackend::new(Vec::new(), Size::new(80, 24), TermCaps::minimal());
        let enter = b.enter_sequences();
        for expected in [
            crate::appearance::SUBSCRIBE,
            crate::appearance::QUERY,
            crate::appearance::BACKGROUND_QUERY,
        ] {
            assert!(
                enter.windows(expected.len()).any(|w| w == expected),
                "{:?} missing from {:?}",
                String::from_utf8_lossy(expected),
                String::from_utf8_lossy(&enter)
            );
        }
    }

    /// The fourth of the profiler's four numbers, and the only one the terminal
    /// actually sees. A figure read back out of a log cannot be checked against
    /// anything, so the backend reports it whether or not the profiler is on
    /// and this asserts it is the number of bytes that were written.
    #[test]
    fn the_frame_byte_count_is_the_bytes_the_frame_wrote() {
        let mut b = AnsiBackend::new(Vec::new(), Size::new(80, 24), truecolor());
        assert_eq!(b.last_frame_bytes(), 0, "before any frame, nothing");

        b.begin_frame().unwrap();
        b.present(&[
            RenderOp::MoveTo(Pos::new(4, 2)),
            RenderOp::Cells(vec![Run::new(5, cell('x'))]),
        ])
        .unwrap();
        b.end_frame().unwrap();
        assert_eq!(
            b.last_frame_bytes(),
            b.out.len(),
            "the reported frame size must be the frame: {:?}",
            String::from_utf8_lossy(&b.out)
        );
        assert!(b.last_frame_bytes() > 5, "five glyphs plus a move and a hide");

        // A second frame reports its own size, not the running total: this is
        // a per-frame figure and the profiler accumulates it itself.
        let first = b.last_frame_bytes();
        let before = b.out.len();
        b.begin_frame().unwrap();
        b.end_frame().unwrap();
        assert_eq!(b.last_frame_bytes(), b.out.len() - before);
        assert!(b.last_frame_bytes() < first);
    }

    fn cell(c: char) -> Cell {
        Cell { text: CellText::from_char(c), ..Cell::BLANK }
    }

    fn styled(c: char, fg: Color, attrs: Attrs) -> Cell {
        Cell { text: CellText::from_char(c), fg, attrs, ..Cell::BLANK }
    }

    fn render(caps: TermCaps, ops: &[RenderOp]) -> String {
        let mut b = AnsiBackend::new(Vec::new(), Size::new(80, 24), caps);
        b.begin_frame().unwrap();
        b.present(ops).unwrap();
        b.end_frame().unwrap();
        // The output buffer is the sink itself.
        let bytes = std::mem::take(&mut b.out);
        String::from_utf8(bytes).expect("ANSI output must be valid UTF-8")
    }

    fn truecolor() -> TermCaps {
        TermCaps { truecolor: true, scroll_region: true, ..TermCaps::minimal() }
    }

    #[test]
    fn half_of_a_wide_glyph_is_drawn_as_one_blank_column() {
        // A lone spacer used to draw nothing, so the next cell landed one
        // column left; a lone wide cell drew two, pushing it one right.
        let wide = Cell { attrs: Attrs::WIDE, ..cell('\u{4F60}') };
        let spacer = Cell { text: CellText::SPACER, ..Cell::BLANK };
        let out = render(
            truecolor(),
            &[
                RenderOp::MoveTo(Pos::new(0, 0)),
                RenderOp::Cells(vec![Run::new(1, spacer), Run::new(1, cell('a'))]),
                RenderOp::MoveTo(Pos::new(0, 1)),
                RenderOp::Cells(vec![Run::new(1, wide), Run::new(1, cell('b'))]),
                RenderOp::MoveTo(Pos::new(0, 2)),
                RenderOp::Cells(vec![
                    Run::new(1, wide),
                    Run::new(1, spacer),
                    Run::new(1, cell('c')),
                ]),
            ],
        );
        assert!(out.contains(" a"), "a lone spacer is a blank column: {out:?}");
        assert!(out.contains(" b") && !out.contains("\u{4F60}b"), "a lone wide cell too: {out:?}");
        let row3 = out.rsplit("\x1b[3;1H").next().unwrap_or_default();
        assert!(
            row3.contains("\u{4F60}") && !row3.contains(' '),
            "a whole glyph is untouched: {out:?}"
        );
    }

    #[test]
    fn text_and_positioning_are_emitted() {
        let out = render(
            truecolor(),
            &[RenderOp::MoveTo(Pos::new(4, 2)), RenderOp::Cells(vec![Run::new(1, cell('X'))])],
        );
        assert!(out.contains("\x1b[3;5H"), "CUP is 1-based: {out:?}");
        assert!(out.contains('X'));
    }

    /// The optimisation that keeps a styled row cheap.
    #[test]
    fn identical_styling_emits_one_sgr_sequence() {
        let red = styled('x', Color::indexed(1), Attrs::BOLD);
        let runs: Vec<Run> = (0..20).map(|_| Run::new(1, red)).collect();
        let out = render(truecolor(), &[RenderOp::Cells(runs)]);
        assert_eq!(out.matches("\x1b[1m").count(), 1, "bold emitted once: {out:?}");
        assert_eq!(out.matches("\x1b[31m").count(), 1, "colour emitted once: {out:?}");
        assert_eq!(out.matches('x').count(), 20);
    }

    /// Turning an attribute off has no single code, so a reset is the correct
    /// cheap answer.
    #[test]
    fn removing_an_attribute_emits_a_reset() {
        let out = render(
            truecolor(),
            &[RenderOp::Cells(vec![
                Run::new(1, styled('a', Color::DEFAULT, Attrs::BOLD)),
                Run::new(1, cell('b')),
            ])],
        );
        assert!(out.contains("\x1b[0m"), "clearing bold needs a reset: {out:?}");
    }

    #[test]
    fn colors_use_the_shortest_correct_form() {
        let out = render(
            truecolor(),
            &[RenderOp::Cells(vec![Run::new(1, styled('a', Color::indexed(1), Attrs::empty()))])],
        );
        assert!(out.contains("\x1b[31m"), "the first eight have short forms: {out:?}");

        let bright = render(
            truecolor(),
            &[RenderOp::Cells(vec![Run::new(1, styled('a', Color::indexed(9), Attrs::empty()))])],
        );
        assert!(bright.contains("\x1b[91m"), "9..16 are the bright range: {bright:?}");

        let indexed = render(
            truecolor(),
            &[RenderOp::Cells(vec![Run::new(1, styled('a', Color::indexed(200), Attrs::empty()))])],
        );
        assert!(indexed.contains("\x1b[38;5;200m"), "{indexed:?}");

        let rgb = render(
            truecolor(),
            &[RenderOp::Cells(vec![Run::new(
                1,
                styled('a', Color::rgb(10, 20, 30), Attrs::empty()),
            )])],
        );
        assert!(rgb.contains("\x1b[38;2;10;20;30m"), "{rgb:?}");
    }

    /// Dropping colour entirely on a 256-colour terminal would look broken, so it
    /// degrades to the cube instead.
    #[test]
    fn truecolor_degrades_to_the_256_color_cube() {
        let caps = TermCaps { truecolor: false, ..TermCaps::minimal() };
        let out = render(
            caps,
            &[RenderOp::Cells(vec![Run::new(
                1,
                styled('a', Color::rgb(255, 0, 0), Attrs::empty()),
            )])],
        );
        assert!(!out.contains("38;2;"), "must not claim truecolor: {out:?}");
        assert!(out.contains("38;5;"), "should fall back to the cube: {out:?}");
    }

    #[test]
    fn a_frame_hides_the_cursor_and_shows_it_again() {
        let out = render(
            truecolor(),
            &[RenderOp::Cursor { pos: Pos::new(0, 0), shape: CursorShape::Block, visible: true }],
        );
        assert!(out.starts_with("\x1b[?25l"), "the cursor is hidden while drawing: {out:?}");
        assert!(out.contains("\x1b[?25h"), "and shown again at the end: {out:?}");
        assert!(out.contains("\x1b[2 q"), "the shape is set: {out:?}");
    }

    /// Without synchronized output a fast agent produces visible tearing.
    #[test]
    fn synchronized_output_wraps_the_frame_when_supported() {
        let caps = TermCaps { sync_output: true, ..TermCaps::minimal() };
        let out = render(caps, &[RenderOp::Cells(vec![Run::new(1, cell('x'))])]);
        assert!(out.contains("\x1b[?2026h"), "{out:?}");
        assert!(out.contains("\x1b[?2026l"), "{out:?}");

        let without = render(TermCaps::minimal(), &[RenderOp::Cells(vec![Run::new(1, cell('x'))])]);
        assert!(!without.contains("2026"), "must not emit it unsupported: {without:?}");
    }

    #[test]
    fn a_scroll_region_is_set_and_immediately_reset() {
        let out = render(truecolor(), &[RenderOp::ScrollRegion { top: 0, bot: 10, n: 3 }]);
        assert!(out.contains("\x1b[1;10r"), "{out:?}");
        assert!(out.contains("\x1b[3S"), "{out:?}");
        assert!(
            out.contains("\x1b[r"),
            "leaving the region set would confine every later write: {out:?}"
        );
    }

    #[test]
    fn a_scroll_is_skipped_on_a_terminal_that_lacks_regions() {
        let out = render(TermCaps::minimal(), &[RenderOp::ScrollRegion { top: 0, bot: 10, n: 3 }]);
        assert!(!out.contains('r'), "{out:?}");
    }

    /// Erase paints with the background, so a coloured pen must be reset first.
    #[test]
    fn clearing_resets_the_pen_before_erasing() {
        let out = render(
            truecolor(),
            &[
                RenderOp::Cells(vec![Run::new(1, Cell { bg: Color::indexed(4), ..cell('x') })]),
                RenderOp::ClearToEol,
            ],
        );
        let k = out.find("\x1b[K").expect("should clear");
        let reset = out[..k].rfind("\x1b[0m").or_else(|| out[..k].rfind("\x1b[49m"));
        assert!(reset.is_some(), "the background must be reset before erasing: {out:?}");
    }

    #[test]
    fn wide_cells_advance_two_columns_and_spacers_emit_nothing() {
        let wide =
            Cell { text: CellText::from_char('\u{4F60}'), attrs: Attrs::WIDE, ..Cell::BLANK };
        let spacer = Cell { text: CellText::SPACER, ..Cell::BLANK };
        let out = render(
            truecolor(),
            &[RenderOp::Cells(vec![
                Run::new(1, wide),
                Run::new(1, spacer),
                Run::new(1, cell('X')),
            ])],
        );
        assert!(out.contains('\u{4F60}'));
        assert!(out.contains('X'));
        // The spacer must not insert a stray space, which would shift the row.
        assert_eq!(out.matches('X').count(), 1);
    }

    #[test]
    fn the_whole_frame_is_written_once() {
        /// Counts write calls, which is what a slow link actually cares about.
        #[derive(Debug, Default)]
        struct Counter {
            writes: usize,
            bytes: Vec<u8>,
        }
        impl Write for Counter {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.writes += 1;
                self.bytes.extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let mut b = AnsiBackend::new(Counter::default(), Size::new(80, 24), truecolor());
        b.begin_frame().unwrap();
        for row in 0..24u16 {
            b.present(&[
                RenderOp::MoveTo(Pos::new(0, row)),
                RenderOp::Cells((0..80).map(|_| Run::new(1, cell('x'))).collect()),
            ])
            .unwrap();
        }
        b.end_frame().unwrap();
        assert_eq!(b.out.writes, 1, "a full-screen frame must be one write, not 24");
        assert!(b.out.bytes.len() > 1920);
    }

    #[test]
    fn entering_sets_up_the_alternate_screen_and_paste_mode() {
        let b = AnsiBackend::new(Vec::new(), Size::new(80, 24), truecolor());
        let seq = String::from_utf8(b.enter_sequences()).unwrap();
        assert!(seq.contains("\x1b[?1049h"), "alternate screen: {seq:?}");
        assert!(seq.contains("\x1b[?2004h"), "bracketed paste: {seq:?}");
    }

    #[test]
    fn invalidating_forces_the_next_frame_to_reposition() {
        let mut b = AnsiBackend::new(Vec::new(), Size::new(80, 24), truecolor());
        b.begin_frame().unwrap();
        b.present(&[RenderOp::MoveTo(Pos::new(0, 0))]).unwrap();
        b.end_frame().unwrap();
        b.invalidate();
        b.begin_frame().unwrap();
        b.present(&[RenderOp::MoveTo(Pos::new(0, 0))]).unwrap();
        b.end_frame().unwrap();
        let out = String::from_utf8(std::mem::take(&mut b.out)).unwrap();
        assert!(out.contains("\x1b[1;1H"), "after invalidation the move must be re-emitted");
    }
}
