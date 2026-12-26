//! The `vte::Perform` implementation: escape sequences to grid mutations.
//!
//! `vte` only runs the state machine; every bit of terminal *state* is ours. That
//! is the acknowledged cost of transporting grid deltas rather than raw bytes
//! (ADR-0005), and it is why unimplemented sequences are counted in [`Unhandled`]
//! rather than ignored silently — the counters become a to-do list written by real
//! workloads.

use crate::cell::{Attrs, Color, Underline};
use crate::delta::{CursorShape, ModeFlags};
use crate::grid::Grid;

/// Counts of sequences the parser recognised but the grid does not implement.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Unhandled {
    pub csi: u64,
    pub esc: u64,
    pub osc: u64,
    /// Device Control Strings (`DCS`). Includes DECRQSS and Sixel.
    pub dcs: u64,
    /// Private or ANSI modes we track no state for.
    pub mode: u64,
    pub sgr: u64,
    /// Device status reports, which would need a reply path back to the PTY.
    pub query: u64,
    /// A combining mark was dropped: its cluster had reached
    /// [`GraphemeArena::MAX_CLUSTER_BYTES`](crate::cell::GraphemeArena::MAX_CLUSTER_BYTES),
    /// or the arena itself was exhausted.
    pub arena_full: u64,
}

/// The longest OSC string, in bytes, the parser is allowed to accumulate.
///
/// `vte` with its `std` feature buffers an OSC payload in a `Vec` with no cap,
/// so `printf '\e]0;'; yes` used to grow the daemon until something killed it.
/// The grid therefore tracks OSC length itself ([`OscGuard`]) and, past this
/// many bytes, aborts the sequence and discards the rest of it unparsed. Sixteen
/// KiB is four times the longest title kept ([`crate::grid::MAX_TITLE_BYTES`])
/// and comfortably longer than any OSC 8 hyperlink; OSC 52 clipboard payloads
/// can be longer, and are not acted on here anyway.
pub const MAX_OSC_BYTES: usize = 16 * 1024;

/// A conservative shadow of `vte`'s OSC state, kept so an OSC string can be
/// bounded without patching the parser.
///
/// It only needs to know one thing: whether the parser is inside an OSC string,
/// and how many bytes it has buffered there. That is decidable from the bytes
/// alone because `vte` enters the OSC state on `ESC ]` from *any* state (ESC
/// moves every state to Escape) and leaves it on exactly BEL, CAN, SUB or ESC.
/// The count includes bytes `vte` would discard (some C0 controls), so it is
/// never lower than the parser's buffer: the bound errs towards aborting early.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum OscGuard {
    #[default]
    Ground,
    /// The last byte was an ESC that may open an OSC.
    Esc,
    /// Inside an OSC string with this many payload bytes seen.
    Osc(usize),
    /// An overlong OSC was aborted; its remaining bytes are dropped until it
    /// terminates.
    Skipping,
}

/// What [`Grid::feed`](crate::grid::Grid::feed) should do with the next bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OscStep {
    /// Hand this many bytes to the parser.
    Feed(usize),
    /// Drop this many bytes: the tail of an aborted OSC.
    Skip(usize),
    /// Hand this many bytes to the parser, then abort the OSC it is inside.
    Abort(usize),
}

const fn ends_osc(b: u8) -> bool {
    matches!(b, 0x07 | 0x18 | 0x1a | 0x1b)
}

impl OscGuard {
    /// Classify a prefix of `bytes`, advancing the shadow state over it.
    pub(crate) fn step(&mut self, bytes: &[u8]) -> OscStep {
        if *self == Self::Skipping {
            return match bytes.iter().position(|&b| ends_osc(b)) {
                None => OscStep::Skip(bytes.len()),
                Some(k) => {
                    *self = Self::Ground;
                    // An ESC is left for the parser, which sees it from ground
                    // and so parses the `\` of a string terminator as it would
                    // have after an OSC it had dispatched.
                    OscStep::Skip(if bytes[k] == 0x1b { k } else { k + 1 })
                }
            };
        }
        let mut i = 0;
        while i < bytes.len() {
            match *self {
                Self::Ground => match bytes[i..].iter().position(|&b| b == 0x1b) {
                    None => return OscStep::Feed(bytes.len()),
                    Some(k) => {
                        *self = Self::Esc;
                        i += k + 1;
                    }
                },
                Self::Esc => {
                    *self = match bytes[i] {
                        b']' => Self::Osc(0),
                        0x1b => Self::Esc,
                        _ => Self::Ground,
                    };
                    i += 1;
                }
                Self::Osc(seen) => {
                    let rest = &bytes[i..];
                    let term = rest.iter().position(|&b| ends_osc(b));
                    let body = term.unwrap_or(rest.len());
                    if seen + body > MAX_OSC_BYTES {
                        *self = Self::Skipping;
                        return OscStep::Abort(i + (MAX_OSC_BYTES - seen));
                    }
                    match term {
                        Some(k) => {
                            *self = if rest[k] == 0x1b { Self::Esc } else { Self::Ground };
                            i += k + 1;
                        }
                        None => {
                            *self = Self::Osc(seen + body);
                            i = bytes.len();
                        }
                    }
                }
                Self::Skipping => return OscStep::Feed(i),
            }
        }
        OscStep::Feed(bytes.len())
    }
}

