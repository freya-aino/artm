//! The line editor: a caption, one editable line, and two keys that end it.
//!
//! Eight bindings in `DEFAULT_BINDINGS` ask the user for a line of text —
//! `run.set_label`, `run.send_prompt`, `agent.broadcast`, `session.new`,
//! `worktree.new_session`, `agent.spawn_in_new_worktree` and `:` — and every
//! one of them reported its own name on the status row, because the client
//! could not read a line. This is that missing primitive, and nothing else:
//! text and arithmetic, with no compositor, no socket and no keymap in it, so
//! what it renders and what editing does to it are testable without a terminal.
//! [`crate::attach`] decides what a finished line *means*; this module does not
//! know.
//!
//! Four decisions:
//!
//! - **A prompt owns the keyboard while it is open, `<Esc>` included.** The
//!   passthrough list exists to keep artm's hands off the keys the program in
//!   the pane owns — `<C-c>`, `<C-d>`, `<Esc>` — and it is checked *before* the
//!   keymap for that reason. A prompt has to override it: a line editor that
//!   let `<C-c>` through would send a `^C` to whatever the agent is running
//!   while the user thought they were abandoning a prompt, and one that let
//!   `<Esc>` through would be a box with no way out that also interrupted
//!   vim. [`InputRouter::set_capture`](crate::keys::InputRouter::set_capture) is the
//!   switch, and it is the strongest claim on the keyboard in this client.
//!
//!   **Why it cannot strand anybody**, which is the question this tree has
//!   already paid for once — `:` entered a mode with nothing bound in it, and
//!   a mode swallows every key it has no binding for, so there was no
//!   keystroke that left it ([`artm_config::Keymap::is_escapable`] and
//!   `KeyProblem::StrandedMode` are the invariant that came out of that). The
//!   argument here is a different one, and it is stronger than a binding:
//!   `<Esc>` and `<C-c>` are answered by [`Prompt::key`] *itself*, not by a
//!   keymap entry, so no `keymap.toml` can unbind them; the prompt is on the
//!   screen in a box whose footer names both; and capture lives and dies with
//!   the overlay, which is one `Option` — the client cannot be capturing
//!   without a box on the screen saying so.
//! - **Editing is by character.** A label is whatever a user types, which is
//!   routinely not ASCII, and a cursor counted in bytes puts a backspace in the
//!   middle of a `日`. The buffer is a `Vec<char>` and every index in here is a
//!   character index; the bytes are made once, at [`Prompt::text`].
//! - **The field does not grow as you type.** The box is centred, so a width
//!   that followed the text would move the whole prompt sideways on every
//!   keystroke. The field is a fixed share of the screen and the *text*
//!   scrolls inside it, which is what a one-line editor does everywhere else.
//! - **It is drawn in the which-key panel's box.** [`crate::help::Panel`] owns
//!   borders, centring and clipping, and a second implementation of those
//!   would be a second set of off-by-ones for [`crate::paint`] to trip over.

use artm_config::{Key, KeyCode, Mods};
use artm_core::{Pos, Rect};

use crate::help::Panel;

/// The widest the editable field is drawn, before the screen narrows it.
///
/// Wide enough for a commit-message-shaped sentence and narrower than a modern
/// terminal, so the box reads as a dialog over the panes rather than as a band
/// across them.
const FIELD_COLS: usize = 60;

/// What the user typed in front of the text, so the line reads as a prompt
/// rather than as a stray row of words.
const MARKER: &str = "> ";

/// What a keystroke did to a prompt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Still open: the key edited the buffer, moved the cursor, or did nothing.
    Open,
    /// `<CR>`: the line, as typed. Trimmed of surrounding whitespace, because
    /// every caller of this is naming something and a trailing space in a
    /// branch name is a typo nobody means.
    Accepted(String),
    /// `<Esc>` or `<C-c>`: nothing happens, and nothing is sent.
    Cancelled,
}

