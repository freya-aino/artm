//! Decoding what the user typed.
//!
//! In insert mode artm forwards bytes to the pane **unchanged** — it does not
//! decode and re-encode them. Decoding exists for the modal layer: to recognise
//! `<C-Space>`, chords, and copy-mode motions. Anything the decoder does not
//! recognise becomes [`InputEvent::Raw`] and is passed through, so an unfamiliar
//! sequence from a new terminal reaches the agent rather than being swallowed.

use artm_config::{Key, KeyCode, Mods};

use crate::appearance::{Appearance, Rgb};

/// Something the user did.
///
/// Or, for the last two, something the terminal *answered*. A terminal's reply
/// to a query arrives on the same descriptor as the user's typing, interleaved
/// with it, so it is decoded here or it is decoded twice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InputEvent {
    Key(Key),
    Mouse(MouseEvent),
    /// A bracketed paste's contents, with the markers stripped.
    Paste(Vec<u8>),
    Focus(bool),
    /// The terminal's own answer to "are you light or dark?", solicited by
    /// [`appearance::QUERY`](crate::appearance::QUERY) or pushed unasked after
    /// [`appearance::SUBSCRIBE`](crate::appearance::SUBSCRIBE).
    ///
    /// Never [`Appearance::Unknown`]: this event means the terminal said
    /// something, and `Unknown` is what a caller has when no such event
    /// arrived. See [`crate::appearance::AppearanceProbe`].
    Appearance(Appearance),
    /// The background colour, from an `OSC 11` reply.
    ///
    /// Carried rather than reduced to a verdict on the spot, because the
    /// precedence between this and an [`InputEvent::Appearance`] is a policy
    /// and the decoder does not hold policies.
    Background(Rgb),
    /// Bytes the decoder did not recognise. Forwarded rather than dropped.
    Raw(Vec<u8>),
}

/// Which way the wheel turned.
///
/// Horizontal wheels are reported by the same mechanism and are kept rather
/// than folded onto the vertical pair, because a client that wants to ignore
/// them has to be able to tell them apart from a scroll.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Wheel {
    Up,
    Down,
    Left,
    Right,
}

/// One mouse report.
///
/// `button`, `pressed` and the position were all this used to carry, and the
/// two fields added beside them are both things a *selection* cannot work
/// without. An SGR report encodes "the pointer moved with a button held" as bit
/// 32 and the wheel as bit 64, and masking the button to its low two bits threw
/// both away — so a drag was indistinguishable from a press, and a wheel notch
/// decoded as a left-button press at the pointer. A client that anchored a
/// selection on every press and extended it on every other one would therefore
/// have had a scroll silently redraw the user's selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MouseEvent {
    /// 0 left, 1 middle, 2 right. Meaningless on a wheel report, where the
    /// same bits carry the direction and [`Self::wheel`] has it decoded.
    pub button: u8,
    pub col: u16,
    pub row: u16,
    /// A press or a drag; false for a release.
    pub pressed: bool,
    /// The pointer moved with a button held down.
    pub motion: bool,
    /// The wheel, where this report is a wheel report at all.
    pub wheel: Option<Wheel>,
    pub mods: Mods,
}

impl MouseEvent {
    /// A press of a button, as distinct from a drag of one already down.
    #[must_use]
    pub const fn is_press(self) -> bool {
        self.pressed && !self.motion && self.wheel.is_none()
    }

    /// A drag: the pointer moved with a button held.
    #[must_use]
    pub const fn is_drag(self) -> bool {
        self.pressed && self.motion && self.wheel.is_none()
    }

    /// A button came up.
    #[must_use]
    pub const fn is_release(self) -> bool {
        !self.pressed && self.wheel.is_none()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Ground,
    /// Saw an `ESC`; the next bytes decide what it was.
    Escape,
    /// Inside a `CSI` sequence.
    Csi,
    /// Inside an `OSC` string — a terminal's reply to a colour query, in
    /// practice, since nothing else sends artm one.
    Osc,
    /// Accumulating a bracketed paste.
    Paste,
}

/// Turns bytes into events.
#[derive(Debug)]
pub struct InputDecoder {
    state: State,
    /// Bytes of the sequence in progress.
    pending: Vec<u8>,
    paste: Vec<u8>,
    /// How many bytes of a UTF-8 character are still expected.
    utf8_need: usize,
    utf8_buf: Vec<u8>,
    /// Whether a mouse report is an [`InputEvent::Mouse`] or is left alone.
    ///
    /// Off means the sequence falls through to [`InputEvent::Raw`] and reaches
    /// the pane byte for byte, which is what a program in the pane needs: a
    /// `MouseEvent` has already dropped the motion bit, the wheel buttons and
    /// the modifiers, so re-encoding one would hand a TUI a different event
    /// from the one the user made. Decoding is for the client that means to act
    /// on the mouse itself.
    decode_mouse: bool,
}

impl Default for InputDecoder {
    fn default() -> Self {
        Self::new()
    }
}

const PASTE_START: &[u8] = b"\x1b[200~";
const PASTE_END: &[u8] = b"\x1b[201~";

/// The most a single bracketed paste may hold before it is delivered anyway.
///
/// A paste whose end marker never arrives -- a terminal that died mid-paste, or
/// a stray `ESC [200~` -- would otherwise swallow every later keystroke into a
/// buffer that grows without bound. 16 MiB is far beyond any paste a person
/// means to make and small enough to hold.
pub const MAX_PASTE: usize = 16 * 1024 * 1024;

impl InputDecoder {
    #[must_use]
    pub fn new() -> Self {
        Self {
            state: State::Ground,
            pending: Vec::new(),
            paste: Vec::new(),
            utf8_need: 0,
            utf8_buf: Vec::new(),
            decode_mouse: true,
        }
    }

