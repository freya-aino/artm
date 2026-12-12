//! The workbench: what the panes are and where they go.
//!
//! The manifest has promised "the three-pane terminal" since the pivot and no
//! SPEC in the tree described it. This module is the design, and `SPEC.md` is
//! the argument for it. There are four panes now rather than three, and the
//! reason is in the second section below: the pane holding the agent that is
//! waiting on you is not a summary in a side column, it is a terminal, and a
//! terminal needs the shell's own width. The short version is that artm exists to surface that
//! an agent is **waiting for you** — the root SPEC calls
//! [`TaskState::AwaitingInput`](artm_core::TaskState::AwaitingInput) "the state
//! the whole product exists to surface" — and a screen that makes you *look*
//! for that has failed at the one thing it is for.
//!
//! So the panes are a narrow sidebar and two equal halves:
//!
//! - [`PaneRole::Spaces`] — top left, the shortest pane on the screen: every
//!   session this daemon holds, one line each, the one you are attached to
//!   first. It is what makes a reattach orienting instead of disorienting —
//!   "what else is open" was a question only `artm ls` could answer, which
//!   meant detaching to ask it. See [`crate::spaces`], including why a line is
//!   named for a session rather than for a project directory.
//! - [`PaneRole::Roster`] — under the spaces, titled **agents**: every run in
//!   the session, one line each, sorted so that whatever is waiting on you is
//!   at the top. This is the pane that does the product's job. It is drawn from
//!   events, not from cell content, which is what makes it cheap enough to be
//!   always visible: a monitoring subscription asks for
//!   `RUN | SESSION | NOTIFY | WORKTREE` and gets no frames at all.
//! - [`PaneRole::Shell`] — the agent's *actual* bash shell, scrollback and
//!   all, under artm-shell's lease. Not a transcript of it and not a copy: this
//!   pane attaches you to the shell a run has been working in, so you can look
//!   around before answering it. That is why ownership is a lease and why this
//!   pane can be read-only while a turn is running.
//! - [`PaneRole::Agent`] — the pane the run that is **waiting on you** is in,
//!   mirrored from the daemon's grid: the agent's own screen, its question and
//!   its menu, rather than a summary of them. `<leader> n` points it at the
//!   next run that wants you.
//!
//! ## Why the agent pane is the shell's equal and the sidebar is not
//!
//! Two of these four are terminals showing a program's own output, and the
//! other two are lines artm composes. A line is a glyph, a name and a state: it
//! needs to be *present*, not wide. A terminal needs its columns, because the
//! program inside it wrapped its output to the width it was given — so the
//! sidebar is narrow and the shell and the agent pane split what is left, down
//! the middle.
//!
//! Equal halves are also the only honest geometry available. The client sends
//! the daemon **one** size per attachment ([`Workbench::shell_size`]) and the
//! daemon applies it to the session, so every pane in that session is reflowed
//! to the same width. Two mirrored panes of *different* widths would therefore
//! be one pane drawn at its real width and one drawn at a width its program
//! never agreed to, with the wrapping to match. Splitting the remaining area
//! evenly is what keeps both panes showing text that wrapped where it looks
//! like it wrapped.
//!
//! Geometry comes from artm-session's layout algebra rather than from
//! arithmetic here. That is not ceremony: `LayoutTree`'s computed rects are
//! property-tested to tile their area exactly, and a hand-rolled four-way
//! split with a nested column is precisely the kind of code that leaves a
//! one-column gap at some width nobody tried. The algebra also means the
//! user's own splits and the client's default layout are the same kind of
//! object, so `pane.split_cols` on the roster behaves like any other split
//! instead of being a special case — and it is what makes focus movement
//! between the stacked sidebar panes (`k` and `j`) fall out for free rather
//! than being a second case to maintain.
//!
//! ## What is real here and what is not
//!
//! The layout, the roles, the pane identities and the reserved status row are
//! real and tested. The *content* of the sidebar's two panes is real and
//! tested — see [`crate::status`] and [`crate::spaces`]. The shell pane's content comes from the
//! daemon, so it is as real as [`crate::mirror`] is, which is to say: tested
//! against grids and an in-process peer, never against a daemon, because there
//! is none.
//!
//! The lease is **not** real, and the reason is a gap in artm-proto rather than
//! a decision here. `artm-shell`'s `Holder` is the daemon's type; nothing on
//! the wire carries it, so the client cannot know whether it holds the shell.
//! [`LeaseView`] is this crate's local stand-in, defaulted to
//! [`LeaseView::Unknown`], and the client refuses to forward input in that
//! state rather than guessing. Refusing is the right default: a silently
//! interleaved keystroke in an agent's shell is the one failure artm-shell's
//! lease exists to prevent, and a visible "artm does not know who holds this
//! shell" is recoverable.

use artm_core::{Key, PaneId, Rect, Size};
use artm_session::layout::{Axis, Child, LayoutTree};

/// Which of the four panes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PaneRole {
    /// Top left, above the roster: the sessions this daemon holds.
    Spaces,
    /// Left, under the spaces: every run, sorted by whether it is waiting on
    /// you.
    Roster,
    /// Middle: the agent's real shell.
    Shell,
    /// Right: the pane of the run that is waiting on you.
    Agent,
}

impl PaneRole {
    pub const ALL: [Self; 4] = [Self::Spaces, Self::Roster, Self::Shell, Self::Agent];