impl Unhandled {
    #[must_use]
    pub const fn total(&self) -> u64 {
        self.csi
            + self.esc
            + self.osc
            + self.dcs
            + self.mode
            + self.sgr
            + self.query
            + self.arena_full
    }
}

pub(crate) struct GridPerform<'a> {
    g: &'a mut Grid,
    /// True while inside a DCS string, so `put` bytes are discarded cheaply.
    in_dcs: bool,
}

impl<'a> GridPerform<'a> {
    pub(crate) fn new(g: &'a mut Grid) -> Self {
        Self { g, in_dcs: false }
    }
}

/// First parameter, defaulting to `default` when absent or zero.
///
/// Most CSI parameters are 1-based with 0 meaning 1, which is the single most
/// common off-by-one in terminal emulators.
fn arg(groups: &[Vec<u16>], idx: usize, default: u16) -> u16 {
    match groups.get(idx).and_then(|g| g.first()).copied() {
        Some(0) | None => default,
        Some(v) => v,
    }
}

/// Same, but 0 is a meaningful value (erase modes, SGR codes).
fn arg_raw(groups: &[Vec<u16>], idx: usize) -> u16 {
    groups.get(idx).and_then(|g| g.first()).copied().unwrap_or(0)
}

fn clamp_u8(v: u16) -> u8 {
    u8::try_from(v.min(255)).unwrap_or(255)
}

