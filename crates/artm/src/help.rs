//! The which-key panel: what `<C-Space> ?` puts on the screen.
//!
//! `artm-config` has bound `<leader> ?` to `view.which_key` since the keymap
//! was written, and the default keymap's own doc comment promises that the
//! agentic bindings live under `<leader>` "where they are discoverable via
//! which-key". Nothing drew one: the action reported that it was not drawn yet
//! and pointed at `artm keys list`, which is a different thing — it prints
//! every binding in every mode, to a terminal you are not currently attached
//! to, and it cannot tell you what `<leader>` is bound to *here*.
//!
//! This module is the panel and nothing else. It is text and arithmetic over a
//! [`Keymap`], with no compositor, no backend and no client state in it, so the
//! interesting cases — a leader with nothing under it, a terminal too small to
//! hold the box, more bindings than rows — are testable without a terminal.
//! [`crate::paint`] turns the lines into cells; [`crate::attach`] decides when
//! one is open.
//!
//! Four decisions:
//!
//! - **The panel is the keymap's own answer, not a written-down list.** Every
//!   row comes from [`Keymap::iter`], so a binding added in a user's
//!   `keymap.toml` appears here, one that was unbound disappears, and a
//!   rebound leader moves the whole menu with it. A hand-maintained help text
//!   would be a second source of truth that drifts, which is the failure this
//!   project keeps finding in its own documents.
//! - **What a binding *does* is derived from its action name unless it says
//!   otherwise.** `desc` wins when a binding carries one; otherwise
//!   `agent.focus_next_awaiting` reads as "agent focus next awaiting". A table
//!   of prose per action would read better and would be stale the first time
//!   somebody adds an action without remembering it exists, and a row that
//!   says nothing is worse than a row that says the action's name.
//! - **It is grouped by what a key is for**, from [`Group::of`] — derived
//!   from the action like the description, for the same reason.
//! - **It clips rather than scrolls.** A panel with its own cursor would be a
//!   mode, and a mode needs keys, and those keys would be the ones the panel
//!   exists to explain. What does not fit is counted and the count is on the
//!   footer, which is honest and costs one line.

use artm_config::keymap::Binding;
use artm_config::{Chord, Focus, Group, Key, Keymap, Mode};
use artm_core::{Pos, Rect};

use crate::paint::width_of;

/// One row: the keys still to press, and what they do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// The keys as the user must type them, which is the whole chord when the
    /// panel is a mode's bindings and the tail when it is a prefix's menu.
    pub keys: String,
    pub what: String,
    /// The column it is listed under. See [`Group::of`].
    pub group: Group,
}

impl Entry {
    /// The row for `binding`, reached by typing `keys`.
    #[must_use]
    pub fn of(keys: String, binding: &Binding) -> Self {
        Self { keys, what: describe(binding), group: Group::of(&binding.action) }
    }
}

/// The widest `keys` column the panel will give up to the key names.
///
/// A chord longer than this is not truncated — it is the one part of a row the
/// user has to type exactly — the *column* is what stops growing, and a longer
/// chord pushes its own description right. Without the cap one `<C-w> <lt>`
/// would indent every other row past it.
const MAX_KEY_COL: usize = 12;

/// The least a panel can usefully be: two border columns, a key column and a
/// word of description across, and the box's own five rows plus one of menu
/// down. The screen the workbench refuses below ([`crate::workbench::MIN_ROWS`])
/// leaves exactly that, so the smallest terminal artm draws at all is also the
/// smallest one it will explain itself on.
const MIN_PANEL: (u16, u16) = (24, 7);

/// Two spaces between a row's keys and its description.
const GAP: usize = 2;

/// Three between columns: one more than inside a row, so a description is
/// never read as running on into the next column's keys.
const COL_GAP: usize = 3;

/// The narrowest a description is clipped to before the panel gives up a
/// column instead. Below this "start an agent on a…" stops saying which.
const MIN_WHAT: usize = 16;

/// What the entries under `prefix` in `mode` are.
///
/// A continuation only: a chord equal to `prefix` is not a menu item, and a
/// chord that does not start with it belongs to a different menu.
///
/// `focus` is where the focus is, which is what a binding's `when` clause is
/// evaluated against: the panel lists what the **keyboard would do right now**,
/// so a binding that is not live where the user is looking must not be in it.
/// A panel that advertised `d` in the view would be a panel that lied about one
/// row and was therefore worth less on all of them.
#[must_use]
pub fn menu(keymap: &Keymap, mode: Mode, prefix: &[Key], focus: Focus) -> Vec<Entry> {
    let mut rows: Vec<Entry> = keymap
        .iter_live(focus)
        .filter(|(m, chord, _)| {
            *m == mode && chord.0.len() > prefix.len() && chord.0.starts_with(prefix)
        })
        .filter(|(m, chord, b)| !is_alias(keymap, *m, chord, b, focus))
        .map(|(_, chord, binding)| {
            Entry::of(Chord(chord.0[prefix.len()..].to_vec()).to_string(), binding)
        })
        .collect();
    rows.sort_by(|a, b| a.group.cmp(&b.group).then_with(|| order(&a.keys, &b.keys)));
    rows
}

