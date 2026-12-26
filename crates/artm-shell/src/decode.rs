//! The one place terminal bytes are interpreted.
//!
//! A shell's output stream carries three things artm cares about, interleaved:
//! ordinary text, artm's own OSC 133 marks, and evidence that the command is
//! drawing rather than printing. All three are recovered in a single pass,
//! because they have to be: the mark that opens a turn's output and the first
//! byte of that output can arrive in the same `read`, so a design that finds
//! marks in one pass and text in another cannot say which came first.
//!
//! This is also the only escape-sequence parser in the crate. `artm-grid` parses
//! the same bytes for rendering, which is unavoidable — it is emulating a
//! terminal and artm is reading a transcript — but within artm-shell there is
//! exactly one state machine, so there is nothing to drift.

use crate::framing::{Framing, Mark};

/// What the decoder found, in stream order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event {
    /// A byte of text. Control bytes that affect layout (`\n`, `\r`, `\t`,
    /// backspace) are passed through as themselves; the rest are dropped here.
    Text(u8),
    /// One of artm's own marks.
    Mark(Mark),
    /// The command moved the cursor absolutely or erased a region, so its byte
    /// stream is not a transcript of what it printed.
    Positioning,
    /// The command entered the alternate screen. From here its bytes are a
    /// redraw and mean nothing in order.
    AltScreen,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum St {
    Text,
    Esc,
    Csi,
    /// Inside an OSC string, accumulating the payload.
    Osc,
    /// Saw ESC inside a string: `\` ends it, anything else resumes.
    StrEsc,
    /// Inside DCS/SOS/PM/APC, which artm has no use for.
    Dcs,
    /// A two-byte escape whose second byte is a charset designator.
    EscInter,
}

/// Caps on how much of a malformed sequence is accumulated before giving up.
/// A runaway escape must not swallow the rest of the stream, nor grow a buffer.
const MAX_CSI: usize = 32;
const MAX_OSC: usize = 512;

/// CAN and SUB cancel whatever sequence is in progress (ECMA-48 § 8.3.6, 8.3.148).
const CAN: u8 = 0x18;
const SUB: u8 = 0x1a;

/// The stream decoder. One per shell, living as long as the shell does.
#[derive(Debug)]
pub struct Decoder {
    st: St,
    csi: Vec<u8>,
    osc: Vec<u8>,
    framing: Option<Framing>,
}

impl Decoder {
    /// With framing, artm's marks are recognised. Without it, every OSC is
    /// simply discarded — which is what the pure capture tests want.
    #[must_use]
    pub fn new(framing: Option<Framing>) -> Self {
        Self {
            st: St::Text,
            csi: Vec::with_capacity(MAX_CSI),
            osc: Vec::with_capacity(64),
            framing,
        }
    }

    /// Decode a chunk, calling `out` for each event in order.
    ///
    /// Chunk boundaries are arbitrary: the daemon reads whatever the kernel has.
    /// Every sequence must therefore survive being cut at any byte, which is
    /// what the state living in `self` rather than in a local is for.
    pub fn feed(&mut self, bytes: &[u8], out: &mut impl FnMut(Event)) {
        for &b in bytes {
            self.byte(b, out);
        }
    }

    fn byte(&mut self, b: u8, out: &mut impl FnMut(Event)) {
        match self.st {
            St::Text => match b {
                0x1b => self.st = St::Esc,
                // Layout-bearing controls go through as themselves.
                b'\n' | b'\r' | b'\t' | 0x08 => out(Event::Text(b)),
                // The rest carry no text. A NUL or a BEL in a model's context
                // is pure noise.
                0x00..=0x1f | 0x7f => {}
                _ => out(Event::Text(b)),
            },
            St::Esc => {
                self.st = match b {
                    // A nested ESC restarts the sequence rather than ending it.
                    0x1b => St::Esc,
                    b'[' => {
                        self.csi.clear();
                        St::Csi
                    }
                    b']' => {
                        self.osc.clear();
                        St::Osc
                    }
                    b'P' | b'X' | b'^' | b'_' => St::Dcs,
                    b'(' | b')' | b'*' | b'+' | b'-' | b'.' | b'/' | b'%' | b'#' | b' ' => {
                        St::EscInter
                    }
                    _ => St::Text,
                };
            }
            St::EscInter => self.st = St::Text,
            St::Csi => {
                if matches!(b, CAN | SUB) {
                    self.st = St::Text;
                } else if b == 0x1b {
                    // An ESC mid-CSI abandons it and starts a new sequence.
                    self.st = St::Esc;
                } else if (0x40..=0x7e).contains(&b) {
                    self.classify_csi(b, out);
                    self.st = St::Text;
                } else {
                    if self.csi.len() < MAX_CSI {
                        self.csi.push(b);
                    } else {
                        // Give up rather than consume the stream forever.
                        self.st = St::Text;
                    }
                }
            }
            St::Osc => match b {
                0x07 => {
                    self.finish_osc(out);
                    self.st = St::Text;
                }
                0x1b => self.st = St::StrEsc,
                CAN | SUB => self.abort_string(),
                _ => {
                    if self.osc.len() < MAX_OSC {
                        self.osc.push(b);
                    }
                }
            },
            St::Dcs => match b {
                0x07 => self.st = St::Text,
                0x1b => self.st = St::StrEsc,
                CAN | SUB => self.abort_string(),
                _ => {}
            },
            St::StrEsc => {
                if b == b'\\' {
                    self.finish_osc(out);
                    self.st = St::Text;
                } else {
                    // An ESC that is not the start of ST ends the string
                    // unfinished and begins a new sequence, as it does in a
                    // real terminal. Resuming the string instead meant one
                    // unterminated OSC swallowed every byte after it --
                    // including the mark that ends the turn.
                    self.abort_string();
                    self.st = St::Esc;
                    self.byte(b, out);
                }
            }
        }
    }

