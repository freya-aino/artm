//! What a colour index looks like, so a picture can show what a terminal would.
//!
//! artm's own chrome is drawn in **indexed** colours on purpose — the status
//! table in `artm::status` is SGR indices, so the user's terminal theme supplies
//! the hues and artm never fights it. That is the right decision and it makes
//! this module necessary: to draw a picture of a frame, something has to choose
//! the hues the terminal would have chosen, and the choice is a fiction either
//! way.
//!
//! So there are two, and they are named after what they are: `xterm` is the
//! palette almost every terminal ships as its default, on a near-black
//! background; `light` is the same sixteen hues as a light terminal renders
//! them, on a near-white one. Rendering both is the point — the workspace's
//! rule is that a distinction a reader must not miss is a different glyph and
//! not a dimmer colour, and the fastest way to check that rule is honoured is to
//! look at the light rendering, where half the dark palette disappears.
//!
//! The 256-colour cube is computed rather than tabulated, because it is defined
//! arithmetically and a 256-row table would be 256 chances to typo a hue.

/// Which fiction about the terminal's colours to draw with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Theme {
    /// A dark terminal with the usual xterm palette.
    Dark,
    /// A light terminal. The same indices, the hues a light theme gives them.
    Light,
}

impl Theme {
    /// Parse a `--theme` argument.
    pub(crate) fn parse(s: &str) -> Result<Self, String> {
        match s {
            "dark" => Ok(Self::Dark),
            "light" => Ok(Self::Light),
            other => Err(format!("unknown theme {other:?}: expected dark or light")),
        }
    }

    /// What a program drawing into this terminal would learn if it asked.
    ///
    /// The scenes drive the real `artm_agent::Ui`, and that interface now picks
    /// its brand accent from the terminal's reported background — so a scene
    /// that did not answer would be rendered with the no-answer fallback and
    /// the pictures would show an interface nobody gets. This is the same
    /// fiction the rest of this type is: a `--theme` is a claim about what kind
    /// of terminal the picture is of.
    #[must_use]
    pub(crate) const fn appearance(self) -> artm_term::Appearance {
        match self {
            Self::Dark => artm_term::Appearance::Dark,
            Self::Light => artm_term::Appearance::Light,
        }
    }

    /// The default background: what an unstyled cell is drawn on.
    #[must_use]
    pub(crate) const fn background(self) -> (u8, u8, u8) {
        match self {
            // Not pure black: a real terminal almost never is, and pure black
            // hides the difference between "artm drew nothing" and "artm drew
            // black", which is a difference worth seeing in a picture.
            Self::Dark => (0x16, 0x18, 0x1d),
            Self::Light => (0xfa, 0xfa, 0xf7),
        }
    }

    /// The default foreground: what a cell with no colour of its own draws in.
    #[must_use]
    pub(crate) const fn foreground(self) -> (u8, u8, u8) {
        match self {
            Self::Dark => (0xd0, 0xd4, 0xdc),
            Self::Light => (0x24, 0x26, 0x2b),
        }
    }

    /// One of the 256 indices, as this theme renders it.
    #[must_use]
    pub(crate) fn indexed(self, i: u8) -> (u8, u8, u8) {
        match i {
            0..=15 => self.base16(i),
            16..=231 => {
                // A 6x6x6 cube. The levels are not evenly spaced: 0 then 95,
                // and 40 apart after that, which is xterm's own definition.
                let n = u32::from(i) - 16;
                let level = |v: u32| -> u8 {
                    let steps = [0u8, 95, 135, 175, 215, 255];
                    steps[(v % 6) as usize]
                };
                (level(n / 36), level(n / 6), level(n))
            }
            // Twenty-four greys from 8 to 238, ten apart.
            _ => {
                let v = 8 + (u32::from(i) - 232) * 10;
                let v = u8::try_from(v).unwrap_or(238);
                (v, v, v)
            }
        }
    }

