//! A composed screen, as a picture and as text.
//!
//! The input is always [`artm_term::compositor::Screen`] — the thing artm's own
//! compositor composed, not a re-implementation of it. That is the property that
//! makes this tool worth having: what it draws is what the diff would have sent
//! to the terminal, so a layout bug visible here is a layout bug, and one not
//! visible here is not in the composition.
//!
//! Three outputs, and each answers a different question.
//!
//! - [`to_png`] answers *does this read well* — hierarchy, density, whether two
//!   states are distinguishable, whether the eye lands where it should.
//! - [`to_text`] answers *is this aligned*, and is what a test asserts on,
//!   because a plain-text frame diffs and a picture does not.
//! - [`to_ansi`] answers *does my terminal agree*, for a human who wants to
//!   `cat` the frame into a real one.
//!
//! The honest limits are two and both are visible in the output rather than
//! hidden. A cell holding an **interned** grapheme — a ZWJ sequence, a letter
//! with combining marks — draws as the missing-glyph box, because resolving one
//! needs the grid's private arena and a `Screen` does not carry it. And
//! `italic`, `blink` and `strike` are not drawn at all.

use artm_grid::{Attrs, Cell, Underline};
use artm_term::compositor::Screen;

use crate::font::{self, CELL_H, CELL_W};
use crate::png::Rgb;
use crate::theme::Theme;

/// Render a composed screen as an image.
///
/// `scale` multiplies the 6x10 cell. Two is the smallest that reads
/// comfortably; one is for checking that a dense row still fits.
#[must_use]
pub(crate) fn to_png(screen: &Screen, theme: Theme, scale: u32) -> Rgb {
    let scale = scale.max(1);
    let size = screen.size();
    let (cw, ch) = (CELL_W * scale, CELL_H * scale);
    // A margin, because a frame drawn flush to the edge of a picture reads as
    // cropped and the first question becomes "is something missing" rather than
    // "does this work".
    let margin = cw;
    let mut img = Rgb::filled(
        u32::from(size.cols) * cw + margin * 2,
        u32::from(size.rows) * ch + margin * 2,
        theme.background(),
    );

    for row in 0..size.rows {
        for col in 0..size.cols {
            let Some(cell) = screen.get(col, row) else { continue };
            let x = margin + u32::from(col) * cw;
            let y = margin + u32::from(row) * ch;
            paint_cell(&mut img, x, y, cw, ch, scale, cell, theme);
        }
    }
    img
}

/// One cell: its background, its glyph, its underline.
#[allow(clippy::too_many_arguments)]
fn paint_cell(
    img: &mut Rgb,
    x: u32,
    y: u32,
    cw: u32,
    ch: u32,
    scale: u32,
    cell: Cell,
    theme: Theme,
) {
    let mut fg = theme.resolve(cell.fg, true);
    let mut bg = theme.resolve(cell.bg, false);
    if cell.attrs.contains(Attrs::BOLD) {
        // Bold is drawn as a brighter hue rather than a heavier stroke: there
        // is no bold weight in a 5x7 bitmap, and brightening is what most
        // terminals do with the low eight indices anyway.
        //
        // **Before** reverse video, as those terminals do it: the foreground
        // colour is brightened and then the two are swapped, so a bold
        // reversed cell has a bright *background*. This used to brighten
        // after the swap — a colour that was by then the text — and drew a
        // chip no terminal would.
        if let Some(i) = cell.fg.as_indexed()
            && i < 8
        {
            fg = theme.indexed(i + 8);
        }
    }
    if cell.attrs.contains(Attrs::REVERSE) {
        std::mem::swap(&mut fg, &mut bg);
    }
    if cell.attrs.contains(Attrs::DIM) {
        fg = blend(fg, bg, 0.45);
    }
    if cell.attrs.contains(Attrs::HIDDEN) {
        fg = bg;
    }

    // The background always covers the whole cell, so a reverse-video run reads
    // as a continuous bar rather than as a row of stamps.
    img.fill_rect(x, y, cw, ch, bg);

    if cell.text.is_spacer() {
        // The right half of a wide glyph. Its background is drawn above and its
        // glyph belongs to the cell on the left, which has already drawn it.
        return;
    }
    match cell.text.as_char() {
        Some(ch_) => font::draw(img, x, y, scale, ch_, fg),
        // Interned: a cluster this tool cannot resolve. Drawn as the
        // missing-glyph box so it is visible rather than silently blank.
        None => font::draw(img, x, y, scale, '\u{fffd}', fg),
    }

    match cell.attrs.underline() {
        Underline::None => {}
        Underline::Double => {
            img.fill_rect(x, y + ch - scale * 3, cw, scale, fg);
            img.fill_rect(x, y + ch - scale, cw, scale, fg);
        }
        Underline::Dotted | Underline::Dashed => {
            let step = scale * 2;
            let mut dx = 0;
            while dx < cw {
                img.fill_rect(x + dx, y + ch - scale * 2, scale, scale, fg);
                dx += step;
            }
        }
        // Curly is drawn as a straight line: a wave needs more than two pixels
        // of amplitude and there are two.
        Underline::Single | Underline::Curly => {
            img.fill_rect(x, y + ch - scale * 2, cw, scale, fg);
        }
    }
}

