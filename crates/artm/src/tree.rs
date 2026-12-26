//! One sidebar: projects, the agents in them, and what each one is doing.
//!
//! This replaced two panes, and the first thing to say about it is what it
//! deliberately is not: **it folds no events.** [`crate::spaces::Spaces`] folds
//! the session stream and [`crate::status::Roster`] folds the run stream, both
//! with their own tests, and this module is a projection of the two plus a
//! cursor. A tree that re-folded either would be a second fold to keep in step
//! with `dash.rs`'s, and the one thing worse than two panes asking the same
//! question is two answers to it.
//!
//! ## Why one pane instead of two
//!
//! The spaces pane and the agents pane were two folds of one question — *what
//! is going on, and where?* — and answering it meant reading two lists and
//! joining them in your head: this agent is waiting, and that project is the
//! one it is in, and those are two different lines in two different panes. A
//! tree says it once.
//!
//! ## What a row has to get right
//!
//! - **A state's qualifier comes before its label**, so narrowing the sidebar
//!   can never be what hides the fact that a state is uncertain. That rule is
//!   [`crate::status`]'s and it is the one assertion carried here verbatim: a
//!   maybe must not render like a certainty at any width.
//! - **An agent is drawn under its own project, or nowhere near one.** A
//!   `RunEvent` names a run and a pane and never the session they are in, so
//!   until the inventory arrives an agent goes under [`ELSEWHERE`] rather than
//!   under whichever project happened to be attached. A wrong parent is worse
//!   than an admitted unknown one.
//! - **A worktree nobody has looked at draws nothing.** The change marker
//!   ([`crate::status::CHANGED`]) appears only where a count is both *known*
//!   and non-zero. Unknown and clean look the same on the row — and they have
//!   to, because the alternative is a row asserting a repository is clean when
//!   no `git status` has been taken. The difference is still carried: `}`
//!   says something different for each.
//! - **Whatever is waiting on you is at the top**, projects included: the
//!   project holding a certainly-waiting agent sorts first, which is the same
//!   rule `Roster::sorted` applies inside one.

use artm_config::Keymap;
use artm_core::{PaneId, RunId, SessionId, WindowId};
use artm_proto::PaneSummary;
use artm_term::Appearance;

use crate::paint::{Span, StyledLine};
use crate::spaces::{SHELL, Spaces};
use crate::status::{CHANGED, Roster, RowStatus, StateGlyph, clip};

/// The group an agent goes in when its project is not known yet.
pub const ELSEWHERE: &str = "elsewhere";

/// What a row stands for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Node {
    /// A project: one of this daemon's sessions.
    Project(SessionId),
    /// A tab: one window of the attached project.
    ///
    /// Drawn **only** when the attached project has more than one window, and
    /// only for the attached project, because a window is a fact the client
    /// learns from `PaneSummary::window` and it holds panes for one session at
    /// a time. With one window the sidebar keeps the flat shape it has always
    /// had: a lone tab row is a row of pane spent saying nothing, which is the
    /// same argument `Spaces::spans_workspaces` already made about a workspace
    /// header and which transfers unchanged.
    Tab(WindowId),
    /// An agent, wherever it is running.
    Agent(RunId),
    /// A pane of the attached project with no agent in it.
    Terminal(PaneId),
    /// The group agents go in while their project is unknown. Not selectable:
    /// there is nothing to show for it.
    Elsewhere,
}

/// One drawn line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    pub node: Node,
    /// 0 for a project, 1 for what is under one.
    pub depth: u8,
    /// The line as drawn, cursor marker and all.
    pub text: String,
    /// The same line, in the styles its parts are drawn in.
    ///
    /// Beside [`Self::text`] rather than instead of it: the text is what a test
    /// asserts a user would read and what anything measuring a row wants, and
    /// deriving one from the other at every call site would be the same
    /// concatenation written many times. They cannot drift — `text` *is* the
    /// concatenation, computed once here.
    pub spans: Vec<Span>,
    /// Whether this is a row's *second* line rather than its first.
    ///
    /// A row is one line, or two when there is work to name, and both lines
    /// carry the same [`Node`] — the second is where the work is, not a thing
    /// of its own. The cursor walks nodes, so `AgentTree::nodes` drops these
    /// and `j` moves by whole rows however many lines a row happens to take.
    ///
    /// The blank line between two projects is a continuation too, of nothing:
    /// it stands for [`Node::Elsewhere`], which the cursor never lands on.
    pub continuation: bool,
    /// Whether the cursor is on this row. Every line of a selected row is,
    /// so the band runs under both.
    pub selected: bool,
}

/// Everything the tree draws from, borrowed for the length of one frame.
///
/// A struct rather than four arguments because every caller passes all four and
/// three of them are references into the client's own state; and because a
/// signature that reads `rows(&view, width, rows)` is one a test can set up
/// without a daemon, a terminal or a socket.
#[derive(Debug, Clone, Copy)]
pub struct View<'a> {
    pub spaces: &'a Spaces,
    pub roster: &'a Roster,
    /// The panes of the attached session, from the snapshot the client adopted.
    pub panes: &'a [PaneSummary],
    /// Which project this client is attached to, if any.
    pub attached: Option<SessionId>,
    /// The attached session's active window, as the last `Attached` said.
    ///
    /// Beside `panes` because it is the same kind of thing — a fact about the
    /// snapshot this frame draws from — and because the tab rows and the status
    /// row's `tabs 1 [2] 3` must mark the same tab. Both read this.
    pub active_window: Option<WindowId>,
    /// Whether this terminal is light, dark, or would not say.
    ///
    /// In the view rather than an argument to [`AgentTree::rows`] because it is
    /// the same kind of thing as the other four — a fact about *this frame*
    /// that the tree reads and never owns — and because a terminal that answers
    /// again at dusk must change every row at once rather than whichever
    /// call site remembered to pass the new value.
    pub appearance: Appearance,
    /// The keymap this client resolved, for the copy that names a key.
    ///
    /// **Read rather than written down**, which is the only design that does
    /// not drift: `crate::help`'s panel already proves it, and the empty view's
    /// own sentence used to say `<C-Space> n` -- naming a key by a name only the
    /// configuration uses, to the user reading the first sentence artm shows
    /// them. A rebound leader now moves that sentence with it.
    pub keys: &'a Keymap,
    /// Whether this terminal can draw the glyph vocabulary artm's chrome uses.
    ///
    /// In the view for the reason `appearance` is: it is a fact about *this
    /// frame* that the tree reads and never owns, and a terminal that turns out
    /// to draw none of it must change every row at once rather than whichever
    /// call site remembered. See `artm_term::TermCaps::unicode`.
    pub unicode: bool,
    /// The client's clock, in milliseconds since the Unix epoch, for how long
    /// an agent has been in its state. `None` draws no ages: a test that is
    /// not about time stays independent of the clock it runs at.
    pub now_ms: Option<u64>,
}

/// The sidebar's cursor, and the lines it draws.
#[derive(Debug, Default, Clone)]
pub struct AgentTree {
    cursor: Option<Node>,
}

/// The edge on the selected row, in column zero, on every line of the row.
///
/// What took the place of a `▸` cursor column. A marker that only points is
/// one column saying one thing; an edge in the row's own state colour, on a
/// band across the row, says *which row* from across the room and *what state
/// it is in* without looking for the glyph. The band is the painter's and only
/// where the brand is sure of a background, so the edge is what carries the
/// selection everywhere: glyph first, colour reinforces.
const EDGE: char = '▌';

/// [`EDGE`] on a terminal that cannot draw the block elements.
const EDGE_ASCII: char = '>';

/// The marker on the project this client is attached to.
const HERE: char = '◀';

/// One level of nesting.
///
/// Indentation and not a drawn trunk. `├─ │ └─` spent three columns a level on
/// saying what the indentation already said, drew a second line's trunk in a
/// glyph that had to be chosen by whether its row was the last, and put
/// chrome between the edge of the pane and the state, which is the column
/// the eye goes to first. The reference sidebars draw none.
const INDENT: &str = "  ";

/// The fewest columns a name is squeezed to before a tail token yields
/// instead.
///
/// Three, because [`clip`] spends one of them on the ellipsis: two characters
/// and a `…` is the shortest thing that still reads as a shortened name rather
/// than as a smudge, and a row that cannot be identified cannot be acted on.
const NAME_FLOOR: usize = 3;

/// One line of a row, before the pane's width is applied.
///
/// Four parts because they yield in four different ways, and the order is the
/// SPEC's: **the glyph and the name are the last two things standing.**
#[derive(Debug, Clone, Default)]
struct Line {
    /// The cursor marker and the nesting trunk: where the row *is*.
    ///
    /// Yields before the glyph, which is the one ordering here that is not
    /// obvious. A child row spends three columns on `├─` before its dot, so a
    /// lead that yielded as one piece would take the dot with it — and at that
    /// point the sidebar is still saying *where* a row is while no longer
    /// saying *what* it is, which is the wrong half to keep. Indentation is
    /// recoverable from the rows above; a state is not.
    trunk: String,
    /// The glyph, its confidence qualifier and the urgency column.
    ///
    /// Never yields and is never truncated. The qualifier is in here and not
    /// in the tail on purpose: dropping it to save a column is how a maybe
    /// comes to render like a certainty.
    mark: String,
    name: String,
    /// In draw order, so the **last** element is the rightmost and yields
    /// first.
    tail: Vec<String>,
    /// How many columns the name claims before any tail token yields.
    ///
    /// [`NAME_FLOOR`] on a row's first line, where the name is the row's
    /// identity and everything after it is a qualifier of something. The whole
    /// name on a **continuation** line, where it is not: a continuation's
    /// leftmost token is the branch, and the one global yield order has the
    /// change count going before the branch it qualifies rather than after.
    /// Without this the branch would be squeezed to `artm/fix…` to keep a
    /// `±4` that was supposed to leave first.
    floor: usize,
    /// The SGR index [`Self::mark`] is drawn in, or `None` for the terminal's
    /// own foreground.
    ///
    /// Resolved here rather than carried as a [`crate::status::RowStatus`] and
    /// resolved by the painter, because the appearance is a property of *this
    /// frame* and the row already has it: [`View::appearance`] is in the same
    /// borrow as the roster the status came from. A painter that resolved it
    /// would need the status table, and the table is `crate::status`'s.
    colour: Option<u8>,
    /// How the text after the mark is drawn.
    tone: Tone,
    /// The colour of the trunk's first column, which is the selection's edge
    /// when the row is selected and a blank when it is not.
    edge: Option<u8>,
}

/// How a line's text, as distinct from its mark, is drawn.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum Tone {
    /// The terminal's own foreground: a row's name.
    #[default]
    Plain,
    /// Bold: a project's name, and the selected row's.
    Strong,
    /// Dimmed: a second line that qualifies the row above it, such as the
    /// branch it is on.
    Quiet,
    /// In a state's colour: what an agent that wants you says it wants. The
    /// glyph above still carries the state, so this adds no carrier; it is
    /// the same hue on the words that explain it.
    State(u8),
}