    /// The sixteen that themes actually disagree about.
    ///
    /// The bright half of a dark palette is the half that stops working on a
    /// light background — bright yellow on white being the example artm's own
    /// palette decision turns on — so the light column is not the dark one
    /// lightened. It is the hues a light theme picks, which are *darker*.
    #[must_use]
    const fn base16(self, i: u8) -> (u8, u8, u8) {
        match (self, i) {
            (Self::Dark, 0) => (0x1c, 0x1f, 0x26),
            (Self::Dark, 1) => (0xe0, 0x56, 0x61),
            (Self::Dark, 2) => (0x78, 0xc6, 0x79),
            (Self::Dark, 3) => (0xd6, 0xa3, 0x4f),
            (Self::Dark, 4) => (0x5c, 0x9c, 0xe6),
            (Self::Dark, 5) => (0xc2, 0x7a, 0xdb),
            (Self::Dark, 6) => (0x4c, 0xb8, 0xc0),
            (Self::Dark, 7) => (0xb8, 0xbd, 0xc7),
            (Self::Dark, 8) => (0x5f, 0x66, 0x73),
            (Self::Dark, 9) => (0xff, 0x7b, 0x85),
            (Self::Dark, 10) => (0x9a, 0xe3, 0x99),
            (Self::Dark, 11) => (0xf5, 0xc5, 0x6b),
            (Self::Dark, 12) => (0x85, 0xbb, 0xff),
            (Self::Dark, 13) => (0xdc, 0x9a, 0xf0),
            (Self::Dark, 14) => (0x6e, 0xd9, 0xe0),
            (Self::Dark, _) if i == 15 => (0xf2, 0xf4, 0xf8),
            (Self::Light, 0) => (0x24, 0x26, 0x2b),
            (Self::Light, 1) => (0xc0, 0x29, 0x3a),
            (Self::Light, 2) => (0x2d, 0x7d, 0x3f),
            (Self::Light, 3) => (0x96, 0x6a, 0x00),
            (Self::Light, 4) => (0x1f, 0x5f, 0xb0),
            (Self::Light, 5) => (0x8c, 0x33, 0xa8),
            (Self::Light, 6) => (0x1b, 0x74, 0x7e),
            (Self::Light, 7) => (0x55, 0x5a, 0x63),
            (Self::Light, 8) => (0x8b, 0x91, 0x9b),
            (Self::Light, 9) => (0xd8, 0x3c, 0x4d),
            (Self::Light, 10) => (0x36, 0x93, 0x4a),
            (Self::Light, 11) => (0xa8, 0x7a, 0x00),
            (Self::Light, 12) => (0x2b, 0x72, 0xc8),
            (Self::Light, 13) => (0xa0, 0x45, 0xbd),
            (Self::Light, 14) => (0x21, 0x86, 0x91),
            (Self::Light, _) => (0x6f, 0x74, 0x7d),
            (Self::Dark, _) => (0xd0, 0xd4, 0xdc),
        }
    }

    /// Resolve a cell colour, given which side of the cell it is.
    #[must_use]
    pub(crate) fn resolve(self, c: artm_grid::Color, is_fg: bool) -> (u8, u8, u8) {
        if let Some((r, g, b)) = c.as_rgb() {
            return (r, g, b);
        }
        if let Some(i) = c.as_indexed() {
            return self.indexed(i);
        }
        if is_fg { self.foreground() } else { self.background() }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The cube's corners, which are the four values a wrong step table gets
    /// wrong first.
    #[test]
    fn the_colour_cube_matches_xterms_own_definition() {
        // 16 is the cube's black, 231 its white.
        assert_eq!(Theme::Dark.indexed(16), (0, 0, 0));
        assert_eq!(Theme::Dark.indexed(231), (255, 255, 255));
        // 196 is pure red: 16 + 36*5 + 6*0 + 0.
        assert_eq!(Theme::Dark.indexed(196), (255, 0, 0));
        // 46 is pure green: 16 + 36*0 + 6*5 + 0.
        assert_eq!(Theme::Dark.indexed(46), (0, 255, 0));
        // 21 is pure blue: 16 + 0 + 0 + 5.
        assert_eq!(Theme::Dark.indexed(21), (0, 0, 255));
    }

    #[test]
    fn the_grey_ramp_runs_from_eight_to_two_hundred_and_thirty_eight() {
        assert_eq!(Theme::Dark.indexed(232), (8, 8, 8));
        assert_eq!(Theme::Dark.indexed(255), (238, 238, 238));
    }

    /// The reason there are two themes at all: a hue that reads on one
    /// background must be *different* on the other, not merely present.
    #[test]
    fn the_attention_colour_is_not_the_same_hue_in_both_themes() {
        assert_ne!(Theme::Dark.indexed(11), Theme::Light.indexed(11));
        // And the light one has to be dark enough to read on white. WCAG's
        // relative luminance, roughly: a light theme's yellow must be well
        // under half.
        let (r, g, b) = Theme::Light.indexed(11);
        let lum = 0.2126f64.mul_add(
            f64::from(r) / 255.0,
            0.7152f64.mul_add(f64::from(g) / 255.0, 0.0722 * f64::from(b) / 255.0),
        );
        assert!(lum < 0.5, "light yellow at luminance {lum} would vanish on white");
    }

    #[test]
    fn a_cell_with_no_colour_takes_the_themes_own_ground() {
        let d = Theme::Dark;
        assert_eq!(d.resolve(artm_grid::Color::DEFAULT, true), d.foreground());
        assert_eq!(d.resolve(artm_grid::Color::DEFAULT, false), d.background());
        assert_eq!(d.resolve(artm_grid::Color::rgb(1, 2, 3), true), (1, 2, 3));
        assert_eq!(d.resolve(artm_grid::Color::indexed(4), true), d.indexed(4));
    }
}
