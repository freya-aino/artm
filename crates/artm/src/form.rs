//! The options form: one row per option of a harness, changed for one run.
//!
//! `<Tab>` on a row of the spawn picker opens it, prefilled with the values
//! that row would start with -- a preset's, over the harness's defaults -- and
//! `<CR>` goes on to the task line with whatever the rows say now. Like
//! [`crate::prompt`] and [`crate::picker`] it is text and arithmetic only: no
//! socket, no configuration, no compositor. [`crate::attach`] builds it and
//! decides what a finished form means.
//!
//! Two kinds of row, and the difference is the option's `choices`:
//!
//! - **A row with choices cycles**, with `<Left>` and `<Right>`, through
//!   exactly those values -- and through "unset" first when the option has no
//!   default, because unset is then a real third answer: the program's own
//!   default. Typing does nothing on such a row; a value outside the choices
//!   is one the daemon would refuse, and the form should not be able to make
//!   one.
//! - **A row without choices is a line**, edited the way the prompt's is.
//!   Empty means unset.
//!
//! `<Esc>` and `<C-c>` abandon the whole spawn, answered here rather than
//! through a keymap for the reason the prompt answers them itself.

use artm_config::{Key, KeyCode, Mods};
use artm_core::{Pos, Rect};

use crate::help::Panel;
use crate::paint::width_of;

/// What an unset row shows.
const UNSET: &str = "(unset)";

/// One option, as a row of the form.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Field {
    name: String,
    /// The values `<Left>`/`<Right>` cycle through, `""` (unset) among them
    /// when the option has no default. Empty for a free row.
    cycle: Vec<String>,
    /// The value, as characters: the line for a free row, the current
    /// element of `cycle` for the other kind.
    chars: Vec<char>,
    /// Where the next character goes, for a free row.
    cursor: usize,
}

impl Field {
    /// A row for the option `name`, holding `value`.
    ///
    /// `choices` empty makes a free row. `has_default` decides whether a row
    /// with choices may also be unset.
    #[must_use]
    pub fn new(name: &str, choices: &[String], has_default: bool, value: Option<&str>) -> Self {
        let mut cycle = Vec::new();
        if !choices.is_empty() {
            if !has_default {
                cycle.push(String::new());
            }
            cycle.extend(choices.iter().cloned());
        }
        let chars: Vec<char> = value.unwrap_or_default().chars().collect();
        Self { name: name.to_owned(), cycle, cursor: chars.len(), chars }
    }

    fn is_free(&self) -> bool {
        self.cycle.is_empty()
    }

    fn value(&self) -> String {
        self.chars.iter().collect()
    }

    /// Step through the choices, wrapping: a short list read round and round.
    fn cycle_by(&mut self, delta: isize) {
        let n = self.cycle.len();
        if n == 0 {
            return;
        }
        let now = self.value();
        let at = self.cycle.iter().position(|c| *c == now).unwrap_or(0);
        let next = (at.cast_signed() + delta).rem_euclid(n.cast_signed()).cast_unsigned();
        self.chars = self.cycle[next].chars().collect();
        self.cursor = self.chars.len();
    }
}

/// What a keystroke did to a form.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Filled {
    /// Still open.
    Open,
    /// `<CR>`: every row that has a value, as `(name, value)`, in row order.
    Accepted(Vec<(String, String)>),
    /// `<Esc>` or `<C-c>`: nothing is sent.
    Cancelled,
}

/// The rows of one harness's options, and which one has the keyboard.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Form {
    caption: String,
    fields: Vec<Field>,
    at: usize,
}

impl Form {
    #[must_use]
    pub fn new(caption: impl Into<String>, fields: Vec<Field>) -> Self {
        Self { caption: caption.into(), fields, at: 0 }
    }

    /// Every row with a value, as `(name, value)`, in row order.
    #[must_use]
    pub fn values(&self) -> Vec<(String, String)> {
        self.fields
            .iter()
            .map(|f| (f.name.clone(), f.value().trim().to_owned()))
            .filter(|(_, v)| !v.is_empty())
            .collect()
    }