    /// Drop a string that never reached its terminator. Nothing in it is acted
    /// on: an unterminated mark is not a mark.
    fn abort_string(&mut self) {
        self.osc.clear();
        self.st = St::Text;
    }

    fn finish_osc(&mut self, out: &mut impl FnMut(Event)) {
        if let Some(f) = &self.framing
            && let Some(m) = f.parse_osc(&self.osc)
        {
            out(Event::Mark(m));
        }
        self.osc.clear();
    }

    fn classify_csi(&mut self, final_byte: u8, out: &mut impl FnMut(Event)) {
        match final_byte {
            // Absolute positioning.
            b'H' | b'f' => out(Event::Positioning),
            // Erase. `CSI K` with no parameter is a progress bar clearing the
            // rest of its own line -- ordinary, and not worth degrading
            // confidence over, or `Medium` would mean nothing.
            b'J' | b'K' => {
                if !(self.csi.is_empty() || self.csi == b"0") {
                    out(Event::Positioning);
                }
            }
            // Relative motion.
            b'A' | b'B' | b'C' | b'D' | b'E' | b'F' | b'd' | b'G' | b'`' => {
                out(Event::Positioning);
            }
            b'h' => {
                if let Some(rest) = self.csi.strip_prefix(b"?") {
                    for num in rest.split(|&c| c == b';') {
                        if matches!(num, b"1049" | b"1047" | b"47") {
                            out(Event::AltScreen);
                        }
                    }
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::framing::{ShellNonce, TurnSeq};

    const N: &str = "0123456789abcdef0123456789abcdef";

    fn collect(framing: Option<Framing>, chunks: &[&[u8]]) -> Vec<Event> {
        let mut d = Decoder::new(framing);
        let mut v = Vec::new();
        for c in chunks {
            d.feed(c, &mut |e| v.push(e));
        }
        v
    }

    fn text_of(events: &[Event]) -> String {
        let b: Vec<u8> = events
            .iter()
            .filter_map(|e| match e {
                Event::Text(b) => Some(*b),
                _ => None,
            })
            .collect();
        String::from_utf8_lossy(&b).into_owned()
    }

    fn framing() -> Option<Framing> {
        Some(Framing::new(ShellNonce::for_test(N)))
    }

    #[test]
    fn a_mark_and_the_text_after_it_arrive_in_order() {
        // The ordering this whole module exists for: the mark that opens a
        // turn and the first byte of its output can share one read.
        let input = format!("\x1b]133;C;artm={N}:7\x07hello\n");
        let events = collect(framing(), &[input.as_bytes()]);
        assert_eq!(events[0], Event::Mark(Mark::OutputStart { seq: TurnSeq(7) }));
        assert_eq!(events[1], Event::Text(b'h'));
        assert_eq!(text_of(&events), "hello\n");
    }

    #[test]
    fn marks_are_recognised_at_any_chunk_boundary() {
        let input = format!("a\x1b]133;D;0;artm={N}:1\x07b");
        let bytes = input.as_bytes();
        for split in 1..bytes.len() {
            let (l, r) = bytes.split_at(split);
            let events = collect(framing(), &[l, r]);
            assert!(
                events.contains(&Event::Mark(Mark::OutputEnd { seq: TurnSeq(1), exit: 0 })),
                "lost the mark when split at {split}"
            );
            assert_eq!(text_of(&events), "ab", "split at {split}");
        }
    }

    #[test]
    fn somebody_elses_osc_133_is_not_a_mark() {
        let events = collect(framing(), &[b"a\x1b]133;A\x07b"]);
        assert!(!events.iter().any(|e| matches!(e, Event::Mark(_))));
        assert_eq!(text_of(&events), "ab");
    }

    #[test]
    fn without_framing_every_osc_is_simply_discarded() {
        let events = collect(None, &[format!("a\x1b]133;A;artm={N}\x07b").as_bytes()]);
        assert!(!events.iter().any(|e| matches!(e, Event::Mark(_))));
        assert_eq!(text_of(&events), "ab");
    }

    #[test]
    fn an_osc_terminated_by_st_is_handled() {
        let input = format!("a\x1b]133;C;artm={N}:2\x1b\\b");
        let events = collect(framing(), &[input.as_bytes()]);
        assert!(events.contains(&Event::Mark(Mark::OutputStart { seq: TurnSeq(2) })));
        assert_eq!(text_of(&events), "ab");
    }

    #[test]
    fn colour_produces_no_positioning_events() {
        let events = collect(framing(), &[b"\x1b[31mred\x1b[0m"]);
        assert!(!events.iter().any(|e| matches!(e, Event::Positioning)));
        assert_eq!(text_of(&events), "red");
    }

    #[test]
    fn a_bare_erase_to_end_of_line_is_not_positioning() {
        // What a progress bar does to tidy up after itself.
        let events = collect(framing(), &[b"50%\r\x1b[K100%"]);
        assert!(!events.iter().any(|e| matches!(e, Event::Positioning)));
    }

    #[test]
    fn absolute_cursor_motion_is_positioning() {
        let events = collect(framing(), &[b"\x1b[2;5Hx"]);
        assert!(events.contains(&Event::Positioning));
    }

    #[test]
    fn a_parameterised_erase_is_positioning() {
        let events = collect(framing(), &[b"\x1b[2Jx"]);
        assert!(events.contains(&Event::Positioning));
    }

    #[test]
    fn entering_the_alt_screen_is_reported() {
        let events = collect(framing(), &[b"\x1b[?1049hredraw"]);
        assert!(events.contains(&Event::AltScreen));
    }

    #[test]
    fn layout_controls_survive_and_the_rest_are_dropped() {
        let events = collect(framing(), &[b"a\x00b\x07c\x7fd\te\nf\rg\x08h"]);
        assert_eq!(text_of(&events), "abcd\te\nf\rg\x08h");
    }

    #[test]
    fn a_runaway_csi_does_not_swallow_the_stream() {
        let mut input = b"a\x1b[".to_vec();
        input.extend(std::iter::repeat_n(b'1', 200));
        input.extend_from_slice(b"b");
        let events = collect(framing(), &[&input]);
        assert!(text_of(&events).contains('b'), "recovered");
    }

    #[test]
    fn a_runaway_osc_does_not_grow_without_bound() {
        let mut input = b"a\x1b]".to_vec();
        input.extend(std::iter::repeat_n(b'x', 10_000));
        input.extend_from_slice(b"\x07b");
        let events = collect(framing(), &[&input]);
        assert_eq!(text_of(&events), "ab");
    }

    #[test]
    fn an_escape_inside_an_osc_ends_it_and_starts_a_new_sequence() {
        // As a real terminal does. `ESC t` is a complete two-byte escape, so
        // what follows it is text again.
        let events = collect(framing(), &[b"a\x1b]0;ti\x1btle\x07b"]);
        assert_eq!(text_of(&events), "aleb");
    }

    #[test]
    fn an_unterminated_osc_does_not_swallow_the_mark_that_ends_the_turn() {
        // A command printed `ESC ] 0;title` and never terminated it. The next
        // ESC is the start of artm's own end mark, which must still be seen,
        // and so must the text after it.
        let d = format!("\x1b]133;D;0;artm={N}:4\x07");
        for split in [None, Some(3), Some(9)] {
            let input = format!("out\x1b]0;half a title{d}after");
            let bytes = input.as_bytes();
            let chunks: Vec<&[u8]> = match split {
                None => vec![bytes],
                Some(n) => vec![&bytes[..n], &bytes[n..]],
            };
            let events = collect(framing(), &chunks);
            assert!(
                events.contains(&Event::Mark(Mark::OutputEnd { seq: TurnSeq(4), exit: 0 })),
                "split {split:?}: {events:?}"
            );
            assert_eq!(text_of(&events), "outafter", "split {split:?}");
        }
    }

    #[test]
    fn can_and_sub_abort_a_string_or_a_csi() {
        for cancel in [0x18u8, 0x1a] {
            let mut input = b"a\x1b]0;title".to_vec();
            input.push(cancel);
            input.extend_from_slice(b"b\x1b[12");
            input.push(cancel);
            input.extend_from_slice(b"c\x1bPdcs");
            input.push(cancel);
            input.extend_from_slice(b"d");
            let events = collect(framing(), &[&input]);
            assert_eq!(text_of(&events), "abcd", "cancel {cancel:#x}");
        }
    }

    #[test]
    fn an_escape_inside_a_csi_starts_a_new_sequence() {
        let events = collect(framing(), &[b"a\x1b[12\x1b[2Jb"]);
        assert_eq!(text_of(&events), "ab");
        assert!(events.contains(&Event::Positioning), "the second CSI was parsed: {events:?}");
    }
}
