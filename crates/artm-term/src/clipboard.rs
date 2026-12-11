//! Putting text on the user's clipboard, by OSC 52.
//!
//! Three decisions, and the first is why this module exists at all.
//!
//! - **OSC 52 rather than a clipboard library.** artm is routinely a client at
//!   the far end of an ssh connection, where there is no X display, no Wayland
//!   socket and no `pbcopy` — and where the clipboard the user means is the one
//!   on the machine in front of them. OSC 52 asks the *terminal* to set it, so
//!   it crosses ssh, screen and another multiplexer for free, and it needs
//!   nothing but the terminal artm already owns. A clipboard crate would be a
//!   dependency, a platform matrix, and wrong over ssh.
//! - **Nothing comes back.** A terminal that does not implement OSC 52 — or
//!   has it switched off, which is the default in xterm and in several others
//!   for the obvious reason that a remote program must not be able to *read*
//!   your clipboard — ignores the sequence silently. There is no reply and no
//!   error. So a caller must report what artm *did*, not that the clipboard was
//!   set: see [`Copied`].
//! - **Too much text is refused, not truncated.** The sequence is a single
//!   escape, and terminals bound how long one may be; past that bound the tail
//!   is dropped and whatever is left of the base64 is pasted as garbage, or the
//!   terminal resynchronises mid-sequence and prints the rest on the screen.
//!   Truncating to fit would be the other option and it is worse: half a
//!   command on the clipboard looks like a whole one, and the user finds out by
//!   running it. A refusal the status row names is recoverable.
//!
//! The base64 is written here rather than taken from a crate because the
//! workspace has a dependency ceiling (`scripts/check-deps.sh`) and this is
//! twenty lines against a known test vector.

/// The longest escape sequence this module will emit, in bytes.
///
/// There is no standard figure. xterm's own limit is a resource
/// (`maxStringParmLen`, 150 bytes by default for *parsing*, far more once
/// `allowC1Printable`-style limits are lifted), tmux accepts about a megabyte,
/// and several terminals sit near 100 kB. 100 000 is the figure the ecosystem
/// has settled on as "generally safe", and a selection that large is not a
/// selection anyone made with a mouse.
pub const MAX_SEQUENCE_BYTES: usize = 100_000;

/// The most text that fits in one sequence.
///
/// Derived from [`MAX_SEQUENCE_BYTES`] rather than chosen, so the two cannot
/// drift: the wrapper is `ESC ] 5 2 ; c ;` and a `BEL`, nine bytes, and base64
/// is four bytes out for every three in.
pub const MAX_BYTES: usize = ((MAX_SEQUENCE_BYTES - 9) / 4) * 3;

/// What happened when a caller asked for text to be copied.
///
/// Deliberately not a `bool` and deliberately not a `Result`: the interesting
/// outcome is "artm emitted the sequence and cannot know whether the terminal
/// obliged", which is neither success nor failure, and a caller that has to
/// write a status line needs to be able to say exactly that.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Copied {
    /// The sequence was written, carrying this many bytes of text. Whether the
    /// terminal took it is unknowable from here — nothing replies to an OSC 52
    /// — so what is reported is what artm *sent*.
    Sent(usize),
    /// Nothing was written because there was nothing to write. An empty
    /// selection must not clear a clipboard the user filled earlier.
    Nothing,
    /// Over [`MAX_BYTES`]; nothing was written. Carries what was asked for, so
    /// a caller can say how much too large it was.
    TooLarge(usize),
}

impl Copied {
    /// A line for the status row.
    ///
    /// It says what artm did and stops. "Copied" would be a claim about the
    /// terminal that nothing in this process is in a position to make.
    #[must_use]
    pub fn describe(self) -> String {
        match self {
            Self::Sent(n) => format!(
                "{n} bytes sent to the clipboard (OSC 52; nothing replies, so artm cannot \
                 confirm your terminal took it)"
            ),
            Self::Nothing => "nothing selected; the clipboard was left alone".to_owned(),
            Self::TooLarge(n) => format!(
                "{n} bytes is too much for one OSC 52 (the limit is {MAX_BYTES}); nothing was \
                 sent, because half a selection on the clipboard looks like a whole one"
            ),
        }
    }
}

/// Base64, RFC 4648 with padding.
#[must_use]
pub fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        // Widened to 24 bits with the missing bytes zero, which is what the
        // padding then stands in for.
        let b0 = u32::from(chunk[0]);
        let b1 = chunk.get(1).copied().map_or(0, u32::from);
        let b2 = chunk.get(2).copied().map_or(0, u32::from);
        let n = (b0 << 16) | (b1 << 8) | b2;
        let idx = |shift: u32| ALPHABET[((n >> shift) & 0x3f) as usize] as char;
        out.push(idx(18));
        out.push(idx(12));
        out.push(if chunk.len() > 1 { idx(6) } else { '=' });
        out.push(if chunk.len() > 2 { idx(0) } else { '=' });
    }
    out
}