/// A one-line editor: a caption, a buffer and a cursor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Prompt {
    caption: String,
    /// The line under the field, which names the keys that end the prompt.
    hint: String,
    chars: Vec<char>,
    /// Where the next character goes, counted in characters: `0` is before the
    /// first and `chars.len()` is after the last.
    cursor: usize,
}

impl Prompt {
    /// An empty prompt with `caption` over it.
    #[must_use]
    pub fn new(caption: impl Into<String>) -> Self {
        Self {
            caption: caption.into(),
            hint: "<CR> accepts · <Esc> abandons".to_owned(),
            chars: Vec::new(),
            cursor: 0,
        }
    }

    /// A prompt that starts with text in it, cursor at the end.
    ///
    /// What a rename wants: `run.set_label` on a run that already has a label
    /// is an edit of that label, and starting from an empty field would make
    /// the common case — adding a word — a retype.
    #[must_use]
    pub fn with_text(mut self, text: &str) -> Self {
        self.chars = text.chars().collect();
        self.cursor = self.chars.len();
        self
    }

    /// Replace the line under the field.
    #[must_use]
    pub fn with_hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = hint.into();
        self
    }

    /// The line as typed.
    #[must_use]
    pub fn text(&self) -> String {
        self.chars.iter().collect()
    }

    /// Where the cursor is, in characters.
    #[must_use]
    pub const fn cursor(&self) -> usize {
        self.cursor
    }

    #[must_use]
    pub fn caption(&self) -> &str {
        &self.caption
    }

    /// Insert pasted text at the cursor.
    ///
    /// Control characters are dropped rather than inserted: a paste that
    /// carries a newline is somebody pasting a line, and a `\n` in a label
    /// would reach the roster and then the pane's own emulator. A paste does
    /// **not** accept the prompt — the user still presses `<CR>` — because a
    /// multi-line paste would otherwise fire the action on whichever line
    /// happened to arrive first.
    pub fn paste(&mut self, text: &str) {
        for c in text.chars().filter(|c| !c.is_control()) {
            self.chars.insert(self.cursor, c);
            self.cursor += 1;
        }
    }

    /// One keystroke.
    ///
    /// Every key this does not recognise is swallowed and reported as
    /// [`Outcome::Open`], which is the same stance a mode takes: the user is
    /// typing into artm, so a key artm has no use for must not fall through to
    /// the pane behind the box.
    pub fn key(&mut self, key: Key) -> Outcome {
        // Nothing here is bound to Alt, and `<M-x>` inserting an `x` would be a
        // keystroke the user did not type.
        if key.mods.contains(Mods::ALT) {
            return Outcome::Open;
        }
        let ctrl = key.mods.contains(Mods::CTRL);
        match (key.code, ctrl) {
            (KeyCode::Enter, false) => return Outcome::Accepted(self.text().trim().to_owned()),
            // Answered here rather than through the keymap, so no configuration
            // can take the way out away. See the module doc.
            (KeyCode::Esc, _) | (KeyCode::Char('c' | 'g'), true) => return Outcome::Cancelled,
            (KeyCode::Backspace, false) => {
                if self.cursor > 0 {
                    self.cursor -= 1;
                    self.chars.remove(self.cursor);
                }
            }
            (KeyCode::Delete, false) => {
                if self.cursor < self.chars.len() {
                    self.chars.remove(self.cursor);
                }
            }
            (KeyCode::Left, false) | (KeyCode::Char('b'), true) => {
                self.cursor = self.cursor.saturating_sub(1);
            }
            (KeyCode::Right, false) | (KeyCode::Char('f'), true) => {
                self.cursor = (self.cursor + 1).min(self.chars.len());
            }
            (KeyCode::Home, false) | (KeyCode::Char('a'), true) => self.cursor = 0,
            (KeyCode::End, false) | (KeyCode::Char('e'), true) => self.cursor = self.chars.len(),
            // The readline keys, because this is a readline-shaped field and a
            // user who knows `<C-u>` will try it before they try holding
            // backspace down.
            (KeyCode::Char('u'), true) => {
                self.chars.drain(..self.cursor);
                self.cursor = 0;
            }
            (KeyCode::Char('k'), true) => {
                self.chars.truncate(self.cursor);
            }
            (KeyCode::Char('w'), true) => self.kill_word(),
            (KeyCode::Space, false) => self.insert(' '),
            (KeyCode::Char(c), false) => self.insert(c),
            _ => {}
        }
        Outcome::Open
    }

    fn insert(&mut self, c: char) {
        self.chars.insert(self.cursor, c);
        self.cursor += 1;
    }

    /// Delete back to the start of the word the cursor is after.
    ///
    /// The whitespace immediately behind the cursor goes with the word, so
    /// `<C-w>` after `fix the bug ` deletes `bug ` rather than one space.
    fn kill_word(&mut self) {
        let mut at = self.cursor;
        while at > 0 && self.chars[at - 1].is_whitespace() {
            at -= 1;
        }
        while at > 0 && !self.chars[at - 1].is_whitespace() {
            at -= 1;
        }
        self.chars.drain(at..self.cursor);
        self.cursor = at;
    }

    /// Lay the prompt out as a box centred in `area`.
    ///
    /// `None` on a screen too small for one, which [`Panel::boxed`] decides.
    /// The panel carries the cursor's position, so the terminal's own cursor
    /// sits in the field: a prompt that hid it would be a box with no sign
    /// that it is listening.
    #[must_use]
    pub fn panel(&self, area: Rect) -> Option<Panel> {
        let width = usize::from(area.w).saturating_sub(4).clamp(1, FIELD_COLS);
        let field = width.saturating_sub(MARKER.chars().count()).max(1);
        // The text scrolls under a fixed field rather than the field growing:
        // with the cursor past the right-hand edge the window starts far enough
        // back to put it on the last column.
        let start = if self.cursor >= field { self.cursor + 1 - field } else { 0 };
        let shown: String = self.chars.iter().skip(start).take(field).collect();
        let mut line = String::from(MARKER);
        line.push_str(&shown);
        let used = line.chars().count();
        if used < width {
            line.push_str(&" ".repeat(width - used));
        }
        let mut panel = Panel::boxed(&self.caption, &[line], &self.hint, area)?;
        // One for the border, then the marker, then however far into the window
        // the cursor is. Clamped into the box, which only bites on a screen so
        // narrow that `boxed` clipped the field.
        let col = 1 + MARKER.chars().count() + (self.cursor - start);
        panel.cursor = Some(Pos::new(
            u16::try_from(col).unwrap_or(u16::MAX).min(panel.rect.w.saturating_sub(1)),
            Panel::BODY_TOP,
        ));
        Some(panel)
    }
}