impl vte::Perform for GridPerform<'_> {
    fn print(&mut self, c: char) {
        self.g.print(c);
    }

    fn execute(&mut self, byte: u8) {
        match byte {
            0x07 => self.g.bell(),
            0x08 => self.g.backspace(),
            0x09 => self.g.tab(),
            // LF, VT and FF all move down one line.
            0x0a..=0x0c => self.g.line_feed(),
            0x0d => self.g.carriage_return(),
            // The CAN the grid injects to abort an overlong OSC; see `Grid::feed`.
            0x18 if self.g.osc_aborted => self.g.osc_aborted = false,
            // NUL and SO/SI (charset shifts) are deliberately no-ops; artm does
            // not implement the G0/G1 charset machinery.
            0x00 | 0x0e | 0x0f => {}
            _ => self.g.unhandled_mut().esc += 1,
        }
    }

    fn hook(&mut self, _params: &vte::Params, _intermediates: &[u8], _ignore: bool, _action: char) {
        self.in_dcs = true;
        self.g.unhandled_mut().dcs += 1;
    }

    fn put(&mut self, _byte: u8) {
        // DCS payload. Discarded; the count was recorded in `hook`.
    }

    fn unhook(&mut self) {
        self.in_dcs = false;
    }

    fn osc_dispatch(&mut self, params: &[&[u8]], _bell_terminated: bool) {
        // An OSC aborted for length is dispatched by `vte` truncated; acting on
        // a prefix of it (a cut-off title) would be wrong, so it is only counted.
        if self.g.osc_aborted {
            self.g.unhandled_mut().osc += 1;
            return;
        }
        let Some(&kind) = params.first() else { return };
        match kind {
            // Window and icon title.
            b"0" | b"1" | b"2" => {
                let text = params.get(1).map(|b| String::from_utf8_lossy(b).into_owned());
                if let Some(t) = text {
                    self.g.set_title(t);
                }
            }
            // OSC 52 (clipboard), 7 (cwd) and 133 (prompt markers) are all
            // forwarded to the client rather than acted on here; until that path
            // exists they are counted so we know they are being used.
            b"52" | b"7" | b"133" | b"8" => self.g.unhandled_mut().osc += 1,
            _ => self.g.unhandled_mut().osc += 1,
        }
    }

    fn csi_dispatch(
        &mut self,
        params: &vte::Params,
        intermediates: &[u8],
        ignore: bool,
        action: char,
    ) {
        if ignore {
            self.g.unhandled_mut().csi += 1;
            return;
        }
        let groups: Vec<Vec<u16>> = params.iter().map(<[u16]>::to_vec).collect();
        let private = intermediates.first().copied();

        match (action, private) {
            // ---- cursor movement ----
            ('A', None) => self.g.move_by(0, -i32::from(arg(&groups, 0, 1))),
            ('B', None) | ('e', None) => self.g.move_by(0, i32::from(arg(&groups, 0, 1))),
            ('C', None) | ('a', None) => self.g.move_by(i32::from(arg(&groups, 0, 1)), 0),
            ('D', None) => self.g.move_by(-i32::from(arg(&groups, 0, 1)), 0),
            ('E', None) => {
                self.g.move_by(0, i32::from(arg(&groups, 0, 1)));
                self.g.move_col(0);
            }
            ('F', None) => {
                self.g.move_by(0, -i32::from(arg(&groups, 0, 1)));
                self.g.move_col(0);
            }
            ('G', None) | ('`', None) => self.g.move_col(arg(&groups, 0, 1).saturating_sub(1)),
            ('d', None) => self.g.move_row(arg(&groups, 0, 1).saturating_sub(1)),
            ('H', None) | ('f', None) => {
                let row = arg(&groups, 0, 1).saturating_sub(1);
                let col = arg(&groups, 1, 1).saturating_sub(1);
                self.g.move_to(col, row);
            }

            // ---- erasing ----
            ('J', None) => self.g.erase_in_display(arg_raw(&groups, 0)),
            ('K', None) => self.g.erase_in_line(arg_raw(&groups, 0)),
            ('X', None) => self.g.erase_cells(arg(&groups, 0, 1)),

            // ---- insert and delete ----
            ('@', None) => self.g.insert_cells(arg(&groups, 0, 1)),
            ('P', None) => self.g.delete_cells(arg(&groups, 0, 1)),
            ('L', None) => self.g.insert_lines(arg(&groups, 0, 1)),
            ('M', None) => self.g.delete_lines(arg(&groups, 0, 1)),
            ('S', None) => self.g.scroll_up(arg(&groups, 0, 1)),
            ('T', None) => self.g.scroll_down(arg(&groups, 0, 1)),

            // ---- state ----
            ('m', None) => self.sgr(&groups),
            ('r', None) => {
                let rows = self.g.size().rows;
                let top = arg(&groups, 0, 1).saturating_sub(1);
                let bot = arg(&groups, 1, rows);
                self.g.set_scroll_region(top, bot);
            }
            ('s', None) => self.g.save_cursor(),
            ('u', None) => self.g.restore_cursor(),
            ('h', p) => self.modes(&groups, p == Some(b'?'), true),
            ('l', p) => self.modes(&groups, p == Some(b'?'), false),

            // DECSCUSR: cursor shape, with a space intermediate.
            ('q', Some(b' ')) => {
                let shape = match arg_raw(&groups, 0) {
                    3 | 4 => CursorShape::Underline,
                    5 | 6 => CursorShape::Bar,
                    _ => CursorShape::Block,
                };
                self.g.set_cursor_shape(shape);
            }

            // Device status reports need a reply written back to the PTY, which
            // the grid has no channel for. Counted so the gap is visible.
            ('n', _) | ('c', _) => self.g.unhandled_mut().query += 1,

            _ => self.g.unhandled_mut().csi += 1,
        }
    }

    fn esc_dispatch(&mut self, intermediates: &[u8], _ignore: bool, byte: u8) {
        match (byte, intermediates.first().copied()) {
            (b'7', None) => self.g.save_cursor(),
            (b'8', None) => self.g.restore_cursor(),
            (b'c', None) => self.g.reset(),
            (b'D', None) => self.g.line_feed(),
            (b'E', None) => {
                self.g.line_feed();
                self.g.move_col(0);
            }
            (b'M', None) => self.g.reverse_index(),
            (b'=', None) => self.g.set_mode(ModeFlags::APP_KEYPAD, true),
            (b'>', None) => self.g.set_mode(ModeFlags::APP_KEYPAD, false),
            // Charset selection (ESC ( B and friends) is accepted and ignored:
            // artm assumes UTF-8, which every agent CLI emits.
            (_, Some(b'(' | b')' | b'*' | b'+')) => {}
            _ => self.g.unhandled_mut().esc += 1,
        }
    }
}

