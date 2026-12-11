//! The three-pane terminal: what the panes are and where they go.
//!
//! The manifest has promised "the three-pane terminal" since the pivot and no
//! SPEC in the tree described it. This module is the design, and `SPEC.md` is
//! the argument for it. The short version is that artm exists to surface that
//! an agent is **waiting for you** — the root SPEC calls
//! [`TaskState::AwaitingInput`](artm_core::TaskState::AwaitingInput) "the state
//! the whole product exists to surface" — and a screen that makes you *look*
//! for that has failed at the one thing it is for.
//!
//! So the three panes are, left to right:
//!
//! - [`PaneRole::Roster`] — every run in the session, one line each, sorted so
//!   that whatever is waiting on you is at the top. This is the pane that does
//!   the product's job. It is drawn from events, not from cell content, which
//!   is what makes it cheap enough to be always visible: a monitoring
//!   subscription asks for `RUN | SESSION | NOTIFY | WORKTREE` and gets no
//!   frames at all.
//! - [`PaneRole::Shell`] — the agent's *actual* bash shell, scrollback and all,
//!   under artm-shell's lease. Not a transcript of it and not a copy: the
//!   middle pane attaches you to the shell a run has been working in, so you
//!   can look around before answering it. That is why ownership is a lease and
//!   why this pane can be read-only while a turn is running.
//! - [`PaneRole::Turn`] — what the current turn is: the command the model
//!   asked for, how long it has run, and the state with its confidence. The
//!   pane that answers "what is it doing" without making you read a shell.
//!
//! Geometry comes from artm-session's layout algebra rather than from
//! arithmetic here. That is not ceremony: `LayoutTree`'s computed rects are
//! property-tested to tile their area exactly, and a hand-rolled three-way
//! split is precisely the kind of code that leaves a one-column gap at some
//! width nobody tried. The algebra also means the user's own splits and the
//! client's default layout are the same kind of object, so `pane.split_cols`
//! on the roster behaves like any other split instead of being a special case.
//!
//! ## What is real here and what is not
//!
//! The layout, the roles, the pane identities and the reserved status row are
//! real and tested. The *content* of the roster and turn panes is real and
//! tested — see [`crate::status`]. The shell pane's content comes from the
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

/// Which of the three panes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PaneRole {
    /// Left: every run, sorted by whether it is waiting on you.
    Roster,
    /// Middle: the agent's real shell.
    Shell,
    /// Right: the current turn.
    Turn,
}

impl PaneRole {
    pub const ALL: [Self; 3] = [Self::Roster, Self::Shell, Self::Turn];

