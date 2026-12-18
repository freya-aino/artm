//! Glyphs, two ways: a bitmap for letters and arithmetic for everything else.
//!
//! The split is the interesting decision in this crate, and it is not a
//! compromise — it is better than a font would be at the job this tool has.
//!
//! **Letters are a 5x7 bitmap**, 95 of them, one `u8` per row with the low five
//! bits read left to right. That is 665 bytes of table, it has no licence, and
//! at the sizes this tool renders a hinted outline font would look no better.
//!
//! **Everything artm's own chrome is drawn with is computed.** The box-drawing
//! characters are not pictures of lines; they *are* lines, and a table of which
//! arms each one has — `┼` is all four, `┬` is three, `╭` is two and rounded —
//! turns into exact pixels at any cell size, with the joins meeting because the
//! arms are drawn to the cell's own centre. A bitmap font at 6x10 draws `┼` as
//! an approximation and a rounded corner as a guess. The same goes for the
//! blocks, the shades, and the geometric shapes the status vocabulary is spelled
//! with: `◐` is a circle with half of it filled, and saying so in four lines
//! produces a better `◐` than seven bytes of bitmap can.
//!
//! What is deliberately **not** here is a fallback that guesses. A character
//! this module does not know is drawn as a hollow box, visibly, so that a
//! missing glyph looks like a missing glyph in the output rather than like a
//! space — the whole point of the tool being to show what is wrong.

use crate::png::Rgb;

/// Columns of one cell at scale 1.
pub(crate) const CELL_W: u32 = 6;
/// Rows of one cell at scale 1.
pub(crate) const CELL_H: u32 = 10;

/// Where the 5x7 letter box sits inside the cell: one blank row above it, two
/// below, one blank column to its right. The asymmetry is deliberate — text
/// reads better sitting high in its line than centred in it.
const GLYPH_X: u32 = 0;
const GLYPH_Y: u32 = 1;

/// Which arms a line glyph has, and how heavy they are.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Arms {
    up: Weight,
    down: Weight,
    left: Weight,
    right: Weight,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Weight {
    None,
    Light,
    Heavy,
    Double,
}

impl Arms {
    const fn new(up: Weight, down: Weight, left: Weight, right: Weight) -> Self {
        Self { up, down, left, right }
    }

    /// `─` style: a horizontal run.
    const fn h(w: Weight) -> Self {
        Self::new(Weight::None, Weight::None, w, w)
    }

    /// `│` style: a vertical run.
    const fn v(w: Weight) -> Self {
        Self::new(w, w, Weight::None, Weight::None)
    }
}