/// The OSC 52 sequence that sets the clipboard to `text`, if it fits.
///
/// `c` is the selection name: the clipboard proper rather than the X primary
/// selection, because copy-on-select on a remote machine is meant to let the
/// user paste with `C-v` in whatever is in front of them.
///
/// Terminated with `BEL` rather than `ESC \`: both are legal and BEL is
/// accepted by every terminal that implements this at all, while a couple of
/// older ones mishandle the two-byte form inside a long string.
#[must_use]
pub fn osc52(text: &str) -> Option<Vec<u8>> {
    if text.is_empty() || text.len() > MAX_BYTES {
        return None;
    }
    let mut v = Vec::with_capacity(text.len().div_ceil(3) * 4 + 9);
    v.extend_from_slice(b"\x1b]52;c;");
    v.extend_from_slice(base64(text.as_bytes()).as_bytes());
    v.push(0x07);
    Some(v)
}

/// Which outcome `text` has, without building the sequence.
#[must_use]
pub const fn verdict(text: &str) -> Copied {
    if text.is_empty() {
        Copied::Nothing
    } else if text.len() > MAX_BYTES {
        Copied::TooLarge(text.len())
    } else {
        Copied::Sent(text.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// RFC 4648 section 10, verbatim. The whole reason to write an encoder
    /// rather than take one is that it can be checked against the document.
    #[test]
    fn the_encoder_matches_the_vectors_in_rfc_4648() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64(b"foob"), "Zm9vYg==");
        assert_eq!(base64(b"fooba"), "Zm9vYmE=");
        assert_eq!(base64(b"foobar"), "Zm9vYmFy");
    }

    /// The whole alphabet, including the two characters that differ between
    /// base64 and base64url — getting those wrong is the classic way a
    /// hand-written encoder passes the short vectors and corrupts real data.
    #[test]
    fn every_sextet_maps_to_its_own_character_including_plus_and_slash() {
        // 0xfb 0xff encodes the sextets 62 and 63: `+` and `/`.
        assert_eq!(base64(&[0xfb, 0xff]), "+/8=");
        let all: Vec<u8> = (0..=255u8).collect();
        let encoded = base64(&all);
        assert_eq!(encoded.len(), 344, "256 bytes is 86 groups: 344 characters with padding");
        assert!(encoded.contains('+') && encoded.contains('/'));
        assert!(encoded.is_ascii(), "base64 is ASCII or it is not base64");
    }

    /// Non-ASCII text must survive, because a shell's output is full of it and
    /// a selection is bytes rather than characters.
    #[test]
    fn utf8_is_encoded_as_its_bytes() {
        assert_eq!(base64("é".as_bytes()), "w6k=");
        assert_eq!(base64("…".as_bytes()), "4oCm");
    }

    #[test]
    fn the_sequence_is_an_osc_52_for_the_clipboard_proper() {
        let seq = osc52("hi").expect("two bytes fit");
        assert_eq!(seq, b"\x1b]52;c;aGk=\x07".to_vec());
    }

    /// An empty selection is not a request to empty the clipboard. Clicking
    /// once in a pane must not lose what the user copied a minute ago.
    #[test]
    fn empty_text_produces_no_sequence_at_all() {
        assert!(osc52("").is_none());
        assert_eq!(verdict(""), Copied::Nothing);
    }

    /// Past the limit the terminal drops the tail and pastes garbage, so artm
    /// refuses rather than emitting it. Truncating would be worse: half a
    /// command looks like a whole one.
    #[test]
    fn text_too_long_for_one_sequence_is_refused_rather_than_truncated() {
        let big = "x".repeat(MAX_BYTES + 1);
        assert!(osc52(&big).is_none(), "nothing may be emitted for a payload that cannot fit");
        assert_eq!(verdict(&big), Copied::TooLarge(MAX_BYTES + 1));
        assert!(verdict(&big).describe().contains("too much"));

        let biggest = "x".repeat(MAX_BYTES);
        let seq = osc52(&biggest).expect("exactly the limit must fit");
        assert!(
            seq.len() <= MAX_SEQUENCE_BYTES,
            "the derived limit must keep the sequence inside the budget: {} > {MAX_SEQUENCE_BYTES}",
            seq.len()
        );
    }

    /// The status line must not claim the clipboard was set: nothing replies to
    /// an OSC 52, so artm genuinely does not know.
    #[test]
    fn what_is_reported_is_what_artm_did_and_not_that_the_clipboard_was_set() {
        let line = Copied::Sent(12).describe();
        assert!(line.contains("sent"), "{line}");
        assert!(line.contains("cannot confirm"), "{line}");
        assert!(!line.contains("copied to"), "a claim about the terminal artm cannot make: {line}");
    }
}
