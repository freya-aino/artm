//! artm's own colours, and the rule that stops them being load-bearing.
//!
//! ## The rule
//!
//! **Every distinction a reader must not miss is a glyph. Colour only ever
//! agrees with a glyph that is already there.** A user on a terminal artm
//! cannot see the colours of — a Linux VT, a pipe, a colour-blind reader, a
//! light theme where half a dark palette vanishes — must lose nothing but
//! polish. So `✓` and `✗` are different characters before they are different
//! hues, and the test that asserts a transcript's meaning asserts it on
//! [`artm_term::StyledLine::text`], which has no colour in it at all.
//!
//! That is why this module is a table of *reinforcements* rather than a theme.
//! Nothing here is the only carrier of anything.
//!
//! ## What the rule does **not** say
//!
//! It does not say *colour is only ever a hint on one glyph*, and for a while
//! this module was read that way: [`Palette::entry_colour`] tinted the marker
//! in column zero and the whole entry beside it stayed the terminal's default
//! foreground, so a transcript had colour in two columns and a grey wall
//! everywhere else. The review in `SPEC.md`'s *visual identity* section calls
//! that the stricter reading and retires it. Colouring an entry's **text** in
//! the same hue as its marker adds no carrier — the glyph still carries the
//! distinction, and stripping the colour still leaves the transcript whole —
//! so [`Palette::entry_text`] exists beside `entry_colour` and the two agree
//! by construction.
//!
//! ## Indices, triples, and which role gets which
//!
//! A colour here is an [`artm_grid::Color`], so it may be an SGR **index** or
//! an **RGB triple**. The split is not arbitrary:
//!
//! - **A state takes an index.** `success`, `failure`, `attention` and the
//!   entry roles map onto a closed set the reader has already learned from
//!   every other program on their terminal, and the right hue for *green means
//!   done* is whatever green their theme says. artm supplies the slot and not
//!   the colour. The two indices that bite are known and avoided: bright yellow
//!   (11) is unreadable on white, so the attention colour is 3; grey (8)
//!   vanishes on both.
//! - **The brand takes a triple.** [`Palette::accent`] is artm speaking as
//!   itself — the wordmark, the prompt, the session block, the branch it is
//!   writing to — and a brand is one hue. Borrowing the terminal's cyan makes
//!   artm look like whatever that terminal thinks cyan is, which is to say
//!   like nothing. The hue is picked from the terminal's *reported background*
//!   ([`artm_term::Appearance`]), so it is chosen against the background it
//!   actually lands on rather than guessed at, and it falls back to index 6 on
//!   a terminal that reports nothing or cannot draw a triple.
//!
//! That fallback is the whole of the old "no bright range, no grey" rule's
//! surviving content: the constraint was never the index set, it was
//! readability against a background artm can now probe.
//!
//! ## Quiet is not chrome
//!
//! `DIM` used to carry three jobs at once — the pane divider on every row,
//! every status token, menu summaries, placeholders and filler — which left
//! none of them tellable from the others. [`Palette::chrome`] is the muted
//! accent-family colour the *structure* is drawn in (dividers, separators,
//! rules), and `DIM` is now reserved for text that is genuinely disposable.
//! Where there is no truecolour to spend, `chrome` resolves to the terminal's
//! own foreground plus [`Palette::chrome_attrs`], which is `DIM` — exactly the
//! behaviour that was there before, as the fallback it should always have
//! been.

use artm_grid::{Attrs, Color};
use artm_term::{Appearance, Span};

use crate::chat::Entry;

/// Which glyph vocabulary to spell the interface with.
///
/// The companion to [`Palette`], and the more important of the two. Colour is
/// reinforcement; a glyph is the distinction itself, so a terminal that cannot
/// draw a guillemet has to be given something that still tells a reader who
/// spoke. `artm_core::TaskState` already draws this distinction with `glyph`
/// and `ascii_glyph`; this is the same idea for everything else artm spells.
///
/// It is a struct over one `bool` rather than a bare `bool` passed around, so
/// that the fallbacks live in one place and a test can walk all of them — which
/// is what caught the rules and the output rail being Unicode-only after the
/// ASCII path had supposedly been handled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Glyphs {
    unicode: bool,
}

impl Glyphs {
    #[must_use]
    pub const fn new(unicode: bool) -> Self {
        Self { unicode }
    }

    #[must_use]
    pub const fn unicode(self) -> bool {
        self.unicode
    }