/// Every binding of `mode`, spelled in full.
///
/// What the panel falls back to when the leader has nothing under it, which is
/// every mode but normal in the default keymap.
#[must_use]
pub fn all_of(keymap: &Keymap, mode: Mode, focus: Focus) -> Vec<Entry> {
    let mut rows: Vec<Entry> = keymap
        .iter_live(focus)
        .filter(|(m, _, _)| *m == mode)
        .filter(|(m, chord, b)| !is_alias(keymap, *m, chord, b, focus))
        .map(|(_, chord, binding)| Entry::of(chord.to_string(), binding))
        .collect();
    rows.sort_by(|a, b| a.group.cmp(&b.group).then_with(|| order(&a.keys, &b.keys)));
    rows
}

/// Whether a shorter chord in the same mode does exactly what this one does.
///
/// `<C-w> h` is `h` for vim's fingers, and a panel that lists both spends a row
/// on a key nobody needs to be taught. The panel is a page of the keymap, not
/// all of it — `artm keys list` still prints every binding.
fn is_alias(keymap: &Keymap, mode: Mode, chord: &Chord, binding: &Binding, focus: Focus) -> bool {
    // A user's own `<leader>` binding is deliberate, whatever else reaches it.
    if chord.0.first() == Some(&keymap.leader) {
        return false;
    }
    keymap.iter_live(focus).any(|(m, other, b)| {
        m == mode
            && other.0.len() < chord.0.len()
            && b.action == binding.action
            && b.args == binding.args
    })
}

/// Order the rows the way a reader scans them: by the key,
/// case-insensitively, so `n` and `N` sit together rather than a screen apart,
/// and the lowercase one first, because that is the one somebody is looking
/// for when they do not yet know the shifted key exists.
fn order(a: &str, b: &str) -> std::cmp::Ordering {
    a.to_lowercase().cmp(&b.to_lowercase()).then_with(|| b.cmp(a))
}

/// What a binding does, in words.
///
/// The binding's own `desc` when it has one — a user who wrote a description
/// meant it to be read — and otherwise the action name with its punctuation
/// turned into spaces. The namespace is kept: "run restart" and "agent spawn"
/// say which half of artm the key reaches, and dropping it to save four
/// columns would make `restart` ambiguous between a run and a daemon.
#[must_use]
pub fn describe(binding: &Binding) -> String {
    binding
        .desc
        .clone()
        .unwrap_or_else(|| binding.action.replace(['.', '_'], " ").trim().to_owned())
}

/// A laid-out panel: where it goes and what it reads.
///
/// The lines include the box itself, so the painter writes cells and makes no
/// decisions. See [`Panel::place`].
///
/// It is this crate's only box. The which-key panel was the first thing drawn
/// in one, and [`crate::prompt`] and [`crate::picker`] are drawn in the same
/// one through [`Panel::boxed`] rather than in a second implementation of
/// borders, centring and clipping — a box drawn two ways is two sets of
/// off-by-ones, and `every_line_is_exactly_as_wide_as_the_rect` is the
/// invariant [`crate::paint`] is written against for all three.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Panel {
    pub rect: Rect,
    pub lines: Vec<String>,
    /// Where the terminal's cursor belongs inside the box, in the panel's own
    /// coordinates.
    ///
    /// `None` for a panel that is only to be read, which hides the cursor
    /// instead: a cursor under the which-key panel is a cursor in a pane the
    /// user cannot see. A line editor is the other case — a prompt with no
    /// cursor is a box you cannot tell is listening — so the panel says where
    /// it goes and [`crate::paint`] puts it there.
    pub cursor: Option<Pos>,
    /// One region of the box to draw as the selected row, in the panel's own
    /// coordinates: a picker's current row. Drawn as the sidebar draws its
    /// selection, a band with an edge; see `Painter::draw_panel`.
    ///
    /// Carried by the panel rather than decided by the painter for the same
    /// reason the lines are: the model knows which row is current and the
    /// painter knows how to mark cells, and a second opinion about which row
    /// that is would be a second thing to keep in step.
    pub highlight: Option<Rect>,
    /// Regions to draw in artm's accent, in the panel's own coordinates: the
    /// keys, so the eye can run down a column of them, and the groups'
    /// headings, which are also bold. Empty for every box but which-key.
    pub accents: Vec<(Rect, Accent)>,
}

/// How an accented region of a [`Panel`] is drawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Accent {
    /// A binding's keys: the accent colour.
    Key,
    /// A group's heading: the accent colour, bold.
    Heading,
    /// A colour of the caller's own: a run's state, in the dashboard.
    Fg(artm_grid::Color),
}

