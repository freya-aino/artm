//! One editable line: the buffer, the cursor and the keys that edit them.
//!
//! Shared by every place the client takes typed text -- [`crate::prompt`]'s
//! line, a free row of [`crate::form`], and [`crate::picker`]'s filter -- so a
//! key that edits text does the same thing in all of them. Each of the three
//! used to carry its own copy of the plain keys and none of them answered to
//! `<C-BS>` or `<C-Del>`, the two a user reaches for first.
//!
//! What it answers to, in three families:
//!
//! | keys | does |
//! |---|---|
//! | `<BS>` `<Del>` `<C-h>` `<C-d>` | delete a character back / forward |
//! | `<C-BS>` `<M-BS>` `<C-w>` | delete a word back |
//! | `<C-Del>` `<M-d>` | delete a word forward |
//! | `<C-u>` `<C-k>` | delete to the start / the end |
//! | `<Left>` `<Right>` `<C-b>` `<C-f>` | move a character |
//! | `<C-Left>` `<C-Right>` `<M-b>` `<M-f>` | move a word |
//! | `<Home>` `<End>` `<C-a>` `<C-e>` | move to the start / the end |
//! | `<C-y>` | put back what the last delete-to or delete-word took |
//! | `<C-z>` `<C-_>` | undo |
//!
//! `<C-h>` is in the table because it is the byte most terminals send for
//! `<C-BS>`, and the decoder reads `0x08` as `<C-BS>` already; a terminal that
//! sends `^H` for plain backspace is configured that way on purpose and then
//! gets word deletion, which is the lesser surprise than nothing.
//!
//! **A word** is a run of letters, digits and `_`, the way a GUI text field
//! counts one: `<C-BS>` after `fix the-parser` takes `parser`, not
//! `the-parser`. `<C-w>` keeps readline's whitespace word, because that is
//! the key whose meaning users already carry from a shell.
//!
//! Editing is by character, for the reason [`crate::prompt`] gives: a cursor
//! counted in bytes puts a backspace in the middle of a `日`.

use artm_config::{Key, KeyCode, Mods};

/// How many states undo keeps. A task line is short; this is far past what
/// anybody presses `<C-z>` for, and bounded so a long paste session cannot
/// grow it without limit.
const UNDO_DEPTH: usize = 100;

/// One line of text being edited.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Line {
    chars: Vec<char>,
    /// Where the next character goes: `0` is before the first, `len` after the
    /// last.
    cursor: usize,
    /// What the last kill took, for `<C-y>`.
    killed: Vec<char>,
    /// Earlier states, newest last, as `(chars, cursor)`.
    undo: Vec<(Vec<char>, usize)>,
    /// Whether the last edit was typing a character, so a run of typing is one
    /// undo step rather than one per letter.
    typing: bool,
}

impl Line {
    /// A line holding `text`, with the cursor at its end.
    #[must_use]
    pub fn new(text: &str) -> Self {
        let chars: Vec<char> = text.chars().collect();
        Self { cursor: chars.len(), chars, ..Self::default() }
    }

    #[must_use]
    pub fn text(&self) -> String {
        self.chars.iter().collect()
    }

    #[must_use]
    pub fn chars(&self) -> &[char] {
        &self.chars
    }

    #[must_use]
    pub const fn cursor(&self) -> usize {
        self.cursor
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.chars.is_empty()
    }

    /// Empty the line, as one undoable step.
    pub fn clear(&mut self) {
        if !self.chars.is_empty() {
            self.save();
            self.chars.clear();
            self.cursor = 0;
        }
    }

    /// Insert `text` at the cursor, without its control characters.
    ///
    /// A newline in a pasted line would reach a label, a branch name or a
    /// pane's emulator, none of which want it.
    pub fn paste(&mut self, text: &str) {
        let clean: Vec<char> = text.chars().filter(|c| !c.is_control()).collect();
        if clean.is_empty() {
            return;
        }
        self.save();
        self.chars.splice(self.cursor..self.cursor, clean.iter().copied());
        self.cursor += clean.len();
    }

