//! A line of text artm composed itself, with styling beside the text.
//!
//! ## Why the style is a field and not an escape sequence
//!
//! Everything artm draws that is not a pane's own content — a sidebar row, a
//! status line, an agent's transcript — is text artm wrote. Some of it contains
//! text artm did **not** write: a run's label comes from a model, a command's
//! output comes from a program, and a transcript line may be either. Those have
//! to be sanitised, because a label containing `\x1b[2J` must not be able to
//! drive a terminal.
//!
//! If styling travelled as escape sequences *inside* the string, sanitising
//! would have to strip the attacker's sequences and artm's own at the same
//! time, since they are the same bytes. That is why the client's locally
//! composed panes had no style channel at all for as long as they went through
//! a private emulator: `sanitize` removed every control character on the way
//! in, and artm's own colour went with it.
//!
//! So a span carries its text and its style side by side. Sanitising applies to
//! the text and cannot touch the style, and the two stopped being mutually
//! exclusive.
//!
//! ## And why this type is in artm-term rather than in a client
//!
//! It was in `artm`, where the sidebar needed it, and `artm-agent` then needed
//! the same thing — a second definition of "a line with colours in it" is how
//! two interfaces of one product start looking like two products. A styled line
//! is a *rendering* concept and this is the rendering crate.
//!
//! It is also the type that keeps the drawing honest about not being
//! terminal-only. A span says *bold*, *dim*, *the terminal's colour 4* — it
//! says nothing about SGR, about bytes, or about how any of that is achieved.
//! [`StyledLine::write_into`] turns spans into cells for the compositor; a renderer that
//! was not a terminal would consume the same spans and never see an escape
//! sequence. See `SPEC.md` on what is and is not bound to a terminal.

use artm_grid::{Attrs, Cell, Color};

use crate::compositor::Screen;

/// A run of text drawn in one style.
///
/// The colour is an [`artm_grid::Color`], so it may be an **SGR index** or an
/// **RGB triple**, and the choice between them is a choice rather than a
/// ceiling. An index means the user's own terminal theme picks the hue, which
/// is what a *status* wants: a closed set of states mapped onto the eight slots
/// a reader has already learned. An RGB triple is what artm's own *brand*
/// wants, because a brand is one hue and borrowing the terminal's cyan for it
/// makes artm look like whatever the terminal thinks cyan is. The hue has to be
/// readable against the background it lands on, which `artm_term::Appearance`
/// can probe rather than guess, and `artm_term::ansi` degrades RGB to the
/// 256-colour cube on a terminal with no truecolour.
///
/// [`Color::DEFAULT`] is the terminal's own foreground rather than a neutral
/// grey, which is not an omission — a grey that looks right on one background
/// is invisible on the other.
///
/// The text is **not** sanitised here. It is sanitised where it becomes cells,
/// so that there is one boundary rather than one per constructor, and so a span
/// cannot be built by a path that forgot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Span {
    pub text: String,
    pub fg: Color,
    /// Weight and emphasis. Kept separate from the colour because the project's
    /// rule is that a distinction a reader must not miss is carried by
    /// something other than a hue, and this is the other thing.
    pub attrs: Attrs,
}

impl Span {
    /// A span in the terminal's own foreground.
    pub fn plain(text: impl Into<String>) -> Self {
        Self { text: text.into(), fg: Color::DEFAULT, attrs: Attrs::empty() }
    }

    /// A span in one SGR colour index.
    pub fn fg(text: impl Into<String>, fg: u8) -> Self {
        Self { text: text.into(), fg: Color::indexed(fg), attrs: Attrs::empty() }
    }

    /// A span in any colour, index or triple.
    ///
    /// The constructor artm's own palette goes through, because a palette that
    /// picks its accent from the terminal's reported background has an RGB
    /// value to hand and no index to reduce it to.
    pub fn colour(text: impl Into<String>, fg: Color) -> Self {
        Self { text: text.into(), fg, attrs: Attrs::empty() }
    }

