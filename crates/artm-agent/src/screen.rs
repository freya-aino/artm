//! The chat, the line you type into, and one row that says where the run is.
//!
//! Three regions, top to bottom: the transcript, the composer, the status row.
//! There is no pane layout here and there is not going to be one — this is
//! **one** agent, and the thing that shows you six of them is the
//! multiplexer, which mirrors this process's pane like any other. A harness
//! that grew its own split screen would be a second multiplexer with a worse
//! model of panes.
//!
//! ## Why it is composed rather than printed
//!
//! Everything goes through [`artm_term::Compositor`], which diffs the frame it
//! composed against the one on the screen and writes only what changed. A chat
//! redraws on every keystroke, and a program that reprinted a screenful of
//! transcript per character typed would be unusable over ssh — the same reason
//! the multiplexer composes, and the same machinery, which is most of the point
//! of `artm-term` being its own crate.
//!
//! Every row is a `Chrome` overlay rather than a grid: the whole screen is text
//! artm composed, and there is no emulator in this process's interface to feed.
//!
//! ## Colour
//!
//! Deliberately almost none. This workspace's rule, stated where
//! `artm-core`'s `Confidence` is explained and tested in `artm`'s own status
//! module, is that a distinction a reader must not miss is **a different
//! glyph, not a dimmer colour** — a user in a light terminal cannot see the
//! dimmer colour, and a user who cannot tell a maybe from a certainty stops
//! reading the signal. So who said a line is a character in the first column
//! ([`crate::chat`]), and the one place colour is used is to push the status
//! row back, where losing it costs nothing.

use artm_config::{Key, KeyCode, Mods};
use artm_core::{Pos, Result, Size, TaskState};
use artm_grid::{Cell, CursorShape};
use artm_term::{Chrome, Compositor, RenderBackend, RenderOp, TermCaps};

use crate::chat::{Chat, Entry};
use crate::composer::Composer;
use crate::driver::{Control, Update};

/// The narrowest terminal this interface is honest at.
///
/// Below this the transcript wraps into nonsense — a marker, a space and
/// nothing to read — and saying so beats drawing it.
pub const MIN_COLS: u16 = 32;
/// The shortest: the composer, the status row, and two lines of transcript.
pub const MIN_ROWS: u16 = 4;

/// What a keystroke meant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// Tell the loop something.
    Send(Control),
    /// Leave.
    Quit,
    /// The interface handled it; redraw.
    Handled,
    /// Nothing happened, so nothing needs drawing.
    Ignored,
}

/// The whole interface.
#[derive(Debug)]
pub struct Ui {
    chat: Chat,
    composer: Composer,
    state: TaskState,
    /// Nanodollars, as the provider's ledger reported them.
    spent: u64,
    /// How many lines up from the bottom the transcript is scrolled.
    scroll: usize,
    /// artm's last word to the user, on the status row.
    note: String,
    compositor: Compositor,
    size: Size,
    /// Whether anything has changed since the last frame.
    ///
    /// A chat is asked to redraw on every keystroke and every message, and
    /// composing a frame to discover it is identical still costs the work of
    /// composing it. The multiplexer's loop keeps the same flag for the same
    /// reason, and it is the caller's cheapest possible question.
    dirty: bool,
}

impl Ui {
    #[must_use]
    pub fn new(size: Size, caps: TermCaps) -> Self {
        Self {
            chat: Chat::new(),
            composer: Composer::new(),
            state: TaskState::Starting,
            spent: 0,
            scroll: 0,
            note: String::new(),
            compositor: Compositor::new(size, caps),
            size,
            dirty: true,
        }
    }

    #[must_use]
    pub const fn chat(&self) -> &Chat {
        &self.chat
    }

    #[must_use]
    pub const fn state(&self) -> TaskState {
        self.state
    }

    #[must_use]
    pub const fn composer(&self) -> &Composer {
        &self.composer
    }

    /// Whether a frame would show anything new.
    #[must_use]
    pub const fn needs_draw(&self) -> bool {
        self.dirty
    }

    pub fn note(&mut self, text: impl Into<String>) {
        self.note = text.into();
        self.dirty = true;
    }

    pub fn push(&mut self, entry: Entry) {
        self.chat.push(entry);
        self.dirty = true;
    }

