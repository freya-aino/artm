//! What the pointer has marked in the transcript, and the text under it.
//!
//! The model is plain and [`crate::screen::Ui`] is its driver: a mouse report
//! becomes [`Selection::begin`], [`Selection::extend`] and
//! [`Selection::settle`], and what comes back out is, per row, a run of
//! columns and the text in them. Nothing here knows about terminals,
//! clipboards or escape sequences, which is what makes the interesting half
//! testable with no terminal anywhere near it.
//!
//! ## The three units
//!
//! The gestures every terminal and text field already answers, because a hand
//! that has used one makes them without thinking:
//!
//! - **A drag selects characters**, from where the button went down to where
//!   the pointer is, across rows in reading order.
//! - **A double click selects a word**, and dragging after it extends by
//!   words.
//! - **A triple click selects the line**, and dragging after it extends by
//!   lines.
//!
//! A single click with no drag selects nothing and copies nothing. It used to
//! copy the whole row it landed on, which meant there was no way to take part
//! of a line: every gesture ended in the same whole-row copy.
//!
//! ## Why this is not `artm`'s selection
//!
//! The multiplexer has one, over a `Grid`, and this is deliberately not it.
//! A row of this interface is the transcript on the left and the standing
//! facts on the right, padded to the terminal's width, and a selection that
//! copied the row as the terminal holds it brought back the prose, forty
//! spaces, a divider and whatever the pane said. So the text is taken from the
//! transcript's own columns, the gutter it was drawn with — the marker, or the
//! rail under a command — is never part of it, and the trailing blanks go.
//!
//! Two further decisions:
//!
//! - **Dragging backwards is the same selection as dragging forwards.** The
//!   anchor stays where the button went down and the head follows the pointer,
//!   so the ends are ordered on the way out, not on the way in.
//! - **Rows are the transcript's, not the screen's.** The caller subtracts the
//!   transcript's origin on the way in, once. A selection stored in screen rows
//!   would be silently wrong the moment the header or the command menu changed
//!   height, which happens while somebody is typing.

/// A cell of the transcript: a row from its first drawn row, and a column.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Point {
    pub row: u16,
    pub col: u16,
}

impl Point {
    #[must_use]
    pub const fn new(row: u16, col: u16) -> Self {
        Self { row, col }
    }
}

/// What a selection grows by.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unit {
    /// A drag after a single press.
    Char,
    /// A double click.
    Word,
    /// A triple click.
    Line,
}

impl Unit {
    /// The unit for the `n`th press in a run of quick presses on one cell.
    #[must_use]
    pub const fn for_clicks(n: u8) -> Self {
        match n {
            0 | 1 => Self::Char,
            2 => Self::Word,
            _ => Self::Line,
        }
    }
}

/// A run of marked text in the transcript.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Selection {
    /// Where the button went down. Fixed for the life of the selection.
    anchor: Point,
    /// Where the pointer is now.
    head: Point,
    unit: Unit,
    /// Whether the button has come up. A settled selection is final: a drag
    /// report after it belongs to some other gesture and is ignored rather
    /// than reviving it.
    settled: bool,
}

impl Selection {
    #[must_use]
    pub const fn begin(at: Point, unit: Unit) -> Self {
        Self { anchor: at, head: at, unit, settled: false }
    }

    /// Follow the pointer.
    pub const fn extend(&mut self, at: Point) {
        if !self.settled {
            self.head = at;
        }
    }

    /// The button came up.
    pub const fn settle(&mut self) {
        self.settled = true;
    }

    #[must_use]
    pub const fn is_settled(self) -> bool {
        self.settled
    }

    #[must_use]
    pub const fn anchor(self) -> Point {
        self.anchor
    }

    #[must_use]
    pub const fn unit(self) -> Unit {
        self.unit
    }

    /// A press that has not moved: by characters, that is nothing at all.
    #[must_use]
    pub fn is_empty(self) -> bool {
        self.unit == Unit::Char && self.anchor == self.head
    }

    /// The two ends, in reading order.
    fn ends(self) -> (Point, Point) {
        if self.anchor <= self.head { (self.anchor, self.head) } else { (self.head, self.anchor) }
    }

    /// The rows this touches, in reading order, both ends inclusive.
    #[must_use]
    pub fn rows(self) -> std::ops::RangeInclusive<u16> {
        let (start, end) = self.ends();
        start.row..=end.row
    }

    /// Whether this selection touches the given transcript row.
    #[must_use]
    pub fn covers(self, row: u16) -> bool {
        self.rows().contains(&row)
    }