    /// A span in a colour that may be the terminal's own.
    pub fn maybe(text: impl Into<String>, fg: Option<u8>) -> Self {
        Self {
            text: text.into(),
            fg: fg.map_or(Color::DEFAULT, Color::indexed),
            attrs: Attrs::empty(),
        }
    }

    /// Pushed back: for text that is present but not what anybody is reading.
    ///
    /// **Reserved for genuinely disposable text.** `DIM` is one attribute and
    /// it was for a while carrying three jobs — quiet, chrome and command
    /// output — which left none of them distinguishable from the others. Chrome
    /// takes a muted *colour* instead; see `artm_agent::theme`.
    pub fn dim(text: impl Into<String>) -> Self {
        Self { text: text.into(), fg: Color::DEFAULT, attrs: Attrs::DIM }
    }

    /// Brought forward.
    pub fn bold(text: impl Into<String>) -> Self {
        Self { text: text.into(), fg: Color::DEFAULT, attrs: Attrs::BOLD }
    }

    /// This span, with attributes added.
    #[must_use]
    pub fn with(mut self, attrs: Attrs) -> Self {
        self.attrs |= attrs;
        self
    }

    /// How many characters this span contributes.
    #[must_use]
    pub fn len(&self) -> usize {
        self.text.chars().count()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    /// The cell style this span paints with.
    #[must_use]
    pub fn cell(&self) -> Cell {
        Cell { fg: self.fg, attrs: self.attrs, ..Cell::BLANK }
    }
}

/// One line of a locally composed pane or interface.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StyledLine {
    spans: Vec<Span>,
    /// Whether the whole width of the line is drawn on the selection's
    /// background, past the end of its text. A fact about the line rather
    /// than a span, because a band runs across columns no span covers, and
    /// the colour is the painter's to choose: it knows the brand and the
    /// terminal, and whoever composed the line knows neither.
    banded: bool,
}

impl StyledLine {
    #[must_use]
    pub const fn new(spans: Vec<Span>) -> Self {
        Self { spans, banded: false }
    }

    /// A whole line in the terminal's own foreground.
    pub fn plain(text: impl Into<String>) -> Self {
        Self { spans: vec![Span::plain(text)], banded: false }
    }

    /// The same line, on the selection's band or off it.
    #[must_use]
    pub const fn banded(mut self, banded: bool) -> Self {
        self.banded = banded;
        self
    }

    /// Whether this line is drawn on the selection's band.
    #[must_use]
    pub const fn is_banded(&self) -> bool {
        self.banded
    }

    #[must_use]
    pub fn spans(&self) -> &[Span] {
        &self.spans
    }

    pub fn push(&mut self, span: Span) {
        if !span.text.is_empty() {
            self.spans.push(span);
        }
    }

    /// The line as plain text, for a test or a width calculation.
    #[must_use]
    pub fn text(&self) -> String {
        self.spans.iter().map(|s| s.text.as_str()).collect()
    }

    /// How many characters wide this line is.
    #[must_use]
    pub fn len(&self) -> usize {
        self.spans.iter().map(Span::len).sum()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.spans.iter().all(Span::is_empty)
    }

    /// Write this line into a screen at `(col, row)`, clipped to its width.
    ///
    /// The one place a span's text becomes glyphs, and therefore the one place
    /// it is sanitised. See this module's header for why that boundary is
    /// singular rather than per-constructor.
    pub fn write_into(&self, screen: &mut Screen, col: u16, row: u16) {
        let mut at = col;
        for span in &self.spans {
            if at >= screen.size().cols {
                return;
            }
            let text = sanitize(&span.text);
            screen.write_str(at, row, &text, span.cell());
            // Advanced by the same measure `Screen::write_str` advances by, so
            // the next span starts where the last one stopped — a count of
            // `char`s here against a count of display columns there puts every
            // span after a wide glyph one column out.
            at = at.saturating_add(u16::try_from(display_width(&text)).unwrap_or(u16::MAX));
        }
    }
}