    /// Fold one message from the loop.
    pub fn apply(&mut self, update: Update) {
        self.dirty = true;
        match update {
            Update::Entry(entry) => self.push(entry),
            Update::State(state) => self.state = state,
            Update::Spent(n) => self.spent = n,
            Update::Failed(reason) => {
                self.push(Entry::Note { text: format!("artm stopped: {reason}") });
            }
            Update::Ended => self.note("the agent has stopped — ^D to leave"),
        }
    }

    /// What a keypress does.
    ///
    /// The bindings are a shell's rather than an editor's, because that is what
    /// the hands of somebody at a prompt expect: `^C` interrupts what is
    /// running, `^D` on an empty line leaves, `^U` and `^W` throw away what you
    /// typed. There is no modal layer here — this is one text field, and a mode
    /// would be a keymap to learn for a program with eight keys.
    pub fn key(&mut self, key: Key) -> Action {
        let ctrl = key.mods.contains(Mods::CTRL);
        let action = self.key_inner(key, ctrl);
        if !matches!(action, Action::Ignored) {
            self.dirty = true;
        }
        action
    }

    fn key_inner(&mut self, key: Key, ctrl: bool) -> Action {
        match (key.code, ctrl) {
            (KeyCode::Enter, _) => match self.composer.take() {
                Some(text) => {
                    self.scroll = 0;
                    Action::Send(Control::Answer(text))
                }
                None => Action::Ignored,
            },
            (KeyCode::Char('c'), true) => Action::Send(Control::Interrupt),
            (KeyCode::Char('d'), true) => {
                if self.composer.is_empty() {
                    Action::Quit
                } else {
                    Action::Ignored
                }
            }
            (KeyCode::Char('u'), true) => {
                self.composer.clear();
                Action::Handled
            }
            (KeyCode::Char('w'), true) => {
                self.composer.delete_word();
                Action::Handled
            }
            (KeyCode::Char(c), false) => {
                self.composer.insert(c);
                Action::Handled
            }
            (KeyCode::Space, false) => {
                self.composer.insert(' ');
                Action::Handled
            }
            (KeyCode::Backspace, _) => {
                if self.composer.backspace() {
                    Action::Handled
                } else {
                    Action::Ignored
                }
            }
            (KeyCode::Left, _) => {
                self.composer.left();
                Action::Handled
            }
            (KeyCode::Right, _) => {
                self.composer.right();
                Action::Handled
            }
            (KeyCode::Home, _) => {
                self.composer.home();
                Action::Handled
            }
            (KeyCode::End, _) => {
                self.composer.end();
                Action::Handled
            }
            (KeyCode::PageUp, _) | (KeyCode::Up, _) => {
                self.scroll = self.scroll.saturating_add(self.page());
                Action::Handled
            }
            (KeyCode::PageDown, _) | (KeyCode::Down, _) => {
                self.scroll = self.scroll.saturating_sub(self.page());
                Action::Handled
            }
            _ => Action::Ignored,
        }
    }

    /// Paste arrives as text rather than as keys, so it never submits.
    pub fn paste(&mut self, text: &str) {
        self.composer.insert_str(text);
        self.dirty = true;
    }

    pub fn resize(&mut self, size: Size) {
        self.size = size;
        self.compositor.resize(size);
        self.dirty = true;
    }

    /// Compose one frame and write what changed.
    ///
    /// Refuses a terminal too small to be honest in, as the multiplexer does:
    /// four rows and thirty-two columns is not a lot to ask, and drawing into
    /// less would be drawing something nobody can read.
    pub fn draw<B: RenderBackend>(&mut self, backend: &mut B) -> Result<Vec<RenderOp>> {
        if self.size.cols < MIN_COLS || self.size.rows < MIN_ROWS {
            return Err(artm_core::Error::Unsupported(format!(
                "artm-agent needs at least {MIN_COLS}x{MIN_ROWS}; this terminal is {}x{}",
                self.size.cols, self.size.rows
            )));
        }
        if !self.dirty {
            return Ok(Vec::new());
        }
        self.dirty = false;
        let rows = self.rows();
        let mut chrome = Chrome::default();
        for (i, text) in rows.iter().enumerate() {
            let row = u16::try_from(i).unwrap_or(u16::MAX);
            let style = if row == self.size.rows - 1 { dim() } else { Cell::BLANK };
            chrome.overlays.push((row, text.clone(), style));
        }
        self.compositor.compose(&[], &chrome);
        // The cursor's column inside the *window* the composer drew, not its
        // index in the text: a long line scrolls under the cursor.
        let room = usize::from(self.size.cols).saturating_sub(2);
        let in_window = self.composer.cursor_col().min(room.saturating_sub(1));
        let col = 2 + u16::try_from(in_window).unwrap_or(u16::MAX);
        self.compositor.set_cursor(
            Pos::new(col.min(self.size.cols.saturating_sub(1)), self.size.rows - 2),
            CursorShape::Bar,
            true,
        );
        let ops = self.compositor.diff();
        if ops.is_empty() {
            return Ok(ops);
        }
        backend.begin_frame()?;
        backend.present(&ops)?;
        backend.end_frame()?;
        Ok(ops)
    }