    /// The row with the keyboard, by its option's name.
    #[must_use]
    pub fn current(&self) -> Option<&str> {
        self.fields.get(self.at).map(|f| f.name.as_str())
    }

    /// One keystroke.
    ///
    /// `<Up>`/`<Down>` (and `<Tab>`/`<S-Tab>`, `<C-p>`/`<C-n>`) move between
    /// rows; `<Left>`/`<Right>` cycle a row with choices and move the cursor
    /// in a free one. Every other key is swallowed, as in the prompt.
    pub fn key(&mut self, key: Key) -> Filled {
        if key.mods.contains(Mods::ALT) {
            return Filled::Open;
        }
        let ctrl = key.mods.contains(Mods::CTRL);
        let shift = key.mods.contains(Mods::SHIFT);
        let rows = self.fields.len();
        match (key.code, ctrl) {
            (KeyCode::Enter, false) => return Filled::Accepted(self.values()),
            (KeyCode::Esc, _) | (KeyCode::Char('c' | 'g'), true) => return Filled::Cancelled,
            (KeyCode::Tab, false) if shift => self.at = (self.at + rows - 1) % rows.max(1),
            (KeyCode::Up, false) | (KeyCode::Char('p'), true) => {
                self.at = self.at.saturating_sub(1)
            }
            (KeyCode::Down | KeyCode::Tab, false) | (KeyCode::Char('n'), true) => {
                self.at = (self.at + 1).min(rows.saturating_sub(1));
            }
            _ => {
                let Some(field) = self.fields.get_mut(self.at) else { return Filled::Open };
                if field.is_free() {
                    edit(field, key.code, ctrl);
                } else {
                    match (key.code, ctrl) {
                        (KeyCode::Left, false) => field.cycle_by(-1),
                        (KeyCode::Right | KeyCode::Space, false) => field.cycle_by(1),
                        _ => {}
                    }
                }
            }
        }
        Filled::Open
    }

    /// Lay the form out as a box centred in `area`: one row per option,
    /// `name  value`, the current row highlighted and, when it is free, the
    /// terminal's cursor in it.
    #[must_use]
    pub fn panel(&self, area: Rect) -> Option<Panel> {
        let name_w = self.fields.iter().map(|f| width_of(&f.name)).max().unwrap_or(0);
        let width = usize::from(area.w).saturating_sub(4).clamp(1, 60);
        let body: Vec<String> = self
            .fields
            .iter()
            .map(|f| {
                let value = f.value();
                let shown = if value.is_empty() {
                    UNSET.to_owned()
                } else if f.is_free() {
                    value
                } else {
                    format!("\u{2039} {value} \u{203a}")
                };
                crate::paint::fit(&format!("{:<name_w$}  {shown}", f.name), width)
            })
            .collect();
        let body = if body.is_empty() {
            vec![crate::paint::fit("this harness has no options", width)]
        } else {
            body
        };
        let footer = "\u{2191}\u{2193} moves \u{b7} \u{2190}\u{2192} changes \u{b7} <CR> asks for \
                      the task \u{b7} <Esc> abandons";
        let mut panel = Panel::boxed(&self.caption, &body, footer, area)?;
        if let Some(field) = self.fields.get(self.at) {
            let row = Panel::BODY_TOP + u16::try_from(self.at).unwrap_or(u16::MAX);
            if row < panel.rect.h {
                panel.highlight = Some(Rect::new(1, row, panel.rect.w.saturating_sub(2), 1));
                if field.is_free() {
                    let before: String = field.chars.iter().take(field.cursor).collect();
                    let col = 1 + name_w + 2 + width_of(&before);
                    panel.cursor = Some(Pos::new(
                        u16::try_from(col).unwrap_or(u16::MAX).min(panel.rect.w.saturating_sub(1)),
                        row,
                    ));
                }
            }
        }
        Some(panel)
    }
}