/// `t` of `b` mixed into `a`.
fn blend(a: (u8, u8, u8), b: (u8, u8, u8), t: f64) -> (u8, u8, u8) {
    let mix = |x: u8, y: u8| {
        let v = f64::from(x).mul_add(1.0 - t, f64::from(y) * t);
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        {
            v.clamp(0.0, 255.0) as u8
        }
    };
    (mix(a.0, b.0), mix(a.1, b.1), mix(a.2, b.2))
}

/// The screen as plain text, one line per row, trailing blanks trimmed.
///
/// What a test asserts on. Rows are trimmed on the right because a composed
/// screen is padded to its width and a fixture full of trailing spaces is a
/// fixture nobody will keep correct.
#[must_use]
pub(crate) fn to_text(screen: &Screen) -> String {
    let size = screen.size();
    let mut out = String::new();
    for row in 0..size.rows {
        let mut line = String::new();
        for col in 0..size.cols {
            let Some(cell) = screen.get(col, row) else { continue };
            if cell.text.is_spacer() {
                continue;
            }
            line.push(cell.text.as_char().unwrap_or('\u{fffd}'));
        }
        out.push_str(line.trim_end());
        out.push('\n');
    }
    out
}

/// The screen as ANSI, for `cat`ting into a real terminal.
///
/// Emitted per cell rather than run-length encoded, because this is not a
/// rendering path and correctness beats bytes: `artm_term::AnsiBackend` is the
/// encoder that has to be efficient and is tested for it.
#[must_use]
pub(crate) fn to_ansi(screen: &Screen) -> String {
    let size = screen.size();
    let mut out = String::new();
    for row in 0..size.rows {
        let mut last = Cell::BLANK;
        out.push_str("\x1b[0m");
        for col in 0..size.cols {
            let Some(cell) = screen.get(col, row) else { continue };
            if cell.text.is_spacer() {
                continue;
            }
            if cell.fg != last.fg || cell.bg != last.bg || cell.attrs != last.attrs {
                out.push_str("\x1b[0m");
                out.push_str(&sgr(cell));
                last = cell;
            }
            out.push(cell.text.as_char().unwrap_or('\u{fffd}'));
        }
        out.push_str("\x1b[0m\n");
    }
    out
}