    /// The columns marked on one row, as a half-open range of characters, or
    /// `None` when nothing on it is.
    ///
    /// `rows` is the transcript as drawn, one string per row, so a word or a
    /// line can be measured and the gutter left out.
    #[must_use]
    pub fn span(self, row: u16, rows: &[String], rail: &str) -> Option<(usize, usize)> {
        if self.is_empty() {
            return None;
        }
        let (from, to) = self.columns(row, rows, rail)?;
        (from < to).then_some((from, to))
    }

    fn columns(self, row: u16, rows: &[String], rail: &str) -> Option<(usize, usize)> {
        let (start, end) = self.ends();
        if row < start.row || row > end.row {
            return None;
        }
        let line: Vec<char> = rows.get(usize::from(row))?.chars().collect();
        if is_rule(&line) {
            return Some((0, 0));
        }
        let len = line.iter().rposition(|c| *c != ' ').map_or(0, |i| i + 1);
        let gutter = gutter_cols(&line, rail);
        let (mut from, mut to) = (gutter, len);
        match self.unit {
            Unit::Line => {}
            Unit::Char => {
                if row == start.row {
                    from = usize::from(start.col);
                }
                if row == end.row {
                    to = usize::from(end.col) + 1;
                }
            }
            Unit::Word => {
                if row == start.row {
                    from = word_start(&line, usize::from(start.col).max(gutter));
                }
                if row == end.row {
                    to = word_end(&line, usize::from(end.col).max(gutter));
                }
            }
        }
        Some((from.max(gutter), to.min(len)))
    }

    /// The text under this selection, from the rows it was made over.
    ///
    /// Blank rows at either end go, and a gap in the middle stays, because a
    /// blank row between two entries is the paragraph break the reader saw.
    #[must_use]
    pub fn text(self, rows: &[String], rail: &str) -> String {
        if self.is_empty() {
            return String::new();
        }
        let mut picked: Vec<String> = Vec::new();
        for row in self.rows() {
            let Some((from, to)) = self.columns(row, rows, rail) else { continue };
            let text = rows.get(usize::from(row)).map_or_else(String::new, |line| {
                line.chars().skip(from).take(to.saturating_sub(from)).collect::<String>()
            });
            picked.push(text.trim_end().to_owned());
        }
        while picked.first().is_some_and(|l| l.trim().is_empty()) {
            picked.remove(0);
        }
        while picked.last().is_some_and(|l| l.trim().is_empty()) {
            picked.pop();
        }
        picked.join("\n")
    }
}

/// A row that is nothing but a horizontal rule: structure, never text.
fn is_rule(line: &[char]) -> bool {
    line.len() > 2 && line.iter().all(|c| matches!(c, '\u{2500}' | '-'))
}

/// Whether a character belongs to a word, for a double click.
///
/// Wider than alphanumerics on purpose: what somebody double-clicks in an
/// agent's transcript is a path, a flag, a branch or a version, and each of
/// those is one word to them.
fn is_word(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '_' | '-' | '.' | '/' | '~' | ':' | '@' | '+' | '=' | '#')
}

fn word_start(line: &[char], col: usize) -> usize {
    let Some(&c) = line.get(col) else { return col };
    if !is_word(c) {
        return col;
    }
    let mut i = col;
    while i > 0 && line.get(i - 1).copied().is_some_and(is_word) {
        i -= 1;
    }
    i
}

fn word_end(line: &[char], col: usize) -> usize {
    let Some(&c) = line.get(col) else { return col + 1 };
    if !is_word(c) {
        return col + 1;
    }
    let mut i = col;
    while line.get(i).copied().is_some_and(is_word) {
        i += 1;
    }
    i
}

/// How many columns at the start of a row are its gutter.
fn gutter_cols(line: &[char], rail: &str) -> usize {
    let rail: Vec<char> = rail.chars().collect();
    if line.starts_with(&rail) {
        return rail.len();
    }
    // Two columns: a marker and a space, or the blank the marker left on a
    // wrapped line. Checked as "the second character is a space" rather than
    // against the marker alphabet, because the alphabet has two spellings
    // (Unicode and ASCII) and a row that begins with any single character
    // followed by a space is a row with a two-column lead by construction.
    match line {
        [_, ' ', ..] => 2,
        _ => 0,
    }
}

/// The row with its gutter taken off.
#[must_use]
pub fn strip_gutter<'a>(row: &'a str, rail: &str) -> &'a str {
    let chars: Vec<char> = row.chars().collect();
    let n = gutter_cols(&chars, rail);
    let at = row.char_indices().nth(n).map_or(row.len(), |(i, _)| i);
    &row[at..]
}

#[cfg(test)]
mod tests {
    use super::*;

