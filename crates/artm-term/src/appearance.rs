//! Asking the terminal whether it is light or dark.
//!
//! artm's own rule — stated in three SPECs — is that *a distinction a reader
//! must not miss is a glyph, not a colour, because a user in a light terminal
//! cannot see the colour.* The rule is sound and the premise behind it had
//! never been checked: nothing in this workspace had ever asked which kind of
//! terminal it was in. This module asks.
//!
//! There are two questions and they are not the same question:
//!
//! 1. **The terminal's own answer.** `CSI ? 996 n` asks, and a terminal that
//!    implements the DEC private mode 2031 family replies `CSI ? 997 ; 1 n` for
//!    dark or `CSI ? 997 ; 2 n` for light. `CSI ? 2031 h` subscribes to the
//!    *same* reply being pushed unasked whenever the user changes their theme,
//!    which is the only way to notice that a terminal went light at 18:00.
//! 2. **What the background colour implies.** `OSC 11 ; ? ST` asks for the
//!    background colour, which far more terminals answer, and a relative
//!    luminance over it decides. This is a fallback and is labelled as one:
//!    it is an inference from a colour, not a report of an intent.
//!
//! > **A terminal that answers nothing is [`Appearance::Unknown`].** Guessing
//! > `Dark` is how a user in a light terminal gets an interface they cannot
//! > read, and the guess is invisible — it looks exactly like a terminal that
//! > answered. `Unknown` is the honest third answer, and it is the one that
//! > lets a caller pick a palette that works either way rather than one that
//! > works in the half of the world it assumed.
//!
//! The replies are parsed by [`crate::input::InputDecoder`], with everything
//! else the terminal sends. This module owns the sequences, the luminance and
//! the precedence between the two answers; it does not own a second, private
//! reader of the terminal's input.

/// Which kind of terminal this is.
///
/// Three-valued on purpose. See the module docs: the third value is the point.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Appearance {
    /// Light text on a dark background.
    Dark,
    /// Dark text on a light background.
    Light,
    /// The terminal did not say, and nothing has been inferred. A caller must
    /// choose something that reads on both.
    #[default]
    Unknown,
}

impl Appearance {
    /// Whether an answer was actually obtained.
    #[must_use]
    pub const fn is_known(self) -> bool {
        !matches!(self, Self::Unknown)
    }
}

impl std::fmt::Display for Appearance {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Dark => "dark",
            Self::Light => "light",
            Self::Unknown => "unknown",
        })
    }
}

/// A background colour the terminal reported, reduced to eight bits a channel.
///
/// OSC 11 answers in up to sixteen bits a channel and the extra bits decide
/// nothing here — the luminance of `1e1e/1e1e/2e2e` and of `1e/1e/2e` are the
/// same number to five decimal places — so they are scaled down at the parse
/// rather than carried through a calculation that cannot use them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rgb {
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

impl Rgb {
    #[must_use]
    pub const fn new(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b }
    }
}

/// Subscribe to unsolicited appearance reports (DEC private mode 2031).
///
/// Part of [`crate::AnsiBackend::enter_sequences`], and undone by
/// `TtyGuard`'s leave sequences. This crate takes **one** entry on the
/// terminal's mode stack and gives it back: a multiplexer that died in a way
/// its `Drop` did not cover must not leave a terminal pushing theme-change
/// reports at a shell that will read them as keystrokes.
pub const SUBSCRIBE: &[u8] = b"\x1b[?2031h";

/// Stop the unsolicited reports. Written by `TtyGuard`'s leave sequences.
pub const UNSUBSCRIBE: &[u8] = b"\x1b[?2031l";

/// Ask the terminal outright (DEC private mode 996, a DSR).
pub const QUERY: &[u8] = b"\x1b[?996n";

/// Ask for the background colour, for the luminance fallback.
///
/// ST-terminated rather than BEL-terminated: this is a *query*, and the
/// terminal chooses the terminator of its reply regardless. The BEL form is
/// for `OSC 52`, where some terminals honour only that — see
/// [`crate::clipboard`].
pub const BACKGROUND_QUERY: &[u8] = b"\x1b]11;?\x1b\\";