fn sgr(cell: Cell) -> String {
    let mut parts: Vec<String> = Vec::new();
    if cell.attrs.contains(Attrs::BOLD) {
        parts.push("1".into());
    }
    if cell.attrs.contains(Attrs::DIM) {
        parts.push("2".into());
    }
    if cell.attrs.contains(Attrs::REVERSE) {
        parts.push("7".into());
    }
    if !matches!(cell.attrs.underline(), Underline::None) {
        parts.push("4".into());
    }
    if let Some(i) = cell.fg.as_indexed() {
        parts.push(format!("38;5;{i}"));
    } else if let Some((r, g, b)) = cell.fg.as_rgb() {
        parts.push(format!("38;2;{r};{g};{b}"));
    }
    if let Some(i) = cell.bg.as_indexed() {
        parts.push(format!("48;5;{i}"));
    } else if let Some((r, g, b)) = cell.bg.as_rgb() {
        parts.push(format!("48;2;{r};{g};{b}"));
    }
    if parts.is_empty() { String::new() } else { format!("\x1b[{}m", parts.join(";")) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use artm_core::Size;

    fn screen_of(lines: &[&str]) -> Screen {
        let cols = lines.iter().map(|l| l.chars().count()).max().unwrap_or(0);
        let mut s = Screen::new(Size::new(
            u16::try_from(cols).unwrap_or(1),
            u16::try_from(lines.len()).unwrap_or(1),
        ));
        for (r, line) in lines.iter().enumerate() {
            s.write_str(0, u16::try_from(r).unwrap_or(0), line, Cell::BLANK);
        }
        s
    }

    #[test]
    fn the_text_dump_is_the_rows_as_written() {
        let s = screen_of(&["hello", "world"]);
        assert_eq!(to_text(&s), "hello\nworld\n");
    }

    /// The whole point of the picture: it has to be the size the screen is, or
    /// the thing being judged is a different layout.
    #[test]
    fn the_picture_is_the_screens_own_shape_plus_a_margin() {
        let s = screen_of(&["ab", "cd"]);
        let img = to_png(&s, Theme::Dark, 2);
        let margin = CELL_W * 2;
        assert_eq!(img.width, 2 * CELL_W * 2 + margin * 2);
        assert_eq!(img.height, 2 * CELL_H * 2 + margin * 2);
    }

    /// Bold brightens the foreground **before** reverse video swaps it, the
    /// way terminals that draw bold as bright do it, so a bold reversed cell
    /// has the bright colour as its background and the plain background as
    /// its text. Brightening after the swap drew artm's light-theme chip as
    /// amber text on amber, which no terminal shows.
    #[test]
    fn bold_brightens_the_colour_before_reverse_video_swaps_it() {
        let bold = Cell {
            fg: artm_grid::Color::indexed(3),
            attrs: Attrs::REVERSE | Attrs::BOLD,
            ..Cell::BLANK
        };
        let mut s = Screen::new(Size::new(1, 1));
        s.write_str(0, 0, " ", bold);
        let img = to_png(&s, Theme::Light, 1);
        let i = ((CELL_W as usize) * (img.width as usize) + CELL_W as usize) * 3;
        let px = (img.pixels[i], img.pixels[i + 1], img.pixels[i + 2]);
        assert_eq!(px, Theme::Light.indexed(11), "the field is the brightened colour");
    }

    /// A reverse-video cell is how a selection is drawn, and it must come out as
    /// a filled block rather than as inverted text on an unfilled cell.
    #[test]
    fn a_reversed_cell_fills_its_background_with_the_foreground_colour() {
        let mut s = Screen::new(Size::new(1, 1));
        s.write_str(0, 0, " ", Cell { attrs: Attrs::REVERSE, ..Cell::BLANK });
        let img = to_png(&s, Theme::Dark, 1);
        let margin = CELL_W;
        let i = (((margin) as usize) * (img.width as usize) + (margin as usize)) * 3;
        let px = (img.pixels[i], img.pixels[i + 1], img.pixels[i + 2]);
        assert_eq!(px, Theme::Dark.foreground(), "a reversed blank is a solid bar");
    }

    /// An unresolvable cluster has to be visible. A blank would read as a
    /// spacing bug somewhere else entirely.
    #[test]
    fn an_interned_cluster_draws_the_missing_glyph_box() {
        let mut s = Screen::new(Size::new(1, 1));
        s.set(0, 0, Cell { text: artm_grid::CellText::interned(3), ..Cell::BLANK });
        assert_eq!(to_text(&s), "\u{fffd}\n");
        let img = to_png(&s, Theme::Dark, 2);
        assert!(
            (0..img.width * img.height).any(|i| {
                let at = (i as usize) * 3;
                img.pixels.get(at..at + 3).map(|p| (p[0], p[1], p[2]))
                    == Some(Theme::Dark.foreground())
            }),
            "something must be drawn for an unresolvable cluster"
        );
    }

    /// A spacer carries no glyph of its own; drawing one would double the wide
    /// character next to it.
    #[test]
    fn a_wide_glyphs_spacer_draws_no_glyph_of_its_own() {
        let mut s = Screen::new(Size::new(2, 1));
        s.write_str(0, 0, "字", Cell::BLANK);
        // `write_str` lays a WIDE cell and a SPACER beside it.
        assert!(s.get(0, 0).expect("cell").attrs.contains(Attrs::WIDE));
        assert!(s.get(1, 0).expect("cell").text.is_spacer());
        // And the text dump does not repeat it.
        assert_eq!(to_text(&s).trim_end().chars().count(), 1);
    }

    #[test]
    fn the_ansi_dump_resets_at_the_end_of_every_row() {
        let s = screen_of(&["x"]);
        let a = to_ansi(&s);
        assert!(a.ends_with("\x1b[0m\n"), "{a:?}");
    }
}