impl Line {
    fn new(trunk: impl Into<String>, mark: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            trunk: trunk.into(),
            mark: mark.into(),
            name: name.into(),
            tail: Vec::new(),
            floor: NAME_FLOOR,
            colour: None,
            tone: Tone::Plain,
            edge: None,
        }
    }

    /// Draw the edge column in this colour.
    const fn edged(mut self, colour: Option<u8>) -> Self {
        self.edge = colour;
        self
    }

    /// Draw the text after the mark in this tone.
    const fn toned(mut self, tone: Tone) -> Self {
        self.tone = tone;
        self
    }

    /// Draw the mark in a status's colour.
    fn coloured(mut self, status: RowStatus, appearance: Appearance) -> Self {
        self.colour = status.colour(appearance);
        self
    }

    /// A line whose name yields only once every token after it has.
    fn name_first(mut self) -> Self {
        self.floor = crate::paint::width_of(&self.name);
        self
    }

    /// Append a token, which will yield before everything already there.
    fn then(mut self, token: impl Into<String>) -> Self {
        let token = token.into();
        if !token.is_empty() {
            self.tail.push(token);
        }
        self
    }

    /// Compose the line at a width, in the styles its parts are drawn in.
    ///
    /// **The rightmost token yields first and every survivor keeps a column.**
    /// The policy is the reference's
    /// ([herdr-review.md](../../../herdr-review.md) §3.11); the code is not,
    /// because that file's implementation is licence-visible. In artm's order
    /// the row gives up the change count, then the shells, then the branch,
    /// then the harness, then the folder — which is the order they are pushed
    /// in, reversed.
    ///
    /// A surviving token is drawn whole and right-aligned. It is never
    /// squeezed, which is how "keeps a column" is honoured here: a `±` with
    /// its number cut off is a marker claiming something it no longer says,
    /// and the three-column `▫12` either fits or is not the fact this pane has
    /// room for.
    ///
    /// Spans rather than a `String`, which is the change that let a row be
    /// drawn in colour at all; `Row::text` is this concatenated, so there is
    /// one width policy and not two. A styled sidebar that computed its own
    /// layout would be a second place for the yield order to be got wrong, and
    /// the tests that assert on row *text* would stop covering the thing that
    /// reaches the screen.
    ///
    /// **The mark carries the state's colour, and a name never does.** The
    /// trunk is chrome, the name came from a label, and the tail tokens qualify
    /// the name — none of them is the state, and a row whose name took the
    /// state's colour would be telling the eye that the name is the signal.
    /// The mark is the whole state column: the glyph, its confidence qualifier
    /// and the urgency marker, which are three facts about the same thing. The
    /// one other text that may take the colour is an agent's own note on a
    /// second line, when the state is one that wants you: see [`Tone::State`].
    fn spans(&self, width: u16) -> Vec<Span> {
        let w = usize::from(width);
        // Every width in this function is display columns: a label is chosen
        // by a user or a model, and the row it lands in is drawn beside a frame
        // that has to stay where it is. See [`crate::paint::fit`].
        let mark_w = crate::paint::width_of(&self.mark);
        // Not even the glyph and a column of name. Nothing this narrow is a
        // usable sidebar — `MIN_COLS` refuses the layout long before it — but
        // what is left must still be the signal rather than the indentation,
        // and it is taken rather than [`clip`]ped: an `…` in the one column
        // there is would say *something was here* where the glyph says what.
        // The glyph is the mark's first character and the qualifier its
        // second, which is the order they must survive in.
        if mark_w + 1 > w {
            let mark = crate::paint::fit(&self.mark, w).trim_end().to_owned();
            return vec![Span::maybe(mark, self.colour)];
        }
        // The trunk is the first thing to go, and it goes whole: half a `├─` is
        // a box-drawing character pointing at nothing.
        let mut out: Vec<Span> = Vec::new();
        let trunk_w = crate::paint::width_of(&self.trunk);
        let lead_w = if trunk_w + mark_w + 1 > w {
            mark_w
        } else {
            // The edge is the trunk's first column and is drawn in its own
            // colour; the rest is indentation.
            let mut chars = self.trunk.chars();
            if let Some(edge) = chars.next() {
                out.push(Span::maybe(edge.to_string(), self.edge));
            }
            out.push(Span::plain(chars.as_str().to_owned()));
            trunk_w + mark_w
        };
        out.push(Span::maybe(self.mark.clone(), self.colour));
        let avail = w - lead_w;
        let cost = |keep: usize| -> usize {
            self.tail.iter().take(keep).map(|t| 1 + crate::paint::width_of(t)).sum()
        };
        let mut keep = self.tail.len();
        while keep > 0 && self.floor + cost(keep) > avail {
            keep -= 1;
        }
        let field = avail - cost(keep);
        // An ellipsis earns its column only when there is a character of the
        // name beside it; in the one column a very narrow pane leaves, `f` is
        // the name and `…` is not.
        let name = if field <= 1 {
            crate::paint::fit(&self.name, field).trim_end().to_owned()
        } else {
            clip(&self.name, u16::try_from(field).unwrap_or(u16::MAX))
        };
        let mut tail = String::new();
        if keep > 0 {
            // Columns, not characters: a CJK name is two columns a character,
            // and padding it by its char count pushed the tail off the row.
            for _ in crate::paint::width_of(&name)..field {
                tail.push(' ');
            }
            for t in self.tail.iter().take(keep) {
                tail.push(' ');
                tail.push_str(t);
            }
        }
        let styled = |text: String, attrs: artm_grid::Attrs| Span {
            text,
            fg: artm_grid::Color::DEFAULT,
            attrs,
        };
        match self.tone {
            Tone::Plain => out.push(Span::plain(name + &tail)),
            // The name and nothing else: an age in bold would be an age
            // claiming to be the row's identity.
            Tone::Strong => {
                out.push(styled(name, artm_grid::Attrs::BOLD));
                out.push(Span::plain(tail));
            }
            Tone::Quiet => out.push(styled(name + &tail, artm_grid::Attrs::DIM)),
            Tone::State(colour) => out.push(Span::fg(name + &tail, colour)),
        }
        // A span of nothing is a span the painter would walk for no glyphs: a
        // continuation line has an empty mark, and every line at a width that
        // leaves no room for a name has an empty rest.
        out.retain(|s| !s.text.is_empty());
        out
    }
}

/// How long something has been the way it is, in the fewest columns that
/// still read: `41s`, `2m`, `3h`, `2d`. Whole units, rounded down, because a
/// sidebar that said `1.5m` would be spending a column on precision nobody
/// acts on.
pub(crate) fn age(ms: u64) -> String {
    let s = ms / 1000;
    match s {
        0..=59 => format!("{s}s"),
        60..=3599 => format!("{}m", s / 60),
        3600..=86_399 => format!("{}h", s / 3600),
        _ => format!("{}d", s / 86_400),
    }
}

/// Shorten a path against the viewer's home directory.
///
/// `~` rather than the whole path, because every project under one checkout
/// root shares the same prefix and the prefix is the part that is never the
/// answer. The home is a parameter so this is a function of its inputs: the
/// one call site reads the environment, and a test does not have to.
fn tildify(path: &str, home: Option<&str>) -> String {
    let Some(home) = home.filter(|h| !h.is_empty()) else { return path.to_owned() };
    if path == home {
        return "~".to_owned();
    }
    match path.strip_prefix(home) {
        Some(rest) if rest.starts_with('/') => format!("~{rest}"),
        _ => path.to_owned(),
    }
}

impl AgentTree {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub const fn cursor(&self) -> Option<Node> {
        self.cursor
    }

    /// What the view pane should be showing: the pane behind the cursor.
    ///
    /// `None` for a project row and for the elsewhere group, which have no pane
    /// of their own — the view then says so rather than showing the last pane
    /// the cursor happened to pass over.
    #[must_use]
    pub fn selected_pane(&self, view: &View<'_>) -> Option<(SessionId, PaneId)> {
        match self.cursor? {
            Node::Agent(run) => {
                let e = view.roster.get(run)?;
                Some((e.session?, e.pane))
            }
            Node::Terminal(pane) => Some((view.attached?, pane)),
            // A tab has no pane of its own any more than a project does. The
            // view says so rather than going on showing whichever pane the
            // cursor last passed over.
            Node::Project(_) | Node::Tab(_) | Node::Elsewhere => None,
        }
    }

    /// The tab the cursor is on, if it is on one.
    #[must_use]
    pub const fn selected_tab(&self) -> Option<WindowId> {
        match self.cursor {
            Some(Node::Tab(window)) => Some(window),
            _ => None,
        }
    }

    /// The agent the cursor is on, if it is on one.
    #[must_use]
    pub const fn selected_agent(&self) -> Option<RunId> {
        match self.cursor {
            Some(Node::Agent(run)) => Some(run),
            _ => None,
        }
    }

    /// The project the cursor is in: its own, or the one it is under.
    #[must_use]
    pub fn selected_project(&self, view: &View<'_>) -> Option<SessionId> {
        match self.cursor? {
            Node::Project(session) => Some(session),
            Node::Agent(run) => view.roster.get(run).and_then(|e| e.session),
            // A tab is only ever drawn under the attached project, so that is
            // the project it is in.
            Node::Tab(_) | Node::Terminal(_) => view.attached,
            Node::Elsewhere => None,
        }
    }

    pub fn select(&mut self, node: Node) {
        self.cursor = Some(node);
    }

    /// Move the cursor by whole rows, clamped at both ends.
    ///
    /// Clamped rather than wrapped: a list you can fall off the bottom of is a
    /// list you lose your place in, and the top of this one is where the thing
    /// that wants you is.
    pub fn move_by(&mut self, view: &View<'_>, delta: i32) {
        let nodes: Vec<Node> = self.nodes(view).into_iter().filter(Self::selectable).collect();
        if nodes.is_empty() {
            self.cursor = None;
            return;
        }
        // From nowhere, the first move lands on an end rather than one row in:
        // `j` with no cursor means "start at the top", and anything else makes
        // the first keystroke skip a row.
        let Some(at) = self.cursor.and_then(|c| nodes.iter().position(|n| *n == c)) else {
            self.cursor = if delta < 0 { nodes.last().copied() } else { nodes.first().copied() };
            return;
        };
        let next = i64::try_from(at).unwrap_or(0) + i64::from(delta);
        let last = i64::try_from(nodes.len() - 1).unwrap_or(0);
        let next = usize::try_from(next.clamp(0, last)).unwrap_or(0);
        self.cursor = nodes.get(next).copied();
    }

    /// Put the cursor on an agent, and on nothing else.
    ///
    /// What `<C-Space> n` lands with: the run is what the caller found, and the
    /// tree's job is only to agree with it so the view and the sidebar cannot
    /// disagree about what is selected.
    pub fn select_agent(&mut self, run: RunId) {
        self.cursor = Some(Node::Agent(run));
    }

    /// Drop a cursor that no longer stands for anything.
    ///
    /// Called when the roster or the session list changes: a cursor on an agent
    /// that has gone would keep the view pointed at a dead pane, and the pane
    /// behind it may since have been reused.
    pub fn reconcile(&mut self, view: &View<'_>) {
        let Some(cursor) = self.cursor else { return };
        if !self.nodes(view).contains(&cursor) {
            self.cursor = None;
        }
    }

    const fn selectable(node: &Node) -> bool {
        !matches!(node, Node::Elsewhere)
    }

    /// Every node, in drawn order.
    ///
    /// One entry per *row*, not per line: a two-line row is one thing the
    /// cursor can be on, so `j` moves past both of its lines at once.
    fn nodes(&self, view: &View<'_>) -> Vec<Node> {
        self.rows_inner(view, u16::MAX, u16::MAX, false)
            .into_iter()
            .filter(|r| !r.continuation)
            .map(|r| r.node)
            .collect()
    }

    /// The lines the pane draws, as text.
    ///
    /// What a user would read, with the styling dropped — which is exactly the
    /// thing "colour is reinforcement and never the only carrier" promises is
    /// still a complete sidebar. The tests that hold the promise assert on
    /// this.
    #[must_use]
    pub fn render(&self, view: &View<'_>, width: u16, rows: u16) -> Vec<String> {
        self.rows(view, width, rows).into_iter().map(|r| r.text).collect()
    }

    /// The lines the pane draws, styled, which is what reaches the screen.
    #[must_use]
    pub fn styled(&self, view: &View<'_>, width: u16, rows: u16) -> Vec<StyledLine> {
        self.rows(view, width, rows)
            .into_iter()
            .map(|r| StyledLine::new(r.spans).banded(r.selected))
            .collect()
    }

    /// The rows the pane draws, with what each one stands for.
    #[must_use]
    pub fn rows(&self, view: &View<'_>, width: u16, rows: u16) -> Vec<Row> {
        self.rows_inner(view, width, rows, true)
    }

