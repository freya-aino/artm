//! The list picker: rows, a cursor, and one key that takes what it is on.
//!
//! Four bindings ask for a chooser — `<leader> a`, `<leader> s`, `<leader> w`
//! and `<leader> f` — and all four were served by *focusing the sidebar*,
//! which was the honest answer while there was no list to draw and is not any
//! more for the two of them whose rows this client already holds. This module
//! is the chooser: text and arithmetic over rows somebody else assembled, with
//! no compositor, no socket and no roster in it. [`crate::attach`] builds the
//! rows and decides what taking one means.
//!
//! Three decisions:
//!
//! - **It pages rather than scrolls.** A scroll offset is state, and state the
//!   model could only keep correctly if it were told how tall the box turned
//!   out to be — which is decided at layout, one call later, on a screen that
//!   resizes. Paging is arithmetic over the cursor alone: the row's place in
//!   the box is `cursor % height` and the page is `cursor / height`. The cost
//!   is that the list jumps a boxful at a time instead of sliding; the gain is
//!   that there is no second copy of "where are we" to go stale.
//! - **A choice is an id, not an index.** [`Choice`] carries the run or the
//!   session itself, so a roster that changed between the picker opening and a
//!   row being taken cannot make the key act on the wrong agent — the row the
//!   user was looking at names what it was about.
//! - **`<CR>` on an empty list closes it.** A picker with no rows is a question
//!   with no answers; the box says so and the only key that could mean
//!   anything is the one that puts it away.

use artm_config::{Key, KeyCode, Mods};
use artm_core::{Rect, RunId, SessionId};

use crate::help::Panel;

/// What a row is about.
///
/// The id rather than the row's position: see the module doc.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Choice {
    /// An agent, by the run that is it.
    Agent(RunId),
    /// A session, which the client then attaches to.
    Session(SessionId),
}

/// One row: what it reads as, and what it is about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    pub label: String,
    pub choice: Choice,
}

impl Row {
    #[must_use]
    pub fn new(label: impl Into<String>, choice: Choice) -> Self {
        Self { label: label.into(), choice }
    }
}

/// What a keystroke did to a picker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Picked {
    /// Still open.
    Open,
    /// `<CR>` on a row.
    Taken(Choice),
    /// `<Esc>`, `<C-c>`, or `<CR>` with nothing to take.
    Cancelled,
}

/// A chooser over a list of rows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Picker {
    caption: String,
    rows: Vec<Row>,
    cursor: usize,
}

impl Picker {
    /// A picker over `rows`, with the cursor on the first.
    #[must_use]
    pub fn new(caption: impl Into<String>, rows: Vec<Row>) -> Self {
        Self { caption: caption.into(), rows, cursor: 0 }
    }

