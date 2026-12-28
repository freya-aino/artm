//! The workbench: what the panes are and where they go.
//!
//! artm exists to surface that an agent is **waiting for you** — the root SPEC
//! calls [`TaskState::AwaitingInput`](artm_core::TaskState::AwaitingInput) "the
//! state the whole product exists to surface" — and a screen that makes you
//! *look* for that has failed at the one thing it is for. This module is the
//! design; `SPEC.md` is the argument for it.
//!
//! Two panes:
//!
//! - [`PaneRole::Tree`] — the sidebar: every project this daemon holds, the
//!   agents in each one with what they are doing, and the attached project's
//!   plain terminals. It is drawn from events rather than from cell content,
//!   which is what makes it cheap enough to be always visible: a monitoring
//!   subscription asks for `RUN | SESSION | NOTIFY | WORKTREE` and gets no
//!   frames at all. See [`crate::tree`].
//! - [`PaneRole::View`] — whatever the sidebar's cursor is on, mirrored from
//!   the daemon's grid: an agent's own screen, its question and its menu, or a
//!   terminal in the project. `<C-Space> n` puts the cursor on the next agent
//!   that wants you, and the view follows.
//!
//! ## Why the shell pane went
//!
//! There were four panes, and the middle two were the agent's `$SHELL` and the
//! waiting agent's own screen, each half the width. The argument for the shell
//! pane was real and is worth keeping in view: it attached you to the shell a
//! run had been working in, so you could look around before answering it. What
//! made it the *centre* of the screen was that a run's bash was the thing you
//! looked at. An agent whose interface is a chat has no `$SHELL` to show beside
//! it, and a harness somebody else wrote has one artm cannot see into at all —
//! so the pane that mattered became the agent's own view, and the shell became
//! one thing in a project you can select. The capability survives as a node in
//! the tree; the dedicated column does not.
//!
//! ## What one mirrored pane buys
//!
//! The hardest constraint in this module is gone with it. The client sends the
//! daemon **one** size per attachment ([`Workbench::view_size`]) and the daemon
//! applies it to the whole session, so two mirrored panes of different widths
//! meant one of them drawing text that wrapped at a width it was not being
//! shown at — which is why they had to be exactly equal, why a horizontal
//! resize had to move the sidebar's boundary and re-halve the rest, and why
//! there was a `halve_main` at all. With one mirrored pane there is one size to
//! send and one boundary to move.
//!
//! Geometry still comes from artm-session's layout algebra rather than from
//! arithmetic here. That is not ceremony: `LayoutTree`'s computed rects are
//! property-tested to tile their area exactly, and the day a user splits the
//! view pane, focus movement still lands where the screen says it should
//! instead of following a hard-coded order.
//!
//! ## What is real here and what is not
//!
//! The layout, the roles, the pane identities and the reserved status row are
//! real and tested. The sidebar's content is real and tested — see
//! [`crate::tree`], [`crate::status`] and [`crate::spaces`]. The shell pane's content comes from the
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

/// Which of the two panes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PaneRole {
    /// The sidebar: projects, their agents, and the attached project's
    /// terminals.
    Tree,
    /// Whatever the sidebar's cursor is on.
    View,
}

impl PaneRole {
    pub const ALL: [Self; 2] = [Self::Tree, Self::View];

