//! The line you type into.
//!
//! A chat needs somewhere to type, and the smallest honest version of that is
//! one line with a cursor in it. It is here, pure and on its own, because the
//! part of a text editor that goes wrong is the part that does arithmetic on
//! byte offsets: a cursor that lands inside a multi-byte character panics in
//! release as surely as in debug, and the way to be sure it never does is to
//! test it without a terminal in the way.
//!
//! What it deliberately is not: multi-line or history-browsing. A composer that
//! grew those would be a small editor nobody asked for, and the keys it would
//! need (`Up` for history) are the keys a transcript wants for scrolling. The
//! one gesture it does owe is submitting, and `Enter` is it.
//!
//! The *editing* keys are another matter, and this used to disclaim them too.
//! `^A`, `^E`, `^K`, `^W`, `^U` and Alt+B/F are not a feature a line editor
//! adds, they are what a hand that has used a shell, a browser address bar or
//! any other single line of text already knows -- a composer that answers
//! `^A` by typing nothing is not minimal, it is broken. So the motions and the
//! kills are here, one method each, and `screen.rs` is the only thing that
//! decides which key reaches which. What is still refused is anything that
//! needs a second line or a history.

/// One line of input, and where the cursor is in it.
#[derive(Debug, Default, Clone)]
pub struct Composer {
    text: String,
    /// A byte index into `text`, always on a character boundary.
    cursor: usize,
}

impl Composer {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn text(&self) -> &str {
        &self.text
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    /// Where the cursor is, counted in characters from the start.
    ///
    /// Characters rather than bytes, because that is what a column is. Width is
    /// not display width: artm-grid owns the double-width question, and a
    /// cursor one column out is a cosmetic bug where a cursor inside a
    /// character is a crash.
    #[must_use]
    pub fn cursor_col(&self) -> usize {
        self.text[..self.cursor].chars().count()
    }

    pub fn insert(&mut self, c: char) {
        self.text.insert(self.cursor, c);
        self.cursor += c.len_utf8();
    }

    /// Insert pasted text, with its newlines flattened to spaces.
    ///
    /// Flattened rather than refused: pasting three lines of a stack trace into
    /// a chat is an ordinary thing to do, and a composer that is one line has
    /// to say what it does with the rest. One message, one submission.
    pub fn insert_str(&mut self, text: &str) {
        for c in text.chars() {
            match c {
                '\n' | '\r' | '\t' => self.insert(' '),
                c if c.is_control() => {}
                c => self.insert(c),
            }
        }
    }

    /// Delete the character before the cursor. `false` when there was none.
    pub fn backspace(&mut self) -> bool {
        let Some(prev) = self.text[..self.cursor].chars().next_back() else { return false };
        let at = self.cursor - prev.len_utf8();
        self.text.remove(at);
        self.cursor = at;
        true
    }

    /// Delete the character under the cursor. `false` when there was none.
    ///
    /// `Delete`, and `^D` on a line that is not empty -- which is why `^D`'s
    /// other meaning is reachable only on an empty one: a key that both edits
    /// and quits has to pick by something, and "there is nothing left to edit"
    /// is the same rule a shell uses.
    pub fn delete(&mut self) -> bool {
        if self.text[self.cursor..].chars().next().is_none() {
            return false;
        }
        // `String::remove` takes a byte index on a character boundary and
        // removes the whole character there, which is exactly the invariant
        // `cursor` carries.
        self.text.remove(self.cursor);
        true
    }

    /// Delete the word before the cursor, as `^W` does in a shell.
    pub fn delete_word(&mut self) {
        let head = &self.text[..self.cursor];
        let trimmed = head.trim_end_matches(' ');
        let start = trimmed.rfind(' ').map_or(0, |i| i + 1);
        self.text.replace_range(start..self.cursor, "");
        self.cursor = start;
    }

    /// Delete from the cursor to the end of the line, as `^K` does.
    /// `false` when the cursor was already at the end.
    pub fn kill_to_end(&mut self) -> bool {
        if self.cursor == self.text.len() {
            return false;
        }
        self.text.truncate(self.cursor);
        true
    }