/// One line of a column of the which-key panel.
#[derive(Debug, Clone, Copy)]
enum Cell<'a> {
    Heading(Group),
    Row(&'a Entry),
    Blank,
}

/// Lay the groups out into columns at most `height` lines tall, in order.
///
/// A group starts a new column when it would not fit under the one before it,
/// so a group is split only when it is taller than a whole column — and then
/// it carries on at the top of the next one without a second heading, which
/// is the order it would have been read in anyway.
fn pack<'a>(groups: &[(Group, Vec<&'a Entry>)], height: usize) -> Vec<Vec<Cell<'a>>> {
    let height = height.max(2);
    let mut cols: Vec<Vec<Cell<'a>>> = vec![Vec::new()];
    for (group, rows) in groups {
        let cur = cols.last().expect("never empty");
        let gap = usize::from(!cur.is_empty());
        // The heading and at least its first row, or a column of its own.
        let want = gap + 1 + rows.len().min(height - 1).max(1);
        if !cur.is_empty() && cur.len() + want > height {
            cols.push(Vec::new());
        }
        let cur = cols.last_mut().expect("never empty");
        if !cur.is_empty() {
            cur.push(Cell::Blank);
        }
        cur.push(Cell::Heading(*group));
        for row in rows {
            if cols.last().expect("never empty").len() >= height {
                cols.push(Vec::new());
            }
            cols.last_mut().expect("never empty").push(Cell::Row(row));
        }
    }
    cols
}

impl Panel {
    /// The panel for `mode`, centred in `area`.
    ///
    /// `None` when `area` cannot hold a box worth drawing: a panel that
    /// overflowed its area would cover the sidebar's cursor and the status row
    /// — the two things on the screen that say where you are — to explain keys
    /// you could no longer see the effect of.
    ///
    /// Which rows it shows is three cases rather than one, and insert mode is
    /// why. The leader's bindings live in **normal** mode, and
    /// [`crate::keys`]'s one-shot prefix resolves a chord typed at a shell
    /// prompt against exactly those; so `<C-Space> ?` arrives here with the
    /// mode still `Insert`, and a panel that listed insert mode's own
    /// bindings would be an empty box — insert mode binds nothing, by design.
    /// The order is: this mode's leader menu, else everything this mode binds,
    /// else the leader menu that a one-shot chord from here would reach.
    #[must_use]
    pub fn for_mode(keymap: &Keymap, mode: Mode, area: Rect, focus: Focus) -> Option<Self> {
        let leader = [keymap.leader];
        let rows = menu(keymap, mode, &leader, focus);
        let (title, rows) = if !rows.is_empty() {
            (format!("keys · {} …", keymap.leader), rows)
        } else {
            let own = all_of(keymap, mode, focus);
            if own.is_empty() {
                // Insert mode binds nothing, so this is what the prefix would
                // reach from it: a user's leader menu if there is one, and
                // otherwise normal mode's own keys, which is where every
                // default is.
                let led = menu(keymap, Mode::Normal, &leader, focus);
                let rows = if led.is_empty() { all_of(keymap, Mode::Normal, focus) } else { led };
                (format!("keys · {} …", keymap.leader), rows)
            } else {
                (format!("keys · {} mode", mode.name()), own)
            }
        };
        Self::place(&title, &rows, area)
    }