impl GridPerform<'_> {
    /// DEC private (`CSI ? Pm h`) and ANSI mode set/reset.
    fn modes(&mut self, groups: &[Vec<u16>], private: bool, on: bool) {
        if !private {
            // ANSI modes: only IRM (4) and LNM (20) exist in practice, and artm
            // implements neither.
            self.g.unhandled_mut().mode += 1;
            return;
        }
        for group in groups {
            let Some(&code) = group.first() else { continue };
            match code {
                1 => self.g.set_mode(ModeFlags::APP_CURSOR_KEYS, on),
                6 => self.g.set_mode(ModeFlags::ORIGIN, on),
                7 => self.g.set_mode(ModeFlags::AUTOWRAP, on),
                25 => self.g.set_cursor_visible(on),
                1000 => self.g.set_mode(ModeFlags::MOUSE_CLICK, on),
                1002 => self.g.set_mode(ModeFlags::MOUSE_DRAG, on),
                1003 => self.g.set_mode(ModeFlags::MOUSE_MOTION, on),
                1004 => self.g.set_mode(ModeFlags::FOCUS_EVENT, on),
                1006 => self.g.set_mode(ModeFlags::MOUSE_SGR, on),
                2004 => self.g.set_mode(ModeFlags::BRACKETED_PASTE, on),
                2026 => self.g.set_mode(ModeFlags::SYNC_OUTPUT, on),
                // The alternate screen. artm tracks the flag but keeps one grid:
                // a second buffer is a later change, and the flag is what the
                // agentic classifiers actually need (a full-screen TUI is running).
                47 | 1047 | 1048 | 1049 => {
                    self.g.set_mode(ModeFlags::ALT_SCREEN, on);
                    if code == 1049 {
                        if on {
                            self.g.save_cursor();
                            self.g.erase_in_display(2);
                        } else {
                            self.g.erase_in_display(2);
                            self.g.restore_cursor();
                        }
                    }
                }
                _ => self.g.unhandled_mut().mode += 1,
            }
        }
    }

    /// SGR. Handles both the `38;2;r;g;b` and `38:2::r:g:b` spellings, because
    /// real programs emit both.
    fn sgr(&mut self, groups: &[Vec<u16>]) {
        if groups.is_empty() {
            *self.g.pen_mut() = crate::cell::Cell::BLANK;
            return;
        }
        let mut i = 0;
        while i < groups.len() {
            let group = &groups[i];
            let code = group.first().copied().unwrap_or(0);
            match code {
                0 => *self.g.pen_mut() = crate::cell::Cell::BLANK,
                1 => self.g.pen_mut().attrs |= Attrs::BOLD,
                2 => self.g.pen_mut().attrs |= Attrs::DIM,
                3 => self.g.pen_mut().attrs |= Attrs::ITALIC,
                4 => {
                    // `4:3` selects a curly underline.
                    let style = match group.get(1).copied() {
                        Some(0) => Underline::None,
                        Some(2) => Underline::Double,
                        Some(3) => Underline::Curly,
                        Some(4) => Underline::Dotted,
                        Some(5) => Underline::Dashed,
                        _ => Underline::Single,
                    };
                    self.g.pen_mut().attrs.set_underline(style);
                }
                5 | 6 => self.g.pen_mut().attrs |= Attrs::BLINK,
                7 => self.g.pen_mut().attrs |= Attrs::REVERSE,
                8 => self.g.pen_mut().attrs |= Attrs::HIDDEN,
                9 => self.g.pen_mut().attrs |= Attrs::STRIKE,
                21 => self.g.pen_mut().attrs.set_underline(Underline::Double),
                22 => self.g.pen_mut().attrs.remove(Attrs::BOLD | Attrs::DIM),
                23 => self.g.pen_mut().attrs.remove(Attrs::ITALIC),
                24 => self.g.pen_mut().attrs.set_underline(Underline::None),
                25 => self.g.pen_mut().attrs.remove(Attrs::BLINK),
                27 => self.g.pen_mut().attrs.remove(Attrs::REVERSE),
                28 => self.g.pen_mut().attrs.remove(Attrs::HIDDEN),
                29 => self.g.pen_mut().attrs.remove(Attrs::STRIKE),
                30..=37 => self.g.pen_mut().fg = Color::indexed(clamp_u8(code - 30)),
                39 => self.g.pen_mut().fg = Color::DEFAULT,
                40..=47 => self.g.pen_mut().bg = Color::indexed(clamp_u8(code - 40)),
                49 => self.g.pen_mut().bg = Color::DEFAULT,
                90..=97 => self.g.pen_mut().fg = Color::indexed(clamp_u8(code - 90 + 8)),
                100..=107 => self.g.pen_mut().bg = Color::indexed(clamp_u8(code - 100 + 8)),
                38 | 48 => {
                    let is_fg = code == 38;
                    let (color, consumed) = if group.len() > 1 {
                        // Subparameter spelling: everything is inside this group.
                        (parse_extended(&group[1..]), 0)
                    } else {
                        // Separate-parameter spelling: read the following groups.
                        let rest: Vec<u16> =
                            groups[i + 1..].iter().filter_map(|g| g.first().copied()).collect();
                        let (c, used) = parse_extended_flat(&rest);
                        (c, used)
                    };
                    match color {
                        Some(c) if is_fg => self.g.pen_mut().fg = c,
                        Some(c) => self.g.pen_mut().bg = c,
                        None => self.g.unhandled_mut().sgr += 1,
                    }
                    i += consumed;
                }
                // Underline colour: needs the per-row side table, which exists in
                // the cell layout but has no writer yet.
                58 | 59 => self.g.unhandled_mut().sgr += 1,
                _ => self.g.unhandled_mut().sgr += 1,
            }
            i += 1;
        }
    }
}