    /// Move to the start of the word before the cursor, as `Alt+B` does.
    ///
    /// The same boundary [`Self::delete_word`] deletes to, deliberately: a
    /// motion and a kill that disagreed about where a word starts would make
    /// `Alt+B` then `^K` delete something other than what `^W` does.
    pub fn word_left(&mut self) {
        let head = &self.text[..self.cursor];
        let trimmed = head.trim_end_matches(' ');
        self.cursor = trimmed.rfind(' ').map_or(0, |i| i + 1);
    }

    /// Move past the word after the cursor, as `Alt+F` does.
    pub fn word_right(&mut self) {
        let tail = &self.text[self.cursor..];
        let spaces = tail.len() - tail.trim_start_matches(' ').len();
        let rest = &tail[spaces..];
        self.cursor += spaces + rest.find(' ').unwrap_or(rest.len());
    }

    /// Replace what is typed, putting the cursor at the end.
    ///
    /// For `<Tab>` completion, which is the only thing that writes into the
    /// composer on the user's behalf. Deliberately not a general setter: a
    /// composer whose contents could be rewritten from anywhere is a composer
    /// a user watches change under their hands.
    pub fn set(&mut self, text: impl Into<String>) {
        self.clear();
        self.insert_str(&text.into());
    }

    /// Throw the line away, as `^U` does.
    pub fn clear(&mut self) {
        self.text.clear();
        self.cursor = 0;
    }

    pub fn left(&mut self) {
        if let Some(prev) = self.text[..self.cursor].chars().next_back() {
            self.cursor -= prev.len_utf8();
        }
    }

    pub fn right(&mut self) {
        if let Some(next) = self.text[self.cursor..].chars().next() {
            self.cursor += next.len_utf8();
        }
    }

    pub fn home(&mut self) {
        self.cursor = 0;
    }

    pub fn end(&mut self) {
        self.cursor = self.text.len();
    }