    /// Put the cursor on the row about `choice`, if there is one.
    ///
    /// What makes `<leader> a` open *where you are*: a picker that always
    /// started at the top would make the agent you are looking at one more
    /// thing to find.
    #[must_use]
    pub fn starting_at(mut self, choice: Choice) -> Self {
        if let Some(at) = self.rows.iter().position(|r| r.choice == choice) {
            self.cursor = at;
        }
        self
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    #[must_use]
    pub const fn cursor(&self) -> usize {
        self.cursor
    }

    #[must_use]
    pub fn rows(&self) -> &[Row] {
        &self.rows
    }

    /// What `<CR>` would take.
    #[must_use]
    pub fn selected(&self) -> Option<Choice> {
        self.rows.get(self.cursor).map(|r| r.choice)
    }

    /// One keystroke.
    ///
    /// `j`/`k` as well as the arrows, because this is a list in a modal client
    /// and `j` is what the sidebar's own cursor already answers to; `<C-n>` and
    /// `<C-p>` because they are the same two keys everywhere else. Every other
    /// key is swallowed — the box has the keyboard, and a key that fell
    /// through would reach the pane behind it.
    pub fn key(&mut self, key: Key) -> Picked {
        if key.mods.contains(Mods::ALT) {
            return Picked::Open;
        }
        let ctrl = key.mods.contains(Mods::CTRL);
        match (key.code, ctrl) {
            (KeyCode::Enter, false) => {
                return self.selected().map_or(Picked::Cancelled, Picked::Taken);
            }
            // `q` as well, which is what copy mode already means by it and what
            // every other list in a terminal answers to.
            (KeyCode::Esc, _) | (KeyCode::Char('q'), false) | (KeyCode::Char('c'), true) => {
                return Picked::Cancelled;
            }
            (KeyCode::Down, false) | (KeyCode::Char('j'), false) | (KeyCode::Char('n'), true) => {
                self.move_by(1);
            }
            (KeyCode::Up, false) | (KeyCode::Char('k'), false) | (KeyCode::Char('p'), true) => {
                self.move_by(-1);
            }
            (KeyCode::Home, false) | (KeyCode::Char('g'), false) => self.cursor = 0,
            (KeyCode::End, false) | (KeyCode::Char('G'), false) => {
                self.cursor = self.rows.len().saturating_sub(1);
            }
            _ => {}
        }
        Picked::Open
    }

    /// Move the cursor, stopping at the ends.
    ///
    /// Stopping rather than wrapping: a list is a list, and a cursor that
    /// reappeared at the top would make "is that all of them?" a question the
    /// user cannot answer by holding `j`.
    pub fn move_by(&mut self, delta: i32) {
        if self.rows.is_empty() {
            return;
        }
        let last = self.rows.len() - 1;
        let next = i64::try_from(self.cursor).unwrap_or(0) + i64::from(delta);
        self.cursor = usize::try_from(next.max(0)).unwrap_or(0).min(last);
    }

    /// Lay the picker out as a box centred in `area`.
    ///
    /// `None` on a screen too small for one, which [`Panel::boxed`] decides.
    /// The panel carries the current row as its highlight, because the model
    /// is what knows which row that is.
    #[must_use]
    pub fn panel(&self, area: Rect) -> Option<Panel> {
        // What `boxed` will give the body, derived the same way it does: the
        // layout has to agree with it about how many rows are on a page, and
        // the alternative to deriving it twice is a box that highlights a row
        // it did not draw.
        let height = usize::from(area.h).saturating_sub(7).max(1);
        let page = self.cursor / height;
        let start = page * height;
        let shown: Vec<&Row> = self.rows.iter().skip(start).take(height).collect();

        let width = usize::from(area.w).saturating_sub(4).clamp(1, WIDEST);
        let body: Vec<String> = if shown.is_empty() {
            vec![pad_to(EMPTY, width)]
        } else {
            shown.iter().map(|r| pad_to(&r.label, width)).collect()
        };

        let pages = self.rows.len().div_ceil(height).max(1);
        let footer = if self.rows.is_empty() {
            "<Esc> closes".to_owned()
        } else if pages > 1 {
            format!(
                "{} of {} · page {} of {pages} · <CR> takes · <Esc> abandons",
                self.cursor + 1,
                self.rows.len(),
                page + 1
            )
        } else {
            format!("{} of {} · <CR> takes · <Esc> abandons", self.cursor + 1, self.rows.len())
        };

        let mut panel = Panel::boxed(&self.caption, &body, &footer, area)?;
        if !self.rows.is_empty() {
            let row = u16::try_from(self.cursor - start).unwrap_or(0) + Panel::BODY_TOP;
            if row < panel.rect.h {
                panel.highlight = Some(Rect::new(1, row, panel.rect.w.saturating_sub(2), 1));
            }
        }
        Some(panel)
    }
}

/// The widest a picker is drawn, before the screen narrows it.
const WIDEST: usize = 64;

/// What an empty picker says, which is a sentence rather than a blank row.
const EMPTY: &str = "nothing to choose from";

/// Clip or pad `s` to exactly `width` characters.
///
/// Padded so that the highlight covers the whole row rather than the word on
/// it: a reverse-video label with plain space beside it reads as a different
/// row for every length of label.
fn pad_to(s: &str, width: usize) -> String {
    let mut out: String = s.chars().take(width).collect();
    let have = out.chars().count();
    if have < width {
        out.push_str(&" ".repeat(width - have));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use artm_core::Key as _;

    const AREA: Rect = Rect::new(0, 0, 80, 23);

    fn run(n: u32) -> RunId {
        RunId::from_parts(n, 1)
    }

    fn picker(n: u32) -> Picker {
        Picker::new(
            "agents",
            (0..n).map(|i| Row::new(format!("agent {i}"), Choice::Agent(run(i)))).collect(),
        )
    }

    /// What the box says with rows in it: the caption, a row per agent, the
    /// keys that end it, and a highlight on exactly one row.
    #[test]
    fn the_picker_draws_its_rows_with_the_current_one_marked() {
        let p = picker(3);
        let panel = p.panel(AREA).expect("80x23 holds a picker");
        let text = panel.lines.join("\n");
        assert!(text.contains("agents"), "{text}");
        for i in 0..3 {
            assert!(text.contains(&format!("agent {i}")), "{text}");
        }
        assert!(text.contains("<CR> takes"), "{text}");
        let hl = panel.highlight.expect("a row is current");
        assert_eq!(hl.y, Panel::BODY_TOP, "the first row, which is where the cursor starts");
        assert_eq!(hl.h, 1);
        assert_eq!(hl.w, panel.rect.w - 2, "the whole row, not the word on it");
        for line in &panel.lines {
            assert_eq!(line.chars().count(), usize::from(panel.rect.w), "{line:?}");
        }
    }

    /// A question with no answers says so, and the one key that means anything
    /// is the one that puts it away.
    #[test]
    fn an_empty_picker_says_so_and_takes_nothing() {
        let mut p = Picker::new("agents", Vec::new());
        let panel = p.panel(AREA).expect("fits");
        let text = panel.lines.join("\n");
        assert!(text.contains("nothing to choose from"), "{text}");
        assert!(panel.highlight.is_none(), "nothing is current");
        assert_eq!(p.selected(), None);
        assert_eq!(p.key(Key::plain(KeyCode::Enter)), Picked::Cancelled);
        assert_eq!(p.key(Key::plain(KeyCode::Down)), Picked::Open, "and moving is harmless");
    }

    /// More rows than the box holds: every row is reachable, the footer says
    /// where you are, and the highlight stays inside the box.
    #[test]
    fn more_rows_than_fit_are_paged_and_the_footer_says_where_you_are() {
        let mut p = picker(100);
        let first = p.panel(AREA).expect("fits");
        let height = first.lines.len() - 5;
        assert!(height < 100, "the fixture must overflow the box");
        assert!(first.lines[usize::from(Panel::BODY_TOP)].contains("agent 0"), "{:?}", first.lines);

        for _ in 0..height {
            assert_eq!(p.key(Key::char('j')), Picked::Open);
        }
        assert_eq!(p.cursor(), height, "j moves one row at a time");
        let next = p.panel(AREA).expect("fits");
        assert_eq!(next.lines.len(), first.lines.len(), "the box does not change size");
        assert!(
            next.lines[usize::from(Panel::BODY_TOP)].contains(&format!("agent {height}")),
            "the page turned: {:?}",
            next.lines
        );
        let hl = next.highlight.expect("current");
        assert_eq!(hl.y, Panel::BODY_TOP, "and the cursor is the first row of the new page");
        let footer = &next.lines[next.lines.len() - 2];
        assert!(footer.contains(&format!("{} of 100", height + 1)), "{footer:?}");
        assert!(footer.contains("page 2 of"), "{footer:?}");

        // The end is the end: a cursor that wrapped would make "is that all of
        // them?" unanswerable by holding `j`.
        let _ = p.key(Key::plain(KeyCode::End));
        assert_eq!(p.cursor(), 99);
        let _ = p.key(Key::char('j'));
        assert_eq!(p.cursor(), 99);
        let last = p.panel(AREA).expect("fits");
        let hl = last.highlight.expect("current");
        assert!(hl.y < last.rect.h, "the highlight stays in the box: {hl:?}");
    }

    #[test]
    fn enter_takes_the_row_the_cursor_is_on_and_escape_takes_nothing() {
        let mut p = picker(5);
        let _ = p.key(Key::char('j'));
        let _ = p.key(Key::char('j'));
        assert_eq!(p.key(Key::plain(KeyCode::Enter)), Picked::Taken(Choice::Agent(run(2))));
        assert_eq!(p.key(Key::plain(KeyCode::Esc)), Picked::Cancelled);
        assert_eq!(p.key(Key::ctrl('c')), Picked::Cancelled);
    }

    /// The picker opens where you already are, so the agent you were looking
    /// at is not one more thing to find.
    #[test]
    fn a_picker_can_open_with_the_cursor_on_a_row_the_caller_names() {
        let p = picker(5).starting_at(Choice::Agent(run(3)));
        assert_eq!(p.cursor(), 3);
        assert_eq!(p.selected(), Some(Choice::Agent(run(3))));
        // A choice that is not in the list leaves the cursor alone rather than
        // moving it somewhere arbitrary.
        let p = picker(5).starting_at(Choice::Session(SessionId::from_parts(9, 1)));
        assert_eq!(p.cursor(), 0);
    }

    #[test]
    fn a_key_the_picker_has_no_use_for_is_swallowed_rather_than_passed_on() {
        let mut p = picker(3);
        for key in [Key::plain(KeyCode::F(5)), Key::plain(KeyCode::Tab), Key::ctrl('z')] {
            assert_eq!(p.key(key), Picked::Open, "{key:?}");
        }
        assert_eq!(p.cursor(), 0);
    }

    #[test]
    fn a_terminal_too_small_for_a_box_gets_none_rather_than_a_broken_one() {
        let p = picker(3);
        assert!(p.panel(Rect::new(0, 0, 23, 20)).is_none());
        assert!(p.panel(Rect::new(0, 0, 80, 6)).is_none());
    }
}