/// How a cell's glyph is drawn.
enum Shape {
    /// Nothing at all.
    Blank,
    /// A letter, as 7 rows of 5 bits.
    Bitmap(&'static [u8; 7]),
    /// Lines to the cell's centre, optionally with rounded corners.
    Lines { arms: Arms, rounded: bool },
    /// A filled fraction of the cell: `(from_x, from_y, to_x, to_y)` as
    /// fractions in eighths.
    Block { x0: u32, y0: u32, x1: u32, y1: u32 },
    /// A dithered fill at `n/4` coverage.
    Shade(u32),
    /// A circle, filled over the fraction of its width given.
    Circle { fill: Fill, radius_num: u32 },
    /// A diamond.
    Diamond { filled: bool },
    /// A tick or a cross.
    Mark(Mark),
    /// A triangle pointing somewhere.
    Triangle(Dir),
    /// An arrow: a stem and a head.
    Arrow(Dir),
    /// Two or three chevrons.
    Chevrons { dir: Dir, count: u32 },
    /// Dots along the baseline.
    Dots(u32),
    /// A braille cell: the low eight bits of the codepoint, as a 2x4 grid of
    /// dots.
    ///
    /// Computed rather than tabulated, which is this module's whole argument
    /// applied to the one block where it is least arguable: there are 256 of
    /// these and they *are* a bit pattern, so a table would be 256 pictures of
    /// something the codepoint already says. The agent's working spinner is
    /// spelled in them, and a spinner that rendered as a hollow box is the one
    /// glyph a still picture cannot show is wrong.
    Braille(u8),
    /// Nothing this module knows: drawn as a hollow box on purpose.
    Unknown,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Fill {
    Empty,
    Half,
    Full,
    Dotted,
    Slashed,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mark {
    Tick,
    Cross,
    Times,
    Plus,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Dir {
    Up,
    Down,
    Left,
    Right,
}

/// Draw one character into the image at a cell origin.
///
/// `scale` multiplies both axes. Nothing is drawn for a blank, which is what
/// makes a background fill the caller's job and not this function's.
pub(crate) fn draw(img: &mut Rgb, ox: u32, oy: u32, scale: u32, ch: char, fg: (u8, u8, u8)) {
    let (w, h) = (CELL_W * scale, CELL_H * scale);
    match shape_of(ch) {
        Shape::Blank => {}
        Shape::Bitmap(rows) => {
            for (r, bits) in rows.iter().enumerate() {
                for c in 0..5u32 {
                    // Bit 4 is the leftmost column.
                    if bits & (1 << (4 - c)) != 0 {
                        let x = ox + (GLYPH_X + c) * scale;
                        let y = oy + (GLYPH_Y + u32::try_from(r).unwrap_or(0)) * scale;
                        img.fill_rect(x, y, scale, scale, fg);
                    }
                }
            }
        }
        Shape::Lines { arms, rounded } => lines(img, ox, oy, w, h, scale, arms, rounded, fg),
        Shape::Block { x0, y0, x1, y1 } => {
            let (bx, by) = (ox + w * x0 / 8, oy + h * y0 / 8);
            img.fill_rect(bx, by, w * (x1 - x0) / 8, h * (y1 - y0) / 8, fg);
        }
        Shape::Shade(n) => {
            for y in 0..h {
                for x in 0..w {
                    // An ordered 2x2 dither, which is what these characters are
                    // in every font that has them.
                    let cell = (x / scale % 2) + 2 * (y / scale % 2);
                    if cell < n {
                        img.fill_rect(ox + x, oy + y, 1, 1, fg);
                    }
                }
            }
        }
        Shape::Circle { fill, radius_num } => {
            circle(img, ox, oy, w, h, scale, fill, radius_num, fg);
        }
        Shape::Diamond { filled } => diamond(img, ox, oy, w, h, scale, filled, fg),
        Shape::Mark(m) => mark(img, ox, oy, w, h, scale, m, fg),
        Shape::Triangle(d) => triangle(img, ox, oy, w, h, d, fg),
        Shape::Arrow(d) => arrow(img, ox, oy, w, h, scale, d, fg),
        Shape::Chevrons { dir, count } => chevrons(img, ox, oy, w, h, scale, dir, count, fg),
        Shape::Dots(n) => {
            let s = scale.max(1);
            for i in 0..n {
                let x = ox + (w * (2 * i + 1)) / (2 * n) - s / 2;
                img.fill_rect(x, oy + h * 6 / 10, s, s, fg);
            }
        }
        Shape::Braille(bits) => braille(img, ox, oy, w, h, scale, bits, fg),
        Shape::Unknown => {
            // A hollow box, inset, so it reads as "this glyph is missing"
            // rather than as a character.
            let (x, y) = (ox + scale, oy + scale * 2);
            let (bw, bh) = (w.saturating_sub(scale * 2), h.saturating_sub(scale * 4));
            img.fill_rect(x, y, bw, scale, fg);
            img.fill_rect(x, y + bh.saturating_sub(scale), bw, scale, fg);
            img.fill_rect(x, y, scale, bh, fg);
            img.fill_rect(x + bw.saturating_sub(scale), y, scale, bh, fg);
        }
    }
}

/// A braille cell: two columns of four dots, lit by the codepoint's low bits.
///
/// The bit order is Unicode's and not the obvious one — dots 1, 2, 3 are the
/// left column's top three and dot 7 is its bottom, because the 8-dot cell was
/// added under the 6-dot one. Writing the mapping out as a table of
/// `(bit, column, row)` is the only way this stays readable, and it is the
/// thing a reader checks against the chart rather than derives.
#[allow(clippy::too_many_arguments)]
fn braille(
    img: &mut Rgb,
    ox: u32,
    oy: u32,
    w: u32,
    h: u32,
    scale: u32,
    bits: u8,
    fg: (u8, u8, u8),
) {
    const DOTS: [(u8, u32, u32); 8] = [
        (0x01, 0, 0),
        (0x02, 0, 1),
        (0x04, 0, 2),
        (0x40, 0, 3),
        (0x08, 1, 0),
        (0x10, 1, 1),
        (0x20, 1, 2),
        (0x80, 1, 3),
    ];
    // A dot is a square of one scaled pixel at the centre of its eighth of the
    // cell -- two columns across, four rows down -- so the pattern stays
    // legible at scale 1 and grows with the cell rather than drifting off it.
    let s = scale.max(1);
    for (bit, col, row) in DOTS {
        if bits & bit == 0 {
            continue;
        }
        let x = ox + (w * (2 * col + 1)) / 4 - s / 2;
        let y = oy + (h * (2 * row + 1)) / 8 - s / 2;
        img.fill_rect(x, y, s, s, fg);
    }
}

/// How thick an arm of the given weight is, in pixels.
const fn thickness(w: Weight, scale: u32) -> u32 {
    match w {
        Weight::None => 0,
        Weight::Light | Weight::Double => scale,
        Weight::Heavy => scale * 2,
    }
}

#[allow(clippy::too_many_arguments)]
fn lines(
    img: &mut Rgb,
    ox: u32,
    oy: u32,
    w: u32,
    h: u32,
    scale: u32,
    arms: Arms,
    rounded: bool,
    fg: (u8, u8, u8),
) {
    let cx = ox + w / 2;
    let cy = oy + h / 2;
    // A double line is two light lines either side of the centre, which is why
    // it cannot share the single-line code path.
    let gap = scale;
    let mut arm = |weight: Weight, dir: Dir| {
        if matches!(weight, Weight::None) {
            return;
        }
        let t = thickness(weight, scale);
        let gap = i64::from(gap);
        let offsets: &[i64] = if matches!(weight, Weight::Double) { &[-gap, gap] } else { &[0] };
        for &off in offsets {
            match dir {
                Dir::Left | Dir::Right => {
                    let y = u32::try_from((i64::from(cy) - i64::from(t) / 2 + off).max(0))
                        .unwrap_or(0);
                    // Rounded corners stop the arm short of the centre and the
                    // curve joins it; a square join runs the arm through.
                    let x = if matches!(dir, Dir::Left) { ox } else { cx };
                    let len = if matches!(dir, Dir::Left) { cx - ox + t } else { ox + w - cx };
                    img.fill_rect(x, y, len, t, fg);
                }
                Dir::Up | Dir::Down => {
                    let x = u32::try_from((i64::from(cx) - i64::from(t) / 2 + off).max(0))
                        .unwrap_or(0);
                    let y = if matches!(dir, Dir::Up) { oy } else { cy };
                    let len = if matches!(dir, Dir::Up) { cy - oy + t } else { oy + h - cy };
                    img.fill_rect(x, y, t, len, fg);
                }
            }
        }
    };

    arm(arms.up, Dir::Up);
    arm(arms.down, Dir::Down);
    arm(arms.left, Dir::Left);
    arm(arms.right, Dir::Right);

    // `rounded` is carried through the table and then deliberately ignored.
    //
    // A quarter-circle needs pixels to curve through, and at six by ten there
    // are none: the arc would be one pixel, which is the corner, which is what
    // the square glyph already draws. Un-painting the elbow is not available
    // either — this function has the foreground colour and not the background,
    // because the caller fills the cell before calling. So `╭` renders as `┌`,
    // and a reader comparing a rendered frame against a real terminal should
    // know that is this tool's limit rather than a difference in the frame.
    let _ = rounded;
}

/// The state vocabulary: `● ○ ◐ ◌ ⊘` and the bullet.
///
/// These five carry more meaning per glyph than anything else artm draws — they
/// are how a run says what it is doing — so the thing that matters here is that
/// a reader can tell them apart at a glance, which means the **stroke** has to
/// be thin relative to the radius. A ring drawn a fifth of its own radius thick
/// is a filled circle with a dent in it, which is what the first version of this
/// function produced and what made `○` and `●` indistinguishable in the first
/// rendering.
#[allow(clippy::too_many_arguments)]
fn circle(
    img: &mut Rgb,
    ox: u32,
    oy: u32,
    w: u32,
    h: u32,
    scale: u32,
    fill: Fill,
    radius_num: u32,
    fg: (u8, u8, u8),
) {
    let cx = f64::from(w) / 2.0;
    let cy = f64::from(h) / 2.0;
    let r = f64::from(w.min(h)) * f64::from(radius_num) / 8.0 / 2.0;
    // One pixel of stroke per unit of scale, and never more than a third of the
    // radius however large the scale gets.
    let stroke = f64::from(scale.max(1)).min(r / 3.0).max(1.0);
    let inner = r - stroke;
    for y in 0..h {
        for x in 0..w {
            let dx = f64::from(x) + 0.5 - cx;
            let dy = f64::from(y) + 0.5 - cy;
            let d = dx.mul_add(dx, dy * dy).sqrt();
            let ring = d <= r && d >= inner;
            let on = match fill {
                Fill::Empty => ring,
                Fill::Full => d <= r,
                // The left half solid, the right half open: `◐`. A half-filled
                // disc, not a disc with a ring on it, because the contrast
                // between the two halves is the whole signal.
                Fill::Half => ring || (d <= r && dx <= 0.0),
                // A ring broken into arcs: `◌`. Broken by *angle* rather than
                // by pixel parity, so the gaps are evenly spaced instead of
                // forming a moire that reads as texture.
                Fill::Dotted => {
                    ring && {
                        let turns = dy.atan2(dx) / std::f64::consts::TAU * 8.0 + 8.0;
                        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                        let sector = turns as u32;
                        sector.is_multiple_of(2)
                    }
                }
                // A ring with a bar through it: `⊘`.
                Fill::Slashed => ring || (d <= r && (dx + dy).abs() < stroke),
            };
            if on {
                img.fill_rect(ox + x, oy + y, 1, 1, fg);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn diamond(
    img: &mut Rgb,
    ox: u32,
    oy: u32,
    w: u32,
    h: u32,
    scale: u32,
    filled: bool,
    fg: (u8, u8, u8),
) {
    let cx = f64::from(w) / 2.0;
    let cy = f64::from(h) / 2.0;
    let r = f64::from(w.min(h)) * 0.40;
    for y in 0..h {
        for x in 0..w {
            let dx = (f64::from(x) + 0.5 - cx).abs();
            let dy = (f64::from(y) + 0.5 - cy).abs();
            // The L1 metric: a square rotated by a quarter turn is a diamond.
            let d = dx * f64::from(h) / f64::from(w) + dy;
            let edge = r * f64::from(h) / f64::from(w) + r;
            let on = if filled {
                d <= edge
            } else {
                d <= edge && d >= edge - f64::from(scale) * 1.5
            };
            if on {
                img.fill_rect(ox + x, oy + y, 1, 1, fg);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn mark(img: &mut Rgb, ox: u32, oy: u32, w: u32, h: u32, scale: u32, m: Mark, fg: (u8, u8, u8)) {
    let t = scale.max(1);
    match m {
        Mark::Tick => {
            // Two strokes: a short one down-right, a long one up-right.
            let (x0, y0) = (w / 5, h / 2);
            for i in 0..(w / 5 + 1) {
                img.fill_rect(ox + x0 + i, oy + y0 + i, t, t, fg);
            }
            let (x1, y1) = (x0 + w / 5, y0 + w / 5);
            for i in 0..(w * 2 / 5 + 1) {
                img.fill_rect(ox + x1 + i, oy + y1.saturating_sub(i), t, t, fg);
            }
        }
        Mark::Cross | Mark::Times => {
            // Two diagonals of a box inset from the cell. `×` is drawn smaller
            // than `✗`, which is the difference between the two characters:
            // one is arithmetic and sits on the text's own scale, the other is
            // a mark and sits on the glyph's.
            let inset = if matches!(m, Mark::Times) { w / 4 } else { w / 8 };
            let x0 = inset;
            let x1 = w.saturating_sub(inset);
            let y0 = h / 2 - (x1 - x0) / 2;
            let span = x1.saturating_sub(x0);
            for i in 0..=span {
                // Both diagonals are walked in x, with y following, so neither
                // can run off the top of the cell the way a y-walk does when
                // the cell is taller than it is wide.
                img.fill_rect(ox + x0 + i, oy + y0 + i, t, t, fg);
                img.fill_rect(ox + x0 + i, oy + y0 + span.saturating_sub(i), t, t, fg);
            }
        }
        Mark::Plus => {
            img.fill_rect(ox + w / 6, oy + h / 2, w * 4 / 6, t, fg);
            img.fill_rect(ox + w / 2, oy + h / 4, t, h / 2, fg);
        }
    }
}

fn triangle(img: &mut Rgb, ox: u32, oy: u32, w: u32, h: u32, d: Dir, fg: (u8, u8, u8)) {
    let steps = match d {
        Dir::Up | Dir::Down => h / 2,
        Dir::Left | Dir::Right => w / 2,
    }
    .max(1);
    for i in 0..steps {
        // Widen as the triangle runs from its point to its base.
        let span = (i * 2).max(1);
        match d {
            Dir::Right => img.fill_rect(ox + w / 4 + i, oy + h / 2 - i, 1, span, fg),
            Dir::Left => img.fill_rect(ox + w * 3 / 4 - i, oy + h / 2 - i, 1, span, fg),
            Dir::Down => img.fill_rect(ox + w / 2 - i, oy + h / 4 + i, span, 1, fg),
            Dir::Up => img.fill_rect(ox + w / 2 - i, oy + h * 3 / 4 - i, span, 1, fg),
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn arrow(img: &mut Rgb, ox: u32, oy: u32, w: u32, h: u32, scale: u32, d: Dir, fg: (u8, u8, u8)) {
    let t = scale.max(1);
    match d {
        Dir::Right | Dir::Left => {
            img.fill_rect(ox, oy + h / 2, w, t, fg);
            let tip = if matches!(d, Dir::Right) { w.saturating_sub(t) } else { 0 };
            for i in 0..(h / 4 + 1) {
                let x = if matches!(d, Dir::Right) { tip - i } else { tip + i };
                img.fill_rect(ox + x, oy + h / 2 - i, t, t, fg);
                img.fill_rect(ox + x, oy + h / 2 + i, t, t, fg);
            }
        }
        Dir::Up | Dir::Down => {
            img.fill_rect(ox + w / 2, oy, t, h, fg);
            let tip = if matches!(d, Dir::Down) { h.saturating_sub(t) } else { 0 };
            for i in 0..(w / 3 + 1) {
                let y = if matches!(d, Dir::Down) { tip - i } else { tip + i };
                img.fill_rect(ox + w / 2 - i, oy + y, t, t, fg);
                img.fill_rect(ox + w / 2 + i, oy + y, t, t, fg);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn chevrons(
    img: &mut Rgb,
    ox: u32,
    oy: u32,
    w: u32,
    h: u32,
    scale: u32,
    dir: Dir,
    count: u32,
    fg: (u8, u8, u8),
) {
    let t = scale.max(1);
    let arm = h / 4;
    for n in 0..count {
        let base = w * (2 * n + 1) / (2 * count + 1);
        for i in 0..=arm {
            // `i` is the distance from the chevron's *point*, so a chevron
            // pointing right has its point at the far side and widens going
            // back. Having these the other way round drew every `>` as a `<`,
            // which is the kind of thing that is invisible in a test asserting
            // the glyph is drawable and obvious the moment somebody looks at a
            // rendered frame.
            let x = match dir {
                Dir::Right => base + arm - i,
                _ => base + i,
            };
            img.fill_rect(ox + x, oy + h / 2 - i, t, t, fg);
            img.fill_rect(ox + x, oy + h / 2 + i, t, t, fg);
        }
    }
}

/// What a character is drawn as.
#[allow(clippy::match_same_arms, clippy::too_many_lines)]
fn shape_of(ch: char) -> Shape {
    use Weight::{Double, Heavy, Light, None as No};
    match ch {
        ' ' | '\u{a0}' => Shape::Blank,
        // ---- the lines ----
        '─' => Shape::Lines { arms: Arms::h(Light), rounded: false },
        '━' => Shape::Lines { arms: Arms::h(Heavy), rounded: false },
        '│' => Shape::Lines { arms: Arms::v(Light), rounded: false },
        '┃' => Shape::Lines { arms: Arms::v(Heavy), rounded: false },
        '═' => Shape::Lines { arms: Arms::h(Double), rounded: false },
        '║' => Shape::Lines { arms: Arms::v(Double), rounded: false },
        '┌' => Shape::Lines { arms: Arms::new(No, Light, No, Light), rounded: false },
        '┏' => Shape::Lines { arms: Arms::new(No, Heavy, No, Heavy), rounded: false },
        '╔' => Shape::Lines { arms: Arms::new(No, Double, No, Double), rounded: false },
        '╭' => Shape::Lines { arms: Arms::new(No, Light, No, Light), rounded: true },
        '┐' => Shape::Lines { arms: Arms::new(No, Light, Light, No), rounded: false },
        '┓' => Shape::Lines { arms: Arms::new(No, Heavy, Heavy, No), rounded: false },
        '╗' => Shape::Lines { arms: Arms::new(No, Double, Double, No), rounded: false },
        '╮' => Shape::Lines { arms: Arms::new(No, Light, Light, No), rounded: true },
        '└' => Shape::Lines { arms: Arms::new(Light, No, No, Light), rounded: false },
        '┗' => Shape::Lines { arms: Arms::new(Heavy, No, No, Heavy), rounded: false },
        '╚' => Shape::Lines { arms: Arms::new(Double, No, No, Double), rounded: false },
        '╰' => Shape::Lines { arms: Arms::new(Light, No, No, Light), rounded: true },
        '┘' => Shape::Lines { arms: Arms::new(Light, No, Light, No), rounded: false },
        '┛' => Shape::Lines { arms: Arms::new(Heavy, No, Heavy, No), rounded: false },
        '╝' => Shape::Lines { arms: Arms::new(Double, No, Double, No), rounded: false },
        '╯' => Shape::Lines { arms: Arms::new(Light, No, Light, No), rounded: true },
        '├' => Shape::Lines { arms: Arms::new(Light, Light, No, Light), rounded: false },
        '┣' => Shape::Lines { arms: Arms::new(Heavy, Heavy, No, Heavy), rounded: false },
        '╠' => Shape::Lines { arms: Arms::new(Double, Double, No, Double), rounded: false },
        '┤' => Shape::Lines { arms: Arms::new(Light, Light, Light, No), rounded: false },
        '┫' => Shape::Lines { arms: Arms::new(Heavy, Heavy, Heavy, No), rounded: false },
        '╣' => Shape::Lines { arms: Arms::new(Double, Double, Double, No), rounded: false },
        '┬' => Shape::Lines { arms: Arms::new(No, Light, Light, Light), rounded: false },
        '┳' => Shape::Lines { arms: Arms::new(No, Heavy, Heavy, Heavy), rounded: false },
        '╦' => Shape::Lines { arms: Arms::new(No, Double, Double, Double), rounded: false },
        '┴' => Shape::Lines { arms: Arms::new(Light, No, Light, Light), rounded: false },
        '┻' => Shape::Lines { arms: Arms::new(Heavy, No, Heavy, Heavy), rounded: false },
        '╩' => Shape::Lines { arms: Arms::new(Double, No, Double, Double), rounded: false },
        '┼' => Shape::Lines { arms: Arms::new(Light, Light, Light, Light), rounded: false },
        '╋' => Shape::Lines { arms: Arms::new(Heavy, Heavy, Heavy, Heavy), rounded: false },
        '╬' => Shape::Lines { arms: Arms::new(Double, Double, Double, Double), rounded: false },
        // ---- the blocks ----
        '█' => Shape::Block { x0: 0, y0: 0, x1: 8, y1: 8 },
        '▀' => Shape::Block { x0: 0, y0: 0, x1: 8, y1: 4 },
        '▄' => Shape::Block { x0: 0, y0: 4, x1: 8, y1: 8 },
        '▌' => Shape::Block { x0: 0, y0: 0, x1: 4, y1: 8 },
        '▐' => Shape::Block { x0: 4, y0: 0, x1: 8, y1: 8 },
        '▁' => Shape::Block { x0: 0, y0: 7, x1: 8, y1: 8 },
        '▔' => Shape::Block { x0: 0, y0: 0, x1: 8, y1: 1 },
        '▏' => Shape::Block { x0: 0, y0: 0, x1: 1, y1: 8 },
        '▕' => Shape::Block { x0: 7, y0: 0, x1: 8, y1: 8 },
        '░' => Shape::Shade(1),
        '▒' => Shape::Shade(2),
        '▓' => Shape::Shade(3),
        // ---- the status vocabulary ----
        '●' => Shape::Circle { fill: Fill::Full, radius_num: 6 },
        '○' => Shape::Circle { fill: Fill::Empty, radius_num: 6 },
        '◐' => Shape::Circle { fill: Fill::Half, radius_num: 6 },
        '◌' => Shape::Circle { fill: Fill::Dotted, radius_num: 6 },
        '◍' => Shape::Circle { fill: Fill::Dotted, radius_num: 7 },
        '⊘' => Shape::Circle { fill: Fill::Slashed, radius_num: 6 },
        '◆' => Shape::Diamond { filled: true },
        '◇' => Shape::Diamond { filled: false },
        '✓' | '✔' => Shape::Mark(Mark::Tick),
        '✗' | '✘' => Shape::Mark(Mark::Cross),
        '×' => Shape::Mark(Mark::Times),
        '±' => Shape::Mark(Mark::Plus),
        '•' => Shape::Circle { fill: Fill::Full, radius_num: 3 },
        '·' => Shape::Dots(1),
        '…' => Shape::Dots(3),
        '▸' | '▶' => Shape::Triangle(Dir::Right),
        '◂' | '◀' => Shape::Triangle(Dir::Left),
        '▾' | '▼' => Shape::Triangle(Dir::Down),
        '▴' | '▲' => Shape::Triangle(Dir::Up),
        '→' => Shape::Arrow(Dir::Right),
        '←' => Shape::Arrow(Dir::Left),
        '↑' => Shape::Arrow(Dir::Up),
        '↓' => Shape::Arrow(Dir::Down),
        '»' => Shape::Chevrons { dir: Dir::Right, count: 2 },
        '«' => Shape::Chevrons { dir: Dir::Left, count: 2 },
        '›' => Shape::Chevrons { dir: Dir::Right, count: 1 },
        '‹' => Shape::Chevrons { dir: Dir::Left, count: 1 },
        '—' | '–' => Shape::Lines { arms: Arms::h(Light), rounded: false },
        // ---- braille, the whole block ----
        c @ '\u{2800}'..='\u{28ff}' => {
            Shape::Braille(u8::try_from((c as u32) & 0xff).unwrap_or(0))
        }
        // ---- the letters ----
        c if (' '..='~').contains(&c) => {
            let i = (c as usize) - 0x20;
            ASCII.get(i).map_or(Shape::Unknown, Shape::Bitmap)
        }
        _ => Shape::Unknown,
    }
}

/// Whether this module can draw a character.
///
/// Public because the tool's own test walks every glyph artm's vocabulary
/// contains and fails if one would render as a hollow box — which is the only
/// way a missing glyph gets noticed before somebody is squinting at a picture
/// wondering why the status row has a rectangle in it.
#[must_use]
#[cfg_attr(not(test), allow(dead_code, reason = "the glyph-coverage test is its only caller"))]
pub(crate) fn can_draw(ch: char) -> bool {
    !matches!(shape_of(ch), Shape::Unknown)
}

/// 5x7, from `0x20` to `0x7e`. Low five bits per row, bit 4 leftmost.
#[rustfmt::skip]
static ASCII: [[u8; 7]; 95] = [
    [0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b00000], // space
    [0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00000, 0b00100], // !
    [0b01010, 0b01010, 0b00000, 0b00000, 0b00000, 0b00000, 0b00000], // "
    [0b01010, 0b01010, 0b11111, 0b01010, 0b11111, 0b01010, 0b01010], // #
    [0b00100, 0b01111, 0b10100, 0b01110, 0b00101, 0b11110, 0b00100], // $
    [0b11000, 0b11001, 0b00010, 0b00100, 0b01000, 0b10011, 0b00011], // %
    [0b01100, 0b10010, 0b10100, 0b01000, 0b10101, 0b10010, 0b01101], // &
    [0b00100, 0b00100, 0b00000, 0b00000, 0b00000, 0b00000, 0b00000], // '
    [0b00010, 0b00100, 0b01000, 0b01000, 0b01000, 0b00100, 0b00010], // (
    [0b01000, 0b00100, 0b00010, 0b00010, 0b00010, 0b00100, 0b01000], // )
    [0b00000, 0b00100, 0b10101, 0b01110, 0b10101, 0b00100, 0b00000], // *
    [0b00000, 0b00100, 0b00100, 0b11111, 0b00100, 0b00100, 0b00000], // +
    [0b00000, 0b00000, 0b00000, 0b00000, 0b00110, 0b00100, 0b01000], // ,
    [0b00000, 0b00000, 0b00000, 0b11111, 0b00000, 0b00000, 0b00000], // -
    [0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b00110, 0b00110], // .
    [0b00001, 0b00010, 0b00010, 0b00100, 0b01000, 0b01000, 0b10000], // /
    [0b01110, 0b10001, 0b10011, 0b10101, 0b11001, 0b10001, 0b01110], // 0
    [0b00100, 0b01100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110], // 1
    [0b01110, 0b10001, 0b00001, 0b00010, 0b00100, 0b01000, 0b11111], // 2
    [0b11111, 0b00010, 0b00100, 0b00010, 0b00001, 0b10001, 0b01110], // 3
    [0b00010, 0b00110, 0b01010, 0b10010, 0b11111, 0b00010, 0b00010], // 4
    [0b11111, 0b10000, 0b11110, 0b00001, 0b00001, 0b10001, 0b01110], // 5
    [0b00110, 0b01000, 0b10000, 0b11110, 0b10001, 0b10001, 0b01110], // 6
    [0b11111, 0b10001, 0b00001, 0b00010, 0b00100, 0b00100, 0b00100], // 7
    [0b01110, 0b10001, 0b10001, 0b01110, 0b10001, 0b10001, 0b01110], // 8
    [0b01110, 0b10001, 0b10001, 0b01111, 0b00001, 0b00010, 0b01100], // 9
    [0b00000, 0b00110, 0b00110, 0b00000, 0b00110, 0b00110, 0b00000], // :
    [0b00000, 0b00110, 0b00110, 0b00000, 0b00110, 0b00100, 0b01000], // ;
    [0b00010, 0b00100, 0b01000, 0b10000, 0b01000, 0b00100, 0b00010], // <
    [0b00000, 0b00000, 0b11111, 0b00000, 0b11111, 0b00000, 0b00000], // =
    [0b01000, 0b00100, 0b00010, 0b00001, 0b00010, 0b00100, 0b01000], // >
    [0b01110, 0b10001, 0b00001, 0b00010, 0b00100, 0b00000, 0b00100], // ?
    [0b01110, 0b10001, 0b00001, 0b01101, 0b10101, 0b10101, 0b01110], // @
    [0b01110, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001], // A
    [0b11110, 0b10001, 0b10001, 0b11110, 0b10001, 0b10001, 0b11110], // B
    [0b01110, 0b10001, 0b10000, 0b10000, 0b10000, 0b10001, 0b01110], // C
    [0b11100, 0b10010, 0b10001, 0b10001, 0b10001, 0b10010, 0b11100], // D
    [0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b11111], // E
    [0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b10000], // F
    [0b01110, 0b10001, 0b10000, 0b10111, 0b10001, 0b10001, 0b01111], // G
    [0b10001, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001], // H
    [0b01110, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110], // I
    [0b00111, 0b00010, 0b00010, 0b00010, 0b00010, 0b10010, 0b01100], // J
    [0b10001, 0b10010, 0b10100, 0b11000, 0b10100, 0b10010, 0b10001], // K
    [0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b11111], // L
    [0b10001, 0b11011, 0b10101, 0b10101, 0b10001, 0b10001, 0b10001], // M
    [0b10001, 0b10001, 0b11001, 0b10101, 0b10011, 0b10001, 0b10001], // N
    [0b01110, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110], // O
    [0b11110, 0b10001, 0b10001, 0b11110, 0b10000, 0b10000, 0b10000], // P
    [0b01110, 0b10001, 0b10001, 0b10001, 0b10101, 0b10010, 0b01101], // Q
    [0b11110, 0b10001, 0b10001, 0b11110, 0b10100, 0b10010, 0b10001], // R
    [0b01111, 0b10000, 0b10000, 0b01110, 0b00001, 0b00001, 0b11110], // S
    [0b11111, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100], // T
    [0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110], // U
    [0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01010, 0b00100], // V
    [0b10001, 0b10001, 0b10001, 0b10101, 0b10101, 0b11011, 0b10001], // W
    [0b10001, 0b10001, 0b01010, 0b00100, 0b01010, 0b10001, 0b10001], // X
    [0b10001, 0b10001, 0b10001, 0b01010, 0b00100, 0b00100, 0b00100], // Y
    [0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b10000, 0b11111], // Z
    [0b01110, 0b01000, 0b01000, 0b01000, 0b01000, 0b01000, 0b01110], // [
    [0b10000, 0b01000, 0b01000, 0b00100, 0b00010, 0b00010, 0b00001], // \
    [0b01110, 0b00010, 0b00010, 0b00010, 0b00010, 0b00010, 0b01110], // ]
    [0b00100, 0b01010, 0b10001, 0b00000, 0b00000, 0b00000, 0b00000], // ^
    [0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b11111], // _
    [0b01000, 0b00100, 0b00000, 0b00000, 0b00000, 0b00000, 0b00000], // `
    [0b00000, 0b00000, 0b01110, 0b00001, 0b01111, 0b10001, 0b01111], // a
    [0b10000, 0b10000, 0b11110, 0b10001, 0b10001, 0b10001, 0b11110], // b
    [0b00000, 0b00000, 0b01111, 0b10000, 0b10000, 0b10000, 0b01111], // c
    [0b00001, 0b00001, 0b01111, 0b10001, 0b10001, 0b10001, 0b01111], // d
    [0b00000, 0b00000, 0b01110, 0b10001, 0b11111, 0b10000, 0b01110], // e
    [0b00110, 0b01001, 0b01000, 0b11100, 0b01000, 0b01000, 0b01000], // f
    [0b00000, 0b00000, 0b01111, 0b10001, 0b01111, 0b00001, 0b01110], // g
    [0b10000, 0b10000, 0b11110, 0b10001, 0b10001, 0b10001, 0b10001], // h
    [0b00100, 0b00000, 0b01100, 0b00100, 0b00100, 0b00100, 0b01110], // i
    [0b00010, 0b00000, 0b00110, 0b00010, 0b00010, 0b10010, 0b01100], // j
    [0b10000, 0b10000, 0b10010, 0b10100, 0b11000, 0b10100, 0b10010], // k
    [0b01100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110], // l
    [0b00000, 0b00000, 0b11010, 0b10101, 0b10101, 0b10101, 0b10101], // m
    [0b00000, 0b00000, 0b11110, 0b10001, 0b10001, 0b10001, 0b10001], // n
    [0b00000, 0b00000, 0b01110, 0b10001, 0b10001, 0b10001, 0b01110], // o
    [0b00000, 0b00000, 0b11110, 0b10001, 0b11110, 0b10000, 0b10000], // p
    [0b00000, 0b00000, 0b01111, 0b10001, 0b01111, 0b00001, 0b00001], // q
    [0b00000, 0b00000, 0b10110, 0b11001, 0b10000, 0b10000, 0b10000], // r
    [0b00000, 0b00000, 0b01111, 0b10000, 0b01110, 0b00001, 0b11110], // s
    [0b01000, 0b01000, 0b11100, 0b01000, 0b01000, 0b01001, 0b00110], // t
    [0b00000, 0b00000, 0b10001, 0b10001, 0b10001, 0b10011, 0b01101], // u
    [0b00000, 0b00000, 0b10001, 0b10001, 0b10001, 0b01010, 0b00100], // v
    [0b00000, 0b00000, 0b10001, 0b10101, 0b10101, 0b10101, 0b01010], // w
    [0b00000, 0b00000, 0b10001, 0b01010, 0b00100, 0b01010, 0b10001], // x
    [0b00000, 0b00000, 0b10001, 0b10001, 0b01111, 0b00001, 0b01110], // y
    [0b00000, 0b00000, 0b11111, 0b00010, 0b00100, 0b01000, 0b11111], // z
    [0b00010, 0b00100, 0b00100, 0b01000, 0b00100, 0b00100, 0b00010], // {
    [0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100], // |
    [0b01000, 0b00100, 0b00100, 0b00010, 0b00100, 0b00100, 0b01000], // }
    [0b00000, 0b00000, 0b01001, 0b10101, 0b10010, 0b00000, 0b00000], // ~
];

#[cfg(test)]
mod tests {
    use super::*;

    /// The table has to line up with the range it claims, or every character
    /// past the mistake is drawn as its neighbour — which looks like a font
    /// problem and is an indexing one.
    #[test]
    fn the_ascii_table_covers_space_through_tilde_exactly() {
        assert_eq!(ASCII.len(), (b'~' - b' ' + 1) as usize);
        for c in ' '..='~' {
            assert!(can_draw(c), "{c:?} must be drawable");
        }
    }

    /// A spot check that the table is not off by one: `A` has a crossbar in the
    /// middle and `O` does not.
    #[test]
    fn the_letters_are_the_letters_and_not_their_neighbours() {
        let a = ASCII[('A' as usize) - 0x20];
        assert_eq!(a[3], 0b11111, "A's crossbar");
        let o = ASCII[('O' as usize) - 0x20];
        assert_eq!(o[3], 0b10001, "O is hollow all the way down");
        let zero = ASCII[('0' as usize) - 0x20];
        assert_eq!(zero[3], 0b10101, "a slashed zero is distinguishable from O");
    }

    /// Every glyph in artm's own vocabulary, which is the set this tool exists
    /// to show. A hollow box in a rendered frame is this test not having been
    /// written.
    #[test]
    fn every_glyph_artms_chrome_is_spelled_with_can_be_drawn() {
        let vocabulary = "─━│┃═║┌┏╔╭┐┓╗╮└┗╚╰┘┛╝╯├┣╠┤┫╣┬┳╦┴┻╩┼╋╬\
                          █▀▄▌▐▁▔▏▕░▒▓\
                          ●○◐◌◍⊘◆◇✓✔✗✘×±•·…\
                          ▸▶◂◀▾▼▴▲→←↑↓»«›‹—–";
        for c in vocabulary.chars() {
            assert!(can_draw(c), "{c:?} (U+{:04X}) renders as a hollow box", c as u32);
        }

        // And the agent's own table, walked rather than transcribed. The string
        // above is a list somebody has to remember to extend; this is the thing
        // the interface actually draws with, so a glyph added there cannot
        // reach a picture as a hollow box without failing here first. The
        // spinner is why: it was added to the interface, it was not in the
        // string, and the first rendered frame had a rectangle where the state
        // was.
        let g = artm_agent::theme::Glyphs::new(true);
        let b = g.box_parts();
        let (m1, m2, m3) = g.vendor_marks();
        let mut from_the_table: String = [
            g.rail(),
            g.rule(),
            g.mark(),
            g.prompt(),
            g.select(),
            g.divider(),
            g.separator(),
            g.ellipsis(),
            m1,
            m2,
            m3,
            b.top_left,
            b.top_right,
            b.bottom_left,
            b.bottom_right,
            b.horizontal,
            b.vertical,
        ]
        .concat();
        from_the_table.push_str(&g.spinner().concat());
        for c in from_the_table.chars() {
            assert!(
                can_draw(c),
                "{c:?} (U+{:04X}) is in artm_agent::theme and renders as a hollow box",
                c as u32
            );
        }
    }

    /// A chevron points the way its character does. Drawn backwards, the
    /// right-pointing guillemets read as the left-pointing ones, which inverts
    /// the meaning of every one of them in a transcript — and no test about
    /// drawability catches it, because a backwards chevron is perfectly
    /// drawable. Looking at a rendered frame is what caught it.
    ///
    /// The measure is the **point against the glyph's own mean**, not against
    /// the cell's centre: a chevron is not centred in its cell, so a
    /// left-half/right-half count says where the glyph sits rather than which
    /// way it faces, and the first version of this test failed a correct glyph
    /// for that reason.
    #[test]
    fn a_chevron_points_the_way_its_character_does() {
        let s = 4;
        let (w, h) = (CELL_W * s, CELL_H * s);
        // `(x of the point, mean x of the whole glyph)`. The point is the lit
        // pixel furthest from the mean on the vertical centre line.
        let shape = |ch: char| -> (f64, f64) {
            let mut img = Rgb::filled(w, h, (0, 0, 0));
            draw(&mut img, 0, 0, s, ch, (255, 255, 255));
            let lit = |x: u32, y: u32| -> bool {
                let i = ((y as usize) * (w as usize) + (x as usize)) * 3;
                img.pixels[i] > 0
            };
            let (mut sum, mut n) = (0f64, 0f64);
            for y in 0..h {
                for x in 0..w {
                    if lit(x, y) {
                        sum += f64::from(x);
                        n += 1.0;
                    }
                }
            }
            // The tip: on the middle rows, the extreme lit column.
            let mut min = w;
            let mut max = 0;
            for y in (h / 2).saturating_sub(s)..(h / 2 + s).min(h) {
                for x in 0..w {
                    if lit(x, y) {
                        min = min.min(x);
                        max = max.max(x);
                    }
                }
            }
            let mean = if n > 0.0 { sum / n } else { 0.0 };
            // Whichever extreme is further from the mean is the point.
            let tip = if (f64::from(max) - mean).abs() >= (mean - f64::from(min)).abs() {
                f64::from(max)
            } else {
                f64::from(min)
            };
            (tip, mean)
        };

        let (tip, mean) = shape('\u{203a}');
        assert!(tip > mean, "a right chevron's point is right of its mass: {tip} vs {mean}");
        let (tip, mean) = shape('\u{2039}');
        assert!(tip < mean, "a left chevron's point is left of its mass: {tip} vs {mean}");
        // And the doubled forms face the same way as the single ones.
        let (tip, mean) = shape('\u{bb}');
        assert!(tip > mean, "a right double chevron: {tip} vs {mean}");
        let (tip, mean) = shape('\u{ab}');
        assert!(tip < mean, "a left double chevron: {tip} vs {mean}");
    }

    /// Something genuinely unknown must look wrong rather than look absent.
    #[test]
    fn an_unknown_character_is_a_visible_box_and_not_a_space() {
        assert!(!can_draw('\u{1f600}'));
        let mut img = Rgb::filled(CELL_W, CELL_H, (0, 0, 0));
        draw(&mut img, 0, 0, 1, '\u{1f600}', (255, 255, 255));
        assert!(img.pixels.iter().any(|&b| b > 0), "an unknown glyph must draw something");
    }

    #[test]
    fn a_space_draws_nothing_at_all() {
        let mut img = Rgb::filled(CELL_W, CELL_H, (0, 0, 0));
        draw(&mut img, 0, 0, 1, ' ', (255, 255, 255));
        assert!(img.pixels.iter().all(|&b| b == 0));
    }

    /// A cross glyph must reach both diagonals, which is the one shape the
    /// procedural path gets wrong if its span arithmetic underflows.
    #[test]
    fn a_crossing_line_draws_in_all_four_quadrants() {
        let s = 3;
        let mut img = Rgb::filled(CELL_W * s, CELL_H * s, (0, 0, 0));
        draw(&mut img, 0, 0, s, '┼', (255, 255, 255));
        let (w, h) = (CELL_W * s, CELL_H * s);
        for (qx, qy) in [(0, 0), (w / 2, 0), (0, h / 2), (w / 2, h / 2)] {
            let mut lit = false;
            for y in qy..qy + h / 2 {
                for x in qx..qx + w / 2 {
                    let i = ((y as usize) * (w as usize) + (x as usize)) * 3;
                    if img.pixels[i] > 0 {
                        lit = true;
                    }
                }
            }
            assert!(lit, "quadrant at ({qx},{qy}) is empty");
        }
    }
}