    /// What the pane's first row says.
    ///
    /// The roster's title is "agents" rather than "runs" because that is what
    /// the lines under it are to the person reading them. A run is artm's word
    /// for the record; an agent is the thing that is waiting.
    #[must_use]
    pub const fn title(self) -> &'static str {
        match self {
            Self::Spaces => "spaces",
            Self::Roster => "agents",
            Self::Shell => "shell",
            Self::Agent => "agent",
        }
    }

    /// Whether this pane's content comes from the daemon's grids.
    ///
    /// The shell and the agent pane do. The sidebar's two are composed locally
    /// from events, which is what lets them stay correct while a mirrored pane
    /// is waiting for a snapshot.
    #[must_use]
    pub const fn is_mirrored(self) -> bool {
        matches!(self, Self::Shell | Self::Agent)
    }

    /// The slot this role's client-local pane id uses.
    ///
    /// These ids never go on the wire. The daemon's pane ids come from its own
    /// slot map and the client has no business minting one that could collide
    /// with a real pane, so these live in a generation of their own: generation
    /// [`LOCAL_GENERATION`], which no daemon slot map hands out, because
    /// `SlotMap` starts generations at 1.
    #[must_use]
    pub const fn slot(self) -> u32 {
        match self {
            Self::Roster => 0,
            Self::Shell => 1,
            // The slot the turn pane used to hold. Reused rather than appended
            // to, because these ids are local to one client's process and
            // nothing persists them: there is no old id to stay compatible
            // with.
            Self::Agent => 2,
            Self::Spaces => 3,
        }
    }

    /// This role's client-local pane id.
    #[must_use]
    pub fn local_id(self) -> PaneId {
        PaneId::from_parts(self.slot(), LOCAL_GENERATION)
    }
}

/// The generation client-local pane ids use.
///
/// `SlotMap::insert` hands out generation 1 and upwards, so generation 0 is
/// unreachable from any daemon-side id. A local id is therefore never equal to
/// a real one even by accident, which matters because the mirror is keyed by
/// `PaneId` and a collision would have a locally composed pane eating a real
/// pane's deltas.
pub const LOCAL_GENERATION: u16 = 0;

/// Default column weights, out of [`TOTAL_WEIGHT`]: the sidebar, the shell,
/// the agent pane.
///
/// The two mirrored panes are **equal** and the sidebar takes what a list of
/// names needs and no more. See the module doc for why equal is the only
/// honest split between two panes the daemon reflows to one width.
pub const DEFAULT_WEIGHTS: [u16; 3] = [200, 400, 400];

/// How the sidebar divides, out of [`TOTAL_WEIGHT`]: the spaces, then the
/// agents.
///
/// The spaces pane is the shorter of the two on purpose. A session list is
/// bounded by how many projects a person has open, and it does not grow while
/// you watch it; the roster under it does, and it is the pane the product
/// exists for, so it gets the rows that are left.
pub const SIDEBAR_WEIGHTS: [u16; 2] = [300, 700];

/// What [`DEFAULT_WEIGHTS`] and [`SIDEBAR_WEIGHTS`] each sum to.
pub const TOTAL_WEIGHT: u16 = 1000;

/// The widest the sidebar is allowed to get on its own.
///
/// [`DEFAULT_WEIGHTS`] is a proportion, and a proportion that reads well at 80
/// columns reads badly at 300: a fifth of a very wide terminal is forty columns
/// of session names with nothing in them. The sidebar is a list of short
/// labels, so past this it stops growing and the two terminals take the rest.
///
/// A ceiling rather than a fixed width, because the proportion is right where
/// it bites — on a narrow terminal, where a fixed 32 columns would be half the
/// screen. And it yields to the user: a horizontal resize pins the sidebar
/// where they put it ([`Workbench::resize_focus`]), and `=` gives the ceiling
/// back.
pub const MAX_SIDEBAR_COLS: u16 = 32;

/// The narrowest terminal the layout is honest at.
///
/// Below this the panes are too narrow to read and artm says so instead of
/// drawing unusable columns. `Error::Unsupported` naming the width is a
/// better answer than a screen the user has to guess at.
pub const MIN_COLS: u16 = 60;

/// The shortest terminal the layout is honest at.
///
/// Eight rather than the six it was: the sidebar is two panes now, and each of
/// them needs its title row plus a line of content to be worth the columns it
/// takes. Seven rows of panes and a status row is the floor at which every
/// pane on the screen still says something.
pub const MIN_ROWS: u16 = 8;

/// The panes, their layout, and which one has focus.
#[derive(Debug, Clone)]
pub struct Workbench {
    tree: LayoutTree,
    focus: PaneRole,
    /// The daemon-side pane the shell pane is mirroring, once attached.
    shell_pane: Option<PaneId>,
    /// The daemon-side pane the agent pane is mirroring: the pane of the run
    /// that is waiting on you. `None` until there is such a run, which is why
    /// the pane can say "nothing is waiting" rather than showing the shell
    /// twice.
    agent_pane: Option<PaneId>,
    lease: LeaseView,
    agent_lease: LeaseView,
    /// Set once the user has moved the sidebar's boundary themselves, which
    /// takes [`MAX_SIDEBAR_COLS`] out of the way: a ceiling that silently
    /// undid a drag would be a layout that argues with its user.
    sidebar_pinned: bool,
}

/// What the client believes about who holds the agent's shell.
///
/// Mirrors artm-shell's `Holder` without depending on it: the client has no
/// business with the shell's state machine, and the daemon owns it. The values
/// exist so that the moment the wire carries the holder, this becomes a
/// decoding problem rather than a design problem.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LeaseView {
    /// Nothing on the wire says who holds the shell, so artm does not pretend
    /// to know. Input is refused in this state.
    #[default]
    Unknown,
    /// At a prompt, nobody driving.
    Nobody,
    /// A turn is running; the shell pane is read-only.
    Agent,
    /// This client holds it and may type.
    Mine,
    /// Another attached client holds it.
    OtherClient,
    /// The run asked a question and is waiting on an answer. The shell is free
    /// — a question never touches the PTY — which is exactly the state the
    /// middle pane exists for.
    Blocked,
}

impl LeaseView {
    /// Whether this client's keystrokes may reach the shell.
    #[must_use]
    pub const fn may_type(self) -> bool {
        matches!(self, Self::Mine)
    }