    /// The rail a command's output hangs behind.
    #[must_use]
    pub const fn rail(self) -> &'static str {
        if self.unicode { "  \u{2502} " } else { "  | " }
    }

    /// One cell of a horizontal rule.
    #[must_use]
    pub const fn rule(self) -> &'static str {
        if self.unicode { "\u{2500}" } else { "-" }
    }

    /// The wordmark's bar.
    #[must_use]
    pub const fn mark(self) -> &'static str {
        if self.unicode { "\u{258c}" } else { "|" }
    }

    /// The composer's prompt.
    #[must_use]
    pub const fn prompt(self) -> &'static str {
        if self.unicode { "\u{203a} " } else { "> " }
    }

    /// The mark on the command the menu would accept.
    ///
    /// Two columns, the same two every other menu row spends on its indent, so
    /// the names stay in one column whether or not a row is the selected one.
    #[must_use]
    pub const fn select(self) -> &'static str {
        if self.unicode { "\u{25b8} " } else { "> " }
    }

    /// The pane's left edge: one column of vertical rule.
    ///
    /// A rule rather than blank columns, because the pane is a different
    /// *surface* from the transcript and not a wide margin of it. Two spaces
    /// read as a gap in the prose; a line reads as an edge.
    #[must_use]
    pub const fn divider(self) -> &'static str {
        if self.unicode { "\u{2502}" } else { "|" }
    }

    /// The separator between status-row tokens.
    #[must_use]
    pub const fn separator(self) -> &'static str {
        if self.unicode { " \u{b7} " } else { " | " }
    }

    /// A command that exited 0, beside it. The same pair a finish and a stop
    /// use, so "ended well" and "ended badly" have one spelling each.
    #[must_use]
    pub const fn ok(self) -> &'static str {
        if self.unicode { "\u{2713}" } else { "+" }
    }

    /// A command that did not.
    #[must_use]
    pub const fn failed(self) -> &'static str {
        if self.unicode { "\u{2717}" } else { "!" }
    }

    /// The elision marker's leader.
    #[must_use]
    pub const fn ellipsis(self) -> &'static str {
        if self.unicode { "\u{2026}" } else { "..." }
    }

    /// The frames of the working spinner, in order.
    ///
    /// **The one thing on the screen that moves.** A state row that said
    /// `working` and sat still is indistinguishable from a state row that has
    /// stopped being updated, and *waiting on you* — the state the whole
    /// product exists to surface — had to be found by re-reading a word. A
    /// spinner is found by its motion, from across a room, without reading
    /// anything.
    ///
    /// Braille where there is Unicode, because every frame is one column wide
    /// and they differ by a dot rather than by a shape, so the row does not
    /// jitter. The ASCII stand-ins are the four spokes, which are also one
    /// column and also only differ in the middle.
    #[must_use]
    pub const fn spinner(self) -> &'static [&'static str] {
        if self.unicode {
            &[
                "\u{280b}", "\u{2819}", "\u{2839}", "\u{2838}", "\u{283c}", "\u{2834}", "\u{2826}",
                "\u{2827}", "\u{2807}", "\u{280f}",
            ]
        } else {
            &["|", "/", "-", "\\"]
        }
    }

    /// One frame of the spinner, for a tick count.
    ///
    /// Indexed rather than stepped, so the animation is a pure function of the
    /// frame counter and nothing has to be kept in step with the draw.
    #[must_use]
    pub fn spinner_frame(self, tick: u64) -> &'static str {
        let frames = self.spinner();
        frames[usize::try_from(tick % frames.len() as u64).unwrap_or(0)]
    }

    /// The corners and edges of a box, clockwise from the top left.
    ///
    /// For the opening session block, which is the one place artm draws a
    /// closed shape. A header row of three spans has no edges, and four regions
    /// of a screen with no edges between them bleed into one another; a box
    /// says *this is a page* in the one gesture that needs no words.
    #[must_use]
    pub const fn box_parts(self) -> BoxParts {
        if self.unicode {
            BoxParts {
                top_left: "\u{256d}",
                top_right: "\u{256e}",
                bottom_left: "\u{2570}",
                bottom_right: "\u{256f}",
                horizontal: "\u{2500}",
                vertical: "\u{2502}",
            }
        } else {
            BoxParts {
                top_left: "+",
                top_right: "+",
                bottom_left: "+",
                bottom_right: "+",
                horizontal: "-",
                vertical: "|",
            }
        }
    }

    /// A vendor's readiness mark: ready, needs no key, waiting on one.
    #[must_use]
    pub const fn vendor_marks(self) -> (&'static str, &'static str, &'static str) {
        if self.unicode { ("\u{25cf}", "\u{25d0}", "\u{25cb}") } else { ("*", "o", "-") }
    }

    /// Who an entry came from, in one column.
    #[must_use]
    pub const fn marker(self, entry: &Entry) -> char {
        if self.unicode { entry.marker() } else { entry.ascii_marker() }
    }
}