    /// Lay `rows` out as a centred box inside `area`, grouped.
    ///
    /// **By what a key is for, not by its key code.** Sorted by key, `h` "move
    /// left" sat between `G` "agent on a branch" and `H` "swap left", and the
    /// `<C-w>` family was split across the list: the panel answered "what does
    /// `H` do", which nobody opens it to ask, rather than "how do I swap a
    /// pane". Each [`Group`] is a block with a heading, in the order the enum
    /// declares, and the rows inside one are by key.
    ///
    /// **As many columns as the width holds without clipping a description**,
    /// up to one a group, so a wide terminal reads like a page of headed lists
    /// and a short one stacks groups in a column. A terminal too narrow for
    /// that clips the descriptions, not the keys — the keys are what has to be
    /// typed exactly — and one too small for even that counts what it hid on
    /// the footer.
    #[must_use]
    pub fn place(title: &str, rows: &[Entry], area: Rect) -> Option<Self> {
        if area.w < MIN_PANEL.0 || area.h < MIN_PANEL.1 {
            return None;
        }
        // The box keeps a column of the area on each side so it reads as
        // floating over the panes rather than welded to them.
        let max_w = usize::from(area.w.saturating_sub(2));
        let max_h = usize::from(area.h).saturating_sub(2);
        // The box's own rows: two borders, the title, the rule under it and the
        // footer. What is left is menu, and never less than one row — at the
        // smallest size [`MIN_PANEL`] admits, the box gives up its margin
        // rather than its only row of content.
        let body_h = max_h.saturating_sub(5).max(1);
        let inner_max = max_w.saturating_sub(2);

        let mut groups: Vec<(Group, Vec<&Entry>)> = Vec::new();
        for entry in rows {
            match groups.last_mut() {
                Some((g, members)) if *g == entry.group => members.push(entry),
                _ => groups.push((entry.group, vec![entry])),
            }
        }
        // Callers sort by group; one that did not still gets each group once.
        groups.sort_by_key(|(g, _)| *g);
        let mut merged: Vec<(Group, Vec<&Entry>)> = Vec::new();
        for (g, members) in groups {
            match merged.last_mut() {
                Some((last, all)) if *last == g => all.extend(members),
                _ => merged.push((g, members)),
            }
        }
        let groups = merged;

        // Columns, not `char`s, throughout this function: the box is sized
        // from these numbers and its cells are written by `paint::fit`, so the
        // two measuring differently is how a box comes out a column wrong.
        // Each column's keys are as wide as *its* widest, so one `<C-d> <C-d>`
        // does not push every single-letter column's descriptions ten
        // columns right.
        let key_w = |col: &[Cell<'_>]| {
            col.iter()
                .filter_map(|c| match c {
                    Cell::Row(e) => Some(width_of(&e.keys)),
                    _ => None,
                })
                .max()
                .unwrap_or(1)
                .min(MAX_KEY_COL)
        };
        // What one column needs, with its descriptions clipped to `cap`.
        let col_width = |col: &[Cell<'_>], cap: usize| {
            let kw = key_w(col);
            col.iter()
                .map(|c| match c {
                    Cell::Heading(g) => width_of(g.name()),
                    Cell::Row(e) => kw.max(width_of(&e.keys)) + GAP + width_of(&e.what).min(cap),
                    Cell::Blank => 0,
                })
                .max()
                .unwrap_or(0)
        };
        let total = |cols: &[Vec<Cell<'_>>], cap: usize| {
            cols.iter().map(|c| col_width(c, cap)).sum::<usize>()
                + COL_GAP * cols.len().saturating_sub(1)
        };
        // The shortest packing into at most `n` columns, if one fits the height.
        let shortest =
            |n: usize| (2..=body_h.max(2)).map(|h| pack(&groups, h)).find(|cols| cols.len() <= n);
        // The widest a description may be and still let `cols` share the
        // width: zero when not even `MIN_WHAT` would.
        let cap_for = |cols: &[Vec<Cell<'_>>]| {
            (MIN_WHAT..=inner_max).rev().find(|cap| total(cols, *cap) <= inner_max).unwrap_or(0)
        };

        let most = groups.len().max(1);
        let mut chosen: Option<(Vec<Vec<Cell<'_>>>, usize)> = None;
        // Unclipped, as many columns as fit, one a group at most.
        for n in (1..=most).rev() {
            if let Some(cols) = shortest(n)
                && total(&cols, usize::MAX) <= inner_max
            {
                chosen = Some((cols, usize::MAX));
                break;
            }
        }
        // Clipped: the fewest columns the height allows, if the width can
        // still give each a description worth reading.
        if chosen.is_none() {
            chosen = (1..=rows.len().max(1))
                .filter_map(shortest)
                .map(|cols| {
                    let cap = cap_for(&cols);
                    (cols, cap)
                })
                .find(|(_, cap)| *cap > 0);
            if chosen.is_none() {
                // Not everything fits: as many whole columns as the width
                // holds, and a count of the rest.
                let mut cols = pack(&groups, body_h);
                while cols.len() > 1 && cap_for(&cols) == 0 {
                    cols.pop();
                }
                let cap = cap_for(&cols).max(MIN_WHAT);
                chosen = Some((cols, cap));
            }
        }
        let (cols, cap) = chosen.expect("one of the three always chooses");
        let shown = cols.iter().flatten().filter(|c| matches!(c, Cell::Row(_))).count();
        let hidden = rows.len() - shown;

        let footer = if hidden == 0 {
            "<Esc> closes · `artm keys list` prints every binding".to_owned()
        } else {
            format!("{hidden} more · `artm keys list` prints every binding")
        };

        let widths: Vec<usize> = cols.iter().map(|c| col_width(c, cap)).collect();
        let inner =
            total(&cols, cap).max(width_of(title)).max(width_of(&footer)).min(inner_max).max(1);

        let height = cols.iter().map(Vec::len).max().unwrap_or(1).max(1);
        let mut body = Vec::with_capacity(height + 4);
        let mut accents = Vec::new();
        for r in 0..height {
            let mut text = String::new();
            let mut x = 0usize;
            for (c, col) in cols.iter().enumerate() {
                if c > 0 {
                    x += COL_GAP;
                }
                let at = |x: usize, w: usize| {
                    Rect::new(
                        u16::try_from(x + 1).unwrap_or(u16::MAX),
                        Self::BODY_TOP + u16::try_from(r).unwrap_or(u16::MAX),
                        u16::try_from(w).unwrap_or(u16::MAX),
                        1,
                    )
                };
                let cell = match col.get(r) {
                    Some(Cell::Heading(g)) => {
                        accents.push((at(x, width_of(g.name())), Accent::Heading));
                        g.name().to_owned()
                    }
                    Some(Cell::Row(e)) => {
                        accents.push((at(x, width_of(&e.keys)), Accent::Key));
                        let kw = key_w(col);
                        let what_w = widths[c].saturating_sub(kw.max(width_of(&e.keys)) + GAP);
                        let pad_to = kw.saturating_sub(width_of(&e.keys));
                        format!("{}{}{}", e.keys, " ".repeat(pad_to + GAP), clip(&e.what, what_w))
                    }
                    Some(Cell::Blank) | None => String::new(),
                };
                let used = width_of(&text);
                if used < x {
                    text.push_str(&" ".repeat(x - used));
                }
                text.push_str(&cell);
                x += widths[c];
            }
            // Every row out to the full menu width, so the width the box is
            // sized to is the width the menu occupies.
            body.push(pad(&text, inner));
        }
        // Nothing accented past the box's inner width: a clipped row must not
        // colour the border.
        let limit = u16::try_from(inner + 1).unwrap_or(u16::MAX);
        accents.retain_mut(|(rect, _)| {
            if rect.x >= limit {
                return false;
            }
            rect.w = rect.w.min(limit - rect.x);
            true
        });
        // **The legend, because the status row's `◐0 ●2` had no key anywhere in
        // the product.** Generated from `RowStatus::ALL` rather than written
        // down, so a status added to that closed set appears here on the next
        // build and a legend cannot go stale -- which is the objection this
        // module's doc raises against a table of prose, and the objection is
        // right about a *written* one.
        //
        // Last, below the bindings, and dropped entirely on a box too short for
        // it: the keyboard is what the user opened this for.
        let legend = legend_lines(inner);
        // The blank separator row is the `+ 1`.
        if body.len() + legend.len() < body_h {
            body.push(" ".repeat(inner));
            body.extend(legend);
        }
        let mut panel = Self::boxed(title, &body, &footer, area)?;
        panel.accents = accents;
        Some(panel)
    }

    /// Draw `body` in a centred box with `title` over it and `footer` under it.
    ///
    /// The box every overlay in this crate is drawn in. It owns the borders,
    /// the width — the widest of the title, the footer and the body, so a long
    /// title is never clipped by a short line — the centring and the clip, and
    /// it is the only place that writes a `┌`.
    ///
    /// `None` on a screen too small to hold a box worth drawing, which is the
    /// same refusal [`Self::place`] makes and for the same reason: a box that
    /// overflowed its area would cover the sidebar's cursor and the status row,
    /// the two things on the screen that say where you are.
    ///
    /// The body is clipped to what the height allows and never to nothing: at
    /// the smallest size this module admits, the box gives up its margin
    /// rather than its only row of content. A caller that has more rows than
    /// fit is expected to say so on the footer, as both callers do — what is
    /// silently dropped here is what the caller already decided not to pass.
    #[must_use]
    pub fn boxed(title: &str, body: &[String], footer: &str, area: Rect) -> Option<Self> {
        if area.w < MIN_PANEL.0 || area.h < MIN_PANEL.1 {
            return None;
        }
        let max_w = usize::from(area.w.saturating_sub(2));
        let max_h = usize::from(area.h).saturating_sub(2);
        let inner_max = max_w.saturating_sub(2);
        let body_h = max_h.saturating_sub(5).max(1);
        let body = &body[..body.len().min(body_h)];

        let inner = body
            .iter()
            .map(|l| width_of(l))
            .max()
            .unwrap_or(1)
            .max(width_of(title))
            .max(width_of(footer))
            .min(inner_max)
            .max(1);

        let mut lines = Vec::with_capacity(body.len() + 5);
        lines.push(format!("┌{}┐", "─".repeat(inner)));
        lines.push(format!("│{}│", pad(title, inner)));
        lines.push(format!("├{}┤", "─".repeat(inner)));
        // One row at least, blank if the caller had nothing to put in it: a box
        // of title and footer with no space between them reads as a broken box
        // rather than as an empty one, and every caller here has something to
        // say in that row — "no events yet", "nothing to choose from".
        for i in 0..body.len().max(1) {
            lines.push(format!("│{}│", pad(body.get(i).map_or("", String::as_str), inner)));
        }
        lines.push(format!("│{}│", pad(footer, inner)));
        lines.push(format!("└{}┘", "─".repeat(inner)));

        let w = u16::try_from(inner + 2).unwrap_or(u16::MAX).min(area.w);
        let h = u16::try_from(lines.len()).unwrap_or(u16::MAX).min(area.h);
        let x = area.x + (area.w - w) / 2;
        let y = area.y + (area.h - h) / 2;
        Some(Self {
            rect: Rect::new(x, y, w, h),
            lines,
            cursor: None,
            highlight: None,
            accents: Vec::new(),
        })
    }

    /// The row of the box its first body line is drawn on.
    ///
    /// Two borders and a title above it. A caller that wants to point at one of
    /// its own rows — a cursor, a highlight — counts from here rather than
    /// knowing how many lines of chrome [`Self::boxed`] drew.
    pub const BODY_TOP: u16 = 3;
}

/// Clip or pad `s` to exactly `width` display **columns**.
///
/// [`crate::paint::fit`] does the measuring, so this panel, the picker, the
/// prompt and the panes all agree about how wide a row is. It counted `char`s,
/// which put a binding description containing a wide glyph one column past the
/// box it was drawn in.
fn pad(s: &str, width: usize) -> String {
    crate::paint::fit(s, width)
}

/// `s` in at most `width` columns, ending in `…` when anything was cut, so a
/// clipped description says it was clipped rather than reading as finished.
fn clip(s: &str, width: usize) -> String {
    if width_of(s) <= width {
        return s.to_owned();
    }
    let mut out = crate::paint::fit(s, width.saturating_sub(1)).trim_end().to_owned();
    out.push('…');
    out
}

/// The status glyphs and their words, wrapped to `width` columns.
///
/// Two or three rows rather than ten, because ten rows of legend under four
/// rows of bindings would make the legend the panel. Generated from
/// [`crate::status::Roster::legend`], which is generated from `RowStatus::ALL`.
fn legend_lines(width: usize) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    let mut row = String::new();
    for (glyph, word) in crate::status::Roster::legend() {
        let item = format!("{glyph} {word}");
        let sep = if row.is_empty() { "" } else { "  " };
        if !row.is_empty() && width_of(&row) + width_of(sep) + width_of(&item) > width {
            lines.push(crate::paint::fit(&row, width));
            row = item;
        } else {
            row.push_str(sep);
            row.push_str(&item);
        }
    }
    if !row.is_empty() {
        lines.push(crate::paint::fit(&row, width));
    }
    lines
}