/// What a keystroke did to a confirmation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    /// Still up: the key was not one of the two answers.
    Open,
    /// `y`: do it.
    Yes,
    /// Anything that means no — `n`, `<Esc>`, `<C-c>`, and `<CR>`, which is
    /// the default.
    No,
}

/// A yes-or-no question, whose default is no.
///
/// **Its own overlay rather than an [`Intent`](crate::attach::Intent) on
/// [`Prompt`].** A prompt is a *line editor*: it has a buffer, a cursor, a
/// readline keymap and an `Accepted(String)` that callers read as text. A
/// confirmation has two answers and no text at all, and riding it on the prompt
/// would mean a user could type `maybe` and press `<CR>`, and that the handler
/// would have to decide what an empty accepted line meant — which for
/// `Intent::NewSession` already means "let the daemon name it". The cost of a
/// second type is one `key` function and one `panel`; both are short, and the
/// box they draw is [`Panel::boxed`]'s, so there is no second set of
/// off-by-ones.
///
/// Three rules, and each of them is the kind of thing a confirmation gets wrong:
///
/// - **The question names what will be closed and what is in it.** "kill
///   project artm — 2 agents, 1 shell?" and not "are you sure?". A
///   confirmation that does not say what it is about is one the user answers
///   from memory of what they pressed.
/// - **The default is no.** `<CR>` — the key a user hits to get a box off the
///   screen — answers no, and so do `<Esc>`, `<C-c>` and `n`. Only `y` is yes.
/// - **Nothing is sent until the answer is yes.** The caller holds what it
///   would do and asks first; see `Attachment::confirm`.
///
/// `<Esc>` is answered here rather than through the keymap, for the same reason
/// [`Prompt`] answers it here: no `keymap.toml` can take the way out away. See
/// this module's doc.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Confirm {
    question: String,
    hint: String,
}