    /// Whether this client could take the lease by typing.
    #[must_use]
    pub const fn could_claim(self) -> bool {
        matches!(self, Self::Nobody | Self::Blocked)
    }

    /// What the shell pane's header says.
    #[must_use]
    pub const fn describe(self) -> &'static str {
        match self {
            Self::Unknown => "lease unknown — artm will not type blind",
            Self::Nobody => "idle — type to take the shell",
            Self::Agent => "the agent is driving — read only",
            Self::Mine => "yours",
            Self::OtherClient => "another client is typing — read only",
            Self::Blocked => "waiting on you — the shell is free",
        }
    }
}

impl Default for Workbench {
    fn default() -> Self {
        Self::new()
    }
}

impl Workbench {
    /// The default layout: a stacked sidebar, the shell, the agent pane, with
    /// the shell focused.
    ///
    /// The shell has focus because that is where you type when you have come to
    /// answer a question, and making the roster focused would mean every attach
    /// starts with a keystroke that does nothing.
    #[must_use]
    pub fn new() -> Self {
        let sidebar = LayoutTree::Split {
            axis: Axis::Rows,
            children: vec![
                Child {
                    tree: LayoutTree::leaf(PaneRole::Spaces.local_id()),
                    weight: SIDEBAR_WEIGHTS[0],
                },
                Child {
                    tree: LayoutTree::leaf(PaneRole::Roster.local_id()),
                    weight: SIDEBAR_WEIGHTS[1],
                },
            ],
        };
        let children = vec![
            Child { tree: sidebar, weight: DEFAULT_WEIGHTS[0] },
            Child {
                tree: LayoutTree::leaf(PaneRole::Shell.local_id()),
                weight: DEFAULT_WEIGHTS[1],
            },
            Child {
                tree: LayoutTree::leaf(PaneRole::Agent.local_id()),
                weight: DEFAULT_WEIGHTS[2],
            },
        ];
        Self {
            tree: LayoutTree::Split { axis: Axis::Cols, children },
            focus: PaneRole::Shell,
            shell_pane: None,
            agent_pane: None,
            lease: LeaseView::default(),
            agent_lease: LeaseView::default(),
            sidebar_pinned: false,
        }
    }

    #[must_use]
    pub const fn tree(&self) -> &LayoutTree {
        &self.tree
    }

    #[must_use]
    pub const fn focus(&self) -> PaneRole {
        self.focus
    }

    /// The shell pane's lease.
    #[must_use]
    pub const fn lease(&self) -> LeaseView {
        self.lease
    }

    pub fn set_lease(&mut self, lease: LeaseView) {
        self.lease = lease;
    }

    /// The agent pane's lease.
    ///
    /// A second lease rather than one shared with the shell, because the two
    /// panes are usually two different panes of the session and "who may type
    /// here" is a fact about a pane. One lease would have an agent pane
    /// read-only because the *shell* has a turn running in it, which is the
    /// opposite of what this pane is for.
    #[must_use]
    pub const fn agent_lease(&self) -> LeaseView {
        self.agent_lease
    }

    pub fn set_agent_lease(&mut self, lease: LeaseView) {
        self.agent_lease = lease;
    }

    /// One role's lease. Roles that are not mirrored have nothing to hold, and
    /// [`LeaseView::Unknown`] is the answer that refuses input.
    #[must_use]
    pub const fn lease_of(&self, role: PaneRole) -> LeaseView {
        match role {
            PaneRole::Shell => self.lease,
            PaneRole::Agent => self.agent_lease,
            _ => LeaseView::Unknown,
        }
    }

    /// The daemon-side pane whose grid the shell pane shows.
    #[must_use]
    pub const fn shell_pane(&self) -> Option<PaneId> {
        self.shell_pane
    }

    /// Bind the shell pane to a daemon pane from an `Attached` reply.
    pub fn bind_shell(&mut self, pane: PaneId) {
        self.shell_pane = Some(pane);
    }

    /// The daemon-side pane whose grid the agent pane shows.
    #[must_use]
    pub const fn agent_pane(&self) -> Option<PaneId> {
        self.agent_pane
    }

    /// Point the agent pane at a run's pane.
    pub fn bind_agent(&mut self, pane: PaneId) {
        self.agent_pane = Some(pane);
    }

    /// Forget which pane the agent pane was showing.
    ///
    /// For a run whose pane has gone: a mirrored pane bound to an id the
    /// session no longer has would draw the last grid that id ever had, which
    /// is a picture of a dead agent with nothing saying so.
    pub fn unbind_agent(&mut self) {
        self.agent_pane = None;
        self.agent_lease = LeaseView::Unknown;
    }

    /// The daemon-side pane a mirrored role is showing, if any.
    #[must_use]
    pub const fn bound_pane(&self, role: PaneRole) -> Option<PaneId> {
        match role {
            PaneRole::Shell => self.shell_pane,
            PaneRole::Agent => self.agent_pane,
            _ => None,
        }
    }

    pub fn focus_role(&mut self, role: PaneRole) {
        self.focus = role;
    }

    /// Move focus along the row.
    ///
    /// Through the layout tree's own `neighbor`, so focus follows geometry
    /// rather than a hard-coded order. The day a user splits the agent pane,
    /// `l` still lands where the screen says it should.
    pub fn focus_dir(&mut self, area: Rect, dir: artm_core::Dir) -> bool {
        let Some(next) = self.tree.neighbor(area, self.focus.local_id(), dir) else {
            return false;
        };
        match Self::role_of(next) {
            Some(role) => {
                self.focus = role;
                true
            }
            None => false,
        }
    }

    /// Which role a client-local pane id belongs to.
    #[must_use]
    pub fn role_of(pane: PaneId) -> Option<PaneRole> {
        PaneRole::ALL.into_iter().find(|r| r.local_id() == pane)
    }