/// The line-editing half of a free row: the prompt's keys, minus the ones
/// that end it.
fn edit(f: &mut Field, code: KeyCode, ctrl: bool) {
    match (code, ctrl) {
        (KeyCode::Backspace, false) => {
            if f.cursor > 0 {
                f.cursor -= 1;
                f.chars.remove(f.cursor);
            }
        }
        (KeyCode::Delete, false) => {
            if f.cursor < f.chars.len() {
                f.chars.remove(f.cursor);
            }
        }
        (KeyCode::Left, false) | (KeyCode::Char('b'), true) => {
            f.cursor = f.cursor.saturating_sub(1)
        }
        (KeyCode::Right, false) | (KeyCode::Char('f'), true) => {
            f.cursor = (f.cursor + 1).min(f.chars.len());
        }
        (KeyCode::Home, false) | (KeyCode::Char('a'), true) => f.cursor = 0,
        (KeyCode::End, false) | (KeyCode::Char('e'), true) => f.cursor = f.chars.len(),
        (KeyCode::Char('u'), true) => {
            f.chars.drain(..f.cursor);
            f.cursor = 0;
        }
        (KeyCode::Space, false) => {
            f.chars.insert(f.cursor, ' ');
            f.cursor += 1;
        }
        (KeyCode::Char(c), false) if !c.is_control() => {
            f.chars.insert(f.cursor, c);
            f.cursor += 1;
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode) -> Key {
        Key { code, mods: Mods::empty() }
    }

    fn choices(cs: &[&str]) -> Vec<String> {
        cs.iter().map(|c| (*c).to_owned()).collect()
    }

    fn form() -> Form {
        Form::new(
            "options for claude",
            vec![
                Field::new("effort", &choices(&["low", "high"]), false, Some("high")),
                Field::new("model", &choices(&["opus", "haiku"]), true, Some("opus")),
                Field::new("name", &[], false, None),
            ],
        )
    }

    /// A row with choices cycles through them, wrapping, and through unset
    /// only when the option has no default.
    #[test]
    fn a_row_with_choices_cycles_and_unset_is_a_choice_only_without_a_default() {
        let mut f = form();
        f.key(key(KeyCode::Right));
        assert!(f.values().iter().all(|(k, _)| k != "effort"), "high wraps to unset");
        f.key(key(KeyCode::Right));
        assert_eq!(f.values()[0], ("effort".to_owned(), "low".to_owned()));
        f.key(key(KeyCode::Down));
        f.key(key(KeyCode::Right));
        f.key(key(KeyCode::Right));
        assert!(f.values().contains(&("model".to_owned(), "opus".to_owned())), "no unset: wraps");
        f.key(key(KeyCode::Char('x')));
        assert!(f.values().contains(&("model".to_owned(), "opus".to_owned())), "typing is ignored");
    }

    /// A free row is a line; `<CR>` hands back every row with a value, and
    /// `<Esc>` hands back nothing.
    #[test]
    fn a_free_row_is_edited_and_enter_returns_the_values() {
        let mut f = form();
        f.key(key(KeyCode::Down));
        f.key(key(KeyCode::Down));
        assert_eq!(f.current(), Some("name"));
        for c in "gpt-5".chars() {
            f.key(key(KeyCode::Char(c)));
        }
        f.key(key(KeyCode::Backspace));
        assert_eq!(
            f.key(key(KeyCode::Enter)),
            Filled::Accepted(vec![
                ("effort".to_owned(), "high".to_owned()),
                ("model".to_owned(), "opus".to_owned()),
                ("name".to_owned(), "gpt-".to_owned()),
            ])
        );
        assert_eq!(form().key(key(KeyCode::Esc)), Filled::Cancelled);
    }

    /// Drawn as a box with a row per option, unset rows saying so.
    #[test]
    fn the_panel_has_a_row_per_option() {
        let panel = form().panel(Rect::new(0, 0, 80, 24)).expect("room for it");
        let text = panel.lines.join("\n");
        assert!(text.contains("effort  \u{2039} high \u{203a}"), "{text}");
        assert!(text.contains("name    (unset)"), "{text}");
        assert!(panel.highlight.is_some());
    }
}