/// The relative luminance of an sRGB colour, per WCAG 2.
///
/// **The one implementation in this workspace, deliberately.** The review that
/// prompted this module notes that the reference project carries three
/// independent copies of this arithmetic; three copies of a constant-laden
/// formula are three chances for one of them to drift, and the drift is
/// invisible because each copy looks right in isolation. Everything here that
/// needs a luminance calls this.
///
/// Channels are linearised before weighting, which is the step that is usually
/// skipped: a plain weighted sum of the sRGB bytes answers a different question
/// and answers it wrongly for saturated colours.
#[must_use]
pub fn relative_luminance(colour: Rgb) -> f64 {
    fn linearise(channel: u8) -> f64 {
        let c = f64::from(channel) / 255.0;
        if c <= 0.040_45 { c / 12.92 } else { ((c + 0.055) / 1.055).powf(2.4) }
    }
    0.2126 * linearise(colour.r) + 0.7152 * linearise(colour.g) + 0.0722 * linearise(colour.b)
}

/// The luminance at which black text and white text are equally readable.
///
/// Not a round number and not a guess. WCAG's contrast ratio between a
/// luminance `L` and white is `1.05 / (L + 0.05)`, and between `L` and black is
/// `(L + 0.05) / 0.05`. Those are equal when `(L + 0.05)^2 = 1.05 * 0.05`, so
/// `L = sqrt(0.0525) - 0.05`, which is this number.
///
/// Choosing the crossover rather than `0.5` matters because it is the decision
/// a caller is actually making. "Is this terminal light?" is not a question
/// about the midpoint of a scale; it is the question "does dark text read on
/// this background, or light text?", and that has an exact answer.
pub const LIGHT_THRESHOLD: f64 = 0.179_128_784_747_792;

impl Appearance {
    /// Infer an appearance from a reported background colour.
    ///
    /// The fallback path, for the many terminals that answer `OSC 11` and not
    /// `CSI ? 996 n`. Never returns [`Self::Unknown`]: a colour that arrived is
    /// an answer to *something*, and the caller learns from
    /// [`AppearanceProbe::is_authoritative`] that it was inferred rather than
    /// reported.
    #[must_use]
    pub fn from_background(colour: Rgb) -> Self {
        if relative_luminance(colour) > LIGHT_THRESHOLD { Self::Light } else { Self::Dark }
    }
}

/// Parse the parameters of a `CSI ? … n` reply into an appearance.
///
/// `params` is everything between the `?` and the final `n`, so `"997;1"` for
/// a dark terminal. Returns `None` for any other report in that space — there
/// are several, and a `CSI ? 997 ; 3 n` from a future terminal must reach the
/// pane as bytes rather than being rounded to the nearest thing this code
/// knows.
#[must_use]
pub fn parse_report(params: &str) -> Option<Appearance> {
    let value = params.strip_prefix("997;")?;
    match value {
        "1" => Some(Appearance::Dark),
        "2" => Some(Appearance::Light),
        _ => None,
    }
}

/// Parse the body of an `OSC 11` reply into a colour.
///
/// `body` is everything after `OSC`, with the terminator already stripped, so
/// `"11;rgb:1e1e/1e1e/2e2e"`. Both the `rgb:` form every terminal that answers
/// at all uses and the `#rrggbb` form a few use are accepted; anything else is
/// `None` and the bytes pass through untouched.
#[must_use]
pub fn parse_background(body: &str) -> Option<Rgb> {
    let spec = body.strip_prefix("11;")?;

    if let Some(hex) = spec.strip_prefix('#') {
        // `#rgb`, `#rrggbb`, `#rrrgggbbb`, `#rrrrggggbbbb`: a fixed width per
        // channel, which is what distinguishes this form from `rgb:`.
        if hex.len() % 3 != 0 || hex.is_empty() {
            return None;
        }
        let width = hex.len() / 3;
        let mut channels = [0_u8; 3];
        for (i, channel) in channels.iter_mut().enumerate() {
            *channel = scale_channel(hex.get(i * width..(i + 1) * width)?)?;
        }
        return Some(Rgb::new(channels[0], channels[1], channels[2]));
    }

    let rest = spec.strip_prefix("rgb:")?;
    let mut parts = rest.split('/');
    let r = scale_channel(parts.next()?)?;
    let g = scale_channel(parts.next()?)?;
    let b = scale_channel(parts.next()?)?;
    if parts.next().is_some() {
        return None;
    }
    Some(Rgb::new(r, g, b))
}