    /// The area the panes get, with the status row carved off the bottom.
    ///
    /// Carved rather than overlaid: artm-term's compositor draws overlays last
    /// and a pane would otherwise be composed into a row the status bar then
    /// overwrites, which shows up as one row of flicker per frame on a busy
    /// pane.
    pub fn split_status(screen: Size) -> artm_core::Result<(Rect, u16)> {
        if screen.cols < MIN_COLS || screen.rows < MIN_ROWS {
            return Err(artm_core::Error::Unsupported(format!(
                "the layout needs at least {MIN_COLS}x{MIN_ROWS}; this terminal is \
                 {}x{}",
                screen.cols, screen.rows
            )));
        }
        let status_row = screen.rows - 1;
        Ok((Rect::new(0, 0, screen.cols, status_row), status_row))
    }

    /// Where each pane goes, for a screen of this size.
    pub fn rects(&self, screen: Size) -> artm_core::Result<Vec<(PaneRole, Rect)>> {
        let (area, _) = Self::split_status(screen)?;
        let tree = self.capped(area.w);
        Ok(tree
            .rects(area)
            .into_iter()
            .filter_map(|(pane, rect)| Self::role_of(pane).map(|r| (r, rect)))
            .collect())
    }

    /// The layout tree with [`MAX_SIDEBAR_COLS`] applied, for this width.
    ///
    /// A clone rather than a mutation, because the ceiling is a function of the
    /// screen and the weights are not: a terminal widened and narrowed again
    /// must come back to the layout it had, and folding the ceiling into the
    /// stored weights would make the proportions depend on the widest the
    /// window has ever been.
    fn capped(&self, width: u16) -> std::borrow::Cow<'_, LayoutTree> {
        use std::borrow::Cow;
        if self.sidebar_pinned || width == 0 {
            return Cow::Borrowed(&self.tree);
        }
        let LayoutTree::Split { axis, children } = &self.tree else {
            return Cow::Borrowed(&self.tree);
        };
        let total: u32 = children.iter().map(|c| u32::from(c.weight)).sum();
        if total == 0 || children.len() != 3 {
            return Cow::Borrowed(&self.tree);
        }
        let sidebar_cols = u32::from(width) * u32::from(children[0].weight) / total;
        if sidebar_cols <= u32::from(MAX_SIDEBAR_COLS) {
            return Cow::Borrowed(&self.tree);
        }
        // The weight that renders as exactly the ceiling at this width, with
        // the rest shared evenly by the two terminals.
        let sidebar = u16::try_from(u32::from(MAX_SIDEBAR_COLS) * total / u32::from(width))
            .unwrap_or(children[0].weight)
            .max(1);
        let rest = u16::try_from(total).unwrap_or(u16::MAX).saturating_sub(sidebar);
        let half = rest / 2;
        let mut capped = children.clone();
        capped[0].weight = sidebar;
        capped[1].weight = rest - half;
        capped[2].weight = half;
        Cow::Owned(LayoutTree::Split { axis: *axis, children: capped })
    }

    /// The part of a pane's rect its own content is drawn in.
    ///
    /// Every pane gives up its **last column** to a vertical rule, so the
    /// panes read as panes instead of as text that happens to stop. Before
    /// this, a shell line long enough to fill its pane ran straight into the
    /// first character of the pane beside it, and the only thing telling the
    /// user where one ended was the content itself.
    ///
    /// Taken from the pane rather than carved out of the layout on purpose.
    /// The alternative is reserving divider columns before the split, which
    /// means arithmetic alongside the layout algebra and a `rects` that no
    /// longer tiles its area — exactly the property the algebra is here to
    /// keep. A column off each pane is a rule that cannot overlap a neighbour
    /// by construction, and it keeps the two mirrored panes equal: they are
    /// equal rects, so they are equal content.
    ///
    /// The rightmost pane gives up a column too, which reads as the screen's
    /// right-hand edge. It is not decoration for its own sake: without it the
    /// agent pane would be one column wider than the shell, and the daemon
    /// reflows both to one size.
    pub fn content_rect(&self, screen: Size, role: PaneRole) -> artm_core::Result<Rect> {
        Ok(Self::content_of(self.rect_of(screen, role)?))
    }

    /// The content part of a pane rect: everything but the rule column.
    #[must_use]
    pub const fn content_of(rect: Rect) -> Rect {
        if rect.w == 0 {
            return rect;
        }
        Rect::new(rect.x, rect.y, rect.w - 1, rect.h)
    }

    /// Every pane and the rect its content occupies.
    pub fn content_rects(&self, screen: Size) -> artm_core::Result<Vec<(PaneRole, Rect)>> {
        Ok(self.rects(screen)?.into_iter().map(|(r, rect)| (r, Self::content_of(rect))).collect())
    }

    /// The rule columns: one per pane, down its last column.
    ///
    /// Returned as rects rather than drawn here because this module owns the
    /// geometry and [`crate::paint`] owns the cells. A zero-width pane
    /// contributes nothing, which is the degenerate case a very narrow
    /// terminal reaches before [`MIN_COLS`] refuses it.
    pub fn rules(&self, screen: Size) -> artm_core::Result<Vec<Rect>> {
        Ok(self
            .rects(screen)?
            .into_iter()
            .filter(|&(_, rect)| rect.w > 1 && rect.h > 0)
            .map(|(_, rect)| Rect::new(rect.x + rect.w - 1, rect.y, 1, rect.h))
            .collect())
    }

    /// One role's rect.
    pub fn rect_of(&self, screen: Size, role: PaneRole) -> artm_core::Result<Rect> {
        self.rects(screen)?.into_iter().find(|(r, _)| *r == role).map(|(_, rect)| rect).ok_or_else(
            || {
                artm_core::Error::Unsupported(format!(
                    "{role:?} is not in this layout, which should be impossible"
                ))
            },
        )
    }

    /// The size the daemon should give the shell pane.
    ///
    /// Sent with `Resize` so the daemon reflows the agent's shell to the width
    /// of the pane it is actually shown in. Getting this wrong is not cosmetic:
    /// the shell's own line wrapping is decided by the size the daemon set, and
    /// a mismatch means the agent's commands wrap somewhere the user cannot
    /// see.
    ///
    /// It is the *shell* pane's size and it governs the agent pane too, because
    /// the daemon applies one size to the whole session. That is sound only
    /// while the two panes are the same width, which is why
    /// [`DEFAULT_WEIGHTS`] makes them equal and why
    /// [`Self::resize_focus`] on one of them moves the other.
    pub fn shell_size(&self, screen: Size) -> artm_core::Result<Size> {
        let rect = self.content_rect(screen, PaneRole::Shell)?;
        Ok(Size::new(rect.w, rect.h))
    }

    /// Put the layout back, as `=` does.
    ///
    /// Back to [`DEFAULT_WEIGHTS`] rather than to equal shares of the screen,
    /// which is what `LayoutTree::equalize` would give. Equal shares were a
    /// sensible reading of `=` when the three panes were three columns of
    /// comparable worth; they are not now. A third of the screen is far more
    /// than a list of names needs and far less than two terminals want, so
    /// "equalize" here means the proportions this layout was designed with —
    /// and those keep the two mirrored panes equal, which the daemon's
    /// one-size-per-session resize depends on.
    pub fn equalize(&mut self) {
        *self = Self {
            tree: Self::new().tree,
            focus: self.focus,
            shell_pane: self.shell_pane,
            agent_pane: self.agent_pane,
            lease: self.lease,
            agent_lease: self.agent_lease,
            sidebar_pinned: false,
        };
    }

    /// Widen or narrow the focused pane.
    ///
    /// Horizontally this moves **the sidebar's boundary** and then re-halves
    /// what is left, whichever pane has focus. That is narrower than what a
    /// tiling multiplexer's resize usually does, and it is the one direction
    /// this layout has: the shell and the agent pane are reflowed by the daemon
    /// to a single width (see [`Self::shell_size`]), so a resize that moved the
    /// boundary *between* them would leave one of them drawing text that
    /// wrapped at a width it is no longer being shown at. The adjustment the
    /// user actually wants here is how much room the lists get, and that is the
    /// boundary they can move.
    ///
    /// Vertically it is an ordinary resize, which means something only inside
    /// the sidebar — the spaces pane against the agents list. The two mirrored
    /// panes are full height and `false` says so.
    pub fn resize_focus(&mut self, dir: artm_core::Dir, delta: i16) -> bool {
        use artm_core::Dir;
        match dir {
            Dir::Up | Dir::Down => self.tree.resize(self.focus.local_id(), dir, delta),
            Dir::Left | Dir::Right => {
                if !self.tree.resize(PaneRole::Roster.local_id(), dir, delta) {
                    return false;
                }
                self.halve_main();
                // The user has an opinion about the sidebar's width now, and it
                // outranks the ceiling.
                self.sidebar_pinned = true;
                true
            }
        }
    }

    /// Give the shell and the agent pane equal halves of what the sidebar left.
    ///
    /// The odd column goes to the shell, arbitrarily and consistently: one of
    /// them has to have it, and a rule that picks the same pane every time is
    /// the one that does not make the layout depend on which pane had focus.
    fn halve_main(&mut self) {
        let LayoutTree::Split { children, .. } = &mut self.tree else { return };
        let (Some(shell), Some(agent)) = (
            children.iter().position(|c| c.tree == LayoutTree::leaf(PaneRole::Shell.local_id())),
            children.iter().position(|c| c.tree == LayoutTree::leaf(PaneRole::Agent.local_id())),
        ) else {
            return;
        };
        let total = children[shell].weight.saturating_add(children[agent].weight);
        let half = total / 2;
        children[shell].weight = total - half;
        children[agent].weight = half;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use artm_core::Dir;

    const SCREEN: Size = Size::new(120, 40);

    #[test]
    fn the_default_layout_is_a_sidebar_and_two_equal_halves() {
        let w = Workbench::new();
        let rects = w.rects(SCREEN).unwrap();
        assert_eq!(rects.len(), 4);
        let at = |role| rects.iter().find(|(r, _)| *r == role).unwrap().1;

        let (spaces, roster, shell, agent) =
            (at(PaneRole::Spaces), at(PaneRole::Roster), at(PaneRole::Shell), at(PaneRole::Agent));
        // The sidebar is one column, stacked.
        assert_eq!(spaces.x, roster.x, "the spaces sit over the agents");
        assert_eq!(spaces.w, roster.w);
        assert_eq!(spaces.y + spaces.h, roster.y, "stacked, in that order");
        // Then the two terminals, left to right, full height.
        assert!(spaces.x < shell.x && shell.x < agent.x, "sidebar, shell, agent");
        assert_eq!(shell.h, agent.h);
        assert_eq!(shell.y, 0);
        assert_eq!(w.focus(), PaneRole::Shell);
    }

    /// The request this layout exists to serve: the pane that holds the agent
    /// waiting on you is not a sliver next to the shell, it is the shell's
    /// equal.
    #[test]
    fn the_agent_pane_is_the_same_size_as_the_shell_at_every_width() {
        for cols in MIN_COLS..400u16 {
            let screen = Size::new(cols, 40);
            let rects = Workbench::new().rects(screen).unwrap();
            let at = |role| rects.iter().find(|(r, _)| *r == role).unwrap().1;
            let (shell, agent) = (at(PaneRole::Shell), at(PaneRole::Agent));
            assert!(
                shell.w.abs_diff(agent.w) <= 1,
                "the shell is {shell:?} and the agent pane {agent:?} at {cols} columns"
            );
            assert_eq!(shell.h, agent.h);
        }
    }

    /// The invariant the layout algebra is used *for*: no gaps, no overlaps, no
    /// pane off the edge, at every size — including the awkward ones where a
    /// hand-rolled split with a nested column drifts.
    #[test]
    fn the_panes_tile_the_area_exactly_at_every_size() {
        for cols in MIN_COLS..400u16 {
            for rows in [MIN_ROWS, 24, 41] {
                let screen = Size::new(cols, rows);
                let (area, _) = Workbench::split_status(screen).unwrap();
                let rects = Workbench::new().rects(screen).unwrap();

                let covered: usize = rects.iter().map(|(_, r)| r.w as usize * r.h as usize).sum();
                assert_eq!(
                    covered,
                    area.w as usize * area.h as usize,
                    "the panes do not tile a {cols}x{rows} screen"
                );
                for (_, r) in &rects {
                    assert!(
                        u32::from(r.x) + u32::from(r.w) <= u32::from(area.w),
                        "a pane runs off a {cols}-column screen: {r:?}"
                    );
                    assert!(
                        u32::from(r.y) + u32::from(r.h) <= u32::from(area.h),
                        "a pane runs off the bottom of a {rows}-row screen: {r:?}"
                    );
                }
            }
        }
    }

    /// Every pane gets a title row and at least one row of content at the
    /// smallest size artm agrees to draw. A pane that can only show its own
    /// title is a pane that is lying about being there.
    #[test]
    fn no_pane_is_left_with_only_its_title_at_the_minimum_size() {
        let rects = Workbench::new().rects(Size::new(MIN_COLS, MIN_ROWS)).unwrap();
        for (role, rect) in rects {
            assert!(rect.h >= 2, "{role:?} has {} rows at the minimum size", rect.h);
            assert!(rect.w >= 10, "{role:?} is {} columns wide at the minimum size", rect.w);
        }
    }

    #[test]
    fn the_status_row_is_carved_off_rather_than_drawn_over_a_pane() {
        let (area, status_row) = Workbench::split_status(SCREEN).unwrap();
        assert_eq!(status_row, SCREEN.rows - 1);
        assert_eq!(area.h, SCREEN.rows - 1);
        assert!(
            u32::from(area.y) + u32::from(area.h) <= u32::from(status_row),
            "no pane may occupy the status row"
        );
    }

    /// A terminal too small for readable panes gets an error naming the
    /// minimum, not a screen of unusable columns.
    #[test]
    fn a_terminal_too_small_for_the_panes_is_refused_with_the_minimum_named() {
        let err = Workbench::new().rects(Size::new(40, 20)).unwrap_err();
        let text = err.to_string();
        assert!(matches!(err, artm_core::Error::Unsupported(_)), "{err:?}");
        assert!(text.contains("60x8"), "{text}");
        assert!(text.contains("40x20"), "the actual size must be named too: {text}");

        assert!(Workbench::new().rects(Size::new(80, 7)).is_err(), "too few rows is also refused");
    }

    #[test]
    fn the_sidebar_is_the_narrow_one_and_the_two_terminals_share_the_rest() {
        let rects = Workbench::new().rects(SCREEN).unwrap();
        let at = |role| rects.iter().find(|(r, _)| *r == role).unwrap().1;
        let (roster, shell) = (at(PaneRole::Roster), at(PaneRole::Shell));
        assert!(roster.w < shell.w, "a list of names does not need a terminal's width");
        assert!(
            u32::from(shell.w) + u32::from(at(PaneRole::Agent).w) > u32::from(SCREEN.cols) / 2,
            "the two terminals get most of the screen between them"
        );
    }

    #[test]
    fn the_shell_size_sent_to_the_daemon_is_the_shell_panes_own_content_rect() {
        let w = Workbench::new();
        let rect = w.content_rect(SCREEN, PaneRole::Shell).unwrap();
        assert_eq!(w.shell_size(SCREEN).unwrap(), Size::new(rect.w, rect.h));
        assert_eq!(
            rect.w + 1,
            w.rect_of(SCREEN, PaneRole::Shell).unwrap().w,
            "the rule column is not the shell's to wrap text in"
        );
        assert!(
            w.shell_size(SCREEN).unwrap().cols < SCREEN.cols,
            "the agent's shell is narrower than the terminal, and the daemon must be told"
        );
    }

    /// A fifth of a very wide terminal is forty columns of short names, so the
    /// sidebar stops growing and the terminals take the rest.
    #[test]
    fn the_sidebar_stops_growing_once_it_is_wide_enough_for_its_names() {
        let narrow = Workbench::new().rect_of(Size::new(80, 24), PaneRole::Roster).unwrap();
        assert!(narrow.w < MAX_SIDEBAR_COLS, "the proportion still rules a narrow screen");

        for cols in [200u16, 300, 400] {
            let w = Workbench::new();
            let rects = w.rects(Size::new(cols, 24)).unwrap();
            let at = |role| rects.iter().find(|(r, _)| *r == role).unwrap().1;
            assert!(
                at(PaneRole::Roster).w <= MAX_SIDEBAR_COLS,
                "the sidebar is {} columns wide at {cols}",
                at(PaneRole::Roster).w
            );
            assert!(
                at(PaneRole::Shell).w.abs_diff(at(PaneRole::Agent).w) <= 1,
                "and the terminals still share the rest evenly: {rects:?}"
            );
            let covered: usize = rects
                .iter()
                .filter(|(r, _)| *r != PaneRole::Spaces)
                .map(|(_, r)| r.w as usize)
                .sum();
            assert_eq!(covered, cols as usize, "the capped layout still tiles");
        }
    }

    /// The ceiling is artm's opinion and the user's drag is the user's, so the
    /// drag wins — and `=` hands the opinion back.
    #[test]
    fn resizing_the_sidebar_past_the_ceiling_pins_it_there_until_equalized() {
        let wide = Size::new(300, 24);
        let mut w = Workbench::new();
        assert!(w.rect_of(wide, PaneRole::Roster).unwrap().w <= MAX_SIDEBAR_COLS);

        w.focus_role(PaneRole::Roster);
        assert!(w.resize_focus(artm_core::Dir::Right, 100));
        assert!(
            w.rect_of(wide, PaneRole::Roster).unwrap().w > MAX_SIDEBAR_COLS,
            "a deliberate drag is not undone by the ceiling"
        );

        w.equalize();
        assert!(
            w.rect_of(wide, PaneRole::Roster).unwrap().w <= MAX_SIDEBAR_COLS,
            "`=` puts the ceiling back"
        );
    }

    /// The rules are what make the panes read as panes, and the one thing that
    /// must never happen is a rule over a neighbour's content.
    #[test]
    fn every_rule_sits_in_its_own_panes_last_column_and_touches_no_content() {
        for cols in MIN_COLS..400u16 {
            let screen = Size::new(cols, 24);
            let w = Workbench::new();
            let rules = w.rules(screen).unwrap();
            let content = w.content_rects(screen).unwrap();
            assert_eq!(rules.len(), PaneRole::ALL.len(), "one rule per pane at {cols} columns");
            for rule in &rules {
                for (role, c) in &content {
                    assert!(
                        rule.x < c.x || rule.x >= c.x + c.w,
                        "a rule at {} is inside {role:?}'s content {c:?} at {cols} columns",
                        rule.x
                    );
                }
            }
        }
    }

    /// The two mirrored panes stay equal *after* the rule column is taken off
    /// each of them, which is the form of the equality the daemon's one-size
    /// resize actually depends on.
    #[test]
    fn the_two_terminals_are_equal_in_content_and_not_merely_in_rect() {
        for cols in MIN_COLS..400u16 {
            let screen = Size::new(cols, 24);
            let w = Workbench::new();
            let shell = w.content_rect(screen, PaneRole::Shell).unwrap();
            let agent = w.content_rect(screen, PaneRole::Agent).unwrap();
            assert!(shell.w.abs_diff(agent.w) <= 1, "{shell:?} and {agent:?} at {cols} columns");
            assert_eq!(shell.h, agent.h);
        }
    }

    /// Client-local pane ids must be unable to collide with a daemon's, because
    /// the mirror is keyed by `PaneId` and a collision would route a real
    /// pane's deltas into a locally composed pane.
    #[test]
    fn local_pane_ids_cannot_collide_with_a_daemons() {
        let locals: Vec<PaneId> = PaneRole::ALL.iter().map(|r| r.local_id()).collect();
        for id in &locals {
            assert!(Workbench::role_of(*id).is_some());
        }
        // Every id a SlotMap hands out has generation >= 1.
        for slot in 0..4u32 {
            for generation in 1..4u16 {
                let daemon_id = PaneId::from_parts(slot, generation);
                assert!(
                    !locals.contains(&daemon_id),
                    "{daemon_id:?} could be handed out by a daemon slot map"
                );
            }
        }
        assert_eq!(LOCAL_GENERATION, 0);
    }

    /// Focus follows geometry rather than a list of roles, which has one
    /// consequence worth pinning: `h` out of a full-height terminal lands on
    /// the *top* sidebar pane, because the layout algebra breaks a tie on
    /// perpendicular alignment and the shell's top edge lines up with the
    /// spaces pane's. `j` is then the agents list. This is the tree's own rule
    /// applied consistently, and a role-ordered exception for one key would be
    /// a second focus model to keep in step with the first.
    #[test]
    fn focus_moves_along_the_row_through_the_layout_tree() {
        let mut w = Workbench::new();
        let (area, _) = Workbench::split_status(SCREEN).unwrap();
        assert!(w.focus_dir(area, Dir::Left));
        assert_eq!(w.focus(), PaneRole::Spaces, "left of the shell is the top of the sidebar");
        assert!(!w.focus_dir(area, Dir::Left), "there is nothing left of the sidebar");
        assert!(w.focus_dir(area, Dir::Down));
        assert_eq!(w.focus(), PaneRole::Roster, "and the agents list is one below it");
        assert!(w.focus_dir(area, Dir::Right));
        assert_eq!(w.focus(), PaneRole::Shell);
        assert!(w.focus_dir(area, Dir::Right));
        assert_eq!(w.focus(), PaneRole::Agent);
        assert!(!w.focus_dir(area, Dir::Right));
    }

    /// The stacked sidebar is why the layout is a tree rather than a row: `k`
    /// and `j` have somewhere to go, and nothing here had to teach them.
    #[test]
    fn focus_moves_up_and_down_inside_the_sidebar() {
        let mut w = Workbench::new();
        let (area, _) = Workbench::split_status(SCREEN).unwrap();
        w.focus_role(PaneRole::Roster);
        assert!(w.focus_dir(area, Dir::Up));
        assert_eq!(w.focus(), PaneRole::Spaces);
        assert!(!w.focus_dir(area, Dir::Up), "there is nothing above the spaces");
        assert!(w.focus_dir(area, Dir::Down));
        assert_eq!(w.focus(), PaneRole::Roster);

        w.focus_role(PaneRole::Shell);
        assert!(!w.focus_dir(area, Dir::Up), "the two terminals are full height");
    }

    #[test]
    fn equalizing_restores_the_default_proportions_rather_than_equal_thirds() {
        let mut w = Workbench::new();
        let before = w.rects(SCREEN).unwrap();
        assert!(w.resize_focus(Dir::Right, 60));
        assert_ne!(w.rects(SCREEN).unwrap(), before, "the resize did something");
        w.equalize();
        assert_eq!(w.rects(SCREEN).unwrap(), before, "`=` puts the layout back");
    }

    #[test]
    fn resizing_moves_the_sidebar_boundary_and_leaves_the_two_terminals_equal() {
        let mut w = Workbench::new();
        let wide = Size::new(200, 50);
        let before = Workbench::new().rect_of(wide, PaneRole::Roster).unwrap().w;

        w.focus_role(PaneRole::Roster);
        assert!(w.resize_focus(Dir::Right, 40), "the sidebar can grow");
        let rects = w.rects(wide).unwrap();
        let at = |role| rects.iter().find(|(r, _)| *r == role).unwrap().1;
        assert!(at(PaneRole::Roster).w > before, "the sidebar took the room");
        assert!(
            at(PaneRole::Shell).w.abs_diff(at(PaneRole::Agent).w) <= 1,
            "and the two terminals stayed equal: {rects:?}"
        );

        let covered: usize =
            rects.iter().filter(|(r, _)| *r != PaneRole::Spaces).map(|(_, r)| r.w as usize).sum();
        assert_eq!(covered, wide.cols as usize, "a resize must not break the tiling");
    }

    /// Focus does not choose which boundary moves, so a resize from the agent
    /// pane cannot steal the shell's columns.
    #[test]
    fn a_horizontal_resize_never_moves_the_boundary_between_the_two_terminals() {
        for focus in PaneRole::ALL {
            for (dir, delta) in [(Dir::Left, 30), (Dir::Right, 30)] {
                let mut w = Workbench::new();
                w.focus_role(focus);
                w.resize_focus(dir, delta);
                let rects = w.rects(SCREEN).unwrap();
                let at = |role| rects.iter().find(|(r, _)| *r == role).unwrap().1;
                assert!(
                    at(PaneRole::Shell).w.abs_diff(at(PaneRole::Agent).w) <= 1,
                    "{focus:?} resized {dir:?} and the halves came apart: {rects:?}"
                );
            }
        }
    }

    #[test]
    fn a_vertical_resize_divides_the_sidebar_and_does_nothing_to_a_terminal() {
        let mut w = Workbench::new();
        let before = w.rect_of(SCREEN, PaneRole::Spaces).unwrap().h;
        w.focus_role(PaneRole::Spaces);
        assert!(w.resize_focus(Dir::Down, 100));
        assert!(w.rect_of(SCREEN, PaneRole::Spaces).unwrap().h > before);

        w.focus_role(PaneRole::Shell);
        assert!(!w.resize_focus(Dir::Down, 100), "a full-height pane has no vertical neighbour");
    }

    // ---- the lease ----

    /// The one that matters: nothing on the wire carries the holder yet, so the
    /// client must refuse to type rather than guess.
    #[test]
    fn an_unknown_lease_refuses_input_rather_than_guessing() {
        let w = Workbench::new();
        assert_eq!(w.lease(), LeaseView::Unknown);
        assert!(!w.lease().may_type(), "artm must not type into a shell it cannot account for");
        assert!(w.lease().describe().contains("unknown"));
    }

    #[test]
    fn only_this_clients_own_hold_permits_typing() {
        for lease in [
            LeaseView::Unknown,
            LeaseView::Nobody,
            LeaseView::Agent,
            LeaseView::OtherClient,
            LeaseView::Blocked,
        ] {
            assert!(!lease.may_type(), "{lease:?} must not permit typing");
        }
        assert!(LeaseView::Mine.may_type());
    }

    /// Blocked is free even though the run is not idle, because a question
    /// never touches the PTY — which is the behaviour the middle pane wants.
    #[test]
    fn a_blocked_run_leaves_the_shell_claimable() {
        assert!(LeaseView::Blocked.could_claim());
        assert!(LeaseView::Nobody.could_claim());
        assert!(!LeaseView::Agent.could_claim(), "a running turn must not be interleaved with");
        assert!(!LeaseView::Unknown.could_claim());
    }

    #[test]
    fn every_lease_state_has_something_to_say_in_the_pane_header() {
        for lease in [
            LeaseView::Unknown,
            LeaseView::Nobody,
            LeaseView::Agent,
            LeaseView::Mine,
            LeaseView::OtherClient,
            LeaseView::Blocked,
        ] {
            assert!(!lease.describe().is_empty(), "{lease:?}");
        }
    }

    #[test]
    fn only_the_two_terminals_are_fed_from_the_daemons_grids() {
        assert!(PaneRole::Shell.is_mirrored());
        assert!(PaneRole::Agent.is_mirrored());
        assert!(!PaneRole::Roster.is_mirrored(), "the roster is composed from events, not cells");
        assert!(!PaneRole::Spaces.is_mirrored());
    }

    #[test]
    fn binding_a_mirrored_pane_records_the_daemons_id_for_the_mirror() {
        let mut w = Workbench::new();
        assert_eq!(w.shell_pane(), None);
        assert_eq!(w.agent_pane(), None);
        let (shell, agent) = (PaneId::from_parts(7, 3), PaneId::from_parts(9, 1));
        w.bind_shell(shell);
        w.bind_agent(agent);
        assert_eq!(w.bound_pane(PaneRole::Shell), Some(shell));
        assert_eq!(w.bound_pane(PaneRole::Agent), Some(agent));
        assert_eq!(w.bound_pane(PaneRole::Roster), None, "a list has no pane to mirror");
        assert!(Workbench::role_of(shell).is_none(), "a daemon id is not a role");

        w.unbind_agent();
        assert_eq!(w.agent_pane(), None);
        assert_eq!(w.agent_lease(), LeaseView::Unknown, "and nothing may be typed into it");
    }

    /// The two mirrored panes hold their leases separately: an agent waiting on
    /// you is answerable even while a turn is running in the shell.
    #[test]
    fn the_agent_pane_holds_its_own_lease() {
        let mut w = Workbench::new();
        w.set_lease(LeaseView::Agent);
        w.set_agent_lease(LeaseView::Blocked);
        assert_eq!(w.lease_of(PaneRole::Shell), LeaseView::Agent);
        assert_eq!(w.lease_of(PaneRole::Agent), LeaseView::Blocked);
        assert!(w.lease_of(PaneRole::Agent).could_claim(), "the question can be answered");
        assert!(!w.lease_of(PaneRole::Shell).could_claim(), "the shell is still the agent's");
        assert_eq!(w.lease_of(PaneRole::Spaces), LeaseView::Unknown);
    }
}