impl Default for Glyphs {
    /// Unicode. The same default `TermCaps::minimal` takes, and for the same
    /// reason: a terminal that cannot draw these is rare, and assuming it
    /// cannot would ship the ASCII fallback to everybody.
    fn default() -> Self {
        Self { unicode: true }
    }
}

/// The parts of a box, for the opening session block.
///
/// A struct rather than a tuple because six `&str` in a row is six chances to
/// put the bottom-left corner where the top-right one goes, and the compiler
/// cannot tell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BoxParts {
    pub top_left: &'static str,
    pub top_right: &'static str,
    pub bottom_left: &'static str,
    pub bottom_right: &'static str,
    pub horizontal: &'static str,
    pub vertical: &'static str,
}

/// artm's brand hue, for a terminal whose background is **dark**.
///
/// A teal, which is where the accent already was in spirit — index 6 is cyan —
/// pulled off the terminal's guess and onto one value. Light enough to clear
/// 4.5:1 against black and saturated enough not to read as grey beside the
/// status colours, which is the pair of constraints
/// `the_brand_accent_is_readable_on_the_background_it_was_chosen_for` checks
/// rather than trusts.
const ACCENT_ON_DARK: Color = Color::rgb(0x45, 0xC3, 0xB0);

/// And for a **light** one. The same hue, taken down until it clears 4.5:1
/// against white — a teal that reads on black is a teal that disappears on
/// paper, which is the specific failure the old "no bright range" rule was a
/// blunt guard against.
const ACCENT_ON_LIGHT: Color = Color::rgb(0x0A, 0x6B, 0x5E);

/// The muted member of the accent's family, for structure, on a dark
/// background. Quiet enough to sit under the text on every row of the pane
/// divider and still be a *colour* rather than an absence.
const CHROME_ON_DARK: Color = Color::rgb(0x3E, 0x6B, 0x66);

/// And on a light one.
const CHROME_ON_LIGHT: Color = Color::rgb(0x6D, 0x95, 0x8F);

/// The colour vocabulary: a brand hue, and a slot per state.
///
/// A struct rather than a set of constants so a test can assert a property of
/// the whole palette — that no two roles collide, that the states are still
/// indices, that the brand reads against the background it was picked for —
/// rather than of each colour one at a time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Palette {
    /// artm speaking as itself: the wordmark, the prompt, the session block,
    /// the branch it is writing to. **The one hue artm chooses rather than
    /// borrows**, and therefore the one it must not spend on everything — a hue
    /// used for everything identifies nothing, which is why the status note,
    /// the pane headings and the menu names no longer take it.
    pub accent: Color,
    /// Structure: the pane divider and its section headings, the output rail,
    /// the rules, the status separators and the status row's quiet figures. The
    /// accent's family, muted.
    ///
    /// Read with [`Self::chrome_attrs`], which carries the `DIM` this falls
    /// back to when there is no truecolour to spend.
    pub chrome: Color,
    /// What [`Self::chrome`] needs alongside it to be quiet. Empty when
    /// `chrome` is a real colour; `DIM` when it is the terminal's own
    /// foreground standing in for one.
    pub chrome_attrs: Attrs,
    /// What the person typed.
    pub you: Color,
    /// A command the agent ran.
    pub command: Color,
    /// A question. The state the whole product exists to surface.
    pub attention: Color,
    /// A finish.
    pub success: Color,
    /// A failure, a stop, a refusal.
    pub failure: Color,
    /// An elision marker: a fact about what is missing.
    pub elision: Color,
}

impl Default for Palette {
    /// The palette for a terminal that has told artm nothing.
    ///
    /// Indices throughout, the accent included: `Appearance::Unknown` is the
    /// honest third answer and a caller holding it must pick something that
    /// reads either way, which is what the terminal's own cyan is.
    fn default() -> Self {
        Self::new(Appearance::Unknown, false)
    }
}

