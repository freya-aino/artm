//! What the pointer has marked in the transcript, and the text under it.
//!
//! The model is plain and [`crate::screen::Ui`] is its driver: a mouse report
//! becomes [`Selection::begin`], [`Selection::extend`] and
//! [`Selection::settle`], and what comes back out is a range of rows and the
//! text on them. Nothing here knows about terminals, clipboards or escape
//! sequences, which is what makes the interesting half testable with no
//! terminal anywhere near it.
//!
//! ## Why this is not `artm`'s selection
//!
//! The multiplexer has one, over a `Grid`, and this is deliberately not it.
//! They mark different substrates and they answer to different complaints:
//!
//! - **This one selects whole rows, not a run of characters.** A transcript row
//!   is a *line of a conversation* — a marker, a gutter and some wrapped prose
//!   — and the gesture people make over one is "that line". A character-wise
//!   selection over a locally composed interface would let somebody drag from
//!   the middle of a note into the middle of a command and get a string that was
//!   in neither.
//! - **The padding does not come with it.** This is the bug it was written for.
//!   A row of this interface is the transcript on the left and the standing
//!   facts on the right, padded to the terminal's width, and a selection that
//!   copied the row as the terminal holds it brought back the prose, forty
//!   spaces, a divider and whatever the pane said — "it is like the selection
//!   respects the pane but the copy still has the pane's padding in it", which
//!   is exactly what it was. So the text is taken from the transcript's own
//!   columns, the gutter it was drawn with is taken off, and the trailing
//!   blanks go.
//!
//! Three further decisions, each with a failure mode behind it:
//!
//! - **A click is a selection of one row, and copies it.** The request was that
//!   selecting a line copies it, and one row is the smallest thing worth
//!   copying. A blank row is the exception: clicking the empty space below a
//!   short transcript must not replace what somebody copied a minute ago with
//!   nothing.
//! - **Dragging backwards is the same selection as dragging forwards.** The
//!   anchor stays where the button went down and the head follows the pointer,
//!   so [`Selection::rows`] orders them on the way out. Reordering on the way
//!   in would leave a drag that crossed back over its own anchor stuck.
//! - **Rows are the transcript's, not the screen's.** The caller subtracts the
//!   transcript's origin on the way in, once. A selection stored in screen rows
//!   would be silently wrong the moment the header or the command menu changed
//!   height, which happens while somebody is typing.

/// A run of marked rows in the transcript.
///
/// Both ends are inclusive row indices in the transcript's own coordinate
/// space, where 0 is its first drawn row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Selection {
    /// Where the button went down. Fixed for the life of the selection.
    anchor: u16,
    /// Where the pointer is now.
    head: u16,
    /// Whether the button has come up. A settled selection is final: a drag
    /// report after it belongs to some other gesture and is ignored rather
    /// than reviving it.
    settled: bool,
}

impl Selection {
    #[must_use]
    pub const fn begin(row: u16) -> Self {
        Self { anchor: row, head: row, settled: false }
    }