/// One hex channel of one to four digits, scaled to eight bits.
///
/// Scaling by repetition rather than by truncation: `f` means full intensity in
/// a one-digit channel, and truncating `ffff` to its top byte happens to be
/// right while truncating `f` to `0xf0` is not. Dividing by the field's own
/// maximum is the only form that is right at both ends.
fn scale_channel(digits: &str) -> Option<u8> {
    if digits.is_empty() || digits.len() > 4 || !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let value = u32::from_str_radix(digits, 16).ok()?;
    let max = (1_u32 << (4 * u32::try_from(digits.len()).ok()?)) - 1;
    u8::try_from(value * 255 / max).ok()
}

/// What the terminal has said about its appearance so far.
///
/// Holds the precedence between the two answers, which has to live somewhere
/// and must not live in the decoder: the decoder's job is to say what arrived,
/// and *which arrival wins* is a policy.
///
/// A report from the terminal beats an inference from its background colour,
/// permanently and in either order of arrival. The two queries are sent
/// together rather than the second being held back until the first times out —
/// one round trip instead of two, and no timer — so an inference routinely
/// arrives first from a terminal that was going to answer properly a
/// millisecond later. A probe that let the newest answer win would therefore
/// flicker on exactly the terminals that are best at this.
///
/// The exception is a *later* report, which is the whole reason to subscribe to
/// mode 2031: a user who switches their terminal to light at dusk sends a
/// second authoritative report, and it replaces the first.
#[derive(Debug, Clone, Copy, Default)]
pub struct AppearanceProbe {
    reported: Option<Appearance>,
    inferred: Option<Appearance>,
    background: Option<Rgb>,
}

impl AppearanceProbe {
    #[must_use]
    pub const fn new() -> Self {
        Self { reported: None, inferred: None, background: None }
    }

    /// Take account of one decoded event.
    ///
    /// Anything that is not an appearance report or a background colour is
    /// ignored, so a caller may hand this its whole event stream rather than
    /// filtering first — which is what keeps the appearance out of the
    /// decoder's business and the decoder out of the appearance's.
    pub fn observe(&mut self, event: &crate::input::InputEvent) {
        match event {
            crate::input::InputEvent::Appearance(appearance) => {
                self.reported = Some(*appearance);
            }
            crate::input::InputEvent::Background(colour) => {
                self.background = Some(*colour);
                self.inferred = Some(Appearance::from_background(*colour));
            }
            _ => {}
        }
    }

    /// The best answer available, or [`Appearance::Unknown`].
    #[must_use]
    pub fn appearance(&self) -> Appearance {
        self.reported.or(self.inferred).unwrap_or(Appearance::Unknown)
    }

    /// Whether [`Self::appearance`] is the terminal's own report rather than an
    /// inference from its background colour.
    ///
    /// A caller that wants to offer "artm thinks this terminal is light" versus
    /// "this terminal says it is light" needs the difference, and a caller that
    /// does not can ignore it.
    #[must_use]
    pub const fn is_authoritative(&self) -> bool {
        self.reported.is_some()
    }