impl Palette {
    /// The palette for a terminal, as it has described itself.
    ///
    /// `appearance` is what [`artm_term::AppearanceProbe`] has learned — from
    /// the terminal's own answer, or inferred from the background colour it
    /// reported — and `truecolor` is whether a triple can be drawn at all.
    /// Either of them coming back empty-handed costs the brand hue and nothing
    /// else: every state keeps its index, so the interface is the same
    /// interface with the terminal's cyan where artm's teal would have been.
    #[must_use]
    pub fn new(appearance: Appearance, truecolor: bool) -> Self {
        let (accent, chrome, chrome_attrs) = match (truecolor, appearance) {
            (true, Appearance::Dark) => (ACCENT_ON_DARK, CHROME_ON_DARK, Attrs::empty()),
            (true, Appearance::Light) => (ACCENT_ON_LIGHT, CHROME_ON_LIGHT, Attrs::empty()),
            // Cyan, and the terminal's own cyan: distinct from every state
            // colour below, which is what makes artm's own chrome recognisably
            // not a status. The structure colour goes back to being the
            // terminal's foreground, dimmed, which is the one thing that cannot
            // clash with its own background.
            _ => (Color::indexed(6), Color::DEFAULT, Attrs::DIM),
        };
        Self {
            accent,
            chrome,
            chrome_attrs,
            // Blue.
            you: Color::indexed(4),
            // Magenta, so a command does not read as a success or a warning
            // before its result is known.
            command: Color::indexed(5),
            // Yellow, and deliberately 3 rather than bright 11: see the module
            // header. This is the one colour whose readability is a
            // requirement rather than a preference.
            attention: Color::indexed(3),
            success: Color::indexed(2),
            failure: Color::indexed(1),
            // The same yellow as attention, because an elision is the same kind
            // of fact: something you need to know that is easy to read past.
            elision: Color::indexed(3),
        }
    }

    /// A span of structure: a divider, a separator, a rule.
    ///
    /// The one place [`Self::chrome`] and [`Self::chrome_attrs`] are put
    /// together, so a caller cannot take the colour and forget the attribute it
    /// needs on the terminals where the colour is not there.
    #[must_use]
    pub fn chrome_span(self, text: impl Into<String>) -> Span {
        Span::colour(text, self.chrome).with(self.chrome_attrs)
    }

    /// The colour an entry's marker is drawn in.
    ///
    /// `Color::DEFAULT` for the model's own prose, which is the bulk of a
    /// transcript and should be the terminal's own foreground: colouring the
    /// common case leaves nothing for the uncommon one to stand out against.
    #[must_use]
    pub const fn entry_colour(self, entry: &Entry) -> Color {
        match entry {
            Entry::You { .. } => self.you,
            Entry::Said { .. } | Entry::Note { .. } => Color::DEFAULT,
            Entry::Ran { .. } => self.command,
            Entry::Asked { .. } => self.attention,
            Entry::Done { .. } => self.success,
            Entry::Stopped { .. } => self.failure,
        }
    }

    /// The colour an entry's **text** is drawn in.
    ///
    /// The correction the review asked for, and the reason it is a second
    /// method rather than a reuse of [`Self::entry_colour`]: they agree on
    /// every kind that has a hue at all, and differ on the two that must stay
    /// the terminal's own foreground whatever their marker does.
    ///
    /// - **The model's prose** is the bulk of the transcript. Colouring it
    ///   would leave nothing for the rest to stand out against, which is the
    ///   argument `entry_colour` already makes.
    /// - **A note** is artm's own aside. It used to take the accent on its
    ///   marker; the accent is now one hue spent on the brand, and an aside is
    ///   the definition of disposable text, so a note is dim and nothing else.
    #[must_use]
    pub const fn entry_text(self, entry: &Entry) -> Color {
        match entry {
            Entry::Said { .. } | Entry::Note { .. } => Color::DEFAULT,
            _ => self.entry_colour(entry),
        }
    }

