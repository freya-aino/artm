//! artm's own colour, shared by everything that draws as artm.
//!
//! artm borrows the terminal's palette for every *state*, because "green means
//! done" should be whatever green the reader's theme says. The brand is the one
//! exception: one hue artm chooses rather than borrows, so the multiplexer and
//! the agent look like one product. It lived in `artm-agent`'s theme alone for a
//! while, and the multiplexer drew its frames in the terminal's blue and grey,
//! which made the two halves of artm look like two programs.
//!
//! The hue is picked from the terminal's *reported background*
//! ([`Appearance`]), so it is chosen against the background it actually lands
//! on. A terminal that reports nothing, or cannot draw a triple, gets the
//! terminal's own cyan and a dimmed foreground: exactly what was there before
//! the brand existed.

use artm_grid::{Attrs, Color};

use crate::Appearance;

/// The brand hue on a **dark** background.
///
/// A teal, light enough to clear 4.5:1 against black and saturated enough not
/// to read as grey beside the status colours.
pub const ACCENT_ON_DARK: Color = Color::rgb(0x45, 0xC3, 0xB0);

/// The brand hue on a **light** background: the same hue taken down until it
/// clears 4.5:1 against white.
pub const ACCENT_ON_LIGHT: Color = Color::rgb(0x0A, 0x6B, 0x5E);

/// The muted member of the accent's family, for structure, on a dark
/// background. Quiet enough to sit on every row of a divider and still be a
/// colour rather than an absence.
pub const CHROME_ON_DARK: Color = Color::rgb(0x3E, 0x6B, 0x66);

/// And on a light one.
pub const CHROME_ON_LIGHT: Color = Color::rgb(0x6D, 0x95, 0x8F);

/// The selected row's background on a dark terminal: a step up from a dark
/// background, toward the accent's blue-green rather than toward grey.
pub const BAND_ON_DARK: Color = Color::rgb(0x2A, 0x31, 0x40);

/// The selected row's background on a light terminal: a step down, in the
/// same family.
pub const BAND_ON_LIGHT: Color = Color::rgb(0xDC, 0xE6, 0xE2);

/// artm's brand, for one terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Brand {
    /// artm speaking as itself: the wordmark, the focused frame, the prompt.
    /// One hue, so it must not be spent on everything.
    pub accent: Color,
    /// Structure: dividers, unfocused frames, rules. The accent's family,
    /// muted. Read with [`Self::chrome_attrs`].
    pub chrome: Color,
    /// What [`Self::chrome`] needs beside it to be quiet: empty when `chrome`
    /// is a real colour, `DIM` when it is the terminal's own foreground
    /// standing in for one.
    pub chrome_attrs: Attrs,
    /// The background of a selected row, or `None` where artm cannot pick
    /// one that is sure to read: a terminal that cannot draw a triple, or one
    /// that has not said how dark it is. A background is the one colour a
    /// wrong guess makes *unreadable* rather than merely ugly, so it is never
    /// guessed; a selection is still marked by its edge without it.
    pub band: Option<Color>,
}

impl Brand {
    /// The brand for a terminal, as it has described itself.
    ///
    /// Either answer coming back empty-handed costs the brand hue and nothing
    /// else: the terminal's cyan stands in for the accent, and its dimmed
    /// foreground for the chrome.
    #[must_use]
    pub const fn new(appearance: Appearance, truecolor: bool) -> Self {
        match (truecolor, appearance) {
            (true, Appearance::Dark) => Self {
                accent: ACCENT_ON_DARK,
                chrome: CHROME_ON_DARK,
                chrome_attrs: Attrs::empty(),
                band: Some(BAND_ON_DARK),
            },
            (true, Appearance::Light) => Self {
                accent: ACCENT_ON_LIGHT,
                chrome: CHROME_ON_LIGHT,
                chrome_attrs: Attrs::empty(),
                band: Some(BAND_ON_LIGHT),
            },
            _ => Self {
                accent: Color::indexed(6),
                chrome: Color::DEFAULT,
                chrome_attrs: Attrs::DIM,
                band: None,
            },
        }
    }
}

impl Default for Brand {
    /// The brand for a terminal that has told artm nothing.
    fn default() -> Self {
        Self::new(Appearance::Unknown, false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_terminal_that_can_draw_a_triple_and_says_how_dark_it_is_gets_the_teal() {
        let dark = Brand::new(Appearance::Dark, true);
        assert_eq!(dark.accent.as_rgb(), Some((0x45, 0xC3, 0xB0)));
        assert_eq!(dark.chrome.as_rgb(), Some((0x3E, 0x6B, 0x66)));
        assert!(dark.chrome_attrs.is_empty());
        assert_eq!(dark.band, Some(BAND_ON_DARK));
        let light = Brand::new(Appearance::Light, true);
        assert_eq!(light.accent.as_rgb(), Some((0x0A, 0x6B, 0x5E)));
        assert_eq!(light.band, Some(BAND_ON_LIGHT));
    }

    #[test]
    fn a_terminal_that_says_nothing_keeps_its_own_cyan_and_a_dimmed_foreground() {
        for b in [
            Brand::new(Appearance::Unknown, true),
            Brand::new(Appearance::Dark, false),
            Brand::default(),
        ] {
            assert_eq!(b.accent, Color::indexed(6));
            assert_eq!(b.chrome, Color::DEFAULT);
            assert_eq!(b.chrome_attrs, Attrs::DIM);
            assert_eq!(b.band, None, "a background is never guessed");
        }
    }
}