/// Whether a character is part of the box this module draws, so the painter can
/// dim the frame without being told where the frame is.
#[must_use]
pub const fn is_frame(c: char) -> bool {
    matches!(c, '┌' | '┐' | '└' | '┘' | '─' | '│' | '├' | '┤')
}

#[cfg(test)]
mod tests {
    use super::*;
    use artm_config::schema::{BindSpec, KeymapConfig};

    fn keymap() -> Keymap {
        Keymap::resolve(&KeymapConfig::default()).unwrap()
    }

    /// The area an 80x24 terminal leaves for the panes.
    const AREA: Rect = Rect::new(0, 0, 80, 23);

    /// No default lives under the leader: the prefix reaches normal mode's
    /// bare keys, so that is the menu, and `h` sits beside `n` in it.
    #[test]
    fn the_default_menu_is_normal_modes_own_keys() {
        let km = keymap();
        assert!(
            menu(&km, Mode::Normal, &[km.leader], Focus::View).is_empty(),
            "nothing is under the leader by default"
        );
        let rows = all_of(&km, Mode::Normal, Focus::View);
        assert!(
            rows.iter().any(|e| e.keys == "n" && e.what == "jump to the next agent waiting on you")
        );
        assert!(rows.iter().any(|e| e.keys == "h"), "{rows:?}");
    }