    /// What the pane's first row says.
    ///
    /// The sidebar is titled "agents" rather than "projects" because the agents
    /// are what it is for; the projects are how they are grouped.
    #[must_use]
    pub const fn title(self) -> &'static str {
        match self {
            Self::Tree => "agents",
            Self::View => "view",
        }
    }

    /// What the pane's frame is labelled with.
    ///
    /// The sidebar's frame carries artm's wordmark, `▌artm` as artm-agent
    /// draws it, because the multiplexer otherwise never says what program
    /// you are in. [`Self::title`] stays the pane's name in a sentence ("the
    /// agents pane takes no typing"). Plain `artm` where the terminal cannot
    /// draw the bar.
    #[must_use]
    pub const fn frame_title(self, unicode: bool) -> &'static str {
        match (self, unicode) {
            (Self::Tree, true) => "\u{258c}artm",
            (Self::Tree, false) => "artm",
            (Self::View, _) => "view",
        }
    }

    /// Whether this pane's content comes from the daemon's grids.
    ///
    /// Only the view does. The sidebar is composed locally from events, which
    /// is what lets it stay correct while the view is waiting for a snapshot.
    #[must_use]
    pub const fn is_mirrored(self) -> bool {
        matches!(self, Self::View)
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
            Self::Tree => 0,
            Self::View => 1,
        }
    }

    /// This role's client-local pane id.
    #[must_use]
    pub fn local_id(self) -> PaneId {
        PaneId::from_parts(self.slot(), LOCAL_GENERATION)
    }

    /// The same role as a keymap `when` clause spells it.
    ///
    /// Two types for one idea, converted here and nowhere else:
    /// [`artm_config::Focus`] is what a config file can write and `artm-config`
    /// must not know what this client draws, while this enum carries a slot, a
    /// title and a layout. The translation is the one place that could drift,
    /// and `every_pane_role_is_a_focus_a_config_can_name` holds it.
    #[must_use]
    pub const fn focus(self) -> artm_config::Focus {
        match self {
            Self::Tree => artm_config::Focus::Tree,
            Self::View => artm_config::Focus::View,
        }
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

/// Default column weights, out of [`TOTAL_WEIGHT`]: the sidebar, then the view.
///
/// The sidebar takes what a list of names needs and no more. Everything else
/// goes to the pane showing a program's own output, because that is the one
/// whose content was wrapped to the width it was given.
pub const DEFAULT_WEIGHTS: [u16; 2] = [250, 750];

/// What [`DEFAULT_WEIGHTS`] sums to.
pub const TOTAL_WEIGHT: u16 = 1000;

/// The widest the sidebar is allowed to get on its own.
///
/// [`DEFAULT_WEIGHTS`] is a proportion, and a proportion that reads well at 80
/// columns reads badly at 300: a quarter of a very wide terminal is seventy
/// columns of short labels. The sidebar is a tree of names, so past this it
/// stops growing and the view takes the rest.
///
/// A ceiling rather than a fixed width, because the proportion is right where
/// it bites — on a narrow terminal, where a fixed 36 columns would be half the
/// screen. And it yields to the user: a horizontal resize pins the sidebar
/// where they put it ([`Workbench::resize_focus`]), and `=` gives the ceiling
/// back.
pub const MAX_SIDEBAR_COLS: u16 = 36;

/// The narrowest terminal the layout is honest at.
///
/// Below this the panes are too narrow to read and artm says so instead of
/// drawing unusable columns. `Error::Unsupported` naming the width is a better
/// answer than a screen the user has to guess at.
///
/// Sixty-two rather than the sixty it was, and the two columns are the frame's
/// (ADR-0042). The arithmetic is per pane: a frame costs each of the two panes
/// two columns, which is four, and the vertical rule each pane used to give up
/// gives two of them back — sixty plus four minus two. The shared divider means
/// the screen actually carries one column *more* content than that at the
/// minimum, which is the direction to be wrong in.
pub const MIN_COLS: u16 = 62;

/// The shortest terminal the layout is honest at.
///
/// Ten rather than the eight it was: the frame's top and bottom edges are two
/// rows, and the panes are side by side so they are paid for once. The title
/// row each pane used to spend out of its own content is what comes back —
/// which is why ten rows of this layout hold more than eight rows of the
/// previous one did, rather than less.
pub const MIN_ROWS: u16 = 10;

/// The panes, their layout, and which one has focus.
#[derive(Debug, Clone)]
pub struct Workbench {
    tree: LayoutTree,
    focus: PaneRole,
    /// The daemon-side pane the view is mirroring: whatever the sidebar's
    /// cursor is on. `None` when the cursor is on a project, or on nothing,
    /// which is why the view can say what to press rather than leaving the
    /// last pane up.
    view_pane: Option<PaneId>,
    lease: LeaseView,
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
    /// This client holds it and may type.
    Mine,
    /// Another attached client holds it.
    OtherClient,
    /// The agent asked a question and is waiting on an answer.
    ///
    /// Claimable, like [`Self::Nobody`]: the agent is a process reading its
    /// terminal, so answering it is typing. The variant exists because the
    /// header should say *"waiting on you"* rather than *"idle"* — the
    /// difference is what the sidebar exists to surface, and losing it in the
    /// one place the user is about to type would be a strange place to lose it.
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

    /// The status row's words for a pane that will not take typing, or
    /// `None` when typing works -- or claims the pane, which is the same thing
    /// to the person typing.
    #[must_use]
    pub const fn refusal(self) -> Option<&'static str> {
        match self {
            Self::Unknown => Some("read only"),
            Self::OtherClient => Some("read only \u{b7} another client is typing"),
            Self::Nobody | Self::Mine | Self::Blocked => None,
        }
    }

    /// What the shell pane's header says.
    #[must_use]
    pub const fn describe(self) -> &'static str {
        match self {
            Self::Unknown => "lease unknown — artm will not type blind",
            Self::Nobody => "idle — type to take it",
            Self::Mine => "yours",
            Self::OtherClient => "another client is typing — read only",
            Self::Blocked => "waiting on you",
        }
    }
}