    /// Whether to turn mouse reports into events, or leave them as bytes.
    ///
    /// Defaults to on, which is what a caller that asked for mouse tracking
    /// wants. See [`Self::decode_mouse`](#structfield.decode_mouse).
    pub fn set_decode_mouse(&mut self, on: bool) {
        self.decode_mouse = on;
    }

    /// True while a sequence is incomplete, so the caller knows not to treat a
    /// lone `ESC` as a keypress yet.
    #[must_use]
    pub fn is_mid_sequence(&self) -> bool {
        self.state != State::Ground || self.utf8_need > 0
    }

    /// Decode `bytes`, appending events.
    ///
    /// Incomplete sequences are held until more bytes arrive, which is required:
    /// a terminal can split an arrow key across two reads.
    pub fn feed(&mut self, bytes: &[u8], out: &mut Vec<InputEvent>) {
        for &b in bytes {
            self.byte(b, out);
        }
    }

    /// Flush a pending lone `ESC` as an `Esc` keypress.
    ///
    /// Called after the chord timeout expires. Without it, pressing `Esc` once
    /// would do nothing until the next key — which is exactly the lag that makes
    /// `Esc`-based modes feel bad, and why artm does not use one.
    ///
    /// Two other states end here too, for the same reason: each is a state in
    /// which nothing the user types would otherwise reach them.
    ///
    /// - **An OSC that never ended.** `Alt+]` is `ESC ]`, which is also how a
    ///   terminal's reply to a query begins. A reply arrives whole and
    ///   terminated, well inside the timeout; a keypress does not. So an OSC
    ///   still open when the timeout fires was `Alt+]`, and the bytes after it
    ///   were keys, and they are decoded as keys.
    /// - **A bracketed paste with no end marker.** What arrived is delivered as
    ///   a paste and input returns to normal.
    pub fn flush_timeout(&mut self, out: &mut Vec<InputEvent>) {
        match self.state {
            State::Escape if self.pending.len() == 1 => {
                self.state = State::Ground;
                self.pending.clear();
                out.push(InputEvent::Key(Key::plain(KeyCode::Esc)));
            }
            State::Osc => {
                let held = std::mem::take(&mut self.pending);
                self.state = State::Ground;
                out.push(InputEvent::Key(Key::new(KeyCode::Char(']'), Mods::ALT)));
                // Everything after `ESC ]`, once each, as typed. Finite, and no
                // byte is put back, so this ends; anything it leaves open waits
                // for the next timeout like any other sequence.
                for &b in held.get(2..).unwrap_or_default() {
                    self.byte(b, out);
                }
            }
            State::Paste => self.flush_paste(out),
            _ => {}
        }
    }

    /// Deliver whatever a bracketed paste has collected and leave paste mode.
    fn flush_paste(&mut self, out: &mut Vec<InputEvent>) {
        let content = std::mem::take(&mut self.paste);
        self.state = State::Ground;
        out.push(InputEvent::Paste(content));
    }

    fn byte(&mut self, b: u8, out: &mut Vec<InputEvent>) {
        match self.state {
            State::Paste => {
                self.paste.push(b);
                if self.paste.ends_with(PASTE_END) {
                    let len = self.paste.len() - PASTE_END.len();
                    self.paste.truncate(len);
                    self.flush_paste(out);
                } else if self.paste.len() >= MAX_PASTE {
                    // No end marker within any sane size: deliver it and stop
                    // collecting, rather than grow until something gives.
                    self.flush_paste(out);
                }
            }
            State::Ground => self.ground(b, out),
            State::Escape => {
                self.pending.push(b);
                if b == b'[' {
                    self.state = State::Csi;
                } else if b == b']' {
                    self.state = State::Osc;
                } else if b == b'O' {
                    // SS3: application-mode cursor keys.
                    self.state = State::Csi;
                } else if b == 0x1b {
                    // ESC ESC: emit one Esc and start over, so holding Escape
                    // produces presses rather than nothing.
                    out.push(InputEvent::Key(Key::plain(KeyCode::Esc)));
                    self.pending.clear();
                    self.pending.push(0x1b);
                } else if b == 0x7f || b == 0x08 {
                    // Alt+Backspace, the other key hands reach for to rub out
                    // a word. Without this it decoded as Alt+<DEL>, a
                    // character nobody can type and nothing matches.
                    self.state = State::Ground;
                    self.pending.clear();
                    out.push(InputEvent::Key(Key::new(KeyCode::Backspace, Mods::ALT)));
                } else {
                    // ESC followed by a character is Alt+character.
                    self.state = State::Ground;
                    self.pending.clear();
                    if let Some(c) = char::from_u32(u32::from(b)) {
                        out.push(InputEvent::Key(Key::new(KeyCode::Char(c), Mods::ALT)));
                    }
                }
            }
            State::Osc => {
                self.pending.push(b);
                // An OSC string ends at a BEL or at a string terminator. Both
                // are in use: xterm's original reply is BEL-terminated and the
                // standard one is `ESC \`, and a terminal picks for itself.
                if b == 0x07 || self.pending.ends_with(b"\x1b\\") {
                    let seq = std::mem::take(&mut self.pending);
                    self.state = State::Ground;
                    match decode_osc(&seq) {
                        Some(ev) => out.push(ev),
                        // Not a reply artm asked for: pass it on, the same
                        // bargain the CSI path makes.
                        None => out.push(InputEvent::Raw(seq)),
                    }
                } else if self.pending.len() > 256 {
                    // Runaway string. An unterminated OSC would otherwise
                    // swallow everything the user typed after it, including the
                    // keystroke they would use to get out.
                    let seq = std::mem::take(&mut self.pending);
                    self.state = State::Ground;
                    out.push(InputEvent::Raw(seq));
                }
            }
            State::Csi => {
                self.pending.push(b);
                // A CSI sequence ends at the first byte in 0x40..=0x7e.
                if (0x40..=0x7e).contains(&b) {
                    let seq = std::mem::take(&mut self.pending);
                    self.state = State::Ground;
                    if seq == PASTE_START {
                        self.state = State::Paste;
                        return;
                    }
                    match decode_csi(&seq, self.decode_mouse) {
                        Some(ev) => out.push(ev),
                        // Unrecognised: pass it through rather than eating it, so
                        // a sequence from a terminal artm does not know about
                        // still reaches the agent.
                        None => out.push(InputEvent::Raw(seq)),
                    }
                } else if self.pending.len() > 64 {
                    // Runaway sequence; bail out rather than buffering forever.
                    let seq = std::mem::take(&mut self.pending);
                    self.state = State::Ground;
                    out.push(InputEvent::Raw(seq));
                }
            }
        }
    }