    #[must_use]
    pub const fn title(self) -> &'static str {
        match self {
            Self::Roster => "runs",
            Self::Shell => "shell",
            Self::Turn => "turn",
        }
    }

    /// Whether this pane's content comes from the daemon's grids.
    ///
    /// Only the shell does. The other two are composed locally from events,
    /// which is what lets them stay correct while the shell pane is waiting for
    /// a snapshot.
    #[must_use]
    pub const fn is_mirrored(self) -> bool {
        matches!(self, Self::Shell)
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
            Self::Turn => 2,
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

/// Default column weights, out of [`TOTAL_WEIGHT`].
///
/// The shell gets half. The roster is narrow because a run's line is a glyph, a
/// label and a state — it does not need width, it needs to be *present*. The
/// turn pane gets the remainder because a command line is the one thing here
/// that is genuinely long.
pub const DEFAULT_WEIGHTS: [u16; 3] = [220, 500, 280];

/// What [`DEFAULT_WEIGHTS`] sums to.
pub const TOTAL_WEIGHT: u16 = 1000;

/// The narrowest terminal the three-pane layout is honest at.
///
/// Below this the panes are too narrow to read and artm says so instead of
/// drawing three unusable columns. `Error::Unsupported` naming the width is a
/// better answer than a screen the user has to guess at.
pub const MIN_COLS: u16 = 60;

/// The narrowest terminal that leaves anything above the status row.
pub const MIN_ROWS: u16 = 6;

/// The three panes, their layout, and which one has focus.
#[derive(Debug, Clone)]
pub struct Workbench {
    tree: LayoutTree,
    focus: PaneRole,
    /// The daemon-side pane the shell pane is mirroring, once attached.
    shell_pane: Option<PaneId>,
    lease: LeaseView,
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
            Self::Nobody => "idle — press i to take the shell",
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
    /// The default layout: three columns, shell focused.
    ///
    /// The shell has focus because that is where you type when you have come to
    /// answer a question, and making the roster focused would mean every attach
    /// starts with a keystroke that does nothing.
    #[must_use]
    pub fn new() -> Self {
        let children = PaneRole::ALL
            .iter()
            .zip(DEFAULT_WEIGHTS)
            .map(|(role, weight)| Child { tree: LayoutTree::leaf(role.local_id()), weight })
            .collect();
        Self {
            tree: LayoutTree::Split { axis: Axis::Cols, children },
            focus: PaneRole::Shell,
            shell_pane: None,
            lease: LeaseView::default(),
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

    #[must_use]
    pub const fn lease(&self) -> LeaseView {
        self.lease
    }

    pub fn set_lease(&mut self, lease: LeaseView) {
        self.lease = lease;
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

    pub fn focus_role(&mut self, role: PaneRole) {
        self.focus = role;
    }

    /// Move focus along the row.
    ///
    /// Through the layout tree's own `neighbor`, so focus follows geometry
    /// rather than a hard-coded order. The day a user splits the turn pane, `l`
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
                "the three-pane layout needs at least {MIN_COLS}x{MIN_ROWS}; this terminal is \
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
        Ok(self
            .tree
            .rects(area)
            .into_iter()
            .filter_map(|(pane, rect)| Self::role_of(pane).map(|r| (r, rect)))
            .collect())
    }

    /// One role's rect.
    pub fn rect_of(&self, screen: Size, role: PaneRole) -> artm_core::Result<Rect> {
        self.rects(screen)?
            .into_iter()
            .find(|(r, _)| *r == role)
            .map(|(_, rect)| rect)
            .ok_or_else(|| {
                artm_core::Error::Unsupported(format!(
                    "{role:?} is not in this layout, which should be impossible"
                ))
            })
    }

    /// The size the daemon should give the shell pane.
    ///
    /// Sent with `Resize` so the daemon reflows the agent's shell to the width
    /// of the pane it is actually shown in. Getting this wrong is not cosmetic:
    /// the shell's own line wrapping is decided by the size the daemon set, and
    /// a mismatch means the agent's commands wrap somewhere the user cannot
    /// see.
    pub fn shell_size(&self, screen: Size) -> artm_core::Result<Size> {
        let rect = self.rect_of(screen, PaneRole::Shell)?;
        Ok(Size::new(rect.w, rect.h))
    }

    /// Equalize the three columns, as `=` does.
    pub fn equalize(&mut self) {
        self.tree.equalize();
    }

    /// Widen or narrow the focused pane.
    pub fn resize_focus(&mut self, dir: artm_core::Dir, delta: i16) -> bool {
        self.tree.resize(self.focus.local_id(), dir, delta)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use artm_core::Dir;

    const SCREEN: Size = Size::new(120, 40);

    #[test]
    fn the_default_layout_is_three_columns_with_the_shell_in_the_middle() {
        let w = Workbench::new();
        let rects = w.rects(SCREEN).unwrap();
        assert_eq!(rects.len(), 3);
        let xs: Vec<u16> = rects.iter().map(|(_, r)| r.x).collect();
        assert!(xs[0] < xs[1] && xs[1] < xs[2], "the panes must be in roster/shell/turn order");
        assert_eq!(rects[0].0, PaneRole::Roster);
        assert_eq!(rects[1].0, PaneRole::Shell);
        assert_eq!(rects[2].0, PaneRole::Turn);
        assert_eq!(w.focus(), PaneRole::Shell);
    }

    /// The invariant the layout algebra is used *for*: no gaps, no overlaps, no
    /// pane off the edge, at every width — including the awkward ones where a
    /// hand-rolled three-way split drifts.
    #[test]
    fn the_three_panes_tile_the_area_exactly_at_every_width() {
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
                    assert_eq!(r.h, area.h, "every column is full height");
                }
                for pair in rects.windows(2) {
                    assert_eq!(
                        u32::from(pair[0].1.x) + u32::from(pair[0].1.w),
                        u32::from(pair[1].1.x),
                        "a gap or an overlap at {cols} columns"
                    );
                }
            }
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

    /// A terminal too small for three readable columns gets an error naming the
    /// minimum, not three unusable columns.
    #[test]
    fn a_terminal_too_small_for_three_panes_is_refused_with_the_minimum_named() {
        let err = Workbench::new().rects(Size::new(40, 20)).unwrap_err();
        let text = err.to_string();
        assert!(matches!(err, artm_core::Error::Unsupported(_)), "{err:?}");
        assert!(text.contains("60x6"), "{text}");
        assert!(text.contains("40x20"), "the actual size must be named too: {text}");

        assert!(Workbench::new().rects(Size::new(80, 3)).is_err(), "too few rows is also refused");
    }

    #[test]
    fn the_shell_gets_the_widest_column_because_it_is_the_one_you_read() {
        let rects = Workbench::new().rects(SCREEN).unwrap();
        let shell = rects.iter().find(|(r, _)| *r == PaneRole::Shell).unwrap().1;
        for (role, rect) in &rects {
            if *role != PaneRole::Shell {
                assert!(rect.w <= shell.w, "{role:?} is wider than the shell");
            }
        }
    }

    #[test]
    fn the_shell_size_sent_to_the_daemon_is_the_shell_panes_own_rect() {
        let w = Workbench::new();
        let rect = w.rect_of(SCREEN, PaneRole::Shell).unwrap();
        assert_eq!(w.shell_size(SCREEN).unwrap(), Size::new(rect.w, rect.h));
        assert!(
            w.shell_size(SCREEN).unwrap().cols < SCREEN.cols,
            "the agent's shell is narrower than the terminal, and the daemon must be told"
        );
    }

    /// Client-local pane ids must be unable to collide with a daemon's, because
    /// the mirror is keyed by `PaneId` and a collision would route a real
    /// pane's deltas into a locally composed pane.
    #[test]
    fn local_pane_ids_cannot_collide_with_a_daemons() {
        let locals: Vec<PaneId> = PaneRole::ALL.iter().map(|r| r.local_id()).collect();
        for id in &locals {
            assert_eq!(Workbench::role_of(*id).is_some(), true);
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

    #[test]
    fn focus_moves_along_the_row_through_the_layout_tree() {
        let mut w = Workbench::new();
        let (area, _) = Workbench::split_status(SCREEN).unwrap();
        assert!(w.focus_dir(area, Dir::Left));
        assert_eq!(w.focus(), PaneRole::Roster);
        assert!(!w.focus_dir(area, Dir::Left), "there is nothing left of the roster");
        assert!(w.focus_dir(area, Dir::Right));
        assert_eq!(w.focus(), PaneRole::Shell);
        assert!(w.focus_dir(area, Dir::Right));
        assert_eq!(w.focus(), PaneRole::Turn);
        assert!(!w.focus_dir(area, Dir::Right));
        assert!(!w.focus_dir(area, Dir::Up), "the columns are full height");
    }

    #[test]
    fn equalizing_gives_the_three_panes_the_same_width() {
        let mut w = Workbench::new();
        w.equalize();
        let rects = w.rects(Size::new(120, 40)).unwrap();
        let widths: Vec<u16> = rects.iter().map(|(_, r)| r.w).collect();
        assert_eq!(widths, vec![40, 40, 40]);
    }

    #[test]
    fn resizing_the_focused_pane_keeps_the_tiling_exact() {
        let mut w = Workbench::new();
        assert!(w.resize_focus(Dir::Right, 50));
        let rects = w.rects(SCREEN).unwrap();
        let covered: usize = rects.iter().map(|(_, r)| r.w as usize).sum();
        assert_eq!(covered, SCREEN.cols as usize, "a resize must not break the tiling");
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
    fn only_the_shell_pane_is_fed_from_the_daemons_grids() {
        assert!(PaneRole::Shell.is_mirrored());
        assert!(!PaneRole::Roster.is_mirrored(), "the roster is composed from events, not cells");
        assert!(!PaneRole::Turn.is_mirrored());
    }

    #[test]
    fn binding_the_shell_pane_records_the_daemons_id_for_the_mirror() {
        let mut w = Workbench::new();
        assert_eq!(w.shell_pane(), None);
        let real = PaneId::from_parts(7, 3);
        w.bind_shell(real);
        assert_eq!(w.shell_pane(), Some(real));
        assert!(Workbench::role_of(real).is_none(), "a daemon id is not a role");
    }
}