/// Strip what must not reach a terminal.
///
/// Control characters are **dropped, not escaped**: there is no legitimate
/// reason for one to be in a line artm composed, and what is left of a stripped
/// sequence stays visible as the text it now is. A tab becomes spaces, because
/// a tab in a composed line is a cursor movement rather than a character.
fn sanitize(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '\t' => out.push_str("    "),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

/// How many columns a string occupies, by grapheme cluster.
fn display_width(text: &str) -> usize {
    use unicode_segmentation::UnicodeSegmentation as _;
    use unicode_width::UnicodeWidthChar as _;
    text.graphemes(true)
        .map(|g| {
            let Some(base) = g.chars().find(|ch| ch.width().unwrap_or(0) > 0) else { return 0 };
            if g.contains('\u{fe0f}') {
                2
            } else if g.contains('\u{fe0e}') {
                1
            } else {
                base.width().unwrap_or(0)
            }
        })
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;
    use artm_core::Size;

    fn screen() -> Screen {
        Screen::new(Size::new(20, 2))
    }

    fn row_text(screen: &Screen, row: u16) -> String {
        (0..screen.size().cols)
            .filter_map(|c| screen.get(c, row))
            .map(|c| c.text.as_char().unwrap_or(' '))
            .collect::<String>()
            .trim_end()
            .to_owned()
    }

    #[test]
    fn spans_are_written_one_after_another() {
        let line =
            StyledLine::new(vec![Span::fg("> ", 4), Span::plain("hello "), Span::dim("world")]);
        let mut s = screen();
        line.write_into(&mut s, 0, 0);
        assert_eq!(row_text(&s, 0), "> hello world");
        assert_eq!(line.text(), "> hello world");
        assert_eq!(line.len(), 13);
    }

    /// The property the whole module exists for: artm's own styling survives
    /// while text from somewhere else is stripped of anything that steers a
    /// terminal.
    #[test]
    fn a_control_sequence_in_the_text_is_stripped_and_the_style_survives() {
        let line = StyledLine::new(vec![Span::fg("be\x1b[2Jfore\x07", 2)]);
        let mut s = screen();
        line.write_into(&mut s, 0, 0);
        assert_eq!(row_text(&s, 0), "be[2Jfore", "the escape byte goes, the text stays");
        let cell = s.get(0, 0).expect("a cell");
        assert_eq!(cell.fg.as_indexed(), Some(2), "and artm's own colour is untouched");
    }

    #[test]
    fn attributes_reach_the_cells() {
        let line = StyledLine::new(vec![Span::bold("B"), Span::dim("d")]);
        let mut s = screen();
        line.write_into(&mut s, 0, 0);
        assert!(s.get(0, 0).expect("cell").attrs.contains(Attrs::BOLD));
        assert!(s.get(1, 0).expect("cell").attrs.contains(Attrs::DIM));
    }

    /// A span after a double-width glyph has to start where the last one
    /// stopped, in columns and not in characters.
    #[test]
    fn a_span_after_a_wide_glyph_starts_in_the_right_column() {
        let line = StyledLine::new(vec![Span::plain("字"), Span::fg("x", 1)]);
        let mut s = screen();
        line.write_into(&mut s, 0, 0);
        assert!(s.get(1, 0).expect("cell").text.is_spacer(), "the wide glyph took two columns");
        assert_eq!(
            s.get(2, 0).expect("cell").fg.as_indexed(),
            Some(1),
            "and the next span is past it"
        );
    }

    /// Nothing may be written past the edge, at any width.
    #[test]
    fn a_line_longer_than_the_screen_is_clipped_rather_than_wrapped() {
        let line = StyledLine::new(vec![Span::plain("x".repeat(100))]);
        let mut s = screen();
        line.write_into(&mut s, 0, 0);
        assert_eq!(row_text(&s, 0).chars().count(), 20);
        assert_eq!(row_text(&s, 1), "", "and nothing wrapped onto the next row");
    }

    #[test]
    fn an_empty_span_is_not_pushed() {
        let mut line = StyledLine::default();
        line.push(Span::plain(""));
        assert!(line.is_empty());
        line.push(Span::plain("x"));
        assert_eq!(line.spans().len(), 1);
    }
}
