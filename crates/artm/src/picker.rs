//! The list picker: rows, a cursor, and one key that takes what it is on.
//!
//! Four bindings ask for a chooser — `<C-Space> a`, `<C-Space> P`, `<C-Space> M`
//! and `<C-Space> f` — and all four were served by *focusing the sidebar*,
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
    /// A `[[harness]]`, by its place in the client's harness list, to start
    /// an agent with (`agent.spawn`).
    ///
    /// The one index here, and it is safe for the reason the module doc
    /// gives for using ids: the list it indexes is the configuration this
    /// client loaded, which does not change while the picker is up.
    Harness(usize),
    /// A `[[preset]]`, by its place in the client's preset list: a harness
    /// with option values chosen. Indexed for the reason `Harness` is.
    Preset(usize),
}

/// One row: what it reads as, and what it is about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    pub label: String,
    pub choice: Choice,
    /// The label's first `n` columns drawn in a colour: a run's state, in the
    /// dashboard. Never the only carrier — the words are in the label.
    pub tint: Option<(usize, artm_grid::Color)>,
}

impl Row {
    #[must_use]
    pub fn new(label: impl Into<String>, choice: Choice) -> Self {
        Self { label: label.into(), choice, tint: None }
    }

    /// Draw the first `cols` columns of the label in `colour`.
    #[must_use]
    pub const fn tinted(mut self, cols: usize, colour: artm_grid::Color) -> Self {
        self.tint = Some((cols, colour));
        self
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
    /// `<Tab>` on a row, in a picker that offers it (see
    /// [`Picker::tabbing`]): the row, to be changed before it is taken.
    Edit(Choice),
}

/// A chooser over a list of rows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Picker {
    caption: String,
    rows: Vec<Row>,
    /// An index into [`Self::shown`], **not** into `rows`.
    ///
    /// Which is the whole reason a filter is cheap here: a `Choice` is an id
    /// rather than an index (see [`Row::choice`]), so narrowing the list cannot
    /// make the cursor point at a different agent than it did a keystroke ago.
    cursor: usize,
    /// What the user has typed to narrow the list.
    ///
    /// **Plain substring, case-insensitively, and not a fuzzy match.** A
    /// subsequence matcher is a second ranking system to explain -- why is
    /// `fix-parser` above `prefix` for `fx`? -- and the rows here are short
    /// names rather than file paths, which is the case fuzzy matching is for.
    filter: String,
    /// A line drawn above the rows and never selected: a table's column
    /// names. See [`Self::with_header`].
    header: Option<String>,
    /// The widest the box is drawn; [`WIDEST`] unless [`Self::spanning`].
    widest: usize,
    /// What the box says with no rows at all. See [`Self::saying_when_empty`].
    empty: &'static str,
    /// What `<CR>` does, for the footer. See [`Self::entering`].
    enter: &'static str,
    /// What `<Tab>` does, when it does anything. See [`Self::tabbing`].
    tab: Option<&'static str>,
}

impl Picker {
    /// A picker over `rows`, with the cursor on the first.
    #[must_use]
    pub fn new(caption: impl Into<String>, rows: Vec<Row>) -> Self {
        Self {
            caption: caption.into(),
            rows,
            cursor: 0,
            filter: String::new(),
            header: None,
            widest: WIDEST,
            empty: EMPTY,
            enter: "chooses",
            tab: None,
        }
    }

    /// Say what `<CR>` does in the footer's own words -- `goes to it` for a
    /// list of places -- rather than the generic `chooses`.
    #[must_use]
    pub const fn entering(mut self, enter: &'static str) -> Self {
        self.enter = enter;
        self
    }

    /// Make `<Tab>` answer [`Picked::Edit`] with the current row, and say
    /// what that does in the footer: the spawn picker's "changes options".
    /// Without this, `<Tab>` does nothing, as before.
    #[must_use]
    pub const fn tabbing(mut self, tab: &'static str) -> Self {
        self.tab = Some(tab);
        self
    }