    fn rows_inner(&self, view: &View<'_>, width: u16, rows: u16, text: bool) -> Vec<Row> {
        let mut out: Vec<Row> = Vec::new();
        if rows == 0 {
            return out;
        }
        // One row's worth of lines. The first carries the node; a second, where
        // there is something to say under it, carries the same node and says
        // so, so the cursor sees one row and the pane sees two lines.
        let cursor = self.cursor;
        let push = |node: Node, depth: u8, lines: Vec<Line>, out: &mut Vec<Row>| -> bool {
            for (i, line) in lines.iter().enumerate() {
                if out.len() >= usize::from(rows) {
                    return false;
                }
                // One call to the width policy per line, and the text is its
                // concatenation: see `Line::spans`. `nodes` passes `text:
                // false` because it only wants the cursor's order, and
                // composing lines it will throw away is the one cost on a path
                // that runs per keystroke.
                let spans = if text { line.spans(width) } else { Vec::new() };
                out.push(Row {
                    node,
                    depth,
                    text: spans.iter().map(|s| s.text.as_str()).collect(),
                    spans,
                    continuation: i > 0,
                    selected: cursor == Some(node),
                });
            }
            true
        };
        // A blank line between two groups: the projects are what the eye
        // scans down, and a gap is how it finds where one ends without a rule
        // or a frame to read. Never above the first, and never as the last
        // line the pane has room for, where it would be a gap above nothing.
        let gap = |out: &mut Vec<Row>| -> bool {
            if out.is_empty() {
                return true;
            }
            if out.len() + 1 >= usize::from(rows) {
                return false;
            }
            out.push(Row {
                node: Node::Elsewhere,
                depth: 0,
                text: String::new(),
                spans: Vec::new(),
                continuation: true,
                selected: false,
            });
            true
        };
        let child = format!("{INDENT}{INDENT}");

        for session in self.project_order(view) {
            let Some(space) = view.spaces.entries().find(|s| s.session == session) else {
                continue;
            };
            if !gap(&mut out) {
                return out;
            }
            let here = view.attached == Some(session);
            if !push(Node::Project(session), 0, self.project_lines(view, space, here), &mut out) {
                return out;
            }
            // The children, gathered first, so a project's agents come before
            // its shells whichever order the panes are in.
            let agents: Vec<&crate::status::RosterEntry> =
                view.roster.sorted().into_iter().filter(|e| e.session == Some(session)).collect();
            // Terminals, for the one project whose panes this client can see.
            let shells: Vec<&PaneSummary> = if here {
                view.panes.iter().filter(|p| p.run.is_none()).collect()
            } else {
                Vec::new()
            };
            // The tabs, when there is more than one of them. A project with a
            // single window keeps the flat shape it has always had — see
            // [`Node::Tab`] for why a lone tab row is not worth a row — and a
            // project this client is not attached to has no windows it can see
            // at all, because a window is only known from the panes of the
            // attached session.
            let windows = if here { crate::status::window_order(view.panes) } else { Vec::new() };
            if windows.len() > 1 {
                for (wi, window) in windows.iter().enumerate() {
                    let in_tab: Vec<&PaneSummary> =
                        view.panes.iter().filter(|p| p.window == *window).collect();
                    let tab_agents: Vec<&crate::status::RosterEntry> = agents
                        .iter()
                        .copied()
                        .filter(|e| in_tab.iter().any(|p| p.id == e.pane))
                        .collect();
                    let tab_shells: Vec<&PaneSummary> =
                        in_tab.iter().copied().filter(|p| p.run.is_none()).collect();
                    let lines = self.tab_lines(view, *window, wi + 1, &tab_agents, &tab_shells);
                    if !push(Node::Tab(*window), 1, lines, &mut out) {
                        return out;
                    }
                    for e in &tab_agents {
                        let lines = self.agent_lines(view, e, &child);
                        if !push(Node::Agent(e.run), 2, lines, &mut out) {
                            return out;
                        }
                    }
                    for p in &tab_shells {
                        let lines = vec![self.terminal_line(view, p, &child)];
                        if !push(Node::Terminal(p.id), 2, lines, &mut out) {
                            return out;
                        }
                    }
                }
                // An agent of this project whose pane is in no window this
                // client holds. It must still be drawn, and under the project
                // rather than under a tab it cannot be placed in: a row that
                // vanished because its pane had not arrived yet would be an
                // agent the sidebar stopped reporting.
                for e in agents.iter().filter(|e| !view.panes.iter().any(|p| p.id == e.pane)) {
                    let lines = self.agent_lines(view, e, INDENT);
                    if !push(Node::Agent(e.run), 1, lines, &mut out) {
                        return out;
                    }
                }
                continue;
            }
            for e in &agents {
                let lines = self.agent_lines(view, e, INDENT);
                if !push(Node::Agent(e.run), 1, lines, &mut out) {
                    return out;
                }
            }
            for p in &shells {
                let lines = vec![self.terminal_line(view, p, INDENT)];
                if !push(Node::Terminal(p.id), 1, lines, &mut out) {
                    return out;
                }
            }
        }

        // Agents whose project is not known yet, under a group that says so.
        let orphans: Vec<&crate::status::RosterEntry> =
            view.roster.sorted().into_iter().filter(|e| e.session.is_none()).collect();
        if !orphans.is_empty() {
            if !gap(&mut out) {
                return out;
            }
            // The group's name starts where a project's does, under a state
            // column it deliberately leaves empty: "elsewhere" is not a thing
            // with a state.
            let header = Line::new(self.edge(view, Node::Elsewhere), "  ", ELSEWHERE);
            if !push(Node::Elsewhere, 0, vec![header], &mut out) {
                return out;
            }
            for e in &orphans {
                let lines = self.agent_lines(view, e, INDENT);
                if !push(Node::Agent(e.run), 1, lines, &mut out) {
                    return out;
                }
            }
        }

        if out.is_empty() {
            // artm's own words about artm's own state, so there is nothing to
            // reinforce and no colour to pick: an empty daemon is not a status.
            let text = clip("no projects", width);
            out.push(Row {
                node: Node::Elsewhere,
                depth: 0,
                spans: vec![Span::plain(text.clone())],
                text,
                continuation: false,
                selected: false,
            });
        }
        out
    }

    /// Projects, with whatever is waiting on you first.
    ///
    /// Then the attached one, then the daemon's own order — which is stable, so
    /// a list that is not about to change does not reshuffle under the cursor.
    fn project_order(&self, view: &View<'_>) -> Vec<SessionId> {
        let mut sessions: Vec<SessionId> = view.spaces.entries().map(|s| s.session).collect();
        sessions.sort_by_key(|s| {
            let waiting = view
                .roster
                .entries()
                .filter(|e| e.session == Some(*s))
                .any(crate::status::RosterEntry::is_certainly_waiting);
            (u8::from(!waiting), u8::from(view.attached != Some(*s)), s.raw())
        });
        sessions
    }

    /// A project's row: the state of what is under it, its folder's name, and
    /// — on a second line — where that folder is.
    fn project_lines(
        &self,
        view: &View<'_>,
        space: &crate::spaces::Space,
        here: bool,
    ) -> Vec<Line> {
        let node = Node::Project(space.session);
        let edge = self.edge(view, node);
        // Column one is **what is under this project**, by the claim order
        // from "The panes" — the same order that decides which pane claims the
        // view, because it is the same question asked of a row. A collapsed
        // project hiding a waiting agent is the failure mode this prevents.
        let status = Self::project_status(view, space.session);
        let mark = match status {
            Some((status, confidence)) => {
                StateGlyph::for_row_in(status, confidence, view.unicode).render()
            }
            // Nothing under it, so there is no state. Two blanks rather than a
            // dot, because `○` would be a claim nobody made — the rule
            // `Space::panes` already follows about zeros.
            None => "  ".to_owned(),
        };
        let mut name = space.label().to_owned();
        if here {
            // Beside the name rather than out among the tail tokens: it says
            // *this* is the project you are in, and a marker that drifted to
            // the right edge would be saying it about the row rather than
            // about the name.
            name.push(' ');
            name.push(HERE);
        }
        let edge_colour = status.and_then(|(s, _)| s.colour(view.appearance));
        let edge_colour = if self.cursor == Some(node) { edge_colour } else { None };
        let mut first = Line::new(edge.clone(), mark, name).toned(Tone::Strong).edged(edge_colour);
        // The borrowed state keeps the borrowed colour. A project row's dot is
        // one of its agents' dots, so drawing it in a different colour from the
        // row it came from would be the parent disagreeing with the child about
        // a fact they share.
        if let Some((status, _)) = status {
            first = first.coloured(status, view.appearance);
        }
        // Only for a project you are not in. The one you are in lists its
        // shells as rows below this line, and a count beside a list of the
        // things it counts is the kind of duplication that goes out of step.
        first = first.then(space.counts());
        if !here {
            first = first.then(space.shells());
        }
        // And last of all, the project's total, which is the same number its
        // agents' rows carry added up rather than a count of how many of them
        // have changes: one meaning for `±n` at every depth. Last because it is
        // the first thing a narrowing pane should give up — the order on this
        // row is states, then shells, then this, which is the order of how
        // badly you want each of them when there is only room for one.
        if let Some(total) = Self::project_changes(view, space)
            && total > 0
        {
            first = first.then(format!("{CHANGED}{total}"));
        }
        let mut out = vec![first];
        // The second line is where the project *is*. The label is only the
        // last component, which is the project; this is the rest of it, and it
        // is the one thing on a project row that cannot be guessed from
        // anything else on the screen. A project whose path has not arrived —
        // or whose daemon is too old to send one — keeps a single line, because
        // a blank second line is a row of pane spent saying nothing.
        if let Some(cwd) = space.cwd.as_deref().filter(|p| !p.is_empty()) {
            let home = std::env::var_os("HOME").and_then(|h| h.into_string().ok());
            out.push(
                Line::new(format!("{edge}{INDENT}"), "", tildify(cwd, home.as_deref()))
                    .name_first()
                    .toned(Tone::Quiet)
                    .edged(edge_colour),
            );
        }
        out
    }

    /// The state a project row borrows from what is under it.
    ///
    /// Carries the winning child's confidence with it, because a project
    /// row's dot is one of its agents' dots and reporting a maybe as a
    /// certainty one level up is the same lie one level down. `None` for a
    /// project with no agents.
    fn project_status(
        view: &View<'_>,
        session: SessionId,
    ) -> Option<(crate::status::RowStatus, artm_core::Confidence)> {
        let mut best: Option<(crate::status::RowStatus, artm_core::Confidence)> = None;
        for e in view.roster.entries().filter(|e| e.session == Some(session)) {
            let status = view.roster.row_status(e);
            let better = match best {
                None => true,
                Some((cur, _)) => {
                    crate::status::RowStatus::worst([status, cur]) == Some(status) && cur != status
                }
            };
            if better {
                best = Some((status, e.confidence));
            }
        }
        best
    }

    /// How much has changed in this project, or `None` if nothing here is
    /// known.
    ///
    /// Every distinct worktree under it: the ones its agents are working in,
    /// and the session's own if it has one. Deduplicated by worktree id,
    /// because two agents sharing a worktree share its changes and adding them
    /// twice would make a project look busier than it is.
    ///
    /// `None` when not one of them has been sampled — not zero. A project drawn
    /// as "nothing has changed here" on the strength of no information is the
    /// one thing this mechanism must not do, and it is the case that arises
    /// every time a client has just attached.
    fn project_changes(view: &View<'_>, space: &crate::spaces::Space) -> Option<u32> {
        let mut seen: Vec<artm_core::WorktreeId> = Vec::new();
        let mut total: Option<u32> = None;
        let worktrees = view
            .roster
            .entries()
            .filter(|e| e.session == Some(space.session))
            .filter_map(|e| e.worktree)
            .chain(space.worktree);
        for w in worktrees {
            if seen.contains(&w) {
                continue;
            }
            seen.push(w);
            if let Some(c) = view.roster.changes_of(w) {
                total = Some(total.unwrap_or(0).saturating_add(c.total()));
            }
        }
        total
    }