    fn ground(&mut self, b: u8, out: &mut Vec<InputEvent>) {
        // Continue a multi-byte UTF-8 character.
        if self.utf8_need > 0 {
            self.utf8_buf.push(b);
            self.utf8_need -= 1;
            if self.utf8_need == 0 {
                let buf = std::mem::take(&mut self.utf8_buf);
                match std::str::from_utf8(&buf) {
                    Ok(s) => {
                        if let Some(c) = s.chars().next() {
                            out.push(InputEvent::Key(Key::char(c)));
                        }
                    }
                    Err(_) => out.push(InputEvent::Raw(buf)),
                }
            }
            return;
        }

        match b {
            0x1b => {
                self.state = State::Escape;
                self.pending.clear();
                self.pending.push(b);
            }
            // Ctrl-Space is NUL, and it is artm's mode switch.
            0x00 => out.push(InputEvent::Key(Key::plain(KeyCode::CtrlSpace))),
            b'\r' => out.push(InputEvent::Key(Key::plain(KeyCode::Enter))),
            b'\n' => out.push(InputEvent::Key(Key::plain(KeyCode::Enter))),
            b'\t' => out.push(InputEvent::Key(Key::plain(KeyCode::Tab))),
            0x7f => out.push(InputEvent::Key(Key::plain(KeyCode::Backspace))),
            // `BS` is what a terminal sends for Ctrl+Backspace, where plain
            // Backspace is `DEL`. They used to be folded together here, which
            // cost the composer its delete-the-last-word key. The ambiguity
            // this leaves is Ctrl+H, which legacy encoding cannot tell apart
            // from Ctrl+Backspace at all; a shell makes the same trade.
            0x08 => out.push(InputEvent::Key(Key::new(KeyCode::Backspace, Mods::CTRL))),
            // Other C0 controls are Ctrl+letter.
            0x01..=0x1a => {
                let c = (b - 1 + b'a') as char;
                out.push(InputEvent::Key(Key::ctrl(c)));
            }
            0x1c..=0x1f => {
                let c = (b - 0x1c + b'\\') as char;
                out.push(InputEvent::Key(Key::ctrl(c)));
            }
            0x20..=0x7e => {
                let c = b as char;
                let code = if c == ' ' { KeyCode::Space } else { KeyCode::Char(c) };
                out.push(InputEvent::Key(Key::plain(code)));
            }
            // The start of a multi-byte UTF-8 character.
            0xc2..=0xdf => {
                self.utf8_need = 1;
                self.utf8_buf = vec![b];
            }
            0xe0..=0xef => {
                self.utf8_need = 2;
                self.utf8_buf = vec![b];
            }
            0xf0..=0xf4 => {
                self.utf8_need = 3;
                self.utf8_buf = vec![b];
            }
            other => out.push(InputEvent::Raw(vec![other])),
        }
    }
}

/// Decode modifier bits from an xterm-style parameter.
///
/// The encoding is `1 + bitmask`, so 2 is Shift and 5 is Ctrl.
fn decode_mods(param: u16) -> Mods {
    let bits = param.saturating_sub(1);
    let mut m = Mods::empty();
    if bits & 1 != 0 {
        m |= Mods::SHIFT;
    }
    if bits & 2 != 0 {
        m |= Mods::ALT;
    }
    if bits & 4 != 0 {
        m |= Mods::CTRL;
    }
    m
}

fn decode_csi(seq: &[u8], decode_mouse: bool) -> Option<InputEvent> {
    let body = seq.get(2..)?;
    let final_byte = *body.last()?;
    let params_text = std::str::from_utf8(&body[..body.len() - 1]).ok()?;

    // SGR mouse: ESC [ < b ; col ; row (M|m)
    if let Some(rest) = params_text.strip_prefix('<') {
        if !decode_mouse {
            // Not ours: fall through to `Raw`, which the router forwards to the
            // pane exactly as the terminal wrote it.
            return None;
        }
        let mut it = rest.split(';');
        let button: u8 = it.next()?.parse().ok()?;
        let col: u16 = it.next()?.parse().ok()?;
        let row: u16 = it.next()?.parse().ok()?;
        // The button byte is a bit field, not a number: bits 0-1 are the
        // button, 2 shift, 3 alt, 4 ctrl, 5 motion, 6 wheel.
        let mut mods = Mods::empty();
        if button & 0x04 != 0 {
            mods |= Mods::SHIFT;
        }
        if button & 0x08 != 0 {
            mods |= Mods::ALT;
        }
        if button & 0x10 != 0 {
            mods |= Mods::CTRL;
        }
        let wheel = (button & 0x40 != 0).then_some(match button & 0x3 {
            0 => Wheel::Up,
            1 => Wheel::Down,
            2 => Wheel::Left,
            _ => Wheel::Right,
        });
        return Some(InputEvent::Mouse(MouseEvent {
            button: button & 0x3,
            col: col.saturating_sub(1),
            row: row.saturating_sub(1),
            pressed: final_byte == b'M',
            motion: button & 0x20 != 0,
            wheel,
            mods,
        }));
    }

    // A private-parameter DSR reply: `CSI ? 997 ; 1 n` is the terminal saying
    // it is dark. Checked before the generic parameter parse because `?997`
    // would otherwise parse as the number zero and be compared against the
    // cursor-key table.
    if let Some(private) = params_text.strip_prefix('?') {
        if final_byte == b'n' {
            // `None` for anything else in this space, which falls through to
            // `Raw` and reaches the pane: there are other `CSI ? … n` reports,
            // and one artm does not know is not one artm may eat.
            return crate::appearance::parse_report(private).map(InputEvent::Appearance);
        }
        return None;
    }

    let params: Vec<u16> = params_text.split(';').map(|p| p.parse().unwrap_or(0)).collect();
    let mods = params.get(1).copied().map_or(Mods::empty(), decode_mods);

    let code = match final_byte {
        b'A' => KeyCode::Up,
        b'B' => KeyCode::Down,
        b'C' => KeyCode::Right,
        b'D' => KeyCode::Left,
        b'H' => KeyCode::Home,
        b'F' => KeyCode::End,
        b'I' => return Some(InputEvent::Focus(true)),
        b'O' => return Some(InputEvent::Focus(false)),
        b'Z' => return Some(InputEvent::Key(Key::new(KeyCode::Tab, Mods::SHIFT))),
        b'P' => KeyCode::F(1),
        b'Q' => KeyCode::F(2),
        b'R' => KeyCode::F(3),
        b'S' => KeyCode::F(4),
        b'~' => match params.first().copied()? {
            1 | 7 => KeyCode::Home,
            2 => KeyCode::Insert,
            3 => KeyCode::Delete,
            4 | 8 => KeyCode::End,
            5 => KeyCode::PageUp,
            6 => KeyCode::PageDown,
            11..=15 => KeyCode::F(u8::try_from(params[0] - 10).ok()?),
            17..=21 => KeyCode::F(u8::try_from(params[0] - 11).ok()?),
            23..=26 => KeyCode::F(u8::try_from(params[0] - 12).ok()?),
            _ => return None,
        },
        _ => return None,
    };
    Some(InputEvent::Key(Key::new(code, mods)))
}

/// Decode an `OSC` string, which for artm means a colour reply or nothing.
///
/// `seq` is the whole thing including the `ESC ]` and its terminator, because
/// the caller passes on exactly these bytes when this returns `None`.
fn decode_osc(seq: &[u8]) -> Option<InputEvent> {
    let body = seq.strip_prefix(b"\x1b]")?;
    let body = body.strip_suffix(b"\x1b\\").or_else(|| body.strip_suffix(b"\x07")).unwrap_or(body);
    let text = std::str::from_utf8(body).ok()?;
    crate::appearance::parse_background(text).map(InputEvent::Background)
}

/// Encode a key back into bytes for a pane's child.
///
/// Used only by `pane.send_keys` and the agentic `send_text` path; ordinary
/// insert-mode typing is forwarded byte-for-byte without a round trip.
#[must_use]
pub fn encode(key: Key, app_cursor_keys: bool) -> Vec<u8> {
    let csi = if app_cursor_keys { b'O' } else { b'[' };
    match (key.code, key.mods) {
        (KeyCode::Char(c), Mods::CTRL) if c.is_ascii_alphabetic() => {
            vec![(c.to_ascii_lowercase() as u8) - b'a' + 1]
        }
        (KeyCode::Char(c), m) if m.contains(Mods::ALT) => {
            let mut v = vec![0x1b];
            v.extend_from_slice(c.to_string().as_bytes());
            v
        }
        (KeyCode::Char(c), _) => c.to_string().into_bytes(),
        (KeyCode::CtrlSpace, _) => vec![0x00],
        (KeyCode::Space, _) => vec![b' '],
        (KeyCode::Enter, _) => vec![b'\r'],
        (KeyCode::Esc, _) => vec![0x1b],
        (KeyCode::Tab, m) if m.contains(Mods::SHIFT) => b"\x1b[Z".to_vec(),
        (KeyCode::Tab, _) => vec![b'\t'],
        (KeyCode::Backspace, m) if m.contains(Mods::ALT) => vec![0x1b, 0x7f],
        (KeyCode::Backspace, m) if m.contains(Mods::CTRL) => vec![0x08],
        (KeyCode::Backspace, _) => vec![0x7f],
        (KeyCode::Up, _) => vec![0x1b, csi, b'A'],
        (KeyCode::Down, _) => vec![0x1b, csi, b'B'],
        (KeyCode::Right, _) => vec![0x1b, csi, b'C'],
        (KeyCode::Left, _) => vec![0x1b, csi, b'D'],
        (KeyCode::Home, _) => b"\x1b[H".to_vec(),
        (KeyCode::End, _) => b"\x1b[F".to_vec(),
        (KeyCode::Delete, _) => b"\x1b[3~".to_vec(),
        (KeyCode::Insert, _) => b"\x1b[2~".to_vec(),
        (KeyCode::PageUp, _) => b"\x1b[5~".to_vec(),
        (KeyCode::PageDown, _) => b"\x1b[6~".to_vec(),
        (KeyCode::F(n), _) => match n {
            1..=4 => vec![0x1b, b'O', b'P' + (n - 1)],
            _ => format!("\x1b[{}~", u16::from(n) + 10).into_bytes(),
        },
    }
}

/// Wrap text as a bracketed paste, so a pane's child knows it was pasted rather
/// than typed — which is what stops an agent CLI auto-submitting every line.
#[must_use]
pub fn bracketed_paste(text: &str) -> Vec<u8> {
    let mut v = PASTE_START.to_vec();
    v.extend_from_slice(text.as_bytes());
    v.extend_from_slice(PASTE_END);
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode(bytes: &[u8]) -> Vec<InputEvent> {
        let mut d = InputDecoder::new();
        let mut out = Vec::new();
        d.feed(bytes, &mut out);
        out
    }

    /// The one mouse report a decode produced, or a failure naming what it got.
    fn mouse(evs: Vec<InputEvent>) -> MouseEvent {
        match evs.as_slice() {
            [InputEvent::Mouse(m)] => *m,
            other => panic!("expected exactly one mouse report, got {other:?}"),
        }
    }

    fn keys(bytes: &[u8]) -> Vec<Key> {
        decode(bytes)
            .into_iter()
            .filter_map(|e| match e {
                InputEvent::Key(k) => Some(k),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn printable_characters_decode() {
        assert_eq!(keys(b"abc"), vec![Key::char('a'), Key::char('b'), Key::char('c')]);
        assert_eq!(keys(b" "), vec![Key::plain(KeyCode::Space)]);
    }

    /// artm's mode switch, which arrives as NUL.
    #[test]
    fn nul_decodes_as_ctrl_space() {
        assert_eq!(keys(&[0x00]), vec![Key::plain(KeyCode::CtrlSpace)]);
    }

    #[test]
    fn control_characters_decode_as_ctrl_letters() {
        assert_eq!(keys(&[0x03]), vec![Key::ctrl('c')]);
        assert_eq!(keys(&[0x17]), vec![Key::ctrl('w')]);
        assert_eq!(keys(&[0x04]), vec![Key::ctrl('d')]);
        assert_eq!(keys(b"\r"), vec![Key::plain(KeyCode::Enter)]);
        assert_eq!(keys(b"\t"), vec![Key::plain(KeyCode::Tab)]);
        assert_eq!(keys(&[0x7f]), vec![Key::plain(KeyCode::Backspace)]);
    }

    /// `DEL` and `BS` are two keys, not one spelling of one key: a terminal
    /// sends `DEL` for Backspace and `BS` for Ctrl+Backspace, and folding them
    /// together left the composer with no way to rub out a word.
    #[test]
    fn backspace_and_ctrl_backspace_are_told_apart() {
        assert_eq!(keys(&[0x7f]), vec![Key::plain(KeyCode::Backspace)]);
        assert_eq!(keys(&[0x08]), vec![Key::new(KeyCode::Backspace, Mods::CTRL)]);
        assert_eq!(
            keys(&[0x1b, 0x7f]),
            vec![Key::new(KeyCode::Backspace, Mods::ALT)],
            "readline's spelling of the same gesture"
        );
    }

    /// Each of the three round-trips through `encode`, so a pane's child is
    /// told which key was pressed rather than being told Backspace three times.
    #[test]
    fn the_backspaces_round_trip_through_encode() {
        for key in [
            Key::plain(KeyCode::Backspace),
            Key::new(KeyCode::Backspace, Mods::CTRL),
            Key::new(KeyCode::Backspace, Mods::ALT),
        ] {
            assert_eq!(keys(&encode(key, false)), vec![key], "{key:?}");
        }
    }

    #[test]
    fn arrow_keys_and_function_keys_decode() {
        assert_eq!(keys(b"\x1b[A"), vec![Key::plain(KeyCode::Up)]);
        assert_eq!(keys(b"\x1b[D"), vec![Key::plain(KeyCode::Left)]);
        assert_eq!(keys(b"\x1bOC"), vec![Key::plain(KeyCode::Right)], "application mode");
        assert_eq!(keys(b"\x1b[3~"), vec![Key::plain(KeyCode::Delete)]);
        assert_eq!(keys(b"\x1b[5~"), vec![Key::plain(KeyCode::PageUp)]);
        assert_eq!(keys(b"\x1b[15~"), vec![Key::plain(KeyCode::F(5))]);
        assert_eq!(keys(b"\x1bOP"), vec![Key::plain(KeyCode::F(1))]);
    }

    /// One of the keys agent CLIs own, so it must decode rather than becoming
    /// three separate events.
    #[test]
    fn shift_tab_decodes_as_one_key() {
        assert_eq!(keys(b"\x1b[Z"), vec![Key::new(KeyCode::Tab, Mods::SHIFT)]);
    }

    #[test]
    fn modified_arrows_carry_their_modifiers() {
        assert_eq!(keys(b"\x1b[1;5A"), vec![Key::new(KeyCode::Up, Mods::CTRL)]);
        assert_eq!(keys(b"\x1b[1;2D"), vec![Key::new(KeyCode::Left, Mods::SHIFT)]);
        assert_eq!(keys(b"\x1b[1;3B"), vec![Key::new(KeyCode::Down, Mods::ALT)]);
    }

    #[test]
    fn alt_plus_character_decodes() {
        assert_eq!(keys(b"\x1bj"), vec![Key::new(KeyCode::Char('j'), Mods::ALT)]);
    }

    /// A sequence can be split across reads, so partial input must be held.
    #[test]
    fn a_sequence_split_across_feeds_still_decodes() {
        let mut d = InputDecoder::new();
        let mut out = Vec::new();
        d.feed(b"\x1b", &mut out);
        assert!(out.is_empty(), "a lone ESC is not yet a keypress");
        assert!(d.is_mid_sequence());
        d.feed(b"[", &mut out);
        assert!(out.is_empty());
        d.feed(b"A", &mut out);
        assert_eq!(out, vec![InputEvent::Key(Key::plain(KeyCode::Up))]);
        assert!(!d.is_mid_sequence());
    }

    /// Pressing Escape once must eventually produce an Escape.
    #[test]
    fn a_lone_escape_is_emitted_on_timeout() {
        let mut d = InputDecoder::new();
        let mut out = Vec::new();
        d.feed(b"\x1b", &mut out);
        assert!(out.is_empty());
        d.flush_timeout(&mut out);
        assert_eq!(out, vec![InputEvent::Key(Key::plain(KeyCode::Esc))]);
        assert!(!d.is_mid_sequence());
    }

    #[test]
    fn escape_escape_produces_a_press_immediately() {
        let evs = decode(b"\x1b\x1b");
        assert_eq!(evs, vec![InputEvent::Key(Key::plain(KeyCode::Esc))]);
    }

    #[test]
    fn bracketed_paste_is_collected_without_its_markers() {
        let evs = decode(b"\x1b[200~hello\nworld\x1b[201~");
        assert_eq!(evs, vec![InputEvent::Paste(b"hello\nworld".to_vec())]);
    }

    /// Content inside a paste must not be interpreted as keys, or pasting a
    /// snippet containing `\x1b` would fire bindings.
    #[test]
    fn escape_sequences_inside_a_paste_are_not_interpreted() {
        let evs = decode(b"\x1b[200~a\x1b[Ab\x1b[201~");
        assert_eq!(evs, vec![InputEvent::Paste(b"a\x1b[Ab".to_vec())]);
    }

    #[test]
    fn sgr_mouse_reports_decode_with_zero_based_coordinates() {
        let evs = decode(b"\x1b[<0;10;5M");
        assert_eq!(
            evs,
            vec![InputEvent::Mouse(MouseEvent {
                button: 0,
                col: 9,
                row: 4,
                pressed: true,
                motion: false,
                wheel: None,
                mods: Mods::empty(),
            })]
        );
        let release = decode(b"\x1b[<0;10;5m");
        assert!(matches!(release[0], InputEvent::Mouse(MouseEvent { pressed: false, .. })));
    }

    /// The three things a selection has to be able to tell apart. They used to
    /// decode identically: `button & 0x3` dropped the motion bit, so a drag
    /// looked like a fresh press, and a wheel notch looked like a left click.
    #[test]
    fn a_press_a_drag_and_a_release_are_three_distinguishable_reports() {
        let press = mouse(decode(b"\x1b[<0;10;5M"));
        let drag = mouse(decode(b"\x1b[<32;11;5M"));
        let release = mouse(decode(b"\x1b[<0;11;5m"));
        assert!(press.is_press() && !press.is_drag() && !press.is_release());
        assert!(drag.is_drag() && !drag.is_press(), "bit 32 is the pointer moving with a button");
        assert!(release.is_release() && !release.is_press());
        assert_eq!((drag.col, drag.row), (10, 4), "and a drag still says where");
    }

    /// A wheel notch is not a click, however much it looks like one on the
    /// wire. A client that anchored a selection on it would have the user's
    /// scroll silently throw their selection away.
    #[test]
    fn a_wheel_notch_is_not_reported_as_a_button_press() {
        let up = mouse(decode(b"\x1b[<64;10;5M"));
        let down = mouse(decode(b"\x1b[<65;10;5M"));
        assert_eq!(up.wheel, Some(Wheel::Up));
        assert_eq!(down.wheel, Some(Wheel::Down));
        assert!(!up.is_press() && !up.is_drag() && !up.is_release());
        assert_eq!(mouse(decode(b"\x1b[<66;10;5M")).wheel, Some(Wheel::Left));
        assert_eq!(mouse(decode(b"\x1b[<67;10;5M")).wheel, Some(Wheel::Right));
    }

    /// The modifier bits were decoded as `Mods::empty()` whatever they said,
    /// which is a field that lies rather than a field that is absent.
    #[test]
    fn a_reports_modifier_bits_are_decoded_rather_than_discarded() {
        assert_eq!(mouse(decode(b"\x1b[<4;1;1M")).mods, Mods::SHIFT);
        assert_eq!(mouse(decode(b"\x1b[<8;1;1M")).mods, Mods::ALT);
        assert_eq!(mouse(decode(b"\x1b[<16;1;1M")).mods, Mods::CTRL);
        assert_eq!(mouse(decode(b"\x1b[<20;1;1M")).mods, Mods::SHIFT | Mods::CTRL);
    }

    // ------------------------------------------------ the terminal's replies

    /// The appearance reply is decoded here, with everything else the terminal
    /// sends, rather than by a reader of its own. A second private path for one
    /// sequence would have to steal bytes out of the same stream this decoder
    /// is reading, and the two would disagree about where a sequence ended.
    #[test]
    fn both_appearance_replies_decode_to_an_appearance_event() {
        assert_eq!(
            decode(b"\x1b[?997;1n"),
            vec![InputEvent::Appearance(crate::appearance::Appearance::Dark)]
        );
        assert_eq!(
            decode(b"\x1b[?997;2n"),
            vec![InputEvent::Appearance(crate::appearance::Appearance::Light)]
        );
    }

    /// A reply does not arrive alone or on a boundary. It arrives in the middle
    /// of whatever the user is typing, possibly split across two reads, and the
    /// keystrokes either side of it must survive intact — a dropped character
    /// is a worse bug than an unanswered query.
    #[test]
    fn an_appearance_reply_interleaved_with_typing_loses_neither() {
        assert_eq!(
            decode(b"ab\x1b[?997;2ncd"),
            vec![
                InputEvent::Key(Key::char('a')),
                InputEvent::Key(Key::char('b')),
                InputEvent::Appearance(crate::appearance::Appearance::Light),
                InputEvent::Key(Key::char('c')),
                InputEvent::Key(Key::char('d')),
            ]
        );

        // And split across reads, which is how it will usually arrive: the
        // query goes out at attach and the answer races the first keystroke.
        let mut d = InputDecoder::new();
        let mut out = Vec::new();
        d.feed(b"x\x1b[?99", &mut out);
        assert_eq!(out, vec![InputEvent::Key(Key::char('x'))]);
        assert!(d.is_mid_sequence());
        d.feed(b"7;1n", &mut out);
        d.feed(b"y", &mut out);
        assert_eq!(
            out,
            vec![
                InputEvent::Key(Key::char('x')),
                InputEvent::Appearance(crate::appearance::Appearance::Dark),
                InputEvent::Key(Key::char('y')),
            ]
        );
    }

    /// The fallback's reply, in both terminators terminals use. An OSC used to
    /// decode as `Alt+]` followed by its own text as keystrokes, which is the
    /// shape of bug that makes a terminal reply look like the user typing.
    #[test]
    fn a_background_reply_decodes_to_a_colour_under_either_terminator() {
        let colour = crate::appearance::Rgb::new(0x1e, 0x1e, 0x2e);
        assert_eq!(
            decode(b"\x1b]11;rgb:1e1e/1e1e/2e2e\x1b\\"),
            vec![InputEvent::Background(colour)]
        );
        assert_eq!(decode(b"\x1b]11;rgb:1e1e/1e1e/2e2e\x07"), vec![InputEvent::Background(colour)]);
        assert_eq!(
            decode(b"a\x1b]11;rgb:ff/ff/ff\x07b"),
            vec![
                InputEvent::Key(Key::char('a')),
                InputEvent::Background(crate::appearance::Rgb::new(255, 255, 255)),
                InputEvent::Key(Key::char('b')),
            ]
        );
    }

    /// Same bargain as the CSI path: an OSC artm did not ask for belongs to
    /// whoever did, so it is forwarded byte for byte.
    #[test]
    fn an_osc_artm_did_not_ask_for_is_passed_through_rather_than_dropped() {
        let seq = b"\x1b]0;a window title\x07";
        match decode(seq).as_slice() {
            [InputEvent::Raw(bytes)] => assert_eq!(bytes, seq),
            other => panic!("expected raw passthrough, got {other:?}"),
        }
    }

    /// An unterminated OSC would otherwise swallow every keystroke after it,
    /// including the one the user would press to escape.
    #[test]
    fn a_runaway_osc_does_not_buffer_forever() {
        let long: Vec<u8> =
            b"\x1b]11;".iter().copied().chain(std::iter::repeat_n(b'1', 400)).collect();
        let evs = decode(&long);
        assert!(!evs.is_empty(), "the decoder must give up and pass the bytes on");
        assert!(matches!(evs[0], InputEvent::Raw(_)));
    }

    /// A paste containing a colour reply is a paste, not a reply. The same
    /// property `escape_sequences_inside_a_paste_are_not_interpreted` pins for
    /// keys: pasted text must not be able to tell artm what its terminal looks
    /// like.
    #[test]
    fn a_reply_inside_a_paste_is_not_interpreted() {
        assert_eq!(
            decode(b"\x1b[200~\x1b]11;rgb:ff/ff/ff\x07\x1b[?997;2n\x1b[201~"),
            vec![InputEvent::Paste(b"\x1b]11;rgb:ff/ff/ff\x07\x1b[?997;2n".to_vec())]
        );
    }

    #[test]
    fn focus_events_decode() {
        assert_eq!(decode(b"\x1b[I"), vec![InputEvent::Focus(true)]);
        assert_eq!(decode(b"\x1b[O"), vec![InputEvent::Focus(false)]);
    }

    /// A sequence artm does not know must reach the agent, not vanish.
    #[test]
    fn unrecognised_sequences_are_passed_through_rather_than_dropped() {
        let evs = decode(b"\x1b[>4;2m");
        assert_eq!(evs.len(), 1);
        match &evs[0] {
            InputEvent::Raw(bytes) => assert_eq!(bytes, b"\x1b[>4;2m"),
            other => panic!("expected raw passthrough, got {other:?}"),
        }
    }

    #[test]
    fn a_runaway_sequence_does_not_buffer_forever() {
        let long: Vec<u8> =
            b"\x1b[".iter().copied().chain(std::iter::repeat_n(b'1', 200)).collect();
        let evs = decode(&long);
        assert!(!evs.is_empty(), "the decoder must give up and pass the bytes on");
        assert!(matches!(evs[0], InputEvent::Raw(_)));
    }

    #[test]
    fn multibyte_utf8_decodes_to_one_key() {
        assert_eq!(keys("\u{4F60}".as_bytes()), vec![Key::char('\u{4F60}')]);
        assert_eq!(keys("\u{1F980}".as_bytes()), vec![Key::char('\u{1F980}')]);
        // And split across reads.
        let bytes = "\u{4F60}".as_bytes();
        let mut d = InputDecoder::new();
        let mut out = Vec::new();
        for b in bytes {
            d.feed(&[*b], &mut out);
        }
        assert_eq!(out, vec![InputEvent::Key(Key::char('\u{4F60}'))]);
    }

    #[test]
    fn invalid_utf8_is_passed_through_rather_than_replaced() {
        let evs = decode(&[0xc3, 0x28]);
        assert!(matches!(evs[0], InputEvent::Raw(_)));
    }

    #[test]
    fn encoding_roundtrips_the_keys_a_pane_needs() {
        for key in [
            Key::char('a'),
            Key::plain(KeyCode::Enter),
            Key::plain(KeyCode::Tab),
            Key::plain(KeyCode::Esc),
            Key::ctrl('c'),
            Key::plain(KeyCode::Up),
            Key::plain(KeyCode::Delete),
            Key::new(KeyCode::Tab, Mods::SHIFT),
            Key::plain(KeyCode::F(1)),
            Key::plain(KeyCode::F(5)),
        ] {
            let bytes = encode(key, false);
            assert!(!bytes.is_empty(), "{key} encoded to nothing");
            // A lone ESC is deliberately held until the chord timeout, so the
            // round trip has to flush it the way the client's timer does.
            let mut d = InputDecoder::new();
            let mut out = Vec::new();
            d.feed(&bytes, &mut out);
            d.flush_timeout(&mut out);
            let decoded: Vec<Key> = out
                .into_iter()
                .filter_map(|e| match e {
                    InputEvent::Key(k) => Some(k),
                    _ => None,
                })
                .collect();
            assert_eq!(decoded, vec![key], "{key} encoded to {bytes:?} and decoded differently");
        }
    }

    #[test]
    fn application_cursor_mode_changes_the_arrow_encoding() {
        assert_eq!(encode(Key::plain(KeyCode::Up), false), b"\x1b[A");
        assert_eq!(encode(Key::plain(KeyCode::Up), true), b"\x1bOA");
    }

    /// Why pasting matters: an agent CLI auto-submits on newline unless it knows
    /// the text was pasted.
    #[test]
    fn bracketed_paste_wraps_text_in_markers() {
        let bytes = bracketed_paste("line one\nline two");
        assert!(bytes.starts_with(PASTE_START));
        assert!(bytes.ends_with(PASTE_END));
        assert_eq!(decode(&bytes), vec![InputEvent::Paste(b"line one\nline two".to_vec())]);
    }

    #[test]
    fn a_paste_with_no_end_marker_is_capped_and_input_returns_to_normal() {
        let mut d = InputDecoder::new();
        let mut out = Vec::new();
        d.feed(PASTE_START, &mut out);
        // Exactly the cap, then a key: the cap delivers the paste, and the key
        // after it is a key again.
        d.feed(&vec![b'x'; MAX_PASTE], &mut out);
        d.feed(b"q", &mut out);
        assert_eq!(out.len(), 2, "one paste and one key");
        assert!(matches!(&out[0], InputEvent::Paste(p) if p.len() == MAX_PASTE));
        assert_eq!(out[1], InputEvent::Key(Key::char('q')));
        assert!(!d.is_mid_sequence());
    }

    #[test]
    fn an_unterminated_paste_is_delivered_when_input_goes_idle() {
        let mut d = InputDecoder::new();
        let mut out = Vec::new();
        d.feed(PASTE_START, &mut out);
        d.feed(b"half a paste", &mut out);
        assert!(out.is_empty() && d.is_mid_sequence());
        d.flush_timeout(&mut out);
        assert_eq!(out, vec![InputEvent::Paste(b"half a paste".to_vec())]);
        out.clear();
        d.feed(b"k", &mut out);
        assert_eq!(out, vec![InputEvent::Key(Key::char('k'))], "typing works again");
    }

    #[test]
    fn alt_close_bracket_times_out_into_a_key_and_the_keys_after_it_survive() {
        // `ESC ]` opens an OSC, which is also Alt+]. Before, it swallowed up to
        // 256 bytes of typing waiting for a terminator that never comes.
        let mut d = InputDecoder::new();
        let mut out = Vec::new();
        d.feed(b"\x1b]", &mut out);
        d.feed(b"ab\x1b[A", &mut out);
        assert!(out.is_empty(), "still undecided before the timeout");
        d.flush_timeout(&mut out);
        assert_eq!(
            out,
            vec![
                InputEvent::Key(Key::new(KeyCode::Char(']'), Mods::ALT)),
                InputEvent::Key(Key::char('a')),
                InputEvent::Key(Key::char('b')),
                InputEvent::Key(Key::plain(KeyCode::Up)),
            ]
        );
        assert!(!d.is_mid_sequence());

        // A lone Alt+] is a key too.
        out.clear();
        d.feed(b"\x1b]", &mut out);
        d.flush_timeout(&mut out);
        assert_eq!(out, vec![InputEvent::Key(Key::new(KeyCode::Char(']'), Mods::ALT))]);
    }

    #[test]
    fn a_terminated_osc_reply_is_not_touched_by_the_timeout() {
        let mut d = InputDecoder::new();
        let mut out = Vec::new();
        d.feed(b"\x1b]11;rgb:0000/0000/0000\x07", &mut out);
        let before = out.clone();
        assert!(!before.is_empty());
        d.flush_timeout(&mut out);
        assert_eq!(out, before, "a finished reply leaves nothing for the timeout");
    }

    #[test]
    fn an_osc_left_open_by_the_reprocessed_bytes_waits_for_the_next_timeout() {
        // The flush reprocesses each held byte once; if those bytes open
        // another OSC it is left for the next timeout, never looped on.
        let mut d = InputDecoder::new();
        let mut out = Vec::new();
        d.feed(b"\x1b]x\x1b]", &mut out);
        d.flush_timeout(&mut out);
        assert!(d.is_mid_sequence());
        d.flush_timeout(&mut out);
        assert!(!d.is_mid_sequence());
        let alt_brackets = out
            .iter()
            .filter(|e| **e == InputEvent::Key(Key::new(KeyCode::Char(']'), Mods::ALT)))
            .count();
        assert_eq!(alt_brackets, 2, "{out:?}");
    }
}