    /// What to say when there are no rows, in place of "nothing to choose
    /// from": a dashboard with no runs is a fact, not a choice.
    #[must_use]
    pub const fn saying_when_empty(mut self, empty: &'static str) -> Self {
        self.empty = empty;
        self
    }

    /// Draw `header` above the rows, in the accent and bold: a table's column
    /// names, which scroll with nothing and are never the current row.
    #[must_use]
    pub fn with_header(mut self, header: impl Into<String>) -> Self {
        self.header = Some(header.into());
        self
    }

    /// As wide as the area allows, rather than `WIDEST`: a table whose
    /// columns are the point.
    #[must_use]
    pub const fn spanning(mut self) -> Self {
        self.widest = usize::MAX;
        self
    }

    /// Replace the rows and the caption with a fresher copy of the same list,
    /// keeping the cursor on the row it was on.
    ///
    /// For a list that is a live view — the dashboard, whose rows are runs
    /// changing state under it. By [`Choice`], for the reason a choice is an
    /// id: the run the user was on may have moved up the list because it
    /// started waiting, and the cursor must move with it rather than stay on
    /// the place it used to be.
    pub fn refresh(&mut self, caption: impl Into<String>, rows: Vec<Row>, header: Option<String>) {
        let was = self.selected();
        self.caption = caption.into();
        self.rows = rows;
        self.header = header;
        match was.and_then(|c| self.shown().iter().position(|r| r.choice == c)) {
            Some(at) => self.cursor = at,
            None => self.clamp_cursor(),
        }
    }

    /// The rows the filter admits, in the order they were given.
    ///
    /// Order preserved rather than ranked: the caller chose it -- `<C-Space> a`
    /// lists agents in roster order so the list matches the sidebar -- and a
    /// filter that reordered the rows would make the list jump under the user
    /// as they type.
    #[must_use]
    pub fn shown(&self) -> Vec<&Row> {
        if self.filter.is_empty() {
            return self.rows.iter().collect();
        }
        let needle = self.filter.to_lowercase();
        self.rows.iter().filter(|r| r.label.to_lowercase().contains(&needle)).collect()
    }

    /// What the user has typed to narrow the list.
    #[must_use]
    pub fn filter(&self) -> &str {
        &self.filter
    }