    /// An agent's row: what state it is in, what it is called, and how long
    /// it has been like that; then, on a second line, the one thing you would
    /// want to know before switching to it.
    ///
    /// **The first line is the row's identity.** The glyph and its qualifier
    /// lead, because they are what must survive a narrow pane; the name
    /// follows; the time in state goes last, because it is the first thing a
    /// narrowing pane can afford to lose. The harness's name is not here: it
    /// is a fact about configuration, `artm agent ls` has it, and spent on
    /// every row it pushed the time and the work off the line.
    ///
    /// **The second line says what the row needs you to know**, in this order:
    ///
    /// 1. The agent's own note, when its state wants you (waiting, failed,
    ///    stalled), in the state's colour: "approve: rm -rf build/?" is the
    ///    whole reason to switch, and a person should not have to.
    /// 2. Otherwise where its work is, dimmed: the branch and the change count.
    /// 3. Otherwise a note it gave about a calmer state, dimmed.
    ///
    /// And nothing at all when there is nothing to say: a blank second line is
    /// a row of pane spent saying nothing.
    ///
    /// `indent` is how deep the row is: one [`INDENT`] under a project, two
    /// under a tab.
    ///
    /// There is no urgency `!` beside the glyph any more. It sat pressed
    /// against the name, where it read as part of it, and what it said the
    /// glyph and the note under it already say: the states that are urgent
    /// are the ones that want you, and those are the ones whose second line is
    /// the question, in their own colour.
    fn agent_lines(
        &self,
        view: &View<'_>,
        e: &crate::status::RosterEntry,
        indent: &str,
    ) -> Vec<Line> {
        use crate::status::RowStatus;
        let node = Node::Agent(e.run);
        let selected = self.cursor == Some(node);
        let edge = self.edge(view, node);
        let status = view.roster.row_status(e);
        let glyph = StateGlyph::for_row_in(status, e.confidence, view.unicode);
        let edge_colour = if selected { status.colour(view.appearance) } else { None };
        let mut first = Line::new(format!("{edge}{indent}"), glyph.render(), e.name())
            .coloured(status, view.appearance)
            .toned(if selected { Tone::Strong } else { Tone::Plain })
            .edged(edge_colour);
        if let (Some(now), Some(since)) = (view.now_ms, e.since_ms) {
            first = first.then(age(now.saturating_sub(since)));
        }
        // Nothing at all for an agent with no worktree, and nothing for one
        // whose worktree has not been sampled: the absence of a marker is how
        // an unknown is drawn, exactly as it is for a count of zero.
        let changed = view
            .roster
            .changes_for(e)
            .filter(crate::status::Changed::any)
            .map(|c| format!("{CHANGED}{}", c.total()));
        let work = view.roster.work_of(e);
        let note = e.note.as_deref();
        let wants_you =
            matches!(status, RowStatus::Awaiting | RowStatus::Failed | RowStatus::Stalled);
        // Indented to the name's own column, with the edge running down
        // beside it when the row is selected.
        let second = |text: &str| {
            Line::new(format!("{edge}{indent}{INDENT}"), "", text).name_first().edged(edge_colour)
        };
        let second = match (note, work) {
            (Some(note), _) if wants_you => {
                let tone = status.colour(view.appearance).map_or(Tone::Plain, Tone::State);
                Some(second(note).toned(tone))
            }
            (_, Some(work)) => {
                let mut line = second(work).toned(Tone::Quiet);
                if let Some(c) = changed.clone() {
                    line = line.then(c);
                }
                Some(line)
            }
            (Some(note), None) => Some(second(note).toned(Tone::Quiet)),
            (None, None) => None,
        };
        // The change count is a fact about the agent's work whether or not
        // the inventory has described where that work is. When no second line
        // carries the branch beside it, it stays on the first.
        let branch_drawn = second.is_some() && work.is_some() && !(wants_you && note.is_some());
        if !branch_drawn && let Some(c) = changed {
            first = first.then(c);
        }
        match second {
            Some(second) => vec![first, second],
            None => vec![first],
        }
    }

    /// A tab's row: how many panes and agents are in it, and whether it is the
    /// one the session is showing.
    ///
    /// The number is the tab's **position**, which is what `<Tab>` moves through
    /// and what the status row's `tabs 1 [2] 3` prints — not the window id. An
    /// id is a slot and a generation, and "window 7 of 3" is not a thing a user
    /// can act on. `crate::status::tabs` has the rest of that argument,
    /// including why no wire type carries a window's name.
    fn tab_lines(
        &self,
        view: &View<'_>,
        window: WindowId,
        position: usize,
        agents: &[&crate::status::RosterEntry],
        shells: &[&PaneSummary],
    ) -> Vec<Line> {
        let node = Node::Tab(window);
        let edge = self.edge(view, node);
        let mut name = format!("tab {position}");
        if view.active_window == Some(window) {
            // The same brackets the status row uses, and for the same reason:
            // a sidebar drawn in one style cannot mark the active tab with a
            // colour a light terminal will not show.
            name = format!("[{name}]");
        }
        // The state the tab borrows from the agents in it, by the same claim
        // order a project row uses — a tab hiding a waiting agent is the
        // failure a nested sidebar would otherwise introduce.
        let mut best: Option<(RowStatus, artm_core::Confidence)> = None;
        for e in agents {
            let status = view.roster.row_status(e);
            let better = match best {
                None => true,
                Some((cur, _)) => RowStatus::worst([status, cur]) == Some(status) && cur != status,
            };
            if better {
                best = Some((status, e.confidence));
            }
        }
        let mark = match best {
            Some((status, confidence)) => {
                StateGlyph::for_row_in(status, confidence, view.unicode).render()
            }
            // Nothing with a state in it. Two blanks rather than a dot, the
            // same rule a project with no agents follows.
            None => "  ".to_owned(),
        };
        let mut line = Line::new(format!("{edge}{INDENT}"), mark, name);
        if let Some((status, _)) = best {
            line = line.coloured(status, view.appearance);
            if self.cursor == Some(node) {
                line = line.edged(status.colour(view.appearance));
            }
        }
        if self.cursor == Some(node) {
            line = line.toned(Tone::Strong);
        }
        if !shells.is_empty() {
            line = line.then(format!("{SHELL}{}", shells.len()));
        }
        vec![line]
    }

    fn terminal_line(&self, view: &View<'_>, pane: &PaneSummary, indent: &str) -> Line {
        let node = Node::Terminal(pane.id);
        // Two columns, as an agent's mark is: the glyph, and a blank where an
        // agent's confidence qualifier would go. So a shell's `▫` lands in the
        // same column as an agent's dot, and its title where a name starts.
        let line = Line::new(
            format!("{}{indent}", self.edge(view, node)),
            format!("{SHELL} "),
            pane.title.clone(),
        );
        if self.cursor == Some(node) { line.toned(Tone::Strong) } else { line }
    }

    /// Column zero of a row: the selection's edge, or a blank.
    fn edge(&self, view: &View<'_>, node: Node) -> String {
        if self.cursor != Some(node) {
            ' '
        } else if view.unicode {
            EDGE
        } else {
            EDGE_ASCII
        }
        .to_string()
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::status::RowStatus;
    use artm_core::{Confidence, Key as _, TaskState, Urgency};
    use artm_proto::{AgentSummary, Event, Payload, RunEvent, SessionSummary};

    fn session(n: u32) -> SessionId {
        SessionId::from_parts(n, 1)
    }

    /// The name is padded to its field in **columns**: a CJK name counted by
    /// characters came up short of the field and the right-aligned tail was
    /// pushed off the end of the row.
    #[test]
    fn a_wide_name_is_padded_by_columns_and_the_tail_stays_on_the_row() {
        let line = Line::new("", "* ", "日本語").then("▫2");
        for width in [12u16, 16, 24] {
            let text: String = line.spans(width).iter().map(|s| s.text.as_str()).collect();
            assert_eq!(crate::paint::width_of(&text), usize::from(width), "{text:?}");
            assert!(text.ends_with("▫2"), "the tail is right-aligned: {text:?}");
        }
    }

    fn pane(n: u32) -> PaneId {
        PaneId::from_parts(n, 1)
    }

    fn run(n: u32) -> RunId {
        RunId::from_parts(n, 1)
    }

    fn summary(n: u32, name: &str) -> SessionSummary {
        SessionSummary {
            id: session(n),
            name: name.to_owned(),
            workspace: artm_core::WorkspaceId::from_parts(1, 1),
            worktree: None,
            panes: 1,
            windows: 1,
            attached: 0,
            run_states: Vec::new(),
            created_ms: 0,
            last_activity_ms: 0,
            memory_bytes: 0,
        }
    }

    fn started(seq: u64, n: u32, pane_n: u32, label: &str) -> Event {
        Event {
            seq,
            ts_ms: 0,
            payload: Payload::Run(RunEvent::Started {
                run: run(n),
                pane: pane(pane_n),
                label: Some(label.to_owned()),
                worktree: None,
            }),
        }
    }

    fn changed(seq: u64, n: u32, to: TaskState, confidence: Confidence) -> Event {
        Event {
            seq,
            ts_ms: 0,
            payload: Payload::Run(RunEvent::StateChanged {
                run: run(n),
                from: TaskState::Working,
                to,
                confidence,
                reason: artm_proto::Reason::HarnessReported { detail: None },
                duration_in_prev_ms: 0,
                urgency: if to == TaskState::AwaitingInput { Urgency::High } else { Urgency::Low },
            }),
        }
    }

    fn agent(n: u32, in_session: u32, harness: Option<&str>) -> AgentSummary {
        AgentSummary {
            session: session(in_session),
            pane: pane(n),
            run: run(n),
            label: None,
            harness: harness.map(ToOwned::to_owned),
            state: TaskState::Working,
            confidence: Confidence::Certain,
            exit_code: None,
            worktree: None,
        }
    }

    /// Two sessions, two agents, one of them waiting.
    fn populated() -> (Spaces, Roster) {
        let mut spaces = Spaces::new();
        spaces.adopt(&[summary(1, "artm"), summary(2, "koki")]);
        spaces.set_current(session(1));

        let mut roster = Roster::new();
        roster.apply_all(&[
            started(1, 10, 10, "build"),
            started(2, 20, 20, "review"),
            changed(3, 20, TaskState::AwaitingInput, Confidence::Certain),
        ]);
        roster.adopt_agents(&[agent(10, 1, Some("claude")), agent(20, 2, Some("artm-agent"))]);
        (spaces, roster)
    }

    /// The default keymap, for a `View` that has to borrow one.
    ///
    /// A `OnceLock` rather than a field on every fixture: the tree reads the
    /// keymap only to name a key in prose, so every one of these tests wants
    /// the same one and none of them wants to own it.
    pub(crate) fn default_keys() -> &'static artm_config::Keymap {
        static KEYS: std::sync::OnceLock<artm_config::Keymap> = std::sync::OnceLock::new();
        // `resolve`, not `Keymap::default()`: the derived default is an *empty*
        // map with a leader, so a view holding one reports every action as
        // unbound and any prose naming a key says nothing instead.
        KEYS.get_or_init(|| {
            artm_config::Keymap::resolve(&artm_config::KeymapConfig::default())
                .expect("the defaults must resolve")
        })
    }