/// Parse the tail of a subparameter-form extended colour: `2[:cs]:r:g:b` or `5:n`.
fn parse_extended(rest: &[u16]) -> Option<Color> {
    match rest.first().copied()? {
        2 => {
            let vals = &rest[1..];
            // `38:2::r:g:b` includes an empty colour-space id, which vte reports
            // as 0, giving four values instead of three.
            let (r, g, b) = match vals.len() {
                0..=2 => return None,
                3 => (vals[0], vals[1], vals[2]),
                _ => (vals[vals.len() - 3], vals[vals.len() - 2], vals[vals.len() - 1]),
            };
            Some(Color::rgb(clamp_u8(r), clamp_u8(g), clamp_u8(b)))
        }
        5 => rest.get(1).map(|&n| Color::indexed(clamp_u8(n))),
        _ => None,
    }
}

/// Parse the separate-parameter form, returning how many extra groups were used.
fn parse_extended_flat(rest: &[u16]) -> (Option<Color>, usize) {
    match rest.first().copied() {
        Some(2) if rest.len() >= 4 => {
            (Some(Color::rgb(clamp_u8(rest[1]), clamp_u8(rest[2]), clamp_u8(rest[3]))), 4)
        }
        Some(5) if rest.len() >= 2 => (Some(Color::indexed(clamp_u8(rest[1]))), 2),
        _ => (None, 0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arg_treats_zero_as_the_default() {
        let groups = vec![vec![0u16], vec![5]];
        assert_eq!(arg(&groups, 0, 1), 1, "0 means 1 for 1-based parameters");
        assert_eq!(arg(&groups, 1, 1), 5);
        assert_eq!(arg(&groups, 9, 7), 7, "missing means the default");
        assert_eq!(arg_raw(&groups, 0), 0, "but raw reads keep the zero");
    }

    #[test]
    fn extended_color_parses_both_rgb_spellings() {
        assert_eq!(parse_extended(&[2, 1, 2, 3]), Some(Color::rgb(1, 2, 3)));
        assert_eq!(
            parse_extended(&[2, 0, 4, 5, 6]),
            Some(Color::rgb(4, 5, 6)),
            "with colourspace id"
        );
        assert_eq!(parse_extended(&[5, 200]), Some(Color::indexed(200)));
        assert_eq!(parse_extended(&[2, 1]), None, "truncated rgb is rejected");
        assert_eq!(parse_extended(&[9]), None);
    }

    #[test]
    fn flat_extended_color_reports_consumption() {
        assert_eq!(parse_extended_flat(&[2, 7, 8, 9]), (Some(Color::rgb(7, 8, 9)), 4));
        assert_eq!(parse_extended_flat(&[5, 3]), (Some(Color::indexed(3)), 2));
        assert_eq!(parse_extended_flat(&[2, 1]), (None, 0));
    }

    #[test]
    fn components_above_255_clamp_rather_than_wrap() {
        assert_eq!(parse_extended(&[2, 999, 1000, 65535]), Some(Color::rgb(255, 255, 255)));
    }

    #[test]
    fn unhandled_total_sums_every_bucket() {
        let u =
            Unhandled { csi: 1, esc: 2, osc: 3, dcs: 4, mode: 5, sgr: 6, query: 7, arena_full: 8 };
        assert_eq!(u.total(), 36);
        assert_eq!(Unhandled::default().total(), 0);
    }
}