    /// Put the cursor on the row about `choice`, if there is one.
    ///
    /// What makes `<C-Space> a` open *where you are*: a picker that always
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
        self.shown().get(self.cursor).map(|r| r.choice)
    }

    /// One keystroke.
    ///
    /// `j`/`k` as well as the arrows, because this is a list in a modal client
    /// and `j` is what the sidebar's own cursor already answers to; `<C-n>` and
    /// `<C-p>` because they are the same two keys everywhere else. Every other
    /// key is swallowed — the box has the keyboard, and a key that fell
    /// through would reach the pane behind it.
    pub fn key(&mut self, key: Key) -> Picked {
        // A word off the filter: `<C-BS>`, `<M-BS>` and `<C-w>`, as in every
        // other field the client has. Before the `Alt` check, which would
        // swallow `<M-BS>`.
        let word_back = matches!(key.code, KeyCode::Backspace)
            && key.mods.intersects(Mods::CTRL | Mods::ALT)
            || key == Key::ctrl('w');
        if word_back {
            let chars: Vec<char> = self.filter.chars().collect();
            let to = crate::line::word_back(&chars, chars.len());
            self.filter = chars[..to].iter().collect();
            self.clamp_cursor();
            return Picked::Open;
        }
        if key.mods.contains(Mods::ALT) {
            return Picked::Open;
        }
        let ctrl = key.mods.contains(Mods::CTRL);
        match (key.code, ctrl) {
            (KeyCode::Enter, false) => {
                return self.selected().map_or(Picked::Cancelled, Picked::Taken);
            }
            (KeyCode::Tab, false) if self.tab.is_some() => {
                if let Some(choice) = self.selected() {
                    return Picked::Edit(choice);
                }
            }
            // **`<Esc>` only, once there is a filter to clear.** `q` and `j`
            // are letters, and a list you can type into cannot keep them as
            // commands: a user filtering for `jq` would have closed the box on
            // its first letter. So the motion letters answer only while the
            // filter is empty, and `<Esc>` clears a filter before it closes the
            // box -- one key, two steps, which is what every other filtered
            // list does.
            (KeyCode::Esc, _) if !self.filter.is_empty() => {
                self.filter.clear();
                self.cursor = 0;
            }
            (KeyCode::Esc, _) | (KeyCode::Char('c'), true) => return Picked::Cancelled,
            (KeyCode::Char('q'), false) if self.filter.is_empty() => return Picked::Cancelled,
            (KeyCode::Down, false) | (KeyCode::Char('n'), true) => self.move_by(1),
            (KeyCode::Up, false) | (KeyCode::Char('p'), true) => self.move_by(-1),
            (KeyCode::Char('j'), false) if self.filter.is_empty() => self.move_by(1),
            (KeyCode::Char('k'), false) if self.filter.is_empty() => self.move_by(-1),
            (KeyCode::Home, false) => self.cursor = 0,
            (KeyCode::Char('g'), false) if self.filter.is_empty() => self.cursor = 0,
            (KeyCode::End, false) => self.cursor = self.shown().len().saturating_sub(1),
            (KeyCode::Char('G'), false) if self.filter.is_empty() => {
                self.cursor = self.shown().len().saturating_sub(1);
            }
            // The typing. `<C-u>` clears the whole filter, which is the one
            // line-editing key worth having in a box with no line editor.
            (KeyCode::Backspace, false) => {
                self.filter.pop();
                self.clamp_cursor();
            }
            (KeyCode::Char('u'), true) => {
                self.filter.clear();
                self.cursor = 0;
            }
            (KeyCode::Char(c), false) if !c.is_control() => {
                self.filter.push(c);
                // To the top on every keystroke: the row that was current may
                // not be in the list any more, and the first match is what a
                // user who has just typed a letter is looking at.
                self.cursor = 0;
            }
            _ => {}
        }
        Picked::Open
    }

    /// Keep the cursor inside the filtered list.
    fn clamp_cursor(&mut self) {
        let last = self.shown().len().saturating_sub(1);
        self.cursor = self.cursor.min(last);
    }

    /// Move the cursor, stopping at the ends.
    ///
    /// Stopping rather than wrapping: a list is a list, and a cursor that
    /// reappeared at the top would make "is that all of them?" a question the
    /// user cannot answer by holding `j`.
    pub fn move_by(&mut self, delta: i32) {
        let shown = self.shown().len();
        if shown == 0 {
            return;
        }
        let last = shown - 1;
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
        // A header costs a row of every page.
        let above = usize::from(self.header.is_some());
        let height = usize::from(area.h).saturating_sub(7 + above).max(1);
        let matching = self.shown();
        let page = self.cursor / height;
        let start = page * height;
        let shown: Vec<&&Row> = matching.iter().skip(start).take(height).collect();

        let width = usize::from(area.w).saturating_sub(4).clamp(1, self.widest);
        let mut body: Vec<String> = self.header.iter().map(|h| pad_to(h, width)).collect();
        if shown.is_empty() {
            body.push(pad_to(if self.filter.is_empty() { self.empty } else { NO_MATCH }, width));
        } else {
            body.extend(shown.iter().map(|r| pad_to(&r.label, width)));
        }
        let top = Panel::BODY_TOP + u16::try_from(above).unwrap_or(0);
        let mut accents = Vec::new();
        if let Some(h) = &self.header {
            let w = crate::paint::width_of(h.trim_end()).min(width);
            accents.push((
                Rect::new(1, Panel::BODY_TOP, u16::try_from(w).unwrap_or(0), 1),
                crate::help::Accent::Heading,
            ));
        }
        for (i, row) in shown.iter().enumerate() {
            if let Some((cols, colour)) = row.tint {
                let y = top + u16::try_from(i).unwrap_or(u16::MAX);
                let w = u16::try_from(cols.min(width)).unwrap_or(0);
                accents.push((Rect::new(1, y, w, 1), crate::help::Accent::Fg(colour)));
            }
        }

        // The filter goes in the caption, where the user is looking, rather
        // than on a row of its own: a box that grew a row the moment you typed
        // into it would move the list under the cursor.
        let caption = if self.filter.is_empty() {
            self.caption.clone()
        } else {
            format!("{} · /{}", self.caption, self.filter)
        };

        let pages = matching.len().div_ceil(height).max(1);
        // `3 of 12 · 47 in all` -- where the cursor is among what the filter
        // left, and then how many there are, because a footer that printed
        // only the first would hide how much the filter had hidden. It was
        // spelled `{cursor} of {matching} of {total} shown`, which came out
        // as "1 of 1 of 5 shown".
        let of = if self.filter.is_empty() {
            format!("{}", self.rows.len())
        } else {
            format!("{} \u{b7} {} in all", matching.len(), self.rows.len())
        };
        // **What each key does, in words.** It said `<CR> takes · <Esc>
        // abandons`, which named two keys in jargon and kept quiet about the
        // third thing the box does: every letter typed filters it, and nothing
        // on screen said so until one had been typed.
        let enter = match self.tab {
            Some(tab) => format!("{} \u{b7} <Tab> {tab}", self.enter),
            None => self.enter.to_owned(),
        };
        let keys = if self.filter.is_empty() {
            format!("<CR> {enter} \u{b7} type to filter \u{b7} <Esc> closes")
        } else {
            format!("<CR> {enter} \u{b7} <Esc> clears the filter")
        };
        let footer = if matching.is_empty() {
            "<Esc> clears the filter \u{b7} <Esc> again closes".to_owned()
        } else if pages > 1 {
            format!("{} of {of} \u{b7} page {} of {pages} \u{b7} {keys}", self.cursor + 1, page + 1)
        } else {
            format!("{} of {of} \u{b7} {keys}", self.cursor + 1)
        };

        let mut panel = Panel::boxed(&caption, &body, &footer, area)?;
        panel.accents = accents;
        if !matching.is_empty() {
            let row = u16::try_from(self.cursor - start).unwrap_or(0) + top;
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

/// What a picker whose filter matches nothing says, which is a different fact
/// from an empty one: there *are* rows, and the user has typed past them.
const NO_MATCH: &str = "nothing matches";

/// Clip or pad `s` to exactly `width` display **columns**.
///
/// Padded so that the highlight covers the whole row rather than the word on
/// it: a banded label with plain space beside it reads as a different
/// row for every length of label. In columns rather than `char`s because that
/// is the bug this padding exists to avoid, one layer down -- a label with a
/// combining mark in it counted two `char`s for one column and came up a column
/// short, so the highlight stopped before the row ended. See
/// [`crate::paint::fit`].
fn pad_to(s: &str, width: usize) -> String {
    crate::paint::fit(s, width)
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

    /// Once something has been typed the footer stops offering the filter
    /// and says what `<Esc>` will do to it; a picker can name its own `<CR>`.
    #[test]
    fn ctrl_backspace_takes_a_word_off_the_filter() {
        let mut p = Picker::new("pick", Vec::new());
        for c in "claude-deep".chars() {
            let _ = p.key(Key::char(c));
        }
        let _ = p.key(Key::new(KeyCode::Backspace, Mods::CTRL));
        assert_eq!(p.filter(), "claude-");
        let _ = p.key(Key::new(KeyCode::Backspace, Mods::ALT));
        assert_eq!(p.filter(), "");
    }

    #[test]
    fn the_footer_says_what_each_key_does_now() {
        let mut p = picker(3).entering("goes to it");
        let text = p.panel(AREA).unwrap().lines.join("\n");
        assert!(text.contains("<CR> goes to it"), "{text}");
        p.key(Key { code: KeyCode::Char('a'), mods: Mods::empty() });
        let text = p.panel(AREA).unwrap().lines.join("\n");
        assert!(text.contains("<Esc> clears the filter"), "{text}");
        assert!(!text.contains("type to filter"), "{text}");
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
        assert!(text.contains("<CR> chooses"), "{text}");
        assert!(text.contains("type to filter"), "the filter is said before it is used: {text}");
        assert!(text.contains("<Esc> closes"), "{text}");
        let hl = panel.highlight.expect("a row is current");
        assert_eq!(hl.y, Panel::BODY_TOP, "the first row, which is where the cursor starts");
        assert_eq!(hl.h, 1);
        assert_eq!(hl.w, panel.rect.w - 2, "the whole row, not the word on it");
        for line in &panel.lines {
            assert_eq!(
                crate::paint::width_of(line),
                usize::from(panel.rect.w),
                "columns, not characters: this is the invariant `paint::draw_panel` writes \
                 cells against -- see `paint::fit` -- and it used to be asserted in `char`s by \
                 code that padded in `char`s, so both agreed and both were wrong: {line:?}"
            );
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

    // ------------------------------------------------------------ filtering

    fn many(n: usize) -> Picker {
        let rows = (0..n)
            .map(|i| {
                Row::new(
                    format!("agent-{i}"),
                    Choice::Agent(RunId::from_parts(u32::try_from(i).unwrap_or(0), 1)),
                )
            })
            .collect();
        Picker::new("agents", rows)
    }

    /// **The thing 47 rows needed.** Paging worked and `j` worked; neither is
    /// an answer to a list with forty things in it, and typeahead is the
    /// affordance every list picker has now.
    #[test]
    fn typing_narrows_the_list_and_the_caption_says_what_was_typed() {
        let mut p = many(30);
        assert_eq!(p.shown().len(), 30);

        for c in "agent-1".chars() {
            assert_eq!(p.key(Key::char(c)), Picked::Open, "typing never answers the box");
        }
        // agent-1, and agent-10..19.
        assert_eq!(
            p.shown().len(),
            11,
            "{:?}",
            p.shown().iter().map(|r| &r.label).collect::<Vec<_>>()
        );
        assert_eq!(p.filter(), "agent-1");

        let panel = p.panel(AREA).expect("fits");
        let text = panel.lines.join("\n");
        assert!(text.contains("/agent-1"), "the caption carries the filter: {text}");
        assert!(text.contains("1 of 11 · 30 in all"), "and the footer both counts: {text}");
        assert!(!text.contains(" of 11 of "), "each count said once: {text}");
    }

    /// A filter that matches nothing says so, and says a different thing from
    /// an empty picker: there *are* rows, and the user has typed past them.
    #[test]
    fn a_filter_that_matches_nothing_says_nothing_matches() {
        let mut p = many(5);
        for c in "zzz".chars() {
            let _ = p.key(Key::char(c));
        }
        assert!(p.shown().is_empty());
        let text = p.panel(AREA).expect("fits").lines.join("\n");
        assert!(text.contains("nothing matches"), "{text}");
        assert!(!text.contains("nothing to choose from"), "which is the other fact: {text}");
        assert_eq!(p.selected(), None, "and `<CR>` has nothing to take");
    }

    /// **The letters stop being commands once there is a filter.** `j`, `k`,
    /// `q`, `g` and `G` are letters, and a user filtering for `jq` would have
    /// closed the box on its first keystroke.
    #[test]
    fn the_motion_letters_are_typing_once_a_filter_has_started() {
        let mut p = many(5);
        assert_eq!(p.key(Key::char('q')), Picked::Cancelled, "with no filter, q still closes");

        let mut p = many(5);
        let _ = p.key(Key::char('a'));
        assert_eq!(p.key(Key::char('q')), Picked::Open, "with one, it is a letter");
        assert_eq!(p.filter(), "aq");

        // The arrows and <C-n>/<C-p> keep working, which is why losing the
        // letters costs nothing.
        let mut p = many(5);
        let _ = p.key(Key::char('a'));
        let _ = p.key(Key::plain(KeyCode::Down));
        assert_eq!(p.selected(), Some(Choice::Agent(RunId::from_parts(1, 1))));
        let _ = p.key(Key::ctrl('p'));
        assert_eq!(p.selected(), Some(Choice::Agent(RunId::from_parts(0, 1))));
    }

    /// `<Esc>` clears a filter before it closes the box: one key, two steps,
    /// which is what every other filtered list does.
    #[test]
    fn escape_clears_the_filter_first_and_closes_second() {
        let mut p = many(5);
        let _ = p.key(Key::char('a'));
        assert_eq!(p.key(Key::plain(KeyCode::Esc)), Picked::Open, "the first clears");
        assert_eq!(p.filter(), "");
        assert_eq!(p.shown().len(), 5, "and the whole list is back");
        assert_eq!(p.key(Key::plain(KeyCode::Esc)), Picked::Cancelled, "the second closes");
    }

    /// Backspace walks it back, one character at a time.
    #[test]
    fn backspace_widens_the_filter_again() {
        let mut p = many(30);
        for c in "agent-12".chars() {
            let _ = p.key(Key::char(c));
        }
        assert_eq!(p.shown().len(), 1);
        let _ = p.key(Key::plain(KeyCode::Backspace));
        assert_eq!(p.filter(), "agent-1");
        assert_eq!(p.shown().len(), 11);
        let _ = p.key(Key::ctrl('u'));
        assert_eq!(p.filter(), "", "<C-u> clears the lot");
        assert_eq!(p.shown().len(), 30);
    }

    /// **The property the filter rests on.** `Choice` is an id rather than an
    /// index, so `<CR>` takes the row the user is looking at however much the
    /// list has narrowed -- which is what makes this feature a small change
    /// rather than a rework of what a selection means.
    #[test]
    fn the_filtered_selection_is_the_row_on_screen_and_not_an_index() {
        let mut p = many(30);
        for c in "agent-25".chars() {
            let _ = p.key(Key::char(c));
        }
        let rows = p.shown();
        assert_eq!(rows.len(), 1);
        let expected = rows[0].choice;
        assert_eq!(p.key(Key::plain(KeyCode::Enter)), Picked::Taken(expected));
        assert_eq!(expected, Choice::Agent(RunId::from_parts(25, 1)));
    }

    /// The case insensitivity is the whole of the matching rule, so it is
    /// asserted rather than assumed.
    #[test]
    fn the_match_is_a_case_insensitive_substring_and_not_a_subsequence() {
        let rows = vec![
            Row::new("Fix-Parser", Choice::Agent(RunId::from_parts(1, 1))),
            Row::new("prefix", Choice::Agent(RunId::from_parts(2, 1))),
        ];
        let mut p = Picker::new("agents", rows);
        for c in "fix".chars() {
            let _ = p.key(Key::char(c));
        }
        assert_eq!(p.shown().len(), 2, "case is ignored, and `fix` is inside `prefix`");

        let mut p = Picker::new(
            "agents",
            vec![Row::new("fix-parser", Choice::Agent(RunId::from_parts(1, 1)))],
        );
        for c in "fxp".chars() {
            let _ = p.key(Key::char(c));
        }
        assert!(
            p.shown().is_empty(),
            "a subsequence is not a match: that is a second ranking \
             system to explain and these rows are short names"
        );
    }
}