    /// The whole reason the rows come from the keymap rather than from a list
    /// written out here: rebinding the leader has to move the menu with it.
    #[test]
    fn a_rebound_leader_moves_the_whole_menu() {
        let cfg = KeymapConfig {
            leader: "<C-a>".to_owned(),
            bind: vec![BindSpec {
                keys: "<leader> z".to_owned(),
                action: "run.restart".to_owned(),
                ..BindSpec::default()
            }],
            ..KeymapConfig::default()
        };
        let km = Keymap::resolve(&cfg).unwrap();
        let rows = menu(&km, Mode::Normal, &[km.leader], Focus::View);
        assert!(rows.iter().any(|e| e.keys == "z"), "{rows:?}");
        assert!(
            menu(&km, Mode::Normal, &[Key::parse("<C-Space>").unwrap()], Focus::View).is_empty(),
            "nothing is under the old leader once it is not the leader"
        );
        let panel = Panel::for_mode(&km, Mode::Normal, AREA, Focus::View).unwrap();
        assert!(
            panel.lines[1].contains("<C-a>"),
            "the title names the leader: {:?}",
            panel.lines[1]
        );
    }

    #[test]
    fn a_binding_describes_itself_with_its_own_words_when_it_has_any() {
        let cfg = KeymapConfig {
            bind: vec![BindSpec {
                keys: "<leader> z".to_owned(),
                mode: vec!["normal".to_owned()],
                action: "run.restart".to_owned(),
                desc: Some("start this run again".to_owned()),
                ..BindSpec::default()
            }],
            ..KeymapConfig::default()
        };
        let km = Keymap::resolve(&cfg).unwrap();
        let rows = menu(&km, Mode::Normal, &[km.leader], Focus::View);
        let z = rows.iter().find(|e| e.keys == "z").expect("the bound key is in the menu");
        assert_eq!(z.what, "start this run again");
        // **A user's own `desc` wins over the default, which now exists.**
        // Every built-in binding carries one (see `DEFAULT_BINDINGS`), so the
        // fallback in `describe` is reached only by a binding a *user* added
        // without describing it -- which is the right place for it.
        let all = all_of(&km, Mode::Normal, Focus::View);
        let r = all.iter().find(|e| e.keys == "R").expect("the default is still there");
        assert_eq!(
            r.what, "start this agent again",
            "the built-in description, which the user's own `z` row overrides for its own key"
        );
        assert_ne!(z.what, r.what, "and the two are the user's words and artm's");
    }