    fn view<'a>(spaces: &'a Spaces, roster: &'a Roster, panes: &'a [PaneSummary]) -> View<'a> {
        // Dark, so the colours in the table are the ones these tests see; the
        // appearance-specific assertions pick their own.
        View {
            spaces,
            roster,
            panes,
            attached: Some(session(1)),
            active_window: None,
            appearance: Appearance::Dark,
            keys: default_keys(),
            unicode: true,
            now_ms: None,
        }
    }

    /// The shape the sidebar exists to draw.
    #[test]
    fn agents_are_drawn_under_their_own_project() {
        let (spaces, roster) = populated();
        let tree = AgentTree::new();
        let v = view(&spaces, &roster, &[]);
        let all = tree.rows(&v, 40, 20);
        let gap = all.iter().position(|r| r.text.is_empty()).expect("a gap between projects");
        assert!(all[gap].continuation && all[gap].node == Node::Elsewhere, "{:?}", all[gap]);
        assert!(all[gap - 1].node == Node::Agent(run(20)), "after the first project's rows");
        let rows: Vec<Row> = all.into_iter().filter(|r| !r.text.is_empty()).collect();

        let shape: Vec<(u8, &str)> = rows.iter().map(|r| (r.depth, r.text.trim())).collect();
        // koki first: it holds the agent that is certainly waiting.
        assert_eq!(shape[0].0, 0, "a project is at depth 0: {shape:?}");
        assert!(shape[0].1.contains("koki"), "the waiting agent's project leads: {shape:?}");
        assert_eq!(rows[1].node, Node::Agent(run(20)));
        assert_eq!(rows[1].depth, 1, "its agent is under it");
        assert!(shape[2].1.contains("artm"), "{shape:?}");
        assert_eq!(rows[3].node, Node::Agent(run(10)));
    }

    /// A `RunEvent` carries no session, so an agent heard of before the
    /// inventory has to go somewhere honest.
    #[test]
    fn an_agent_whose_project_is_unknown_is_drawn_elsewhere_and_not_under_a_guess() {
        let mut spaces = Spaces::new();
        spaces.adopt(&[summary(1, "artm")]);
        spaces.set_current(session(1));
        let mut roster = Roster::new();
        roster.apply_all(&[started(1, 7, 7, "fix")]);
        assert!(roster.wants_inventory(), "an agent with no session wants the listing");

        let tree = AgentTree::new();
        let v = view(&spaces, &roster, &[]);
        let rows = tree.rows(&v, 40, 20);
        let elsewhere = rows
            .iter()
            .position(|r| r.node == Node::Elsewhere && !r.continuation)
            .expect("the group");
        assert!(
            rows[..elsewhere].iter().all(|r| r.node != Node::Agent(run(7))),
            "the agent must not be drawn under the attached project: {rows:?}"
        );
        assert_eq!(rows[elsewhere + 1].node, Node::Agent(run(7)));
        assert!(rows[elsewhere].text.contains(ELSEWHERE));
    }

    /// The rule carried verbatim from `status`: a maybe must never render like
    /// a certainty, at any width.
    #[test]
    fn a_low_confidence_state_never_renders_like_a_certain_one_in_a_row() {
        let mut spaces = Spaces::new();
        spaces.adopt(&[summary(1, "artm")]);
        let mut roster = Roster::new();
        roster.apply_all(&[
            started(1, 1, 1, "sure"),
            changed(2, 1, TaskState::AwaitingInput, Confidence::Certain),
            started(3, 2, 2, "maybe"),
            changed(4, 2, TaskState::AwaitingInput, Confidence::Low),
        ]);
        roster.adopt_agents(&[agent(1, 1, None), agent(2, 1, None)]);
        let tree = AgentTree::new();
        let v = view(&spaces, &roster, &[]);

        for width in 8..40u16 {
            let rows = tree.rows(&v, width, 20);
            let sure = rows.iter().find(|r| r.node == Node::Agent(run(1))).expect("sure");
            let maybe = rows.iter().find(|r| r.node == Node::Agent(run(2))).expect("maybe");
            assert_ne!(
                sure.text.trim(),
                maybe.text.trim(),
                "at {width} columns a maybe reads as a certainty"
            );
            assert!(maybe.text.contains('?'), "the qualifier survives {width} columns");
        }
    }

    #[test]
    fn the_attached_project_is_marked_and_shows_its_terminals() {
        let (spaces, roster) = populated();
        let panes = vec![
            PaneSummary {
                id: pane(1),
                window: artm_core::WindowId::from_parts(0, 1),
                title: "zsh".to_owned(),
                size: artm_core::Size::new(80, 24),
                rect: artm_core::Rect::new(0, 0, 80, 24),
                run: None,
                state: None,
                exited: None,
            },
            PaneSummary {
                id: pane(10),
                window: artm_core::WindowId::from_parts(0, 1),
                title: "claude".to_owned(),
                size: artm_core::Size::new(80, 24),
                rect: artm_core::Rect::new(0, 0, 80, 24),
                run: Some(run(10)),
                state: None,
                exited: None,
            },
        ];
        let tree = AgentTree::new();
        let v = view(&spaces, &roster, &panes);
        let rows = tree.rows(&v, 40, 20);

        let here = rows
            .iter()
            .find(|r| r.node == Node::Project(session(1)))
            .expect("the attached project");
        assert!(here.text.contains(HERE), "the attached project is marked: {:?}", here.text);
        assert!(
            rows.iter().any(|r| r.node == Node::Terminal(pane(1))),
            "a pane with no agent is a terminal in the tree: {rows:?}"
        );
        assert!(
            !rows.iter().any(|r| r.node == Node::Terminal(pane(10))),
            "and a pane with an agent is drawn as the agent, once: {rows:?}"
        );
    }

    // ----------------------------------------------------------- the tabs

    fn pane_in(n: u32, window: u32, run_of: Option<RunId>) -> PaneSummary {
        PaneSummary {
            id: pane(n),
            window: WindowId::from_parts(window, 1),
            title: format!("pane {n}"),
            size: artm_core::Size::new(80, 24),
            rect: artm_core::Rect::new(0, 0, 80, 24),
            run: run_of,
            state: None,
            exited: None,
        }
    }

    fn with_active(v: View<'_>, window: u32) -> View<'_> {
        View { active_window: Some(WindowId::from_parts(window, 1)), ..v }
    }

    /// **The common case must look exactly as it did.** One window is one tab,
    /// and a lone tab row is a row of pane spent saying nothing — the same
    /// argument `Spaces::spans_workspaces` already made about a workspace
    /// header. If this regresses, every single-tab user has to re-learn the
    /// sidebar for no information at all.
    #[test]
    fn a_project_with_one_window_draws_no_tab_row_and_keeps_the_flat_shape() {
        let (spaces, roster) = populated();
        let panes = vec![pane_in(1, 0, None), pane_in(10, 0, Some(run(10)))];
        let tree = AgentTree::new();
        let rows = tree.rows(&with_active(view(&spaces, &roster, &panes), 0), 40, 20);
        assert!(!rows.iter().any(|r| matches!(r.node, Node::Tab(_))), "{rows:?}");
        let shell = rows.iter().find(|r| r.node == Node::Terminal(pane(1))).expect("the shell");
        assert_eq!(shell.depth, 1, "and it still hangs straight off its project");
    }

    /// With two tabs the hierarchy is project → tab → {agents, shells}, and
    /// each child is under the tab its *pane* is in. A child under the wrong
    /// tab would be a sidebar that disagrees with `<Tab>`.
    #[test]
    fn a_project_with_two_windows_nests_its_agents_and_shells_under_the_right_tabs() {
        let (spaces, roster) = populated();
        // run(10) is in session 1, the attached one; its pane is pane(10).
        let panes = vec![pane_in(1, 0, None), pane_in(10, 1, Some(run(10))), pane_in(2, 1, None)];
        let tree = AgentTree::new();
        let rows = tree.rows(&with_active(view(&spaces, &roster, &panes), 1), 40, 30);

        let at = |node: Node| rows.iter().position(|r| r.node == node).expect("the row");
        let project = at(Node::Project(session(1)));
        let tab1 = at(Node::Tab(WindowId::from_parts(0, 1)));
        let tab2 = at(Node::Tab(WindowId::from_parts(1, 1)));
        assert!(project < tab1 && tab1 < tab2, "tabs in id order, under the project: {rows:?}");
        assert_eq!(rows[tab1].depth, 1, "a tab is under its project");
        assert_eq!(rows[tab2].depth, 1);

        // Tab 1 holds only the plain shell; tab 2 holds the agent and a shell.
        assert_eq!(rows[tab1 + 1].node, Node::Terminal(pane(1)));
        assert_eq!(rows[tab1 + 1].depth, 2, "and a child of a tab is under the tab");
        assert!(at(Node::Agent(run(10))) > tab2, "the agent is in tab 2: {rows:?}");
        assert!(at(Node::Terminal(pane(2))) > tab2);
        assert_eq!(rows[at(Node::Agent(run(10)))].depth, 2);

        // The active tab is marked the way the status row marks it, because a
        // sidebar drawn in one style cannot mark it with a colour.
        assert!(rows[tab2].text.contains("[tab 2]"), "{:?}", rows[tab2].text);
        assert!(rows[tab1].text.contains("tab 1"), "{:?}", rows[tab1].text);
        assert!(!rows[tab1].text.contains("[tab 1]"), "only one tab is active");
    }

    /// The cursor walks tab rows like any other row, because `d` and `<CR>` on
    /// a tab are keys a user has to be able to reach.
    #[test]
    fn the_cursor_reaches_a_tab_row() {
        let (spaces, roster) = populated();
        let panes = vec![pane_in(1, 0, None), pane_in(2, 1, None)];
        let v = with_active(view(&spaces, &roster, &panes), 0);
        let mut tree = AgentTree::new();
        let mut seen = Vec::new();
        for _ in 0..12 {
            tree.move_by(&v, 1);
            if let Some(node) = tree.cursor() {
                seen.push(node);
            }
        }
        assert!(
            seen.contains(&Node::Tab(WindowId::from_parts(0, 1)))
                && seen.contains(&Node::Tab(WindowId::from_parts(1, 1))),
            "both tabs must be reachable with `j`: {seen:?}"
        );
        tree.select(Node::Tab(WindowId::from_parts(1, 1)));
        assert_eq!(tree.selected_tab(), Some(WindowId::from_parts(1, 1)));
        assert_eq!(tree.selected_pane(&v), None, "a tab has no pane of its own");
        assert_eq!(
            tree.selected_project(&v),
            Some(session(1)),
            "but it is in the attached project, which is the only one with tabs"
        );
    }

    #[test]
    fn the_cursor_moves_through_every_selectable_row_and_stops_at_the_ends() {
        let (spaces, roster) = populated();
        let mut tree = AgentTree::new();
        let v = view(&spaces, &roster, &[]);

        tree.move_by(&v, 1);
        assert_eq!(tree.cursor(), Some(Node::Project(session(2))), "it starts at the top");
        let mut from_nowhere = AgentTree::new();
        from_nowhere.move_by(&v, -1);
        assert_eq!(
            from_nowhere.cursor(),
            Some(Node::Agent(run(10))),
            "and upwards from nowhere starts at the bottom"
        );
        tree.move_by(&v, 1);
        assert_eq!(tree.cursor(), Some(Node::Agent(run(20))));
        tree.move_by(&v, -5);
        assert_eq!(tree.cursor(), Some(Node::Project(session(2))), "clamped, not wrapped");
        tree.move_by(&v, 99);
        assert_eq!(tree.cursor(), Some(Node::Agent(run(10))), "and clamped at the bottom");

        let row = tree
            .rows(&v, 40, 20)
            .into_iter()
            .find(|r| r.node == Node::Agent(run(10)))
            .expect("the row");
        assert!(row.selected, "the cursor is on the row it says it is");
        assert!(row.text.starts_with(EDGE), "and its edge is drawn there: {:?}", row.text);
    }

    /// The view pane follows the cursor, and a row with no pane says so rather
    /// than leaving the last one up.
    #[test]
    fn only_a_row_with_a_pane_behind_it_has_one() {
        let (spaces, roster) = populated();
        let mut tree = AgentTree::new();
        let v = view(&spaces, &roster, &[]);

        tree.select(Node::Agent(run(20)));
        assert_eq!(tree.selected_pane(&v), Some((session(2), pane(20))));
        assert_eq!(tree.selected_project(&v), Some(session(2)));
        assert_eq!(tree.selected_agent(), Some(run(20)));

        tree.select(Node::Project(session(1)));
        assert_eq!(tree.selected_pane(&v), None, "a project is not a pane");
        assert_eq!(tree.selected_agent(), None);

        tree.select(Node::Terminal(pane(3)));
        assert_eq!(
            tree.selected_pane(&v),
            Some((session(1), pane(3))),
            "a terminal is a pane of the attached project"
        );
    }

    /// An agent that has gone must not leave the view pointed at its pane: the
    /// slot may have been handed to something else by now.
    #[test]
    fn a_cursor_on_an_agent_that_has_gone_is_dropped() {
        let (spaces, roster) = populated();
        let mut tree = AgentTree::new();
        tree.select(Node::Agent(run(99)));
        tree.reconcile(&view(&spaces, &roster, &[]));
        assert_eq!(tree.cursor(), None);

        tree.select(Node::Agent(run(10)));
        tree.reconcile(&view(&spaces, &roster, &[]));
        assert_eq!(tree.cursor(), Some(Node::Agent(run(10))), "and one that is still there stays");
    }

    #[test]
    fn the_tree_never_draws_more_rows_than_the_pane_has() {
        let (spaces, roster) = populated();
        let tree = AgentTree::new();
        let v = view(&spaces, &roster, &[]);
        for rows in 0..6u16 {
            assert!(tree.rows(&v, 40, rows).len() <= usize::from(rows), "{rows} rows");
        }
    }

    #[test]
    fn an_empty_daemon_says_so_rather_than_drawing_nothing() {
        let spaces = Spaces::new();
        let roster = Roster::new();
        let v = View {
            spaces: &spaces,
            roster: &roster,
            panes: &[],
            attached: None,
            active_window: None,
            appearance: Appearance::Dark,
            keys: default_keys(),
            unicode: true,
            now_ms: None,
        };
        let rows = AgentTree::new().rows(&v, 20, 10);
        assert_eq!(rows.len(), 1);
        assert!(rows[0].text.contains("no projects"), "{rows:?}");
    }

    /// The inventory carries two facts a `RunEvent` cannot, and must not
    /// overwrite the one the event stream owns.
    #[test]
    fn an_inventory_fills_in_the_project_without_rewinding_the_state() {
        let mut roster = Roster::new();
        roster.apply_all(&[
            started(1, 5, 5, "fix"),
            changed(2, 5, TaskState::AwaitingInput, Confidence::Certain),
        ]);
        // The listing is older: it still thinks the agent is working.
        roster.adopt_agents(&[agent(5, 1, Some("claude"))]);
        let e = roster.get(run(5)).expect("the agent");
        assert_eq!(e.session, Some(session(1)), "the session is adopted");
        assert_eq!(e.harness(), Some("claude"));
        assert_eq!(
            e.state,
            TaskState::AwaitingInput,
            "but a listing must not walk the state backwards"
        );
        assert!(!roster.wants_inventory(), "and the agent is no longer missing anything");
    }

    /// An agent the client has never heard an event for still belongs in the
    /// tree: it was started before this client attached.
    #[test]
    fn an_inventory_introduces_agents_this_client_never_saw_start() {
        let mut roster = Roster::new();
        roster.adopt_agents(&[AgentSummary {
            state: TaskState::AwaitingInput,
            label: Some("older".to_owned()),
            ..agent(9, 1, Some("claude"))
        }]);
        let e = roster.get(run(9)).expect("introduced by the listing");
        assert_eq!(e.name(), "older");
        assert_eq!(e.state, TaskState::AwaitingInput);
        assert_eq!(e.urgency, Urgency::High, "urgency comes from the state, not from the wire");
        assert!(e.is_certainly_waiting());
    }

    /// What the harness name is, and what it is not.
    #[test]
    fn a_harness_name_is_a_label_and_an_unlisted_agent_is_still_owed_an_answer() {
        let mut roster = Roster::new();
        roster.apply_all(&[started(1, 1, 1, "named"), started(2, 2, 2, "anonymous")]);
        roster.adopt_agents(&[agent(1, 1, Some("claude")), agent(2, 1, None)]);
        assert_eq!(roster.get(run(1)).expect("named").harness(), Some("claude"));
        assert_eq!(
            roster.get(run(2)).expect("anonymous").harness(),
            None,
            "an agent artm did not start has no name artm could print"
        );
        assert!(
            !roster.wants_inventory(),
            "both were listed, so there is nothing left to ask for: a nameless agent is an \
             answer, not a missing one"
        );

        let mut bare = Roster::new();
        bare.apply_all(&[started(1, 3, 3, "fresh")]);
        assert!(
            bare.wants_inventory(),
            "an agent heard of through an event alone has not been described yet"
        );
    }

    /// What a project you are not in now says about itself.
    ///
    /// The sidebar can only list shells for the project this client is
    /// attached to — the daemon sends pane summaries for that one and no other
    /// — so every other project was a bare folder name whatever was inside it,
    /// and the count the listing carries was being dropped on the floor.
    #[test]
    fn a_project_you_are_not_in_shows_how_many_shells_it_has() {
        let mut spaces = Spaces::new();
        let mut here = summary(1, "artm");
        here.panes = 4;
        let mut there = summary(2, "koki");
        there.panes = 2;
        spaces.adopt(&[here, there]);
        spaces.set_current(session(1));
        let roster = Roster::new();
        let tree = AgentTree::new();
        let lines = tree.render(&view(&spaces, &roster, &[]), 40, 10);

        let theirs = lines.iter().find(|l| l.contains("koki")).expect("the other project");
        assert!(theirs.contains("▫2"), "a project you are not in says what is in it: {theirs:?}");
        let mine = lines.iter().find(|l| l.contains("artm")).expect("the attached project");
        assert!(
            !mine.contains("▫4"),
            "the project you are in lists its shells as rows instead: {mine:?}"
        );
    }

    /// An empty project and one whose count has not arrived both stay quiet,
    /// for the reason the state counts already leave their zeros out.
    #[test]
    fn a_project_with_no_shells_or_no_count_yet_says_nothing() {
        let mut spaces = Spaces::new();
        let mut empty = summary(2, "empty");
        empty.panes = 0;
        spaces.adopt(&[summary(1, "artm"), empty]);
        spaces.set_current(session(1));
        // A session learned about from an event, which carries no count.
        spaces.apply(&Event {
            seq: 9,
            ts_ms: 0,
            payload: Payload::SessionCreated {
                session: session(3),
                name: "fresh".to_owned(),
                workspace: artm_core::WorkspaceId::from_parts(1, 1),
            },
        });
        let roster = Roster::new();
        let lines = AgentTree::new().render(&view(&spaces, &roster, &[]), 40, 10);
        for name in ["empty", "fresh"] {
            let line = lines.iter().find(|l| l.contains(name)).expect(name);
            assert!(!line.contains('▫'), "{name} has nothing to count: {line:?}");
        }
    }

    /// Both facts fit on one row, and the agents come first: a project with an
    /// agent waiting is the thing the sidebar exists to surface, and the shell
    /// count is orientation behind it.
    #[test]
    fn agents_and_shells_sit_on_the_same_row_in_that_order() {
        let (mut spaces, roster) = populated();
        spaces.set_states(session(2), roster.state_counts());
        let mut there = summary(2, "koki");
        there.panes = 3;
        spaces.merge(&[summary(1, "artm"), there]);
        let line = AgentTree::new()
            .render(&view(&spaces, &roster, &[]), 60, 10)
            .into_iter()
            .find(|l| l.contains("koki"))
            .expect("the other project");
        let glyph = line.find('◐').or_else(|| line.find('●')).expect("a state glyph: {line:?}");
        let shells = line.find('▫').expect("the shell count");
        assert!(glyph < shells, "states lead, shells follow: {line:?}");
    }

    // ---- the change marker ----

    fn worktree(n: u32) -> artm_core::WorktreeId {
        <artm_core::WorktreeId as artm_core::Key>::from_parts(n, 1)
    }

    fn seen(n: u32, uncommitted: u32, commits: u32) -> artm_proto::WorktreeChanged {
        artm_proto::WorktreeChanged { worktree: worktree(n), uncommitted, commits }
    }

    /// Unknown draws nothing. If this regresses, every freshly attached client
    /// shows a sidebar asserting that every repository in it is clean.
    #[test]
    fn an_unsampled_worktree_puts_no_marker_on_any_row() {
        let mut spaces = Spaces::new();
        spaces.adopt(&[summary(1, "artm")]);
        let mut roster = Roster::new();
        roster.apply_all(&[started(1, 10, 10, "build")]);
        roster.adopt_agents(&[AgentSummary { worktree: Some(worktree(1)), ..agent(10, 1, None) }]);

        let tree = AgentTree::new();
        let lines = tree.render(&view(&spaces, &roster, &[]), 60, 10);
        assert!(
            lines.iter().all(|l| !l.contains('\u{b1}')),
            "nothing has been sampled, so nothing may be claimed: {lines:?}"
        );
    }

    /// And a sampled, clean one draws nothing either — the same as unknown, on
    /// purpose. A marker meaning "clean" would be a column of them.
    #[test]
    fn a_clean_worktree_puts_no_marker_on_any_row() {
        let mut spaces = Spaces::new();
        spaces.adopt(&[summary(1, "artm")]);
        let mut roster = Roster::new();
        roster.apply_all(&[started(1, 10, 10, "build")]);
        roster.adopt_agents(&[AgentSummary { worktree: Some(worktree(1)), ..agent(10, 1, None) }]);
        roster.adopt_changes(&[seen(1, 0, 0)]);

        let tree = AgentTree::new();
        let lines = tree.render(&view(&spaces, &roster, &[]), 60, 10);
        assert!(lines.iter().all(|l| !l.contains('\u{b1}')), "{lines:?}");
    }

    /// The row and its project both say it, and both say the same number: one
    /// meaning for the marker at every depth.
    #[test]
    fn a_changed_worktree_marks_the_agent_and_sums_onto_its_project() {
        let mut spaces = Spaces::new();
        spaces.adopt(&[summary(1, "artm")]);
        let mut roster = Roster::new();
        roster.apply_all(&[started(1, 10, 10, "build"), started(2, 11, 11, "review")]);
        roster.adopt_agents(&[
            AgentSummary { worktree: Some(worktree(1)), ..agent(10, 1, None) },
            AgentSummary { worktree: Some(worktree(2)), ..agent(11, 1, None) },
        ]);
        roster.adopt_changes(&[seen(1, 3, 1), seen(2, 0, 2)]);

        let tree = AgentTree::new();
        let lines = tree.render(&view(&spaces, &roster, &[]), 60, 10);
        let project = &lines[0];
        assert!(project.contains("\u{b1}6"), "the project sums its worktrees: {project:?}");
        assert!(lines.iter().any(|l| l.contains("\u{b1}4")), "the first agent: {lines:?}");
        assert!(lines.iter().any(|l| l.contains("\u{b1}2")), "the second agent: {lines:?}");
    }

    // ---- the row, as ADR-0043 specifies it ----

    /// A worktree inventory, because a row that says where the work is cannot
    /// be drawn without one.
    fn inventory(n: u32, path: &str, branch: Option<&str>) -> artm_proto::WorktreeSummary {
        artm_proto::WorktreeSummary {
            id: worktree(n),
            path: path.to_owned(),
            repo: "/src/artm".to_owned(),
            branch: branch.map(ToOwned::to_owned),
            created_by_artm: true,
            in_use_by: 1,
        }
    }

    /// The row's shape: two lines when there is work to name, one when there
    /// is not. A blank second line is a row of pane spent saying nothing, and
    /// in a sidebar every row costs a row somebody else wanted.
    #[test]
    fn an_agent_in_a_worktree_draws_two_lines_and_one_in_the_session_folder_draws_one() {
        let mut spaces = Spaces::new();
        spaces.adopt(&[summary(1, "artm")]);
        let mut roster = Roster::new();
        roster.apply_all(&[started(1, 10, 10, "fix-tests"), started(2, 11, 11, "plain")]);
        roster.adopt_agents(&[
            AgentSummary { worktree: Some(worktree(1)), ..agent(10, 1, Some("claude")) },
            agent(11, 1, Some("claude")),
        ]);
        roster.adopt_worktrees(&[inventory(1, "/src/wt/fix", Some("artm/fix-1"))]);

        let tree = AgentTree::new();
        let v = view(&spaces, &roster, &[]);
        let rows = tree.rows(&v, 44, 20);

        let branched: Vec<&Row> = rows.iter().filter(|r| r.node == Node::Agent(run(10))).collect();
        assert_eq!(branched.len(), 2, "a worktree is worth a second line: {rows:?}");
        assert!(!branched[0].continuation);
        assert!(branched[0].text.contains("fix-tests"), "{:?}", branched[0].text);
        assert!(
            !branched[0].text.contains("claude"),
            "the harness is configuration, not something a row says: {:?}",
            branched[0].text
        );
        assert!(branched[1].continuation, "the second line is not a row of its own");
        assert!(branched[1].text.contains("artm/fix-1"), "{:?}", branched[1].text);
        assert!(
            !branched[1].text.contains("fix-tests"),
            "the name is on the first line only: {:?}",
            branched[1].text
        );

        let plain: Vec<&Row> = rows.iter().filter(|r| r.node == Node::Agent(run(11))).collect();
        assert_eq!(plain.len(), 1, "no worktree, no second line: {rows:?}");

        // And the cursor sees one row per agent however many lines it took.
        let mut walking = AgentTree::new();
        walking.move_by(&v, 1);
        walking.move_by(&v, 1);
        assert_eq!(walking.cursor(), Some(Node::Agent(run(10))));
        walking.move_by(&v, 1);
        assert_eq!(
            walking.cursor(),
            Some(Node::Agent(run(11))),
            "one `j` past a two-line row lands on the next row, not on its own second line"
        );
    }

    /// A daemon that withholds `WORKTREE_ADMIN` never sends an inventory, and
    /// the row must then draw nothing rather than a placeholder: a `-` where a
    /// branch goes is a claim that there is no branch.
    #[test]
    fn a_row_with_no_inventory_to_read_draws_no_second_line_at_all() {
        let mut spaces = Spaces::new();
        spaces.adopt(&[summary(1, "artm")]);
        let mut roster = Roster::new();
        roster.apply_all(&[started(1, 10, 10, "fix-tests")]);
        roster.adopt_agents(&[AgentSummary { worktree: Some(worktree(1)), ..agent(10, 1, None) }]);

        let tree = AgentTree::new();
        let rows = tree.rows(&view(&spaces, &roster, &[]), 44, 20);
        assert_eq!(
            rows.iter().filter(|r| r.node == Node::Agent(run(10))).count(),
            1,
            "an id with nothing behind it is not a branch: {rows:?}"
        );
    }

    /// **The rightmost token yields first and the name never vanishes.** A row
    /// that cannot be identified cannot be acted on, and the dot is the signal
    /// the whole product exists for, so those two are the last pair standing.
    #[test]
    fn a_row_yields_from_the_right_and_keeps_its_glyph_and_its_name() {
        let mut spaces = Spaces::new();
        spaces.adopt(&[summary(1, "artm")]);
        let mut roster = Roster::new();
        roster.apply_all(&[
            started(1, 10, 10, "fix-tests"),
            changed(2, 10, TaskState::Working, Confidence::Certain),
        ]);
        roster.adopt_agents(&[AgentSummary {
            worktree: Some(worktree(1)),
            ..agent(10, 1, Some("claude"))
        }]);
        roster.adopt_worktrees(&[inventory(1, "/src/wt/fix", Some("artm/fix-1"))]);
        roster.adopt_changes(&[seen(1, 4, 0)]);

        let tree = AgentTree::new();
        // Every event in these tests is stamped at the epoch, so this is an
        // agent that has been working for 42 seconds.
        let v = View { now_ms: Some(42_000), ..view(&spaces, &roster, &[]) };
        let first = |w: u16| {
            tree.rows(&v, w, 20)
                .into_iter()
                .find(|r| r.node == Node::Agent(run(10)) && !r.continuation)
                .expect("the row")
                .text
        };
        let second = |w: u16| {
            tree.rows(&v, w, 20)
                .into_iter()
                .find(|r| r.node == Node::Agent(run(10)) && r.continuation)
                .map(|r| r.text)
        };

        // Wide: everything is there.
        let wide = first(44);
        assert!(wide.contains("fix-tests") && wide.contains("42s"), "{wide:?}");
        let under = second(44).expect("a second line");
        assert!(under.contains("artm/fix-1") && under.contains("\u{b1}4"), "{under:?}");

        // Narrower: the change count goes before the branch it qualifies.
        let under = second(16).expect("a second line");
        assert!(under.contains("artm/fix-1"), "{under:?}");
        assert!(!under.contains("\u{b1}4"), "the count yields first: {under:?}");

        // Narrower still: the time in state goes, and the name does not.
        let narrow = first(11);
        assert!(!narrow.contains("42s"), "the age yields: {narrow:?}");
        assert!(narrow.contains("fix-"), "and the name stays: {narrow:?}");

        // At every width from a single column up, the glyph survives and the
        // name is never reduced to nothing.
        for w in 1..44u16 {
            let line = first(w);
            assert!(
                line.chars().count() <= usize::from(w),
                "a row must fit the pane it was composed for: {w} -> {line:?}"
            );
            assert!(
                line.contains(RowStatus::Working.glyph()),
                "the state is the last thing standing, at {w} columns: {line:?}"
            );
            if w >= 7 {
                assert!(
                    line.trim_end().chars().last().is_some_and(|c| c != ' '),
                    "no row ends in padding: {w} -> {line:?}"
                );
                assert!(line.contains('f'), "a column of the name survives {w}: {line:?}");
            }
        }
    }

    /// A project row shows the state of what is under it, by the **claim
    /// order** — the same order that decides which pane claims the view,
    /// because it is the same question asked of a row. A collapsed project
    /// hiding a waiting agent is the failure mode.
    #[test]
    fn a_project_row_takes_the_claim_order_state_of_its_children() {
        let mut spaces = Spaces::new();
        spaces.adopt(&[summary(1, "artm")]);
        let mut roster = Roster::new();
        roster.apply_all(&[
            started(1, 10, 10, "busy"),
            changed(2, 10, TaskState::Working, Confidence::Certain),
            started(3, 11, 11, "asking"),
        ]);
        roster.adopt_agents(&[agent(10, 1, None), agent(11, 1, None)]);
        let tree = AgentTree::new();

        let line = |roster: &Roster| {
            tree.rows(&view(&spaces, roster, &[]), 40, 20)
                .into_iter()
                .find(|r| r.node == Node::Project(session(1)) && !r.continuation)
                .expect("the project row")
                .text
        };

        // Both working: the project is working.
        roster.apply(&changed(4, 11, TaskState::Working, Confidence::Certain));
        assert!(line(&roster).contains(RowStatus::Working.glyph()), "{:?}", line(&roster));

        // One of them asks. The project says so, however quiet the other is.
        roster.apply(&changed(5, 11, TaskState::AwaitingInput, Confidence::Certain));
        let asking = line(&roster);
        assert!(asking.contains(RowStatus::Awaiting.glyph()), "{asking:?}");
        assert!(!asking.contains(RowStatus::Working.glyph()), "one dot, not two: {asking:?}");

        // A project with nothing under it has no state, and draws none: `○`
        // would be a claim nobody made.
        let empty = Roster::new();
        let bare = line(&empty);
        assert!(
            RowStatus::ALL.iter().all(|s| !bare.contains(s.glyph())),
            "a project with no agents draws no dot: {bare:?}"
        );
        assert!(bare.contains("artm"), "but it is still a row with a name: {bare:?}");
    }

    /// Nesting is indentation, and nothing is drawn for it: a child starts one
    /// [`INDENT`] in from its project, and its second line starts under its
    /// name. No box-drawing character sits between the pane's edge and the
    /// state, which is the column the eye goes to first.
    #[test]
    fn nesting_is_indentation_and_a_second_line_starts_under_the_name() {
        let mut spaces = Spaces::new();
        spaces.adopt(&[summary(1, "artm")]);
        let mut roster = Roster::new();
        roster.apply_all(&[started(1, 10, 10, "first"), started(2, 11, 11, "second")]);
        roster.adopt_agents(&[
            AgentSummary { worktree: Some(worktree(1)), ..agent(10, 1, None) },
            AgentSummary { worktree: Some(worktree(2)), ..agent(11, 1, None) },
        ]);
        roster.adopt_worktrees(&[
            inventory(1, "/src/wt/a", Some("artm/a")),
            inventory(2, "/src/wt/b", Some("artm/b")),
        ]);

        let tree = AgentTree::new();
        let rows = tree.rows(&view(&spaces, &roster, &[]), 44, 20);
        let text: Vec<&str> = rows.iter().map(|r| r.text.as_str()).collect();

        // Row 0 is the project; 1 and 2 are the first child; 3 and 4 the last.
        for (i, line) in text.iter().enumerate().skip(1) {
            assert!(line.starts_with(&format!(" {INDENT}")), "line {i}: {line:?}");
            assert!(
                !line.chars().any(|c| ('\u{2500}'..='\u{257f}').contains(&c)),
                "no box drawing in a row: {line:?}"
            );
        }
        // The branch on a continuation line starts in the same column as the
        // name on the line above it.
        // Char positions, not byte offsets: a glyph is three bytes wide and
        // one column wide, and the two are the whole question here.
        let column = |line: &str, needle: &str| {
            let at = line.find(needle).expect("the token");
            line[..at].chars().count()
        };
        let name_at = column(text[1], "first");
        let branch_at = column(text[2], "artm/a");
        assert_eq!(name_at, branch_at, "the second line is indented under the name");
    }

    /// A shell's `▫` lands in the same column as an agent's dot. A sidebar
    /// whose first column jumped about between row kinds would undo the whole
    /// point of putting the state in it.
    #[test]
    fn every_row_kind_puts_its_glyph_in_the_same_column() {
        let mut spaces = Spaces::new();
        spaces.adopt(&[summary(1, "artm")]);
        spaces.set_current(session(1));
        let mut roster = Roster::new();
        roster.apply_all(&[started(1, 10, 10, "build")]);
        roster.adopt_agents(&[agent(10, 1, None)]);
        let panes = vec![PaneSummary {
            id: pane(1),
            window: artm_core::WindowId::from_parts(0, 1),
            title: "zsh".to_owned(),
            size: artm_core::Size::new(80, 24),
            rect: artm_core::Rect::new(0, 0, 80, 24),
            run: None,
            state: None,
            exited: None,
        }];
        let tree = AgentTree::new();
        let rows = tree.rows(&view(&spaces, &roster, &panes), 40, 20);

        let col = |node: Node, needle: char| {
            rows.iter()
                .find(|r| r.node == node && !r.continuation)
                .and_then(|r| r.text.chars().position(|c| c == needle))
                .unwrap_or_else(|| panic!("{node:?} has no {needle:?}: {rows:?}"))
        };
        assert_eq!(
            col(Node::Agent(run(10)), RowStatus::Starting.glyph()),
            col(Node::Terminal(pane(1)), SHELL),
        );
    }

    /// A project's second line is where the project *is*: the label is only
    /// the last component, and the rest of the path is the one thing on the
    /// row that cannot be guessed from anything else on the screen. A project
    /// whose path has not arrived keeps a single line.
    #[test]
    fn a_project_names_its_folder_on_a_second_line_once_the_path_has_arrived() {
        let mut spaces = Spaces::new();
        spaces.adopt(&[summary(1, "whatever")]);
        let roster = Roster::new();
        let tree = AgentTree::new();

        let rows = tree.rows(&view(&spaces, &roster, &[]), 40, 20);
        assert_eq!(rows.len(), 1, "no path, one line: {rows:?}");

        spaces.adopt_paths(&[artm_proto::SessionPath {
            session: session(1),
            cwd: "/home/fey/src/artm".to_owned(),
        }]);
        let rows = tree.rows(&view(&spaces, &roster, &[]), 40, 20);
        assert_eq!(rows.len(), 2, "{rows:?}");
        // The attached marker rides the name, because it says *this* is the
        // project you are in and a marker that drifted to the right edge would
        // be saying it about the row instead.
        assert_eq!(rows[0].text.trim(), format!("artm {HERE}"), "{:?}", rows[0].text);
        assert!(rows[1].continuation);
        assert!(rows[1].text.contains("src/artm"), "{:?}", rows[1].text);
    }

    /// `~` rather than the whole path, because every project under one
    /// checkout root shares the prefix and the prefix is never the answer.
    #[test]
    fn a_path_under_the_home_directory_is_shortened_to_a_tilde() {
        assert_eq!(tildify("/home/fey/src/artm", Some("/home/fey")), "~/src/artm");
        assert_eq!(tildify("/home/fey", Some("/home/fey")), "~");
        assert_eq!(tildify("/srv/artm", Some("/home/fey")), "/srv/artm");
        assert_eq!(tildify("/home/feynman/x", Some("/home/fey")), "/home/feynman/x");
        assert_eq!(tildify("/srv/artm", None), "/srv/artm");
        assert_eq!(tildify("/srv/artm", Some("")), "/srv/artm");
    }

    /// An agent that finished while you were looking somewhere else must not
    /// read like one you read ten minutes ago — and must stop standing out the
    /// moment the cursor rests on it.
    #[test]
    fn an_unread_finish_draws_its_own_glyph_until_the_cursor_reaches_it() {
        let mut spaces = Spaces::new();
        spaces.adopt(&[summary(1, "artm")]);
        let mut roster = Roster::new();
        roster.apply_all(&[
            started(1, 10, 10, "done"),
            changed(2, 10, TaskState::Finished, Confidence::Certain),
        ]);
        roster.adopt_agents(&[agent(10, 1, None)]);
        let tree = AgentTree::new();

        let line = |roster: &Roster| {
            tree.rows(&view(&spaces, roster, &[]), 40, 20)
                .into_iter()
                .find(|r| r.node == Node::Agent(run(10)))
                .expect("the row")
                .text
        };
        assert!(line(&roster).contains(RowStatus::Unseen.glyph()), "{:?}", line(&roster));
        roster.mark_seen(run(10));
        let read = line(&roster);
        assert!(read.contains(RowStatus::Finished.glyph()), "{read:?}");
        assert!(!read.contains(RowStatus::Unseen.glyph()), "{read:?}");
    }

    /// The whole sidebar at one width, asserted against the sketch in the
    /// SPEC. A golden row, and the thing it is really guarding is that the
    /// sketch and the code cannot drift: every other test here asserts one
    /// property, and a reader deciding whether this feature works reads the
    /// picture.
    #[test]
    fn the_sidebar_draws_what_the_spec_sketches() {
        let mut spaces = Spaces::new();
        spaces.adopt(&[summary(1, "artm"), summary(2, "koki")]);
        spaces.adopt_paths(&[
            artm_proto::SessionPath { session: session(1), cwd: "/home/u/src/artm".to_owned() },
            artm_proto::SessionPath { session: session(2), cwd: "/home/u/src/koki".to_owned() },
        ]);
        spaces.set_current(session(1));

        let mut roster = Roster::new();
        // Drawn ten minutes after the epoch, which every event here is
        // stamped against.
        let now = 600_000;
        roster.apply_all(&[
            started(1, 10, 10, "review-docs"),
            reported(2, now - 120_000, 10, TaskState::AwaitingInput, "approve: rm -rf build/?"),
            started(3, 11, 11, "fix-tests"),
            reported(4, now - 41_000, 11, TaskState::Working, ""),
            started(5, 12, 12, "write-specs"),
            reported(6, now - 540_000, 12, TaskState::Finished, ""),
        ]);
        roster.adopt_agents(&[
            AgentSummary { worktree: Some(worktree(1)), ..agent(10, 1, Some("artm-agent")) },
            AgentSummary { worktree: Some(worktree(2)), ..agent(11, 1, Some("claude")) },
            AgentSummary { worktree: Some(worktree(3)), ..agent(12, 1, Some("claude")) },
        ]);
        roster.adopt_worktrees(&[
            inventory(1, "/src/wt/docs", Some("artm/docs")),
            inventory(2, "/src/wt/fix", Some("artm/fix-1")),
            inventory(3, "/src/wt/specs", Some("artm/specs")),
        ]);
        roster.adopt_changes(&[seen(2, 4, 0), seen(3, 10, 2)]);
        let panes = vec![PaneSummary {
            id: pane(1),
            window: artm_core::WindowId::from_parts(0, 1),
            title: "shell".to_owned(),
            size: artm_core::Size::new(80, 24),
            rect: artm_core::Rect::new(0, 0, 80, 24),
            run: None,
            state: None,
            exited: None,
        }];

        let tree = AgentTree::new();
        let v = View { now_ms: Some(now), ..view(&spaces, &roster, &panes) };
        let lines = tree.render(&v, 34, 20);
        assert_eq!(lines.join("\n"), SKETCH, "\n{}", lines.join("\n"));
    }

    /// A state change that carries what the agent said about it.
    fn reported(seq: u64, ts_ms: u64, n: u32, to: TaskState, note: &str) -> Event {
        Event {
            seq,
            ts_ms,
            payload: Payload::Run(RunEvent::StateChanged {
                run: run(n),
                from: TaskState::Working,
                to,
                confidence: Confidence::Certain,
                reason: artm_proto::Reason::HarnessReported { detail: Some(note.to_owned()) },
                duration_in_prev_ms: 0,
                urgency: if to == TaskState::AwaitingInput { Urgency::High } else { Urgency::Low },
            }),
        }
    }

    /// One agent in a worktree with changes, in whatever state `events` leave
    /// it, drawn at a time `now_ms` after the epoch.
    fn worktree_agent(events: &[Event], now_ms: Option<u64>) -> (Vec<Row>, Vec<Row>) {
        let mut spaces = Spaces::new();
        spaces.adopt(&[summary(1, "artm")]);
        let mut roster = Roster::new();
        roster.apply_all(events);
        roster.adopt_agents(&[AgentSummary {
            worktree: Some(worktree(1)),
            ..agent(10, 1, Some("claude"))
        }]);
        roster.adopt_worktrees(&[inventory(1, "/src/wt/cart", Some("artm/fix-cart-0"))]);
        roster.adopt_changes(&[seen(1, 4, 0)]);
        let v = View { now_ms, ..view(&spaces, &roster, &[]) };
        let rows: Vec<Row> = AgentTree::new()
            .rows(&v, 40, 20)
            .into_iter()
            .filter(|r| r.node == Node::Agent(run(10)))
            .collect();
        let (second, first) = rows.into_iter().partition(|r| r.continuation);
        (first, second)
    }

    /// **An agent that wants you says what it wants, under its name.** The
    /// question is the whole reason to switch to it, and a sidebar that only
    /// said *waiting* made you switch to find out. It takes the place of the
    /// branch, and the change count moves up beside the name rather than
    /// being dropped: it is still a fact about the work.
    #[test]
    fn a_waiting_agent_shows_its_question_where_the_branch_was() {
        let (first, second) = worktree_agent(
            &[
                started(1, 10, 10, "fix-cart"),
                reported(2, 0, 10, TaskState::AwaitingInput, "approve: rm -rf build/?"),
            ],
            None,
        );
        assert_eq!(second.len(), 1, "{second:?}");
        assert!(second[0].text.contains("approve: rm -rf build/?"), "{:?}", second[0].text);
        assert!(!second[0].text.contains("artm/fix-cart-0"), "{:?}", second[0].text);
        assert!(first[0].text.contains("\u{b1}4"), "the count moves up: {:?}", first[0].text);
        // In the attention colour, which the glyph above already carries.
        let note = second[0].spans.last().expect("the note's span");
        let glyph = first[0]
            .spans
            .iter()
            .find(|s| s.text.starts_with(RowStatus::Awaiting.glyph()))
            .expect("the glyph's span");
        assert!(glyph.text.starts_with(RowStatus::Awaiting.glyph()), "{glyph:?}");
        assert_eq!(note.fg, glyph.fg, "{note:?}");
        assert_ne!(note.fg, artm_grid::Color::DEFAULT, "{note:?}");
    }

    /// A working agent's note is not what you need to know about it; where its
    /// work is, is. The branch keeps the second line, dimmed, with its count.
    #[test]
    fn a_working_agent_keeps_its_branch_and_dims_it() {
        let (first, second) = worktree_agent(
            &[
                started(1, 10, 10, "fix-cart"),
                reported(2, 0, 10, TaskState::Working, "reading src/cart.rs"),
            ],
            None,
        );
        assert!(!first[0].text.contains("\u{b1}4"), "{:?}", first[0].text);
        let under = &second[0];
        assert!(
            under.text.contains("artm/fix-cart-0") && under.text.contains("\u{b1}4"),
            "{under:?}"
        );
        assert!(!under.text.contains("reading"), "{under:?}");
        let span = under.spans.last().expect("a span");
        assert!(span.attrs.contains(artm_grid::Attrs::DIM), "{span:?}");
    }

    /// **The age counts from when the state began, by the daemon's clock**,
    /// not from when this client heard of it, and it is drawn only when that
    /// is known: a row from a snapshot says nothing rather than `0s`.
    #[test]
    fn a_row_says_how_long_its_agent_has_been_in_its_state() {
        let events = [
            started(1, 10, 10, "fix-cart"),
            reported(2, 1_000, 10, TaskState::AwaitingInput, "which file?"),
        ];
        let (first, _) = worktree_agent(&events, Some(1_000 + 3 * 60_000 + 5_000));
        assert!(first[0].text.contains(" 3m "), "{:?}", first[0].text);
        let (first, _) = worktree_agent(&events, None);
        assert!(!first[0].text.contains("0s"), "{:?}", first[0].text);
    }

    #[test]
    fn an_age_is_whole_units_in_a_few_columns() {
        assert_eq!(age(0), "0s");
        assert_eq!(age(59_999), "59s");
        assert_eq!(age(60_000), "1m");
        assert_eq!(age(3_599_999), "59m");
        assert_eq!(age(3_600_000), "1h");
        assert_eq!(age(86_400_000 * 3), "3d");
    }

    /// The sketch in [artm's SPEC](../SPEC.md#what-a-sidebar-row-says), to
    /// the column.
    ///
    /// The path is not shortened to a `~` here because `$HOME` is the
    /// environment's and a test may not have one; [`tildify`] has its own
    /// test for that half.
    const SKETCH: &str = concat!(
        " ◐ artm ◀                      ±16\n",
        "   /home/u/src/artm\n",
        "   ◐ review-docs                2m\n",
        "     approve: rm -rf build/?\n",
        "   ◆ write-specs                9m\n",
        "     artm/specs                ±12\n",
        "   ● fix-tests                 41s\n",
        "     artm/fix-1                 ±4\n",
        "   ▫ shell\n",
        "\n",
        "   koki                         ▫1\n",
        "   /home/u/src/koki",
    );

    /// Two agents in one worktree share its changes. Adding the same count
    /// twice would make a project look busier the more agents are pointed at
    /// one directory.
    #[test]
    fn two_agents_in_one_worktree_are_not_counted_twice_on_the_project() {
        let mut spaces = Spaces::new();
        spaces.adopt(&[summary(1, "artm")]);
        let mut roster = Roster::new();
        roster.apply_all(&[started(1, 10, 10, "a"), started(2, 11, 11, "b")]);
        roster.adopt_agents(&[
            AgentSummary { worktree: Some(worktree(1)), ..agent(10, 1, None) },
            AgentSummary { worktree: Some(worktree(1)), ..agent(11, 1, None) },
        ]);
        roster.adopt_changes(&[seen(1, 5, 0)]);

        let tree = AgentTree::new();
        let lines = tree.render(&view(&spaces, &roster, &[]), 60, 10);
        assert!(lines[0].contains("\u{b1}5"), "one worktree, one count: {:?}", lines[0]);
    }

    /// An agent with no worktree at all — the common case today — is drawn
    /// exactly as it was before any of this existed.
    #[test]
    fn an_agent_with_no_worktree_is_never_marked() {
        let mut spaces = Spaces::new();
        spaces.adopt(&[summary(1, "artm")]);
        let mut roster = Roster::new();
        roster.apply_all(&[started(1, 10, 10, "build")]);
        roster.adopt_agents(&[agent(10, 1, None)]);
        roster.adopt_changes(&[seen(1, 9, 9)]);

        let tree = AgentTree::new();
        let lines = tree.render(&view(&spaces, &roster, &[]), 60, 10);
        assert!(
            lines.iter().all(|l| !l.contains('\u{b1}')),
            "changes belong to a worktree, and this agent is in none: {lines:?}"
        );
    }

    /// The styled rows and the text rows are one layout, not two.
    ///
    /// Every test above this one asserts on `Row::text`, and they keep covering
    /// what reaches the screen only for as long as the text *is* the spans
    /// concatenated. If a styled sidebar grew its own width policy, a yield
    /// order could be wrong on screen while every one of those tests passed.
    #[test]
    fn a_styled_row_says_exactly_what_the_text_row_says() {
        let (spaces, roster) = populated();
        let tree = AgentTree::new();
        let v = view(&spaces, &roster, &[]);
        for width in 8..60u16 {
            let text = tree.render(&v, width, 20);
            let styled: Vec<String> =
                tree.styled(&v, width, 20).iter().map(StyledLine::text).collect();
            assert_eq!(styled, text, "at {width} columns the two layouts disagree");
        }
    }

    /// The trunk is chrome and the name came from a label; neither is the
    /// state. A row whose indentation or whose name took the state's colour
    /// would be telling the eye that they are the signal, and would make an
    /// agent called `review` inside a failed run look like part of the failure.
    #[test]
    fn only_the_state_column_of_a_row_is_coloured() {
        let (spaces, roster) = populated();
        let mut tree = AgentTree::new();
        tree.select(Node::Agent(run(20)));
        let v = view(&spaces, &roster, &[]);
        let coloured: String = tree
            .styled(&v, 44, 20)
            .iter()
            .flat_map(|l| l.spans().to_vec())
            .filter(|s| !s.fg.is_default())
            .map(|s| s.text)
            .collect();
        assert!(!coloured.is_empty(), "something is coloured");
        assert!(!coloured.contains("review"), "a name must not be: {coloured:?}");
        assert!(
            coloured.contains(EDGE),
            "the selected row's edge is, in its state's colour: {coloured:?}"
        );
        assert!(
            coloured.contains(RowStatus::Awaiting.glyph()),
            "and the waiting glyph is: {coloured:?}"
        );
    }

    /// A shell is not a run and has no state, so its `▫` takes no colour — the
    /// same rule `project_lines` follows for a project with nothing under it.
    /// A coloured shell row would be claiming a status that does not exist.
    #[test]
    fn a_terminal_row_claims_no_state_and_so_no_colour() {
        let (spaces, roster) = populated();
        let panes = vec![PaneSummary {
            id: pane(1),
            window: artm_core::WindowId::from_parts(0, 1),
            title: "zsh".to_owned(),
            size: artm_core::Size::new(80, 24),
            rect: artm_core::Rect::new(0, 0, 80, 24),
            run: None,
            state: None,
            exited: None,
        }];
        let v = view(&spaces, &roster, &panes);
        let row = AgentTree::new()
            .styled(&v, 44, 20)
            .into_iter()
            .find(|l| l.text().contains("zsh"))
            .expect("the shell's row");
        assert!(
            row.spans().iter().all(|s| s.fg.is_default()),
            "a shell has no status to reinforce: {row:?}"
        );
    }

    /// **The companion to the colour-stripped property, one layer down.** The
    /// project already holds that the sidebar must be legible with colour
    /// stripped, by test; on a Linux VT or in a non-UTF-8 locale the glyphs
    /// themselves degrade to replacement boxes, and the central signal of the
    /// product goes with them.
    #[test]
    fn the_sidebar_is_legible_with_unicode_stripped() {
        let (spaces, roster) = populated();
        let panes: Vec<PaneSummary> = Vec::new();
        let ascii = View { unicode: false, ..view(&spaces, &roster, &panes) };
        let rows = AgentTree::new().rows(&ascii, 28, 20);
        let text: String = rows
            .iter()
            .flat_map(|r| r.spans.iter().map(|s| s.text.clone()))
            .collect::<Vec<_>>()
            .join("");
        assert!(!text.is_empty(), "there must be rows to read");
        for s in RowStatus::ALL {
            assert!(
                !text.contains(s.glyph()),
                "{s:?}'s Unicode glyph must not be drawn on a terminal that cannot draw it: \
                 {text:?}"
            );
        }
        // And the row that is waiting still says so, in the loudest character
        // the ASCII table has.
        assert!(
            text.contains(RowStatus::Awaiting.ascii_glyph()),
            "the attention state survives the fallback: {text:?}"
        );
    }
}