    /// Follow the pointer.
    pub const fn extend(&mut self, row: u16) {
        if !self.settled {
            self.head = row;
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
    pub const fn anchor(self) -> u16 {
        self.anchor
    }

    /// The rows this covers, in reading order, both ends inclusive.
    #[must_use]
    pub const fn rows(self) -> std::ops::RangeInclusive<u16> {
        if self.anchor <= self.head { self.anchor..=self.head } else { self.head..=self.anchor }
    }

    /// How many rows are marked. Never zero: a click marks one.
    #[must_use]
    pub const fn height(self) -> u16 {
        let (a, b) = if self.anchor <= self.head {
            (self.anchor, self.head)
        } else {
            (self.head, self.anchor)
        };
        b - a + 1
    }

    /// Whether this selection covers the given transcript row.
    #[must_use]
    pub const fn covers(self, row: u16) -> bool {
        let (a, b) = if self.anchor <= self.head {
            (self.anchor, self.head)
        } else {
            (self.head, self.anchor)
        };
        row >= a && row <= b
    }

    /// The text under this selection, from the rows it was made over.
    ///
    /// `rows` is the transcript as it is drawn, one string per row, already
    /// narrowed to the transcript's own columns — see this module's header for
    /// why that narrowing is the point. Each row loses the gutter it was drawn
    /// with and its trailing blanks; the rows are joined with newlines, and
    /// blank rows at either end are dropped so that a drag which overshot into
    /// the padding above a short transcript does not come back with empty lines
    /// attached to it.
    ///
    /// Blank rows *between* two marked rows are kept: they are the gaps between
    /// entries, and a transcript pasted without them runs two unrelated things
    /// together.
    #[must_use]
    pub fn text(self, rows: &[String], rail: &str) -> String {
        let mut picked: Vec<String> = Vec::new();
        for row in self.rows() {
            let Some(text) = rows.get(usize::from(row)) else { continue };
            picked.push(strip_gutter(text, rail).trim_end().to_owned());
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

/// Take the transcript's own gutter off one row.
///
/// Every row of a transcript is drawn with one of exactly two leads: two
/// columns for an entry — a marker and a space, or two spaces on a line that
/// wrapped — or the four-column rail that a command's output is railed under.
/// Both are the interface's furniture rather than anything anybody said, and
/// both are a fixed width, so taking them off is exact rather than a guess at
/// what looks like indentation.
///
/// **Nothing else is stripped.** A build log is indented and a diff is indented,
/// and text whose leading spaces were trimmed "to be helpful" is text that no
/// longer compiles. Only the gutter goes.
#[must_use]
pub fn strip_gutter<'a>(row: &'a str, rail: &str) -> &'a str {
    if let Some(rest) = row.strip_prefix(rail) {
        return rest;
    }
    // Two columns: a marker and a space, or the blank the marker left on a
    // wrapped line. Checked as "the second character is a space" rather than
    // against the marker alphabet, because the alphabet has two spellings
    // (Unicode and ASCII) and a row that begins with any single character
    // followed by a space is a row with a two-column lead by construction.
    let mut chars = row.chars();
    match (chars.next(), chars.next()) {
        (Some(_), Some(' ')) => {
            let mut it = row.char_indices();
            it.next();
            it.next();
            &row[it.next().map_or(row.len(), |(i, _)| i)..]
        }
        _ => row,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RAIL: &str = "  \u{2502} ";

    fn rows(lines: &[&str]) -> Vec<String> {
        lines.iter().map(|l| (*l).to_owned()).collect()
    }

    /// The gesture, end to end, in the shape the interface drives it.
    #[test]
    fn a_press_a_drag_and_a_release_mark_the_rows_between_them() {
        let mut s = Selection::begin(1);
        assert_eq!(s.height(), 1, "a press marks the row it landed on");
        s.extend(3);
        assert_eq!(s.rows(), 1..=3);
        assert_eq!(s.height(), 3);
        assert!(!s.is_settled());
        s.settle();
        assert!(s.is_settled());
        s.extend(9);
        assert_eq!(s.rows(), 1..=3, "a drag after the button came up is not this gesture");
    }

    /// Dragging up from the anchor is the same selection as dragging down to it.
    #[test]
    fn dragging_backwards_marks_the_same_rows_as_dragging_forwards() {
        let mut up = Selection::begin(5);
        up.extend(2);
        let mut down = Selection::begin(2);
        down.extend(5);
        assert_eq!(up.rows(), down.rows());
        assert_eq!(up.anchor(), 5, "the anchor does not move under the drag");
        assert!(up.covers(3) && !up.covers(6));
    }

    /// **The bug this module was written for.** A row of this interface is the
    /// transcript, then padding, then the pane — and none of the padding and
    /// none of the pane may come back on the clipboard. The narrowing to the
    /// transcript's columns is the caller's half; this is the rest of it.
    #[test]
    fn what_comes_back_is_the_text_and_not_the_padding_it_was_drawn_with() {
        let drawn = rows(&["~ sandbox: bwrap                    ", "  confined          "]);
        let mut s = Selection::begin(0);
        s.extend(1);
        assert_eq!(s.text(&drawn, RAIL), "sandbox: bwrap\nconfined");
    }

    /// A command's output is railed, and the rail is furniture too — but the
    /// indentation *inside* the output is not, because a log that lost its
    /// leading spaces is a log that no longer lines up.
    #[test]
    fn the_rail_comes_off_and_the_indentation_under_it_stays() {
        let drawn = rows(&[
            "$ cargo test",
            "  \u{2502} running 3 tests",
            "  \u{2502}     test one ... ok",
        ]);
        let mut s = Selection::begin(0);
        s.extend(2);
        assert_eq!(s.text(&drawn, RAIL), "cargo test\nrunning 3 tests\n    test one ... ok");
    }

    /// A drag that overshot into the blank space above a short transcript must
    /// not bring empty lines back with it — and a gap *between* two entries
    /// must, because without it two unrelated things run together.
    #[test]
    fn blank_rows_at_the_edges_go_and_the_gap_in_the_middle_stays() {
        let drawn = rows(&["   ", "» fix the build", "   ", "· looking", "   "]);
        let mut s = Selection::begin(0);
        s.extend(4);
        assert_eq!(s.text(&drawn, RAIL), "fix the build\n\nlooking");
    }

    /// A click is a selection of one row, because that is the request: select a
    /// line and it is copied.
    #[test]
    fn a_click_on_one_row_yields_that_row() {
        let drawn = rows(&["~ cleared", "» next thing"]);
        let s = Selection::begin(1);
        assert_eq!(s.text(&drawn, RAIL), "next thing");
    }

    /// Nothing is copied from nothing. A click in the empty space below a short
    /// transcript must not replace what somebody copied a minute ago.
    #[test]
    fn a_click_on_a_blank_row_yields_nothing_at_all() {
        let drawn = rows(&["     ", "» something"]);
        let s = Selection::begin(0);
        assert_eq!(s.text(&drawn, RAIL), "");
    }

    /// A selection that reaches past the rows it was made over is short rather
    /// than wrong: the transcript can be redrawn shorter between the drag and
    /// the release.
    #[test]
    fn a_row_that_is_no_longer_there_is_skipped_rather_than_guessed_at() {
        let drawn = rows(&["» one"]);
        let mut s = Selection::begin(0);
        s.extend(40);
        assert_eq!(s.text(&drawn, RAIL), "one");
    }

    /// The ASCII rail, for a terminal with no Unicode: the same furniture, the
    /// same width, so the same thing comes off.
    #[test]
    fn the_ascii_rail_is_stripped_as_the_unicode_one_is() {
        assert_eq!(strip_gutter("  | running", "  | "), "running");
        assert_eq!(strip_gutter("+ done", RAIL), "done");
        // A row with no gutter at all — nothing in this interface draws one,
        // but a row that somehow has none keeps every character it has.
        assert_eq!(strip_gutter("plain", RAIL), "plain", "two columns, or nothing at all");
    }
}