    /// The background colour the terminal reported, if it reported one.
    ///
    /// Kept rather than only its luminance because the first real caller — a
    /// palette — wants the colour itself: a theme that blends with the user's
    /// background needs the background, not a verdict about it.
    #[must_use]
    pub const fn background(&self) -> Option<Rgb> {
        self.background
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input::{InputDecoder, InputEvent};

    fn decode(bytes: &[u8]) -> Vec<InputEvent> {
        let mut d = InputDecoder::new();
        let mut out = Vec::new();
        d.feed(bytes, &mut out);
        out
    }

    /// The whole mechanism in one line each: these two byte strings are what a
    /// terminal sends, and getting either backwards inverts the interface for
    /// everyone using the other kind of terminal.
    #[test]
    fn both_appearance_replies_parse_to_the_appearance_they_name() {
        assert_eq!(parse_report("997;1"), Some(Appearance::Dark));
        assert_eq!(parse_report("997;2"), Some(Appearance::Light));
    }

    /// A report artm has not heard of must reach the pane as bytes rather than
    /// being rounded to whichever of two answers is nearest.
    #[test]
    fn an_unknown_report_in_the_same_space_is_not_guessed_at() {
        assert_eq!(parse_report("997;3"), None);
        assert_eq!(parse_report("996;1"), None);
        assert_eq!(parse_report("6"), None, "a cursor position report is not an appearance");
    }

    /// The honest third answer. Defaulting to `Dark` is invisible when it is
    /// wrong -- it looks exactly like a terminal that answered -- and the
    /// person it is wrong for cannot read the result.
    #[test]
    fn a_terminal_that_answers_nothing_is_unknown_rather_than_dark() {
        let mut probe = AppearanceProbe::new();
        for bytes in [&b"hello"[..], b"\x1b[A", b"\x1b[<0;10;5M", b"\x1b[200~x\x1b[201~"] {
            for event in decode(bytes) {
                probe.observe(&event);
            }
        }
        assert_eq!(probe.appearance(), Appearance::Unknown);
        assert!(!probe.appearance().is_known());
        assert!(!probe.is_authoritative());
        assert_eq!(probe.background(), None);
        assert_eq!(
            Appearance::default(),
            Appearance::Unknown,
            "and the default must be the honest answer too, or a struct literal \
             reintroduces the guess"
        );
    }

    /// Both ends of the luminance fallback, which is the path most terminals
    /// will actually take: far more of them answer OSC 11 than answer
    /// `CSI ? 996 n`.
    #[test]
    fn the_luminance_fallback_decides_both_ends_correctly() {
        assert_eq!(Appearance::from_background(Rgb::new(0, 0, 0)), Appearance::Dark);
        assert_eq!(Appearance::from_background(Rgb::new(255, 255, 255)), Appearance::Light);
        // The two backgrounds most terminals actually ship with.
        assert_eq!(Appearance::from_background(Rgb::new(0x1e, 0x1e, 0x2e)), Appearance::Dark);
        assert_eq!(Appearance::from_background(Rgb::new(0xef, 0xf1, 0xf5)), Appearance::Light);
        // A saturated colour is where a weighted sum of the raw sRGB bytes
        // gives a different answer from a real luminance, so it is worth
        // pinning: pure green is bright enough to take dark text.
        assert_eq!(Appearance::from_background(Rgb::new(0, 255, 0)), Appearance::Light);
        assert_eq!(Appearance::from_background(Rgb::new(0, 0, 255)), Appearance::Dark);
    }

    /// Near the threshold, where an off-by-one in the linearisation shows up
    /// and nowhere else does. The crossover is where black text and white text
    /// are equally readable, so the two greys either side of it are the two
    /// backgrounds that must disagree.
    #[test]
    fn the_luminance_fallback_splits_the_greys_either_side_of_the_threshold() {
        let below = Rgb::new(117, 117, 117);
        let above = Rgb::new(118, 118, 118);
        assert!(
            relative_luminance(below) < LIGHT_THRESHOLD,
            "grey 117 sits below the crossover: {}",
            relative_luminance(below)
        );
        assert!(
            relative_luminance(above) > LIGHT_THRESHOLD,
            "grey 118 sits above the crossover: {}",
            relative_luminance(above)
        );
        assert_eq!(Appearance::from_background(below), Appearance::Dark);
        assert_eq!(Appearance::from_background(above), Appearance::Light);

        // And the threshold is the crossover it claims to be, rather than a
        // number somebody liked: at it, the contrast against white and the
        // contrast against black are the same.
        let against_white = 1.05 / (LIGHT_THRESHOLD + 0.05);
        let against_black = (LIGHT_THRESHOLD + 0.05) / 0.05;
        assert!((against_white - against_black).abs() < 1e-9, "{against_white} vs {against_black}");
    }

    /// Luminance is monotonic in brightness, which is the one property every
    /// caller will assume and which a mistyped coefficient breaks.
    #[test]
    fn luminance_rises_with_brightness() {
        let mut last = -1.0;
        for v in 0..=255_u8 {
            let l = relative_luminance(Rgb::new(v, v, v));
            assert!(l > last, "grey {v} is not brighter than grey {}", v.saturating_sub(1));
            last = l;
        }
        assert!((relative_luminance(Rgb::new(255, 255, 255)) - 1.0).abs() < 1e-9);
        assert!(relative_luminance(Rgb::new(0, 0, 0)).abs() < 1e-12);
    }

    #[test]
    fn a_background_reply_parses_in_the_forms_terminals_send_it() {
        assert_eq!(parse_background("11;rgb:1e1e/1e1e/2e2e"), Some(Rgb::new(0x1e, 0x1e, 0x2e)));
        assert_eq!(parse_background("11;rgb:00/00/00"), Some(Rgb::new(0, 0, 0)));
        assert_eq!(parse_background("11;rgb:ffff/ffff/ffff"), Some(Rgb::new(255, 255, 255)));
        assert_eq!(parse_background("11;#ff0000"), Some(Rgb::new(255, 0, 0)));
        // A one-digit channel means full intensity, which truncation gets wrong.
        assert_eq!(parse_background("11;rgb:f/f/f"), Some(Rgb::new(255, 255, 255)));
        // Not ours, or malformed: the bytes belong to whoever asked.
        assert_eq!(parse_background("10;rgb:0/0/0"), None, "OSC 10 is the foreground");
        assert_eq!(parse_background("11;rgb:0/0"), None);
        assert_eq!(parse_background("11;rgb:0/0/0/0"), None);
        assert_eq!(parse_background("11;hsl:0/0/0"), None);
        assert_eq!(parse_background("11;rgb:zz/00/00"), None);
    }

    /// A terminal's own report outranks an inference from its colour, in
    /// whichever order they arrive -- and they arrive in either order, because
    /// both queries go out together.
    #[test]
    fn a_report_outranks_an_inference_in_either_order() {
        let light_background = InputEvent::Background(Rgb::new(255, 255, 255));
        let dark_report = InputEvent::Appearance(Appearance::Dark);

        let mut colour_first = AppearanceProbe::new();
        colour_first.observe(&light_background);
        assert_eq!(colour_first.appearance(), Appearance::Light);
        assert!(!colour_first.is_authoritative(), "a colour is an inference");
        colour_first.observe(&dark_report);
        assert_eq!(colour_first.appearance(), Appearance::Dark);
        assert!(colour_first.is_authoritative());

        let mut report_first = AppearanceProbe::new();
        report_first.observe(&dark_report);
        report_first.observe(&light_background);
        assert_eq!(
            report_first.appearance(),
            Appearance::Dark,
            "a later inference must not overwrite the terminal's own answer"
        );
        assert_eq!(
            report_first.background(),
            Some(Rgb::new(255, 255, 255)),
            "but the colour itself is still worth keeping, for a palette that blends"
        );
    }

    /// The reason to subscribe to mode 2031 at all: the answer can change while
    /// artm is running, and a second report replaces the first.
    #[test]
    fn a_later_report_replaces_an_earlier_one() {
        let mut probe = AppearanceProbe::new();
        probe.observe(&InputEvent::Appearance(Appearance::Dark));
        probe.observe(&InputEvent::Appearance(Appearance::Light));
        assert_eq!(probe.appearance(), Appearance::Light);
    }

    /// The sequences are the interface to the terminal, so they are pinned.
    /// A typo here is a query no terminal answers, which is indistinguishable
    /// from a terminal that does not implement the protocol.
    #[test]
    fn the_queries_are_the_sequences_the_protocol_specifies() {
        assert_eq!(QUERY, b"\x1b[?996n");
        assert_eq!(SUBSCRIBE, b"\x1b[?2031h");
        assert_eq!(UNSUBSCRIBE, b"\x1b[?2031l");
        assert_eq!(BACKGROUND_QUERY, b"\x1b]11;?\x1b\\");
    }
}