    /// The invariant the painter is written against: it patches a rect, and a
    /// line shorter or longer than the rect would leave a hole in the box or
    /// spill out of it.
    #[test]
    fn every_line_is_exactly_as_wide_as_the_rect() {
        let km = keymap();
        for cols in [24u16, 40, 60, 80, 132, 300] {
            for rows in [7u16, 8, 12, 24, 60] {
                let area = Rect::new(0, 0, cols, rows);
                let panel = Panel::for_mode(&km, Mode::Normal, area, Focus::View).expect("fits");
                assert!(panel.rect.w <= cols && panel.rect.h <= rows, "{cols}x{rows}: {panel:?}");
                assert_eq!(
                    panel.lines.len(),
                    usize::from(panel.rect.h),
                    "{cols}x{rows}: one line per row of the rect"
                );
                for line in &panel.lines {
                    assert_eq!(
                        crate::paint::width_of(line),
                        usize::from(panel.rect.w),
                        "{cols}x{rows}: {line:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn the_panel_is_centred_in_the_area_it_was_given() {
        let panel =
            Panel::for_mode(&keymap(), Mode::Normal, Rect::new(10, 3, 100, 25), Focus::View)
                .unwrap();
        let left = panel.rect.x - 10;
        let right = (10 + 100) - (panel.rect.x + panel.rect.w);
        assert!(left.abs_diff(right) <= 1, "{panel:?}");
        let above = panel.rect.y - 3;
        let below = (3 + 25) - (panel.rect.y + panel.rect.h);
        assert!(above.abs_diff(below) <= 1, "{panel:?}");
    }

    #[test]
    fn a_terminal_too_small_for_a_box_gets_none_rather_than_a_broken_one() {
        let km = keymap();
        assert!(Panel::for_mode(&km, Mode::Normal, Rect::new(0, 0, 23, 20), Focus::View).is_none());
        assert!(Panel::for_mode(&km, Mode::Normal, Rect::new(0, 0, 80, 6), Focus::View).is_none());
        assert!(Panel::for_mode(&km, Mode::Normal, Rect::new(0, 0, 0, 0), Focus::View).is_none());
    }

    #[test]
    fn what_does_not_fit_is_counted_rather_than_dropped_silently() {
        let km = keymap();
        let all = all_of(&km, Mode::Normal, Focus::View).len();
        let short =
            Panel::for_mode(&km, Mode::Normal, Rect::new(0, 0, 60, 8), Focus::View).unwrap();
        let footer = &short.lines[short.lines.len() - 2];
        assert!(footer.contains("more"), "{footer:?}");
        // A drawn binding is a row whose keys are accented; headings are not
        // bindings.
        let shown = short.accents.iter().filter(|(_, a)| *a == Accent::Key).count();
        let hidden: usize = footer
            .trim_start_matches('\u{2502}')
            .split_whitespace()
            .next()
            .and_then(|n| n.parse().ok())
            .expect("the count leads the footer");
        assert_eq!(shown + hidden, all, "every row is either drawn or counted");

        let roomy =
            Panel::for_mode(&km, Mode::Normal, Rect::new(0, 0, 220, 60), Focus::View).unwrap();
        assert!(
            roomy.lines[roomy.lines.len() - 2].contains("<Esc> closes"),
            "with room for every row there is nothing to count"
        );
    }

    /// Insert mode binds nothing — that is the point of it — so the panel a
    /// one-shot `<C-Space> ?` opens has to be normal mode's keys rather than
    /// an empty box. See [`Panel::for_mode`].
    #[test]
    fn insert_mode_shows_the_menu_a_one_shot_chord_would_reach() {
        let km = keymap();
        assert!(all_of(&km, Mode::Insert, Focus::View).is_empty(), "insert mode binds nothing");
        let panel =
            Panel::for_mode(&km, Mode::Insert, Rect::new(0, 0, 200, 60), Focus::View).unwrap();
        let text = panel.lines.join("\n");
        assert!(text.contains("jump to the next agent waiting on you"), "{text}");
        assert!(panel.lines[1].contains(&km.leader.to_string()));
    }

    /// Copy mode has bindings of its own and no leader menu, so it shows what
    /// it binds. The motions are the keys somebody in copy mode needs.
    #[test]
    fn a_mode_with_no_leader_menu_shows_what_it_does_bind() {
        let panel =
            Panel::for_mode(&keymap(), Mode::Copy, Rect::new(0, 0, 120, 40), Focus::View).unwrap();
        assert!(panel.lines[1].contains("copy mode"), "{:?}", panel.lines[1]);
        let text = panel.lines.join("\n");
        assert!(text.contains("forward one word"), "{text}");
        assert!(text.contains("search forward through the history"), "{text}");
    }

    #[test]
    fn rows_are_ordered_by_key_with_the_unshifted_one_first() {
        let km = keymap();
        let rows = all_of(&km, Mode::Normal, Focus::View);
        let keys: Vec<&str> = rows.iter().map(|e| e.keys.as_str()).collect();
        let n = keys.iter().position(|k| *k == "n").unwrap();
        assert_eq!(keys[n + 1], "N", "a key and its shifted twin sit together, lowercase first");
    }

    #[test]
    fn the_frame_characters_are_the_ones_the_painter_dims() {
        let panel = Panel::for_mode(&keymap(), Mode::Normal, AREA, Focus::View).unwrap();
        let first = &panel.lines[0];
        assert!(first.chars().all(is_frame), "the top row is all frame: {first:?}");
        assert!(!is_frame('a'), "a letter is not frame");
        assert!(
            panel.lines[1].chars().filter(|c| is_frame(*c)).count() == 2,
            "a body row is frame at each end and nowhere else: {:?}",
            panel.lines[1]
        );
    }

    /// The panel is grouped by what a key is for: `h` sits with the other
    /// keys that move, not between `G` and `H`; every group has one heading;
    /// and the groups come in [`Group`]'s order.
    #[test]
    fn the_menu_is_grouped_by_intent_under_one_heading_each() {
        let km = keymap();
        let rows = all_of(&km, Mode::Normal, Focus::Tree);
        let group = |k: &str| rows.iter().find(|e| e.keys == k).expect(k).group;
        assert_eq!(group("h"), Group::Move);
        assert_eq!(group("n"), Group::Agents);
        assert_eq!(group("t"), Group::Panes);
        assert_eq!(group("P"), Group::Project);
        assert_eq!(group("?"), Group::Modes);
        assert!(rows.windows(2).all(|w| w[0].group <= w[1].group), "sorted by group");
        assert!(rows.iter().all(|e| e.group != Group::Other), "every default has a home");

        let panel =
            Panel::for_mode(&km, Mode::Normal, Rect::new(0, 0, 160, 44), Focus::Tree).unwrap();
        let text = panel.lines.join("\n");
        for g in [Group::Move, Group::Agents, Group::Panes, Group::Project, Group::Modes] {
            let headings = panel
                .lines
                .iter()
                .flat_map(|l| l.split("  "))
                .filter(|cell| cell.trim_matches(['│', ' ']) == g.name())
                .count();
            assert_eq!(headings, 1, "{} is headed once:\n{text}", g.name());
        }
        let headings = panel.accents.iter().filter(|(_, a)| *a == Accent::Heading).count();
        assert_eq!(headings, 5, "{text}");
        assert_eq!(panel.accents.len() - headings, rows.len(), "every key is accented");
    }

    /// An accent sits exactly on the text it colours: a key's region covers
    /// its keys, and nothing reaches the border.
    #[test]
    fn the_accents_cover_the_keys_and_stay_inside_the_box() {
        let km = keymap();
        for area in [Rect::new(0, 0, 160, 44), Rect::new(0, 0, 80, 23)] {
            let panel = Panel::for_mode(&km, Mode::Normal, area, Focus::Tree).unwrap();
            for (rect, accent) in &panel.accents {
                assert!(rect.x >= 1 && rect.x + rect.w < panel.rect.w, "{rect:?}");
                let line = &panel.lines[usize::from(rect.y)];
                let text: String =
                    line.chars().skip(usize::from(rect.x)).take(usize::from(rect.w)).collect();
                assert!(!text.trim().is_empty() && !text.starts_with(' '), "{accent:?} {text:?}");
            }
        }
    }

    /// Clipping says so: a description cut to fit ends in `…`.
    #[test]
    fn a_clipped_description_ends_in_an_ellipsis() {
        assert_eq!(clip("move to the pane on the left", 12), "move to the…");
        assert_eq!(clip("start an agent", 14), "start an agent");
    }
}