    const RAIL: &str = "  \u{2502} ";

    fn rows(lines: &[&str]) -> Vec<String> {
        lines.iter().map(|l| (*l).to_owned()).collect()
    }

    fn drag(from: (u16, u16), to: (u16, u16), unit: Unit) -> Selection {
        let mut s = Selection::begin(Point::new(from.0, from.1), unit);
        s.extend(Point::new(to.0, to.1));
        s.settle();
        s
    }

    #[test]
    fn a_drag_within_a_line_takes_only_the_characters_under_it() {
        let drawn = rows(&["· the doc build is failing on main"]);
        // Columns 10..=14 are "build".
        let s = drag((0, 10), (0, 14), Unit::Char);
        assert_eq!(s.text(&drawn, RAIL), "build");
        assert_eq!(s.span(0, &drawn, RAIL), Some((10, 15)));
    }

    #[test]
    fn a_drag_across_rows_runs_to_the_end_of_the_first_and_from_the_start_of_the_last() {
        let drawn = rows(&["· first line here", "  second line here"]);
        let s = drag((0, 8), (1, 7), Unit::Char);
        assert_eq!(s.text(&drawn, RAIL), "line here\nsecond");
    }

    #[test]
    fn dragging_backwards_marks_the_same_text_as_dragging_forwards() {
        let drawn = rows(&["· first line here", "  second line here"]);
        assert_eq!(
            drag((1, 7), (0, 8), Unit::Char).text(&drawn, RAIL),
            drag((0, 8), (1, 7), Unit::Char).text(&drawn, RAIL)
        );
    }

    #[test]
    fn a_click_that_does_not_move_selects_nothing() {
        let drawn = rows(&["» next thing"]);
        let s = drag((0, 4), (0, 4), Unit::Char);
        assert!(s.is_empty());
        assert_eq!(s.text(&drawn, RAIL), "");
        assert_eq!(s.span(0, &drawn, RAIL), None);
    }

    #[test]
    fn a_double_click_takes_the_word_and_a_path_is_one_word() {
        let drawn = rows(&["$ cargo doc --manifest-path crates/artm/Cargo.toml"]);
        assert_eq!(drag((0, 3), (0, 3), Unit::Word).text(&drawn, RAIL), "cargo");
        assert_eq!(drag((0, 35), (0, 35), Unit::Word).text(&drawn, RAIL), "crates/artm/Cargo.toml");
    }

    #[test]
    fn a_triple_click_takes_the_line_without_its_gutter() {
        let drawn = rows(&["  \u{2502} running 3 tests      "]);
        assert_eq!(drag((0, 9), (0, 9), Unit::Line).text(&drawn, RAIL), "running 3 tests");
    }

    #[test]
    fn the_rail_and_the_marker_are_never_copied() {
        let drawn =
            rows(&["$ cargo test", "  \u{2502} running 3 tests", "  \u{2502}     test one ... ok"]);
        let s = drag((0, 0), (2, 40), Unit::Char);
        assert_eq!(s.text(&drawn, RAIL), "cargo test\nrunning 3 tests\n    test one ... ok");
    }

    #[test]
    fn blank_rows_at_the_edges_go_and_the_gap_in_the_middle_stays() {
        let drawn = rows(&["   ", "» fix the build", "   ", "· looking", "   "]);
        let s = drag((0, 0), (4, 0), Unit::Line);
        assert_eq!(s.text(&drawn, RAIL), "fix the build\n\nlooking");
    }

    #[test]
    fn a_rule_between_turns_is_not_text() {
        let drawn = rows(&["· done", "\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}", "» next"]);
        let s = drag((0, 0), (2, 9), Unit::Char);
        assert_eq!(s.text(&drawn, RAIL), "done\n\nnext");
    }

    #[test]
    fn a_drag_after_the_button_came_up_is_not_this_gesture() {
        let mut s = drag((1, 2), (3, 2), Unit::Char);
        s.extend(Point::new(9, 0));
        assert_eq!(s.rows(), 1..=3);
    }

    #[test]
    fn a_row_that_is_no_longer_there_is_skipped_rather_than_guessed_at() {
        let drawn = rows(&["» one"]);
        let s = drag((0, 0), (40, 0), Unit::Line);
        assert_eq!(s.text(&drawn, RAIL), "one");
    }

    #[test]
    fn the_click_count_picks_the_unit() {
        assert_eq!(Unit::for_clicks(1), Unit::Char);
        assert_eq!(Unit::for_clicks(2), Unit::Word);
        assert_eq!(Unit::for_clicks(3), Unit::Line);
        assert_eq!(Unit::for_clicks(7), Unit::Line);
    }
}