    /// One keystroke. `true` if it was a key this line answers to, whether or
    /// not it changed anything; `false` leaves the key to the caller.
    pub fn key(&mut self, key: Key) -> bool {
        let ctrl = key.mods.contains(Mods::CTRL);
        let alt = key.mods.contains(Mods::ALT);
        let was_typing = std::mem::take(&mut self.typing);
        match (key.code, ctrl, alt) {
            (KeyCode::Char(c), false, false) if !c.is_control() => {
                if !was_typing {
                    self.save();
                }
                self.chars.insert(self.cursor, c);
                self.cursor += 1;
                self.typing = true;
            }
            (KeyCode::Space, false, false) => {
                if !was_typing {
                    self.save();
                }
                self.chars.insert(self.cursor, ' ');
                self.cursor += 1;
                self.typing = true;
            }

            (KeyCode::Backspace, false, false) => {
                if self.cursor > 0 {
                    self.save();
                    self.cursor -= 1;
                    self.chars.remove(self.cursor);
                }
            }
            (KeyCode::Delete, false, false) | (KeyCode::Char('d'), true, false) => {
                if self.cursor < self.chars.len() {
                    self.save();
                    self.chars.remove(self.cursor);
                }
            }
            (KeyCode::Backspace, _, _) | (KeyCode::Char('h'), true, false) => {
                let to = word_back(&self.chars, self.cursor);
                self.kill(to, self.cursor);
            }
            (KeyCode::Char('w'), true, false) => {
                let to = space_word_back(&self.chars, self.cursor);
                self.kill(to, self.cursor);
            }
            (KeyCode::Delete, _, _) | (KeyCode::Char('d'), false, true) => {
                let to = word_end(&self.chars, self.cursor);
                self.kill(self.cursor, to);
            }
            (KeyCode::Char('u'), true, false) => self.kill(0, self.cursor),
            (KeyCode::Char('k'), true, false) => self.kill(self.cursor, self.chars.len()),
            (KeyCode::Char('y'), true, false) => {
                if !self.killed.is_empty() {
                    let killed = self.killed.clone();
                    self.save();
                    self.chars.splice(self.cursor..self.cursor, killed.iter().copied());
                    self.cursor += killed.len();
                }
            }
            (KeyCode::Char('z' | '_' | '7'), true, false) => {
                if let Some((chars, cursor)) = self.undo.pop() {
                    self.chars = chars;
                    self.cursor = cursor;
                }
            }

            (KeyCode::Left, false, false) | (KeyCode::Char('b'), true, false) => {
                self.cursor = self.cursor.saturating_sub(1);
            }
            (KeyCode::Right, false, false) | (KeyCode::Char('f'), true, false) => {
                self.cursor = (self.cursor + 1).min(self.chars.len());
            }
            (KeyCode::Left, _, _) | (KeyCode::Char('b'), false, true) => {
                self.cursor = word_back(&self.chars, self.cursor);
            }
            (KeyCode::Right, _, _) | (KeyCode::Char('f'), false, true) => {
                self.cursor = word_end(&self.chars, self.cursor);
            }
            (KeyCode::Home, _, _) | (KeyCode::Char('a'), true, false) => self.cursor = 0,
            (KeyCode::End, _, _) | (KeyCode::Char('e'), true, false) => {
                self.cursor = self.chars.len();
            }
            _ => return false,
        }
        true
    }

    /// Delete `from..to`, keeping it for `<C-y>`.
    fn kill(&mut self, from: usize, to: usize) {
        if from >= to {
            return;
        }
        self.save();
        self.killed = self.chars.drain(from..to).collect();
        self.cursor = from;
    }