    /// Every row of the screen, as text.
    #[must_use]
    pub fn rows(&self) -> Vec<String> {
        let height = usize::from(self.size.rows);
        let width = self.size.cols;
        let mut rows = Vec::with_capacity(height);

        // The transcript, anchored to the bottom and scrolled back by `scroll`.
        let lines = self.chat.lines(width);
        let room = height.saturating_sub(2);
        let end = lines.len().saturating_sub(self.scroll).max(room.min(lines.len()));
        let start = end.saturating_sub(room);
        let shown = &lines[start.min(lines.len())..end.min(lines.len())];
        for _ in 0..room.saturating_sub(shown.len()) {
            rows.push(String::new());
        }
        for line in shown {
            rows.push(line.clone());
        }

        rows.push(self.composer_line());
        rows.push(clip(&self.status(), width));
        rows.truncate(height);
        rows
    }

    /// The composer's line, windowed so the cursor is always on the screen.
    ///
    /// A line longer than the terminal scrolls under the cursor rather than
    /// wrapping: a composer that wrapped would change height as you type, which
    /// moves the transcript under the reader's eye, and a composer that clipped
    /// from the left would hide what you are typing — which is the one thing it
    /// exists to show.
    #[must_use]
    fn composer_line(&self) -> String {
        let room = usize::from(self.size.cols).saturating_sub(2);
        let text: Vec<char> = self.composer.text().chars().collect();
        let cursor = self.composer.cursor_col().min(text.len());
        let start = cursor.saturating_sub(room.saturating_sub(1));
        let shown: String = text[start..(start + room).min(text.len())].iter().collect();
        format!("» {shown}")
    }

    /// The status row: where the run is, what it has cost, and the last thing
    /// artm had to say.
    #[must_use]
    pub fn status(&self) -> String {
        let mut s = format!("{} {}", self.state.glyph(), self.state.as_str());
        if self.spent > 0 {
            s.push_str(&format!(" · {}", artm_provider::Cost(self.spent)));
        }
        if self.scroll > 0 {
            s.push_str(&format!(" · scrolled back {} lines", self.scroll));
        }
        if !self.note.is_empty() {
            s.push_str(" · ");
            s.push_str(&self.note);
        }
        s
    }

    /// What one row of the composed screen reads as, for a test that asserts
    /// on the screen a user would see rather than on an op list.
    #[must_use]
    pub fn row_text(&self, row: u16) -> String {
        let screen = self.compositor.front_buffer();
        (0..screen.size().cols)
            .map(|col| screen.get(col, row).and_then(|c| c.text.as_char()).unwrap_or(' '))
            .collect::<String>()
            .trim_end()
            .to_owned()
    }

    /// How far a page key moves: a screenful of transcript, less a line of
    /// overlap so the eye has something to join the two views by.
    fn page(&self) -> usize {
        usize::from(self.size.rows).saturating_sub(3).max(1)
    }
}