    /// Take the line to send it, or `None` if there is nothing to send.
    ///
    /// Blank is nothing: `Enter` on an empty line, or on spaces, must not send
    /// a message the model has to interpret. Trimmed, because trailing
    /// whitespace in a chat message is never meant.
    pub fn take(&mut self) -> Option<String> {
        let text = self.text.trim().to_owned();
        self.clear();
        if text.is_empty() { None } else { Some(text) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with(text: &str) -> Composer {
        let mut c = Composer::new();
        c.insert_str(text);
        c
    }

    #[test]
    fn typing_a_line_and_sending_it_gives_the_line_back_trimmed() {
        let mut c = with("  fix the build  ");
        assert_eq!(c.take().as_deref(), Some("fix the build"));
        assert!(c.is_empty(), "sending clears the line");
        assert_eq!(c.cursor_col(), 0);
    }

    #[test]
    fn a_blank_line_sends_nothing() {
        assert_eq!(Composer::new().take(), None);
        assert_eq!(with("    ").take(), None, "nor does whitespace");
    }

    /// The bug class this module exists to make impossible: a cursor that
    /// lands inside a character.
    #[test]
    fn editing_never_splits_a_multi_byte_character() {
        let mut c = with("héllo ✓ wörld");
        // All the way left one character at a time, inserting as we go.
        for _ in 0..20 {
            c.left();
        }
        assert_eq!(c.cursor_col(), 0);
        c.insert('→');
        assert!(c.text().starts_with('→'), "{:?}", c.text());

        c.end();
        // And all the way back with backspace, which is the operation that
        // would panic on a byte-indexed cursor.
        while c.backspace() {}
        assert!(c.is_empty(), "{:?}", c.text());
        assert_eq!(c.cursor_col(), 0);
    }

    #[test]
    fn the_cursor_is_counted_in_characters_not_bytes() {
        let mut c = with("✓✓✓");
        assert_eq!(c.cursor_col(), 3, "three characters, nine bytes");
        c.left();
        assert_eq!(c.cursor_col(), 2);
        c.home();
        assert_eq!(c.cursor_col(), 0);
        c.right();
        assert_eq!(c.cursor_col(), 1);
    }

    #[test]
    fn inserting_happens_where_the_cursor_is() {
        let mut c = with("ac");
        c.left();
        c.insert('b');
        assert_eq!(c.text(), "abc");
        assert_eq!(c.cursor_col(), 2, "and the cursor follows what was typed");
    }

    #[test]
    fn deleting_a_word_takes_the_word_and_its_trailing_spaces() {
        let mut c = with("fix the build   ");
        c.delete_word();
        assert_eq!(c.text(), "fix the ");
        c.delete_word();
        assert_eq!(c.text(), "fix ");
        c.delete_word();
        assert_eq!(c.text(), "");
        c.delete_word();
        assert_eq!(c.text(), "", "and an empty line survives being asked again");
    }

    #[test]
    fn deleting_forward_takes_the_character_under_the_cursor() {
        let mut c = with("abc");
        assert!(!c.delete(), "nothing is under a cursor at the end");
        c.home();
        assert!(c.delete());
        assert_eq!(c.text(), "bc");
        assert_eq!(c.cursor_col(), 0, "and the cursor stays where it was");
    }

    /// The operation a byte-indexed cursor would panic on, which is why this
    /// module exists at all.
    #[test]
    fn deleting_forward_never_splits_a_multi_byte_character() {
        let mut c = with("héllo ✓ wörld");
        c.home();
        while c.delete() {}
        assert!(c.is_empty(), "{:?}", c.text());
        assert_eq!(c.cursor_col(), 0);
    }

    #[test]
    fn killing_to_the_end_leaves_what_is_behind_the_cursor() {
        let mut c = with("fix the build");
        assert!(!c.kill_to_end(), "there is nothing ahead of a cursor at the end");
        for _ in 0..5 {
            c.left();
        }
        assert!(c.kill_to_end());
        assert_eq!(c.text(), "fix the ");
        assert_eq!(c.cursor_col(), 8, "the cursor is where the line now ends");
    }

    /// The motions and `^W` have to agree about where a word starts, or
    /// Alt+B then `^K` would cut something other than the word `^W` deletes.
    #[test]
    fn the_word_motions_land_on_the_same_boundary_delete_word_uses() {
        let mut c = with("fix the build   ");
        c.word_left();
        assert_eq!(c.cursor_col(), 8, "past the trailing spaces and onto `build`");
        c.word_left();
        assert_eq!(c.cursor_col(), 4);
        c.word_left();
        assert_eq!(c.cursor_col(), 0);
        c.word_left();
        assert_eq!(c.cursor_col(), 0, "and the start of the line is a floor");

        c.word_right();
        assert_eq!(c.cursor_col(), 3, "the end of `fix`");
        c.word_right();
        assert_eq!(c.cursor_col(), 7);
        c.word_right();
        assert_eq!(c.cursor_col(), 13);
        c.word_right();
        assert_eq!(c.cursor_col(), 16, "and the end of the line is a ceiling");

        // The same boundary, reached the other way: a word motion followed by
        // a kill to the end cuts exactly the word `^W` would have deleted.
        let mut a = with("fix the build");
        a.word_left();
        a.kill_to_end();
        let mut b = with("fix the build");
        b.delete_word();
        assert_eq!(a.text(), b.text());
    }

    #[test]
    fn the_word_motions_never_split_a_multi_byte_character() {
        let mut c = with("héllo wörld ✓✓");
        c.home();
        for _ in 0..5 {
            c.word_right();
        }
        assert_eq!(c.cursor_col(), 14, "at the end, in characters");
        for _ in 0..5 {
            c.word_left();
        }
        assert_eq!(c.cursor_col(), 0);
        // The invariant itself: the cursor is always on a boundary, which an
        // insert at that position would panic on if it were not.
        c.word_right();
        c.insert('→');
        assert_eq!(c.text(), "héllo→ wörld ✓✓");
    }

    /// Pasting a stack trace into a one-line composer is an ordinary thing to
    /// do, so it has to mean something rather than fail.
    #[test]
    fn pasted_newlines_become_spaces_and_control_bytes_are_dropped() {
        let c = with("error: one\nerror: two\r\n\ttabbed\x07");
        assert_eq!(
            c.text(),
            "error: one error: two   tabbed",
            "\\r, \\n and \\t each become one space"
        );
        assert!(!c.text().contains('\n'), "{:?}", c.text());
        assert!(!c.text().contains('\x07'), "{:?}", c.text());
    }

    #[test]
    fn clearing_throws_the_line_away() {
        let mut c = with("never mind");
        c.clear();
        assert!(c.is_empty());
        assert_eq!(c.take(), None);
    }
}