    fn save(&mut self) {
        if self.undo.len() == UNDO_DEPTH {
            self.undo.remove(0);
        }
        self.undo.push((self.chars.clone(), self.cursor));
    }
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// The start of the word before `at`, past whatever separates it from `at`.
#[must_use]
pub fn word_back(chars: &[char], mut at: usize) -> usize {
    while at > 0 && !is_word(chars[at - 1]) {
        at -= 1;
    }
    while at > 0 && is_word(chars[at - 1]) {
        at -= 1;
    }
    at
}

/// The end of the word after `at`, past whatever separates `at` from it.
fn word_end(chars: &[char], mut at: usize) -> usize {
    while at < chars.len() && !is_word(chars[at]) {
        at += 1;
    }
    while at < chars.len() && is_word(chars[at]) {
        at += 1;
    }
    at
}

/// Readline's `<C-w>`: back over whitespace, then over everything else.
fn space_word_back(chars: &[char], mut at: usize) -> usize {
    while at > 0 && chars[at - 1].is_whitespace() {
        at -= 1;
    }
    while at > 0 && !chars[at - 1].is_whitespace() {
        at -= 1;
    }
    at
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(text: &str, cursor: usize) -> Line {
        let mut l = Line::new(text);
        l.cursor = cursor;
        l
    }

    fn press(l: &mut Line, key: Key) {
        assert!(l.key(key), "{key:?} is a line-editing key");
    }

    fn with(code: KeyCode, mods: Mods) -> Key {
        Key::new(code, mods)
    }

    #[test]
    fn ctrl_backspace_and_alt_backspace_delete_the_word_before_the_cursor() {
        for key in [
            with(KeyCode::Backspace, Mods::CTRL),
            with(KeyCode::Backspace, Mods::ALT),
            Key::ctrl('h'),
        ] {
            let mut l = Line::new("fix the-parser ");
            press(&mut l, key);
            assert_eq!(l.text(), "fix the-", "{key:?}");
            press(&mut l, key);
            assert_eq!(l.text(), "fix ", "{key:?}");
        }
    }

    #[test]
    fn ctrl_w_takes_the_whitespace_word_as_a_shell_does() {
        let mut l = Line::new("fix the-parser ");
        press(&mut l, Key::ctrl('w'));
        assert_eq!(l.text(), "fix ");
    }

    #[test]
    fn ctrl_delete_and_alt_d_delete_the_word_after_the_cursor() {
        for key in [with(KeyCode::Delete, Mods::CTRL), with(KeyCode::Char('d'), Mods::ALT)] {
            let mut l = at("fix the parser", 3);
            press(&mut l, key);
            assert_eq!(l.text(), "fix parser", "{key:?}");
            assert_eq!(l.cursor(), 3);
        }
    }

    #[test]
    fn ctrl_arrows_and_alt_b_f_move_by_word() {
        let mut l = Line::new("fix the parser");
        press(&mut l, with(KeyCode::Left, Mods::CTRL));
        assert_eq!(l.cursor(), 8);
        press(&mut l, with(KeyCode::Char('b'), Mods::ALT));
        assert_eq!(l.cursor(), 4);
        press(&mut l, with(KeyCode::Right, Mods::CTRL));
        assert_eq!(l.cursor(), 7);
        press(&mut l, with(KeyCode::Char('f'), Mods::ALT));
        assert_eq!(l.cursor(), 14);
    }

    #[test]
    fn the_readline_keys_still_do_what_they_did() {
        let mut l = Line::new("fix the parser");
        press(&mut l, Key::ctrl('a'));
        assert_eq!(l.cursor(), 0);
        press(&mut l, Key::ctrl('f'));
        press(&mut l, Key::ctrl('k'));
        assert_eq!(l.text(), "f");
        press(&mut l, Key::ctrl('e'));
        press(&mut l, Key::ctrl('u'));
        assert_eq!(l.text(), "");
    }

    #[test]
    fn ctrl_y_puts_back_what_the_last_kill_took() {
        let mut l = Line::new("fix the parser");
        press(&mut l, with(KeyCode::Backspace, Mods::CTRL));
        press(&mut l, Key::ctrl('a'));
        press(&mut l, Key::ctrl('y'));
        assert_eq!(l.text(), "parserfix the ");
    }

    #[test]
    fn undo_steps_back_a_whole_run_of_typing_or_one_deletion() {
        let mut l = Line::new("fix");
        press(&mut l, Key::plain(KeyCode::Space));
        for c in "it".chars() {
            press(&mut l, Key::char(c));
        }
        press(&mut l, with(KeyCode::Backspace, Mods::CTRL));
        assert_eq!(l.text(), "fix ");
        press(&mut l, Key::ctrl('z'));
        assert_eq!(l.text(), "fix it");
        press(&mut l, Key::ctrl('z'));
        assert_eq!(l.text(), "fix");
        press(&mut l, Key::ctrl('z'));
        assert_eq!(l.text(), "fix", "nothing left to undo is not an error");
    }

    #[test]
    fn words_are_counted_in_characters_so_multibyte_text_survives() {
        let mut l = Line::new("修正 日本語");
        press(&mut l, with(KeyCode::Backspace, Mods::CTRL));
        assert_eq!(l.text(), "修正 ");
    }

    #[test]
    fn keys_a_line_has_no_use_for_are_left_to_the_caller() {
        let mut l = Line::new("x");
        for key in [
            Key::plain(KeyCode::Enter),
            Key::plain(KeyCode::Esc),
            Key::plain(KeyCode::Tab),
            Key::plain(KeyCode::Up),
            Key::ctrl('c'),
            with(KeyCode::Char('j'), Mods::ALT),
        ] {
            assert!(!l.key(key), "{key:?}");
        }
        assert_eq!(l.text(), "x");
    }
}