/// Clip to a column count without splitting a character.
///
/// Characters rather than display columns, for the reason `artm`'s own status
/// line gives: artm-grid owns the double-width question, and over-clipping
/// cannot push anything off the row.
fn clip(text: &str, width: u16) -> String {
    let w = usize::from(width);
    if text.chars().count() <= w {
        return text.to_owned();
    }
    if w == 0 {
        return String::new();
    }
    let mut out: String = text.chars().take(w.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// The one styling this interface uses: pushing the status row back.
fn dim() -> Cell {
    Cell { fg: artm_grid::Color::indexed(8), ..Cell::BLANK }
}

#[cfg(test)]
mod tests {
    use super::*;
    use artm_term::NullBackend;

    const SIZE: Size = Size { cols: 60, rows: 12 };

    fn ui() -> Ui {
        Ui::new(SIZE, TermCaps::minimal())
    }

    fn typed(ui: &mut Ui, text: &str) {
        for c in text.chars() {
            assert_eq!(ui.key(Key::plain(KeyCode::Char(c))), Action::Handled);
        }
    }

    /// The gesture the whole program is for: type a line, press Enter, and the
    /// loop is told.
    #[test]
    fn typing_a_line_and_pressing_enter_sends_it() {
        let mut ui = ui();
        typed(&mut ui, "fix the build");
        assert_eq!(ui.composer().text(), "fix the build");
        assert_eq!(
            ui.key(Key::plain(KeyCode::Enter)),
            Action::Send(Control::Answer("fix the build".to_owned()))
        );
        assert!(ui.composer().is_empty(), "and the line is cleared");
    }

    #[test]
    fn enter_on_an_empty_line_sends_nothing() {
        let mut ui = ui();
        assert_eq!(ui.key(Key::plain(KeyCode::Enter)), Action::Ignored);
    }

    /// A shell's hands: `^C` interrupts, `^D` on an empty line leaves, and
    /// `^D` with something typed does not.
    #[test]
    fn the_control_keys_are_a_shells_and_not_an_editors() {
        let mut ui = ui();
        assert_eq!(ui.key(Key::ctrl('c')), Action::Send(Control::Interrupt));
        assert_eq!(ui.key(Key::ctrl('d')), Action::Quit);
        typed(&mut ui, "wait");
        assert_eq!(ui.key(Key::ctrl('d')), Action::Ignored, "not with a line half typed");
        assert_eq!(ui.key(Key::ctrl('u')), Action::Handled);
        assert!(ui.composer().is_empty());
    }

    /// The transcript is drawn above the composer, the composer above the
    /// status row, and the newest entry is the one you can see.
    #[test]
    fn the_newest_entry_is_the_one_on_the_screen() {
        let mut ui = ui();
        let mut backend = NullBackend::new(SIZE);
        for n in 1..=20 {
            ui.push(Entry::Said { text: format!("line {n}") });
        }
        ui.draw(&mut backend).expect("a frame");

        let rows: Vec<String> = (0..SIZE.rows).map(|r| ui.row_text(r)).collect();
        assert!(
            rows.iter().any(|r| r.contains("line 20")),
            "the newest entry must be visible: {rows:#?}"
        );
        assert!(!rows.iter().any(|r| r.contains("line 1 ")), "and the oldest scrolled off");
        assert!(rows[usize::from(SIZE.rows) - 2].starts_with('»'), "the composer: {rows:#?}");
        assert!(rows[usize::from(SIZE.rows) - 1].contains("starting"), "the status row");
    }

    /// A reader scrolled back is not yanked forward by an arriving entry,
    /// because the thing they are reading is usually why they scrolled.
    #[test]
    fn scrolling_back_holds_its_place_while_the_agent_keeps_talking() {
        let mut ui = ui();
        let mut backend = NullBackend::new(SIZE);
        for n in 1..=40 {
            ui.push(Entry::Said { text: format!("line {n}") });
        }
        ui.draw(&mut backend).expect("a frame");
        ui.key(Key::plain(KeyCode::PageUp));
        ui.draw(&mut backend).expect("a frame");
        let scrolled: Vec<String> = (0..SIZE.rows).map(|r| ui.row_text(r)).collect();
        assert!(
            !scrolled.iter().any(|r| r.contains("line 40")),
            "scrolling back moved the window: {scrolled:#?}"
        );
        assert!(
            ui.status().contains("scrolled back"),
            "and the status row says so: {}",
            ui.status()
        );

        ui.push(Entry::Said { text: "line 41".to_owned() });
        ui.draw(&mut backend).expect("a frame");
        let after: Vec<String> = (0..SIZE.rows).map(|r| ui.row_text(r)).collect();
        assert!(
            !after.iter().any(|r| r.contains("line 41")),
            "an arriving entry must not yank the reader forward: {after:#?}"
        );

        // Enter puts them back at the bottom, because sending a message means
        // you are talking rather than reading.
        typed(&mut ui, "ok");
        ui.key(Key::plain(KeyCode::Enter));
        ui.draw(&mut backend).expect("a frame");
        let back: Vec<String> = (0..SIZE.rows).map(|r| ui.row_text(r)).collect();
        assert!(back.iter().any(|r| r.contains("line 41")), "{back:#?}");
    }

    /// A chat redraws on every keystroke, so a frame that changed nothing must
    /// cost nothing — the same rule the multiplexer's painter keeps.
    #[test]
    fn a_frame_that_changed_nothing_writes_nothing() {
        let mut ui = ui();
        let mut backend = NullBackend::new(SIZE);
        ui.push(Entry::Said { text: "hello".to_owned() });
        assert!(!ui.draw(&mut backend).expect("a frame").is_empty(), "the first frame draws");
        let frames = backend.frames;
        assert!(ui.draw(&mut backend).expect("a frame").is_empty(), "an idle redraw is free");
        assert_eq!(backend.frames, frames, "and does not even start a frame");
    }

    #[test]
    fn a_terminal_too_small_is_refused_with_the_minimum_named() {
        let mut ui = Ui::new(Size::new(20, 3), TermCaps::minimal());
        let mut backend = NullBackend::new(Size::new(20, 3));
        let err = ui.draw(&mut backend).expect_err("too small");
        let text = err.to_string();
        assert!(text.contains("32x4"), "{text}");
        assert!(text.contains("20x3"), "the actual size must be named: {text}");
    }

    /// What the loop says is what the screen shows, including the one update
    /// that is artm admitting it is wrong.
    #[test]
    fn the_updates_from_the_loop_land_on_the_screen() {
        let mut ui = ui();
        ui.apply(Update::State(TaskState::AwaitingInput));
        ui.apply(Update::Spent(1_234_000));
        ui.apply(Update::Entry(Entry::Asked { question: "May I commit?".to_owned() }));
        assert_eq!(ui.state(), TaskState::AwaitingInput);
        let status = ui.status();
        assert!(status.contains("awaiting_input"), "{status}");
        assert!(status.contains('$'), "the spend is money, so it is drawn as money: {status}");

        ui.apply(Update::Failed("no credential".to_owned()));
        assert!(
            matches!(ui.chat().last(), Some(Entry::Note { text }) if text.contains("no credential")),
            "{:?}",
            ui.chat().last()
        );
        ui.apply(Update::Ended);
        assert!(ui.status().contains("stopped"), "{}", ui.status());
    }

    /// Pasting is not typing: it never submits, whatever is in it.
    #[test]
    fn a_paste_with_newlines_in_it_does_not_send_anything() {
        let mut ui = ui();
        ui.paste("one\ntwo\n");
        assert_eq!(ui.composer().text(), "one two ");
    }

    #[test]
    fn a_resize_redraws_rather_than_diffing_against_a_different_shape() {
        let mut ui = ui();
        let mut backend = NullBackend::new(SIZE);
        ui.push(Entry::Said { text: "hello".to_owned() });
        ui.draw(&mut backend).expect("a frame");
        let bigger = Size::new(100, 20);
        ui.resize(bigger);
        backend.resize(bigger);
        let ops = ui.draw(&mut backend).expect("a frame");
        // Every row, including the ones the smaller screen never had — and no
        // `ClearScreen`, because an erase in front of a total repaint is one
        // frame of blank screen and nothing else. See
        // [`Compositor::resize`](artm_term::Compositor::resize).
        assert!(
            !ops.iter().any(|o| matches!(o, RenderOp::ClearScreen)),
            "a resize repaints rather than blanking: {ops:?}"
        );
        for row in 0..bigger.rows {
            assert!(
                ops.iter().any(|o| matches!(o, RenderOp::MoveTo(p) if p.row == row)),
                "row {row} was not repainted"
            );
        }
    }

    /// Nothing is drawn wider than the terminal, at any width worth drawing in.
    #[test]
    fn no_row_is_wider_than_the_terminal() {
        for cols in MIN_COLS..120u16 {
            let size = Size::new(cols, 10);
            let mut ui = Ui::new(size, TermCaps::minimal());
            ui.push(Entry::Ran {
                command: "cargo test --workspace --all-features".to_owned(),
                outcome: "a very long line of output that will certainly need wrapping somewhere"
                    .to_owned(),
                failed: true,
            });
            typed(&mut ui, "and a long line of typing in the composer as well");
            for (i, row) in ui.rows().into_iter().enumerate() {
                assert!(
                    row.chars().count() <= usize::from(cols),
                    "row {i} is {} wide at {cols} columns: {row:?}",
                    row.chars().count()
                );
            }
        }
    }

    #[test]
    fn the_screen_is_exactly_as_tall_as_the_terminal() {
        for rows in MIN_ROWS..24u16 {
            let size = Size::new(60, rows);
            let mut ui = Ui::new(size, TermCaps::minimal());
            for n in 0..50 {
                ui.push(Entry::Said { text: format!("line {n}") });
            }
            assert_eq!(ui.rows().len(), usize::from(rows), "{rows} rows");
        }
    }
}