impl Default for Workbench {
    fn default() -> Self {
        Self::new()
    }
}

impl Workbench {
    /// The default layout: the sidebar, the view, and the view focused.
    ///
    /// The view has focus because that is where you type when you have come to
    /// answer an agent, and starting on the sidebar would mean every attach
    /// begins with a keystroke that does nothing.
    #[must_use]
    pub fn new() -> Self {
        let children = vec![
            Child { tree: LayoutTree::leaf(PaneRole::Tree.local_id()), weight: DEFAULT_WEIGHTS[0] },
            Child { tree: LayoutTree::leaf(PaneRole::View.local_id()), weight: DEFAULT_WEIGHTS[1] },
        ];
        Self {
            tree: LayoutTree::Split { axis: Axis::Cols, children },
            focus: PaneRole::View,
            view_pane: None,
            lease: LeaseView::default(),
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

    /// The view's lease.
    #[must_use]
    pub const fn lease(&self) -> LeaseView {
        self.lease
    }

    pub fn set_lease(&mut self, lease: LeaseView) {
        self.lease = lease;
    }

    /// One role's lease. The sidebar has nothing to hold, and
    /// [`LeaseView::Unknown`] is the answer that refuses input.
    #[must_use]
    pub const fn lease_of(&self, role: PaneRole) -> LeaseView {
        match role {
            PaneRole::View => self.lease,
            PaneRole::Tree => LeaseView::Unknown,
        }
    }

    /// The daemon-side pane whose grid the view shows.
    #[must_use]
    pub const fn view_pane(&self) -> Option<PaneId> {
        self.view_pane
    }

    /// Point the view at a pane of the attached session.
    pub fn bind_view(&mut self, pane: PaneId) {
        self.view_pane = Some(pane);
    }

    /// Forget which pane the view was showing.
    ///
    /// For a cursor that has moved to a project, or to an agent whose pane has
    /// gone: a mirrored pane bound to an id the session no longer has would
    /// draw the last grid that id ever had, which is a picture of a dead agent
    /// with nothing saying so. The lease goes with it, because a lease is a
    /// claim about a particular pane.
    pub fn unbind_view(&mut self) {
        self.view_pane = None;
        self.lease = LeaseView::Unknown;
    }

    /// The daemon-side pane a mirrored role is showing, if any.
    #[must_use]
    pub const fn bound_pane(&self, role: PaneRole) -> Option<PaneId> {
        match role {
            PaneRole::View => self.view_pane,
            PaneRole::Tree => None,
        }
    }

    pub fn focus_role(&mut self, role: PaneRole) {
        self.focus = role;
    }

    /// Move focus along the row.
    ///
    /// Through the layout tree's own `neighbor`, so focus follows geometry
    /// rather than a hard-coded order. The day a user splits the view, `l`
    /// still lands where the screen says it should.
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
        if total == 0 || children.len() != 2 {
            return Cow::Borrowed(&self.tree);
        }
        let sidebar_cols = u32::from(width) * u32::from(children[0].weight) / total;
        if sidebar_cols <= u32::from(MAX_SIDEBAR_COLS) {
            return Cow::Borrowed(&self.tree);
        }
        // The weight that renders as exactly the ceiling at this width; the
        // view takes the rest, which is all of it.
        let sidebar = u16::try_from(u32::from(MAX_SIDEBAR_COLS) * total / u32::from(width))
            .unwrap_or(children[0].weight)
            .max(1);
        let mut capped = children.clone();
        capped[0].weight = sidebar;
        capped[1].weight = u16::try_from(total).unwrap_or(u16::MAX).saturating_sub(sidebar);
        Cow::Owned(LayoutTree::Split { axis: *axis, children: capped })
    }

    /// The part of a pane's rect its own content is drawn in: **inside the
    /// frame**.
    ///
    /// Each pane is outlined, and the outline is geometry rather than
    /// decoration drawn over the panes: a frame painted on top of composed
    /// content would bleed through on the next frame that did not redraw it,
    /// and a pane that believed it owned the cells its own border is in would
    /// wrap text under the line.
    ///
    /// This replaced a single rule column down each pane's right-hand side.
    /// The rule did the one job a frame also does — a shell line long enough
    /// to fill its pane no longer runs into the first character of the pane
    /// beside it — and nothing else: it could not say which pane had focus, it
    /// could not carry a name, and the pane's first row of content had to be
    /// spent on a title to make up for it. A frame does all three, and the
    /// title row comes back.
    ///
    /// Taken out of the pane rather than carved out of the layout before the
    /// split, which would mean arithmetic alongside the layout algebra and a
    /// `rects` that no longer tiles its area — exactly the property the algebra
    /// is here to keep.
    pub fn content_rect(&self, screen: Size, role: PaneRole) -> artm_core::Result<Rect> {
        Ok(Self::content_of(self.rect_of(screen, role)?))
    }

    /// The rect a pane's frame is drawn on, given the pane's own rect.
    ///
    /// A pane with a neighbour to its left extends one column *into* it, so the
    /// two frames share that column and their corners join instead of standing
    /// `┐┌` beside each other with the user left to decide whether the gap
    /// between them means anything. The panes themselves still tile exactly;
    /// it is only the outlines that overlap, and they overlap on cells neither
    /// pane's content is in.
    #[must_use]
    pub const fn frame_of(rect: Rect) -> Rect {
        if rect.x == 0 || rect.w == 0 {
            return rect;
        }
        Rect::new(rect.x - 1, rect.y, rect.w + 1, rect.h)
    }

    /// The content part of a pane rect: the inside of its frame.
    ///
    /// A pane too small to be framed keeps all of its rect, because such a pane
    /// is drawn without a frame rather than with half of one.
    #[must_use]
    pub const fn content_of(rect: Rect) -> Rect {
        artm_term::Frame::content_of(Self::frame_of(rect))
    }

    /// Every pane and the rect its content occupies.
    pub fn content_rects(&self, screen: Size) -> artm_core::Result<Vec<(PaneRole, Rect)>> {
        Ok(self.rects(screen)?.into_iter().map(|(r, rect)| (r, Self::content_of(rect))).collect())
    }

    /// Every pane and the rect its frame is drawn on.
    ///
    /// Returned as rects rather than drawn here because this module owns the
    /// geometry and [`crate::paint`] owns the cells — and because the frames of
    /// adjacent panes overlap, which is a fact about the layout and not about
    /// the glyphs.
    pub fn frames(&self, screen: Size) -> artm_core::Result<Vec<(PaneRole, Rect)>> {
        Ok(self.rects(screen)?.into_iter().map(|(r, rect)| (r, Self::frame_of(rect))).collect())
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

    /// The size the daemon should give the session.
    ///
    /// Sent with `Resize` so the daemon reflows what is in the pane to the
    /// width it is actually shown at. Getting this wrong is not cosmetic: a
    /// program's line wrapping is decided by the size the daemon set, and a
    /// mismatch means its output wraps somewhere the user cannot see.
    ///
    /// It is the **view's** size, and the daemon applies it to every pane of
    /// the session. That was an awkward fact when there were two mirrored panes
    /// of different content and it is a plain one now: one pane is shown at a
    /// time, and it is shown at the size the daemon was told.
    pub fn view_size(&self, screen: Size) -> artm_core::Result<Size> {
        let rect = self.content_rect(screen, PaneRole::View)?;
        Ok(Size::new(rect.w, rect.h))
    }

    /// Put the layout back, as `=` does.
    ///
    /// Back to [`DEFAULT_WEIGHTS`] rather than to equal halves, which is what
    /// `LayoutTree::equalize` would give: half the screen is far more than a
    /// tree of names needs and far less than a terminal wants. "Equalize" here
    /// means the proportions this layout was designed with, and it hands back
    /// the sidebar's ceiling that a drag had pinned.
    pub fn equalize(&mut self) {
        *self = Self {
            tree: Self::new().tree,
            focus: self.focus,
            view_pane: self.view_pane,
            lease: self.lease,
            sidebar_pinned: false,
        };
    }

    /// Widen or narrow the sidebar.
    ///
    /// Horizontally this moves the one boundary there is, whichever pane has
    /// focus, and pins the sidebar where the user put it. Vertically there is
    /// nothing to move: both panes are full height, and `false` says so rather
    /// than silently doing nothing.
    pub fn resize_focus(&mut self, dir: artm_core::Dir, delta: i16) -> bool {
        use artm_core::Dir;
        match dir {
            Dir::Up | Dir::Down => false,
            Dir::Left | Dir::Right => {
                if !self.tree.resize(PaneRole::Tree.local_id(), dir, delta) {
                    return false;
                }
                // The user has an opinion about the sidebar's width now, and it
                // outranks the ceiling.
                self.sidebar_pinned = true;
                true
            }
        }
    }
}

#[cfg(test)]
mod tests {

    /// Only the leases that refuse a keystroke have words for the status row:
    /// one that claims on the first key is as good as held.
    #[test]
    fn only_a_refusing_lease_has_a_refusal() {
        for (lease, refuses) in [
            (LeaseView::Unknown, true),
            (LeaseView::OtherClient, true),
            (LeaseView::Nobody, false),
            (LeaseView::Mine, false),
            (LeaseView::Blocked, false),
        ] {
            assert_eq!(lease.refusal().is_some(), refuses, "{lease:?}");
            assert_eq!(refuses, !lease.may_type() && !lease.could_claim(), "{lease:?}");
        }
    }
    use super::*;
    use artm_core::Dir;

    const SCREEN: Size = Size::new(120, 40);

    fn at(w: &Workbench, screen: Size, role: PaneRole) -> Rect {
        w.rects(screen).unwrap().into_iter().find(|(r, _)| *r == role).unwrap().1
    }

    /// A `when = { focus = … }` clause is evaluated against this translation,
    /// so a role that mapped to the wrong name — or to nothing — would be a
    /// binding live in the wrong pane. Two types for one idea, and this is the
    /// one place they could drift.
    #[test]
    fn every_pane_role_is_a_focus_a_config_can_name() {
        for role in PaneRole::ALL {
            let focus = role.focus();
            assert!(
                artm_config::keymap::FOCUS_ROLES.contains(&focus.name()),
                "{role:?} maps to {focus:?}, which no config file can write"
            );
            assert_eq!(
                artm_config::Focus::parse(focus.name()).expect("it must parse back"),
                focus,
                "{role:?} must round-trip through the spelling a config file uses"
            );
        }
        assert_eq!(PaneRole::Tree.focus(), artm_config::Focus::Tree);
        assert_eq!(PaneRole::View.focus(), artm_config::Focus::View);
    }

    #[test]
    fn the_default_layout_is_a_sidebar_and_a_view_with_the_view_focused() {
        let w = Workbench::new();
        let rects = w.rects(SCREEN).unwrap();
        assert_eq!(rects.len(), 2);
        let (tree, view) = (at(&w, SCREEN, PaneRole::Tree), at(&w, SCREEN, PaneRole::View));
        assert!(tree.x < view.x, "the sidebar is on the left");
        assert_eq!(tree.y, 0);
        assert_eq!(tree.h, view.h, "both are full height");
        assert!(tree.w < view.w, "a tree of names does not need a terminal's width");
        assert_eq!(w.focus(), PaneRole::View);
    }

    /// The invariant the layout algebra is used *for*: no gaps, no overlaps, no
    /// pane off the edge, at every size.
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
                    assert_eq!(r.h, area.h, "both panes are full height");
                }
            }
        }
    }

    /// Every pane keeps a readable amount of content *inside its frame* at the
    /// smallest size artm agrees to draw. The title no longer comes out of this
    /// budget — it rides the top edge — which is the row [`MIN_ROWS`] went up
    /// by two to buy and gave one of back.
    #[test]
    fn no_pane_is_left_with_a_frame_and_nothing_in_it_at_the_minimum_size() {
        let screen = Size::new(MIN_COLS, MIN_ROWS);
        for (role, rect) in Workbench::new().content_rects(screen).unwrap() {
            assert!(rect.h >= 2, "{role:?} has {} content rows at the minimum size", rect.h);
            assert!(rect.w >= 10, "{role:?} is {} content columns wide", rect.w);
        }
        // The frame's whole cost at the minimum, counted once: three columns
        // (two panes, one shared divider) and two rows.
        let content: usize = Workbench::new()
            .content_rects(screen)
            .unwrap()
            .iter()
            .map(|(_, r)| usize::from(r.w))
            .sum();
        assert_eq!(
            content + 3,
            usize::from(MIN_COLS),
            "two frames sharing a column cost three columns, not four"
        );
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
        assert!(text.contains("62x10"), "{text}");
        assert!(text.contains("40x20"), "the actual size must be named too: {text}");

        assert!(Workbench::new().rects(Size::new(61, 24)).is_err(), "one column short is refused");
        assert!(Workbench::new().rects(Size::new(80, 9)).is_err(), "too few rows is also refused");
        assert!(Workbench::new().rects(Size::new(MIN_COLS, MIN_ROWS)).is_ok(), "and 62x10 is not");
    }

    /// A quarter of a very wide terminal is seventy columns of short labels, so
    /// the sidebar stops growing and the view takes the rest.
    #[test]
    fn the_sidebar_stops_growing_once_it_is_wide_enough_for_its_names() {
        assert!(
            at(&Workbench::new(), Size::new(80, 24), PaneRole::Tree).w < MAX_SIDEBAR_COLS,
            "the proportion still rules a narrow screen"
        );
        for cols in [200u16, 300, 400] {
            let screen = Size::new(cols, 24);
            let w = Workbench::new();
            assert!(
                at(&w, screen, PaneRole::Tree).w <= MAX_SIDEBAR_COLS,
                "the sidebar is {} columns at {cols}",
                at(&w, screen, PaneRole::Tree).w
            );
            let rects = w.rects(screen).unwrap();
            let covered: usize = rects.iter().map(|(_, r)| r.w as usize).sum();
            assert_eq!(covered, cols as usize, "the capped layout still tiles");
        }
    }

    /// The ceiling is artm's opinion and a drag is the user's, so the drag wins
    /// — and `=` hands the opinion back.
    #[test]
    fn resizing_the_sidebar_past_the_ceiling_pins_it_there_until_equalized() {
        let wide = Size::new(300, 24);
        let mut w = Workbench::new();
        assert!(at(&w, wide, PaneRole::Tree).w <= MAX_SIDEBAR_COLS);

        w.focus_role(PaneRole::Tree);
        assert!(w.resize_focus(Dir::Right, 100));
        assert!(
            at(&w, wide, PaneRole::Tree).w > MAX_SIDEBAR_COLS,
            "a deliberate drag is not undone by the ceiling"
        );

        w.equalize();
        assert!(at(&w, wide, PaneRole::Tree).w <= MAX_SIDEBAR_COLS, "`=` puts the ceiling back");
    }

    /// One mirrored pane means one boundary, which is the simplification the
    /// shell pane's removal paid for: there is nothing left to keep equal.
    #[test]
    fn a_resize_moves_the_one_boundary_and_a_vertical_one_says_it_cannot() {
        let mut w = Workbench::new();
        let before = at(&w, SCREEN, PaneRole::Tree).w;
        for focus in PaneRole::ALL {
            let mut w = Workbench::new();
            w.focus_role(focus);
            assert!(w.resize_focus(Dir::Right, 40), "{focus:?} can widen the sidebar");
            assert!(at(&w, SCREEN, PaneRole::Tree).w > before, "{focus:?}");
            let rects = w.rects(SCREEN).unwrap();
            let covered: usize = rects.iter().map(|(_, r)| r.w as usize).sum();
            assert_eq!(covered, SCREEN.cols as usize, "a resize must not break the tiling");
        }
        w.focus_role(PaneRole::View);
        assert!(!w.resize_focus(Dir::Down, 10), "both panes are full height");
        assert!(!w.resize_focus(Dir::Up, 10));
    }

    #[test]
    fn focus_moves_between_the_two_panes_through_the_layout_tree() {
        let mut w = Workbench::new();
        let (area, _) = Workbench::split_status(SCREEN).unwrap();
        assert!(w.focus_dir(area, Dir::Left));
        assert_eq!(w.focus(), PaneRole::Tree);
        assert!(!w.focus_dir(area, Dir::Left), "there is nothing left of the sidebar");
        assert!(w.focus_dir(area, Dir::Right));
        assert_eq!(w.focus(), PaneRole::View);
        assert!(!w.focus_dir(area, Dir::Right));
        assert!(!w.focus_dir(area, Dir::Up), "both panes are full height");
    }

    /// The view's size is what the daemon is told, and it is the content size:
    /// the frame is not the view's to wrap text in. A child that wrapped at a
    /// column inside the frame would wrap where the user cannot see it.
    #[test]
    fn the_size_sent_to_the_daemon_is_the_views_content_rect() {
        let w = Workbench::new();
        let pane = at(&w, SCREEN, PaneRole::View);
        let rect = w.content_rect(SCREEN, PaneRole::View).unwrap();
        assert_eq!(w.view_size(SCREEN).unwrap(), Size::new(rect.w, rect.h));
        // The view shares its left-hand frame column with the sidebar, so the
        // frame costs it one column on the left and one on the right.
        assert_eq!(rect.w + 1, pane.w, "a shared column on the left, its own on the right");
        assert_eq!(rect.h + 2, pane.h, "and a top and a bottom edge");
        assert_eq!(rect.y, pane.y + 1, "the content starts below the top edge");
        assert!(
            w.view_size(SCREEN).unwrap().cols < SCREEN.cols,
            "the sidebar's columns are not the view's, and the daemon must be told"
        );
    }

    /// The frames are what make the panes read as panes, and the one thing that
    /// must never happen is a frame over a neighbour's content. The panes still
    /// tile; it is only their outlines that overlap, and they overlap on cells
    /// no pane's content is in.
    #[test]
    fn every_frame_surrounds_its_own_pane_and_touches_no_panes_content() {
        for cols in MIN_COLS..400u16 {
            let screen = Size::new(cols, 24);
            let w = Workbench::new();
            let frames = w.frames(screen).unwrap();
            assert_eq!(frames.len(), PaneRole::ALL.len(), "one frame per pane at {cols} columns");
            let contents = w.content_rects(screen).unwrap();
            for (owner, f) in &frames {
                let edge_cols = [f.x, f.x + f.w - 1];
                let edge_rows = [f.y, f.y + f.h - 1];
                for (role, c) in &contents {
                    for col in edge_cols {
                        assert!(
                            col < c.x || col >= c.x + c.w,
                            "{owner:?}'s frame column {col} is inside {role:?}'s content {c:?} \
                             at {cols} columns"
                        );
                    }
                    for row in edge_rows {
                        assert!(
                            row < c.y || row >= c.y + c.h,
                            "{owner:?}'s frame row {row} is inside {role:?}'s content {c:?}"
                        );
                    }
                }
            }
            // One edge between the two panes, not two: the sidebar's frame ends
            // on the column the view's frame starts on.
            let tree = frames.iter().find(|(r, _)| *r == PaneRole::Tree).unwrap().1;
            let view = frames.iter().find(|(r, _)| *r == PaneRole::View).unwrap().1;
            assert_eq!(
                tree.x + tree.w - 1,
                view.x,
                "the two frames must share one column at {cols} columns"
            );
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
        for slot in 0..4u32 {
            for generation in 1..4u16 {
                let daemon_id = PaneId::from_parts(slot, generation);
                assert!(
                    !locals.contains(&daemon_id),
                    "{daemon_id:?} is both a daemon id and a local one"
                );
            }
        }
    }

    #[test]
    fn binding_the_view_records_the_daemons_id_for_the_mirror() {
        let mut w = Workbench::new();
        assert_eq!(w.view_pane(), None);
        let real = PaneId::from_parts(7, 3);
        w.bind_view(real);
        assert_eq!(w.bound_pane(PaneRole::View), Some(real));
        assert_eq!(w.bound_pane(PaneRole::Tree), None, "a tree has no pane to mirror");
        assert!(Workbench::role_of(real).is_none(), "a daemon id is not a role");

        w.set_lease(LeaseView::Mine);
        w.unbind_view();
        assert_eq!(w.view_pane(), None);
        assert_eq!(
            w.lease(),
            LeaseView::Unknown,
            "and the lease goes with it: a lease is a claim about one pane"
        );
    }

    // ---- the lease ----

    /// The one that matters: nothing on the wire carries the holder yet, so the
    /// client must refuse to type rather than guess.
    #[test]
    fn an_unknown_lease_refuses_input_rather_than_guessing() {
        let w = Workbench::new();
        assert_eq!(w.lease(), LeaseView::Unknown);
        assert!(!w.lease().may_type(), "artm must not type into a pane it cannot account for");
        assert!(w.lease().describe().contains("unknown"));
        assert_eq!(w.lease_of(PaneRole::Tree), LeaseView::Unknown, "and a list takes no typing");
    }

    #[test]
    fn only_this_clients_own_hold_permits_typing() {
        for lease in
            [LeaseView::Unknown, LeaseView::Nobody, LeaseView::OtherClient, LeaseView::Blocked]
        {
            assert!(!lease.may_type(), "{lease:?} must not permit typing");
        }
        assert!(LeaseView::Mine.may_type());
    }

    /// Blocked is claimable even though the agent is not idle: the agent is a
    /// process reading a terminal, and answering it is typing into it.
    #[test]
    fn a_blocked_run_leaves_its_pane_claimable() {
        assert!(LeaseView::Blocked.could_claim());
        assert!(LeaseView::Nobody.could_claim());
        assert!(!LeaseView::Unknown.could_claim(), "artm will not type blind");
        assert!(!LeaseView::OtherClient.could_claim(), "and will not interleave with a peer");
    }

    #[test]
    fn every_lease_state_has_something_to_say_on_the_status_row() {
        for lease in [
            LeaseView::Unknown,
            LeaseView::Nobody,
            LeaseView::Mine,
            LeaseView::OtherClient,
            LeaseView::Blocked,
        ] {
            assert!(!lease.describe().is_empty(), "{lease:?}");
        }
    }

    #[test]
    fn only_the_view_is_fed_from_the_daemons_grids() {
        assert!(PaneRole::View.is_mirrored());
        assert!(!PaneRole::Tree.is_mirrored(), "the tree is composed from events, not cells");
    }
}