    /// The colour a task state is drawn in on the status row.
    #[must_use]
    pub const fn state_colour(self, state: artm_core::TaskState) -> Color {
        use artm_core::TaskState;
        match state {
            TaskState::AwaitingInput => self.attention,
            TaskState::Finished => self.success,
            TaskState::Failed => self.failure,
            TaskState::Stalled => self.elision,
            // Working, Starting, Unknown and anything else: the terminal's own
            // foreground. A run that is simply getting on with it does not need
            // a colour — it has the spinner, which is the thing a colour here
            // would be competing with — and spending one would devalue the
            // three above.
            _ => Color::DEFAULT,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use artm_core::TaskState;
    use artm_term::Rgb;

    /// One of every kind of entry.
    fn every_kind() -> Vec<Entry> {
        vec![
            Entry::You { text: String::new() },
            Entry::Said { text: String::new() },
            Entry::Ran { command: String::new(), outcome: String::new(), failed: false },
            Entry::Asked { question: String::new() },
            Entry::Done { summary: String::new() },
            Entry::Stopped { reason: String::new() },
            Entry::Note { text: String::new() },
        ]
    }

    /// Every palette a terminal can land on, so a property asserted below is
    /// asserted of all of them rather than of the fallback alone.
    fn every_palette() -> Vec<(String, Palette)> {
        let mut out = Vec::new();
        for truecolor in [true, false] {
            for appearance in [Appearance::Dark, Appearance::Light, Appearance::Unknown] {
                out.push((
                    format!("truecolor={truecolor} appearance={appearance}"),
                    Palette::new(appearance, truecolor),
                ));
            }
        }
        out
    }

    /// Two roles sharing a colour is two things a reader cannot tell apart by
    /// the one channel colour provides. `elision` and `attention` share
    /// deliberately and are excused by name.
    #[test]
    fn no_two_roles_share_a_colour_except_the_pair_that_means_to() {
        for (what, p) in every_palette() {
            let roles = [p.accent, p.you, p.command, p.attention, p.success, p.failure];
            let unique: std::collections::HashSet<Color> = roles.iter().copied().collect();
            assert_eq!(unique.len(), roles.len(), "{what}: {roles:?}");
            assert_eq!(p.elision, p.attention, "{what}: the one deliberate sharing");
        }
    }

    /// **The state slots are still indices, and the two that bite are still
    /// avoided.** This is what survives of the retired "nothing in the bright
    /// range, nothing grey" rules: they were never about the index set, they
    /// were about readability on a background artm could not see. A state maps
    /// onto a closed set the reader already knows, so its hue is still the
    /// terminal's to choose — and bright yellow on white and grey on anything
    /// are still the two ways that goes wrong.
    #[test]
    fn every_state_slot_is_an_index_the_terminals_own_theme_supplies() {
        for (what, p) in every_palette() {
            for (name, colour) in [
                ("you", p.you),
                ("command", p.command),
                ("attention", p.attention),
                ("success", p.success),
                ("failure", p.failure),
                ("elision", p.elision),
            ] {
                let index =
                    colour.as_indexed().unwrap_or_else(|| panic!("{what}: {name} is {colour:?}"));
                assert!(index < 8, "{what}: {name} = {index} is in the bright range");
                assert_ne!(index, 7, "{what}: the foreground colour is not a role");
            }
        }
    }

    /// **The brand is a triple where there is one to spend, and an index where
    /// there is not.** The retired rule said the palette may not leave the
    /// eight indices at all; the rule that replaced it says the brand hue is
    /// chosen against the background the terminal reported, and falls back
    /// rather than guessing when nothing was reported.
    #[test]
    fn the_brand_accent_is_a_triple_only_where_one_can_be_chosen_safely() {
        assert_eq!(Palette::new(Appearance::Dark, true).accent.as_rgb(), Some((0x45, 0xC3, 0xB0)),);
        assert_eq!(Palette::new(Appearance::Light, true).accent.as_rgb(), Some((0x0A, 0x6B, 0x5E)),);
        for (what, p) in [
            ("no truecolour", Palette::new(Appearance::Dark, false)),
            ("nothing reported", Palette::new(Appearance::Unknown, true)),
            ("neither", Palette::default()),
        ] {
            assert_eq!(p.accent.as_indexed(), Some(6), "{what} keeps the terminal's own cyan");
            assert!(p.chrome.is_default(), "{what}: and its structure colour");
            assert_eq!(p.chrome_attrs, Attrs::DIM, "{what}: dimmed, as it always was");
        }
    }

    /// The readability the index rules were a blunt guard for, checked
    /// directly: WCAG 4.5:1 against the background each value was picked for.
    ///
    /// This is the test that makes an RGB accent safe where "avoid the bright
    /// range" was a proxy for it. A future change to either hue has to clear
    /// the same bar rather than look right to whoever changed it.
    #[test]
    fn the_brand_accent_is_readable_on_the_background_it_was_chosen_for() {
        fn contrast(a: (u8, u8, u8), b: Rgb) -> f64 {
            let la = artm_term::relative_luminance(Rgb::new(a.0, a.1, a.2));
            let lb = artm_term::relative_luminance(b);
            let (hi, lo) = if la > lb { (la, lb) } else { (lb, la) };
            (hi + 0.05) / (lo + 0.05)
        }
        let black = Rgb::new(0, 0, 0);
        let white = Rgb::new(255, 255, 255);

        let dark = Palette::new(Appearance::Dark, true).accent.as_rgb().expect("a triple");
        let light = Palette::new(Appearance::Light, true).accent.as_rgb().expect("a triple");
        assert!(contrast(dark, black) >= 4.5, "{:.2}", contrast(dark, black));
        assert!(contrast(light, white) >= 4.5, "{:.2}", contrast(light, white));

        // And the muted member of the family stays a *structure* colour: quiet
        // enough not to compete with text, loud enough to be seen at all. 3:1
        // is WCAG's bar for a graphical object, which is what a divider is.
        for (bg, appearance) in [(black, Appearance::Dark), (white, Appearance::Light)] {
            let chrome = Palette::new(appearance, true).chrome.as_rgb().expect("a triple");
            let ratio = contrast(chrome, bg);
            assert!(ratio >= 3.0, "{appearance}: chrome is {ratio:.2} against its background");
            assert!(ratio < 7.0, "{appearance}: chrome is {ratio:.2} and is not quiet");
        }
    }

    /// The model's prose is the bulk of a transcript and must not be coloured,
    /// or there is nothing for the rest to stand out against.
    #[test]
    fn the_models_prose_takes_the_terminals_own_foreground() {
        let p = Palette::default();
        assert!(p.entry_colour(&Entry::Said { text: String::new() }).is_default());
        assert!(p.entry_text(&Entry::Said { text: String::new() }).is_default());
        assert!(!p.entry_colour(&Entry::Asked { question: String::new() }).is_default());
    }

    /// Only the three states a user has to act on get a colour.
    #[test]
    fn a_run_that_is_merely_working_spends_no_colour() {
        let p = Palette::default();
        assert!(p.state_colour(TaskState::Working).is_default());
        assert!(p.state_colour(TaskState::Starting).is_default());
        assert_eq!(p.state_colour(TaskState::AwaitingInput), p.attention);
        assert_eq!(p.state_colour(TaskState::Failed), p.failure);
        assert_eq!(p.state_colour(TaskState::Finished), p.success);
    }

    /// The fallback that was missing until the ASCII test caught it: every
    /// glyph artm spells has a stand-in, and none of the stand-ins is
    /// non-ASCII.
    #[test]
    fn every_glyph_has_an_ascii_stand_in() {
        let g = Glyphs::new(false);
        let (a, b, c) = g.vendor_marks();
        let b_ = g.box_parts();
        let mut all: Vec<String> = [
            g.rail(),
            g.rule(),
            g.mark(),
            g.prompt(),
            g.select(),
            g.divider(),
            g.separator(),
            g.ellipsis(),
            a,
            b,
            c,
            b_.top_left,
            b_.top_right,
            b_.bottom_left,
            b_.bottom_right,
            b_.horizontal,
            b_.vertical,
        ]
        .into_iter()
        .map(ToOwned::to_owned)
        .collect();
        all.extend(g.spinner().iter().map(|f| (*f).to_owned()));
        all.extend(every_kind().iter().map(|e| g.marker(e).to_string()));
        for text in all {
            assert!(text.is_ascii(), "{text:?} is not drawable without Unicode");
        }
    }

    /// And the stand-ins stay distinguishable from one another, which is the
    /// property a fallback is most likely to quietly lose.
    #[test]
    fn the_ascii_markers_are_still_all_different() {
        let g = Glyphs::new(false);
        let marks: std::collections::BTreeSet<char> =
            every_kind().iter().map(|e| g.marker(e)).collect();
        assert_eq!(marks.len(), every_kind().len(), "two kinds share a stand-in: {marks:?}");
    }

    /// The rule the whole module is a footnote to: every entry kind is a
    /// different glyph before it is a different colour.
    #[test]
    fn every_entry_kind_is_distinguishable_with_colour_stripped() {
        let markers: std::collections::BTreeSet<char> =
            every_kind().iter().map(Entry::marker).collect();
        assert_eq!(markers.len(), every_kind().len(), "two kinds share a glyph: {markers:?}");
    }
}