impl Confirm {
    /// A question, which must name what it is about.
    #[must_use]
    pub fn new(question: impl Into<String>) -> Self {
        Self {
            question: question.into(),
            // `y` first because it is the only key that does anything, and the
            // two that do not are named together because they are one answer.
            hint: "y confirms · <CR>/<Esc> cancels".to_owned(),
        }
    }

    #[must_use]
    pub fn question(&self) -> &str {
        &self.question
    }

    /// One keystroke.
    ///
    /// Every key that is not an answer leaves the question up, which is the
    /// same stance [`Prompt::key`] takes: the box is on the screen and a key
    /// that fell through would reach the pane behind it.
    pub fn key(&self, key: Key) -> Answer {
        if key.mods.contains(Mods::ALT) {
            return Answer::Open;
        }
        let ctrl = key.mods.contains(Mods::CTRL);
        match (key.code, ctrl) {
            (KeyCode::Char('y' | 'Y'), false) => Answer::Yes,
            (KeyCode::Char('n' | 'N'), false)
            | (KeyCode::Enter, false)
            | (KeyCode::Esc, _)
            | (KeyCode::Char('c' | 'g'), true) => Answer::No,
            _ => Answer::Open,
        }
    }

    /// Lay the question out as a box centred in `area`.
    ///
    /// No cursor: there is nothing to type into, and a cursor in a box that
    /// takes one letter would be an invitation to type a word. `None` on a
    /// screen too small for a box, which [`Panel::boxed`] decides.
    #[must_use]
    pub fn panel(&self, area: Rect) -> Option<Panel> {
        let width = usize::from(area.w).saturating_sub(4).clamp(1, FIELD_COLS);
        // Clipped to the box rather than wrapped: a question that reflowed
        // would change how many rows the box is, and the caller composes the
        // text short enough to read.
        let mut line: String = self.question.chars().take(width).collect();
        let used = line.chars().count();
        if used < width {
            line.push_str(&" ".repeat(width - used));
        }
        Panel::boxed("confirm", &[line], &self.hint, area)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const AREA: Rect = Rect::new(0, 0, 80, 23);

    fn typed(p: &mut Prompt, s: &str) {
        for c in s.chars() {
            assert_eq!(p.key(Key::char(c)), Outcome::Open);
        }
    }

    /// The box a user sees: the caption over it, what they typed in it, and
    /// the two keys that end it named under it. If this regresses, the prompt
    /// is a box with no visible way out — which is the bug this tree already
    /// found once in command mode.
    #[test]
    fn the_prompt_draws_its_caption_its_text_and_the_keys_that_end_it() {
        let mut p = Prompt::new("label for run:3");
        typed(&mut p, "fix the parser");
        let panel = p.panel(AREA).expect("80x23 holds a prompt");
        let text = panel.lines.join("\n");
        assert!(text.contains("label for run:3"), "{text}");
        assert!(text.contains("> fix the parser"), "{text}");
        assert!(text.contains("<CR>") && text.contains("<Esc>"), "{text}");
        for line in &panel.lines {
            assert_eq!(
                line.chars().count(),
                usize::from(panel.rect.w),
                "the painter patches a rect: {line:?}"
            );
        }
    }

    /// The cursor is the only sign a box is listening, and it has to be where
    /// the next character will land.
    #[test]
    fn the_cursor_sits_on_the_column_the_next_character_goes_in() {
        let mut p = Prompt::new("name");
        typed(&mut p, "abc");
        let panel = p.panel(AREA).expect("fits");
        let at = panel.cursor.expect("a prompt carries a cursor");
        assert_eq!(at.row, Panel::BODY_TOP);
        let row = &panel.lines[usize::from(at.row)];
        let before: String = row.chars().take(usize::from(at.col)).collect();
        assert_eq!(before, "│> abc", "{row:?}");
        let _ = p.key(Key::plain(KeyCode::Left));
        let moved = p.panel(AREA).expect("fits").cursor.expect("cursor");
        assert_eq!(moved.col + 1, at.col, "left moves it one column");
    }

    /// A label is whatever a user types, and a cursor counted in bytes puts a
    /// backspace in the middle of a character.
    #[test]
    fn editing_is_by_character_so_multibyte_text_survives_a_backspace() {
        let mut p = Prompt::new("label");
        typed(&mut p, "日本語");
        assert_eq!(p.cursor(), 3, "three characters, nine bytes");
        let _ = p.key(Key::plain(KeyCode::Backspace));
        assert_eq!(p.text(), "日本");
        let _ = p.key(Key::plain(KeyCode::Home));
        let _ = p.key(Key::plain(KeyCode::Delete));
        assert_eq!(p.text(), "本", "and so is a delete at the front");
    }

    #[test]
    fn the_readline_keys_edit_the_buffer_the_way_a_shell_would() {
        let mut p = Prompt::new("c");
        typed(&mut p, "fix the bug ");
        let _ = p.key(Key::ctrl('w'));
        assert_eq!(p.text(), "fix the ", "the trailing space goes with the word");
        let _ = p.key(Key::ctrl('w'));
        assert_eq!(p.text(), "fix ");
        let _ = p.key(Key::ctrl('u'));
        assert_eq!(p.text(), "");
        assert_eq!(p.cursor(), 0);

        typed(&mut p, "abcdef");
        let _ = p.key(Key::ctrl('a'));
        let _ = p.key(Key::ctrl('f'));
        let _ = p.key(Key::ctrl('k'));
        assert_eq!(p.text(), "a", "<C-k> kills to the end of the line");
    }

    #[test]
    fn enter_accepts_the_trimmed_line_and_escape_accepts_nothing() {
        let mut p = Prompt::new("branch");
        typed(&mut p, "  fix/parser  ");
        assert_eq!(
            p.key(Key::plain(KeyCode::Enter)),
            Outcome::Accepted("fix/parser".to_owned()),
            "a trailing space in a branch name is a typo nobody means"
        );
        assert_eq!(p.key(Key::plain(KeyCode::Esc)), Outcome::Cancelled);
        // And `<C-c>`, which is the other key a user reaches for and which the
        // passthrough list would otherwise have sent to the pane.
        assert_eq!(p.key(Key::ctrl('c')), Outcome::Cancelled);
    }

    /// Every key, not only the ones it uses: a key that fell through would
    /// reach the pane behind the box.
    #[test]
    fn a_key_the_prompt_has_no_use_for_is_swallowed_rather_than_passed_on() {
        let mut p = Prompt::new("c");
        for key in [
            Key::plain(KeyCode::F(5)),
            Key::plain(KeyCode::Tab),
            Key::plain(KeyCode::PageUp),
            Key::ctrl('z'),
            Key::new(KeyCode::Char('j'), Mods::ALT),
        ] {
            assert_eq!(p.key(key), Outcome::Open, "{key:?}");
        }
        assert_eq!(p.text(), "", "and none of them typed anything");
    }

    /// A centred box that grew as you typed would walk sideways across the
    /// screen; the text scrolls under a fixed field instead.
    #[test]
    fn the_box_keeps_its_width_and_the_text_scrolls_under_the_cursor() {
        let mut p = Prompt::new("name");
        let empty = p.panel(AREA).expect("fits").rect;
        typed(&mut p, &"x".repeat(200));
        let full = p.panel(AREA).expect("fits");
        assert_eq!(full.rect, empty, "the box must not move as the line grows");
        let row = &full.lines[usize::from(Panel::BODY_TOP)];
        assert!(row.contains("> xxx"), "{row:?}");
        let at = full.cursor.expect("cursor");
        assert_eq!(
            at.col,
            full.rect.w - 2,
            "with the cursor at the end of a long line it sits on the field's last column"
        );
        // And it comes back: Home scrolls the window to the start.
        let _ = p.key(Key::plain(KeyCode::Home));
        let home = p.panel(AREA).expect("fits");
        assert_eq!(home.cursor.expect("cursor").col, 3, "│, then the two-column marker");
    }

    /// A paste is text, not keys, and not an accept: a multi-line paste must
    /// not fire the action on whichever line arrived first.
    #[test]
    fn a_paste_is_inserted_without_its_control_characters_and_does_not_accept() {
        let mut p = Prompt::new("c");
        p.paste("fix\nthe\tbug");
        assert_eq!(p.text(), "fixthebug");
        assert_eq!(p.cursor(), 9);
    }

    #[test]
    fn a_rename_starts_from_the_label_it_is_renaming() {
        let mut p = Prompt::new("label").with_text("parser");
        assert_eq!(p.cursor(), 6, "the cursor is after the text, ready to add a word");
        typed(&mut p, " fix");
        assert_eq!(p.key(Key::plain(KeyCode::Enter)), Outcome::Accepted("parser fix".to_owned()));
    }

    /// A confirmation is a question, and the box has to say what is being
    /// asked and which keys answer it. A box that said "are you sure?" would be
    /// one the user answers from memory of what they pressed.
    #[test]
    fn a_confirmation_draws_its_question_and_the_keys_that_answer_it() {
        let c = Confirm::new("kill project artm — 2 agents, 1 shell?");
        let panel = c.panel(AREA).expect("80x23 holds a box");
        let text = panel.lines.join("\n");
        assert!(text.contains("2 agents, 1 shell"), "{text}");
        assert!(text.contains('y') && text.contains("<Esc>"), "both answers named: {text}");
        assert!(panel.cursor.is_none(), "there is nothing to type into");
        for line in &panel.lines {
            assert_eq!(
                line.chars().count(),
                usize::from(panel.rect.w),
                "the painter patches a rect: {line:?}"
            );
        }
    }

    /// **The default is no**, and `<CR>` is the key people press to get a box
    /// off the screen. If `<CR>` ever answered yes, every confirmation in this
    /// client would be a formality.
    #[test]
    fn only_y_is_yes_and_everything_else_that_answers_at_all_is_no() {
        let c = Confirm::new("kill agent fix — Working?");
        for key in [Key::char('y'), Key::char('Y')] {
            assert_eq!(c.key(key), Answer::Yes, "{key:?}");
        }
        for key in [
            Key::char('n'),
            Key::char('N'),
            Key::plain(KeyCode::Enter),
            Key::plain(KeyCode::Esc),
            Key::ctrl('c'),
            Key::ctrl('g'),
        ] {
            assert_eq!(c.key(key), Answer::No, "{key:?}");
        }
        // Everything else leaves the question up rather than falling through to
        // the pane behind the box.
        for key in [
            Key::plain(KeyCode::Tab),
            Key::plain(KeyCode::F(5)),
            Key::char('q'),
            Key::ctrl('d'),
            Key::new(KeyCode::Char('y'), Mods::ALT),
        ] {
            assert_eq!(c.key(key), Answer::Open, "{key:?}");
        }
    }

    #[test]
    fn a_terminal_too_small_for_a_box_gets_none_rather_than_a_broken_one() {
        let p = Prompt::new("name");
        assert!(p.panel(Rect::new(0, 0, 23, 20)).is_none());
        assert!(p.panel(Rect::new(0, 0, 80, 6)).is_none());
    }
}
