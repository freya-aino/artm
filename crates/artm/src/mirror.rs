//! Applying what arrives on the wire to a local grid.
//!
//! This module is the gap the root README called the client's second real one:
//! artm-term declared artm-proto and used nothing from it, and nothing anywhere
//! applied an arriving [`GridDelta`] or [`Snapshot`] to anything. ADR-0005
//! (deltas on the wire) and ADR-0013 (two diff stages) were decisions with
//! exactly one half of their implementation.
//!
//! The half that was missing is small, and almost all of its content is
//! *refusals*. Applying a delta is one call into artm-grid; knowing when not to
//! is the work:
//!
//! - **A delta whose `base_seq` is not this grid's `seq` is refused.** A
//!   `GridDelta` is documented as "valid only against the grid state identified
//!   by `base_seq`", and the daemon drops queued deltas under backpressure
//!   precisely so that a stalled client degrades instead of growing the
//!   daemon's memory. So a gap in the sequence is *expected traffic*, not
//!   corruption — and the only correct response is to stop applying and ask for
//!   a snapshot. Applying anyway is how a client's screen silently stops
//!   matching the daemon's, which is the one failure mode the delta design
//!   claims is impossible.
//! - **A delta for an epoch other than the attached one is discarded.** The
//!   epoch increments whenever the daemon rebuilds its view, and a delta that
//!   crossed a layout change describes panes that may no longer be where the
//!   client thinks they are.
//! - **Geometry is not refused.** artm-grid's `apply` clips a row op naming a
//!   row this grid does not have, and that is deliberate: "degrading beats
//!   disconnecting", because the daemon and the client are legitimately
//!   different sizes for one frame on every resize. This module keeps that
//!   tolerance and does not add a size check on top of it.
//!
//! What a caller does with a refusal is send
//! [`ClientMsg::RequestSnapshot`](artm_proto::ClientMsg::RequestSnapshot) for
//! the panes [`Mirror::needing_snapshot`] names. Nothing is drawn from a grid
//! known to be stale in the meantime, because a wrong screen that looks right
//! is worse than a screen that is visibly waiting.
//!
//! ## Scrollback lives here as a window, not as a second history
//!
//! A client that has scrolled back holds a [`ScrollView`]: one window of rows
//! the daemon served, in a grid of its own, drawn in place of the live one. It
//! is deliberately **not** a local scrollback — the daemon keeps the fifty
//! thousand lines and answers bounded requests, which is what stops an attach
//! and now a page-up from costing the history. Three consequences the rest of
//! this module is built around:
//!
//! - The live grid keeps taking deltas while a window is up, so leaving the
//!   window costs no round trip for the live state and the pane is never
//!   behind.
//! - A delta stales the window rather than editing it. A window may straddle
//!   the viewport boundary — a half-page scroll does — so some of its rows were
//!   live when it was served. [`Mirror::needing_scroll_refresh`] is what the
//!   loop reads to ask for it again.
//! - A viewport snapshot never clears a window, because a viewport snapshot is
//!   also what a *resync* carries. Going back to the bottom is a local decision
//!   ([`Mirror::to_bottom`]) taken where the key is pressed.
//!
//! ## And it counts lines, so something can be anchored to one
//!
//! [`PaneMirror::scrolled_lines`] is this client's own count of the rows that
//! have left the pane's live viewport, and `scrolled + r` is therefore the
//! **absolute line** at pane row `r`. The pane's own coordinates cannot serve
//! as an anchor — `region.top` and `region.bot` both shift down by one every
//! time the shell prints a line, so a row index names different text from one
//! frame to the next — and copy mode's cursor has to survive exactly that. See
//! [`ScrollView::top_line`], which is where a window's rows are tied to the
//! frame, and [`copy`](crate::copy), which is the one consumer.
//!
//! The count is taken from the local grid's own scrollback rather than from the
//! wire, because there is nothing on the wire to take it from: the daemon keeps
//! the same number per client (`artmd`'s `ScrollAnchor`) and never sends it. It
//! works because the socket is a stream — a window snapshot is processed after
//! every delta the daemon produced before serving it and before every delta it
//! produced after, so the client's count at the moment a window is adopted is
//! the same clock the daemon measured that window's region in. What it cannot
//! see is a delta that was **dropped**: the rows that scrolled away during a
//! resync gap were never counted here, so the frame slips by that many lines.
//! A cursor then names a line it is not on until the next motion that re-pins
//! it from a served window, which `g g`, `G` and a re-entry to copy mode all
//! do. Counted rather than guessed, and the gap is named rather than papered
//! over.

use std::collections::BTreeMap;

use artm_core::{PaneId, Region, Result, Size};
use artm_grid::{Grid, GridDelta, GridOp, Limits, Snapshot};

/// What happened to a delta.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Applied {
    /// Applied; the local grid now matches the producer's.
    Ok,
    /// Nothing in it. Normal on a frame tick with an idle pane.
    Empty,
    /// The delta's base does not match this grid. Nothing was applied and a
    /// snapshot is now required.
    Diverged { expected: u64, got: u64 },
    /// The delta belongs to a layout epoch this client is not attached to.
    StaleEpoch { attached: u64, got: u64 },
    /// This grid is already known stale and is waiting for its snapshot.
    AwaitingSnapshot,
}

impl Applied {
    /// Whether the local grid changed.
    #[must_use]
    pub const fn changed(self) -> bool {
        matches!(self, Self::Ok)
    }

    /// Whether a snapshot must be requested before drawing this pane again.
    #[must_use]
    pub const fn needs_resync(self) -> bool {
        matches!(self, Self::Diverged { .. } | Self::AwaitingSnapshot)
    }
}

/// A window of a pane's history, held here so it can be drawn.
///
/// The client keeps no scrollback — the daemon holds it and serves windows on
/// request, which is what bounds the cost of an attach — so a scrolled view is
/// exactly one snapshot's worth of rows and nothing more. It lives in a grid of
/// its own rather than being written over the live one: the live grid has to go
/// on accepting deltas while the user reads the past, and overwriting it would
/// mean the next delta applied to history.
#[derive(Debug)]
pub struct ScrollView {
    /// The window, laid out as the pane's own viewport so the compositor can
    /// draw it exactly as it draws a live pane.
    grid: Grid,
    /// The region the daemon actually served, which is how far back this is
    /// and how much there turned out to be.
    region: Region,
    /// Set when the live pane moved underneath this window, cleared when the
    /// window is served again. A scrolled view that has gone stale is still
    /// *drawn*: it was true when it was served and the rows above the live
    /// viewport do not change. What a refresh fixes is the part of the window
    /// that was still live when it was taken.
    stale: bool,
    /// The absolute line this window's first row is, fixed when it was served.
    ///
    /// **Stored rather than derived**, and that is the whole of the anchoring
    /// problem: `region.top` slides down as the pane prints while this window's
    /// *content* stays exactly where it was, so `scrolled + region.top`
    /// recomputed a frame later would name a different line. Taken once, when
    /// the rows arrive, from the count that was true at that moment.
    top_line: i64,
}

impl ScrollView {
    /// How far above the live bottom the top of this window sits.
    #[must_use]
    pub const fn offset(&self) -> i64 {
        -self.region.top
    }

    #[must_use]
    pub const fn region(&self) -> Region {
        self.region
    }

    /// The absolute line of this window's first row. See [`PaneMirror::scrolled_lines`].
    #[must_use]
    pub const fn top_line(&self) -> i64 {
        self.top_line
    }

    /// How many rows were actually served, which is not the pane's height when
    /// the window was clamped at the oldest retained line.
    #[must_use]
    pub fn rows(&self) -> u16 {
        u16::try_from(self.region.rows().max(0)).unwrap_or(u16::MAX)
    }
}

/// One pane's local mirror of a grid the daemon owns.
#[derive(Debug)]
pub struct PaneMirror {
    grid: Grid,
    /// Set when the sequence broke, cleared by a snapshot.
    stale: bool,
    /// Rows the producer has evicted from scrollback, so a gap marker is
    /// honest about there being a gap rather than silently abutting.
    dropped: u64,
    /// True once a snapshot has ever arrived. Before that the grid is blank and
    /// drawing it would claim the pane is empty.
    primed: bool,
    bell: bool,
    /// The window of history this client is looking at, if it has scrolled
    /// back. `None` is the live viewport, which is what almost every pane is.
    scroll: Option<ScrollView>,
    /// Rows this client has watched leave the live viewport. The origin of the
    /// absolute line frame; see the module doc.
    scrolled: u64,
    /// The local grid's archive total at the last count, so `scrolled` is the
    /// sum of increments and therefore monotone — a `restore` leaves the
    /// scrollback alone but a resize need not, and a counter read absolutely
    /// would walk backwards the one time it mattered.
    archived_mark: u64,
    /// Set by [`Self::want_window`] when a scroll into history goes out,
    /// cleared by [`Self::to_bottom`]: whether a window is wanted at all.
    ///
    /// A window still in flight when the user left history — the answer to a
    /// scroll sent a moment earlier — must not put the pane back into
    /// scrollback, or the pane sits frozen on the past with nothing on screen
    /// to say why. The wire carries no request id to match a window to its
    /// scroll, so the client records whether it *wants* one, and drops the
    /// rest.
    window_wanted: bool,
}

impl PaneMirror {
    /// A blank mirror, stale until its first snapshot.
    ///
    /// Stale from birth on purpose: attaching sends `Attach` and *then*
    /// receives snapshots, and a mirror that reported itself fresh in between
    /// would have the client paint an empty pane over whatever the user was
    /// looking at.
    #[must_use]
    pub fn new(size: Size) -> Self {
        Self {
            // Scrollback does not live on the client. The daemon holds it and
            // serves regions on request, which is what bounds attach cost, so
            // the local limit is deliberately tiny rather than a second copy
            // of fifty thousand lines per pane.
            grid: Grid::new(size, Limits::tiny()),
            stale: true,
            dropped: 0,
            primed: false,
            bell: false,
            scroll: None,
            scrolled: 0,
            archived_mark: 0,
            window_wanted: false,
        }
    }

    /// Rows that have left this pane's live viewport since it was first
    /// mirrored.
    ///
    /// The origin of the **absolute line frame**: pane row `r` is absolute line
    /// `scrolled_lines() + r`, so line `n` is the same text however much the
    /// pane has printed since. [`copy`](crate::copy) is the consumer and the
    /// module doc argues for the whole arrangement, including what a dropped
    /// delta costs it.
    #[must_use]
    pub const fn scrolled_lines(&self) -> i64 {
        self.scrolled as i64
    }

    /// The absolute line of the first row of whatever is being **drawn**.
    ///
    /// The window's own anchor when one is up, and the live viewport's top
    /// otherwise, so a caller holding a `visible_grid()` can tie its row zero
    /// to a line without knowing which of the two it got.
    #[must_use]
    pub const fn visible_top_line(&self) -> i64 {
        match &self.scroll {
            Some(v) => v.top_line,
            None => self.scrolled as i64,
        }
    }

    /// How many rows of `visible_grid()` hold content somebody sent.
    #[must_use]
    pub fn visible_rows(&self) -> u16 {
        match &self.scroll {
            Some(v) => v.rows(),
            None => self.grid.size().rows,
        }
    }

    /// Fold however many rows the local grid has archived since the last look
    /// into the absolute frame's origin.
    ///
    /// Increments rather than an absolute read, because `scrolled` has to be
    /// monotone for an anchor to mean anything and the grid's own counters are
    /// only monotone as long as nothing resizes.
    fn count_archived(&mut self) {
        let now = u64::try_from(self.grid.scrollback().len())
            .unwrap_or(u64::MAX)
            .saturating_add(self.grid.scrollback().dropped());
        self.scrolled = self.scrolled.saturating_add(now.saturating_sub(self.archived_mark));
        self.archived_mark = now;
    }

    /// The live grid, whatever the user is currently looking at.
    #[must_use]
    pub const fn grid(&self) -> &Grid {
        &self.grid
    }

    /// The grid that should be **drawn**: the scrolled window if there is one,
    /// the live grid otherwise.
    ///
    /// Two accessors rather than one because the two have different jobs: a
    /// delta is applied to the live grid even while a window is up, and the
    /// window is what the compositor reads. Collapsing them would mean either
    /// drawing the present over the past or applying the pane's next frame to
    /// a page of history.
    #[must_use]
    pub const fn visible_grid(&self) -> &Grid {
        match &self.scroll {
            Some(v) => &v.grid,
            None => &self.grid,
        }
    }

    /// The window of history being drawn, if this pane is scrolled back.
    #[must_use]
    pub const fn scroll_view(&self) -> Option<&ScrollView> {
        self.scroll.as_ref()
    }

    #[must_use]
    pub const fn is_scrolled(&self) -> bool {
        self.scroll.is_some()
    }

    /// Whether the window needs re-asking because the pane moved under it.
    #[must_use]
    pub const fn scroll_is_stale(&self) -> bool {
        match &self.scroll {
            Some(v) => v.stale,
            None => false,
        }
    }

    /// Forget the window and go back to drawing the live grid.
    ///
    /// Done locally, where the decision is made, rather than inferred from the
    /// reply: a viewport snapshot is also what a *resync* carries, and a client
    /// that treated every viewport snapshot as "you are back at the bottom"
    /// would lose the user's place every time a delta was dropped.
    pub fn to_bottom(&mut self) {
        self.scroll = None;
        self.window_wanted = false;
    }

    /// A scroll into history went out, so the window that answers it is
    /// wanted, until [`Self::to_bottom`] says otherwise.
    pub fn want_window(&mut self) {
        self.window_wanted = true;
    }

    /// Whether a window would be adopted if one arrived now: a scroll into
    /// history was asked for and not abandoned since.
    #[must_use]
    pub const fn wants_window(&self) -> bool {
        self.window_wanted
    }

    /// Adopt a window of history the daemon served.
    ///
    /// The window is drawn in the pane's own geometry, so the snapshot's rows
    /// are laid down from row zero: a scrolled view is a viewport-sized slice
    /// of the transcript, not a strip floating in a blank pane. The region is
    /// kept as served — never as asked for — because it is the only honest
    /// answer to "how far back am I, and was there that much?".
    ///
    /// A window nobody wants — one arriving after [`Self::to_bottom`] with no
    /// scroll asked for since — is dropped: it answers a question the user
    /// has stopped asking.
    pub fn apply_window(&mut self, snap: &Snapshot) -> Result<()> {
        if !self.window_wanted {
            return Ok(());
        }
        let mut local = snap.clone();
        local.region = Region {
            top: 0,
            bot: i64::try_from(snap.rows.len()).unwrap_or(0),
            left: snap.region.left,
            right: snap.region.right,
        };
        // Taken from the count as it stands *now*, which is the count that was
        // true when the daemon measured this window's region: the socket is a
        // stream, so every delta produced before it has already been applied
        // and none produced after it has. See the module doc.
        let top_line = self.scrolled as i64 + snap.region.top;
        let view = match self.scroll.take() {
            Some(mut v) => {
                v.grid.restore(&local)?;
                v.region = snap.region;
                v.stale = false;
                v.top_line = top_line;
                v
            }
            None => {
                let mut grid = Grid::new(snap.size, Limits::tiny());
                grid.restore(&local)?;
                ScrollView { grid, region: snap.region, stale: false, top_line }
            }
        };
        self.scroll = Some(view);
        self.dropped = snap.dropped;
        Ok(())
    }

    #[must_use]
    pub const fn is_stale(&self) -> bool {
        self.stale
    }

    /// Whether this pane has ever received authoritative content.
    #[must_use]
    pub const fn is_primed(&self) -> bool {
        self.primed
    }

    #[must_use]
    pub const fn dropped_rows(&self) -> u64 {
        self.dropped
    }

    #[must_use]
    pub fn title(&self) -> &str {
        self.grid.title()
    }

    /// Take the bell flag, so a caller rings once per bell rather than per
    /// frame.
    pub fn take_bell(&mut self) -> bool {
        std::mem::replace(&mut self.bell, false)
    }

    /// Adopt an authoritative snapshot.
    ///
    /// This is the only way out of staleness, and it is total: the grid is
    /// resized to the snapshot's geometry and every row replaced. A snapshot
    /// that arrives while the mirror was perfectly healthy is still applied,
    /// because the daemon only sends one when it has decided the client needs
    /// it.
    pub fn apply_snapshot(&mut self, snap: &Snapshot) -> Result<()> {
        self.grid.restore(snap)?;
        self.stale = false;
        self.primed = true;
        self.dropped = snap.dropped;
        self.count_archived();
        Ok(())
    }

    /// Apply a delta, or say why it was refused.
    pub fn apply_delta(&mut self, delta: &GridDelta) -> Result<Applied> {
        if self.stale {
            return Ok(Applied::AwaitingSnapshot);
        }
        if delta.is_empty() {
            return Ok(Applied::Empty);
        }
        let expected = self.grid.seq();
        if delta.base_seq != expected {
            // Refuse rather than apply. The daemon drops deltas on purpose
            // under backpressure, so this is a routine event with exactly one
            // correct response: resync.
            self.stale = true;
            return Ok(Applied::Diverged { expected, got: delta.base_seq });
        }
        let rang = delta.ops.iter().any(|op| matches!(op, GridOp::Bell));
        self.grid.apply(delta)?;
        self.bell |= rang;
        // Whatever this delta scrolled away is what the absolute frame's origin
        // moves by, so an anchored cursor stays on its text.
        self.count_archived();
        // The live grid moved, so a window taken against the old live rows is
        // no longer the whole truth: a window that straddles the viewport
        // boundary holds rows that were live when it was served and are
        // history now. Marked rather than refreshed here, because a refresh is
        // a request and this type sends nothing.
        if let Some(v) = &mut self.scroll {
            v.stale = true;
        }
        Ok(Applied::Ok)
    }

    /// Resize the local grid because the terminal changed, not because a peer
    /// said so.
    ///
    /// Marks the mirror stale: the daemon is authoritative about geometry and
    /// will answer the `Resize` with a snapshot. Reflowing locally and drawing
    /// the result would show the user one frame of a screen no daemon ever
    /// produced.
    pub fn resize_local(&mut self, size: Size) -> Result<()> {
        self.grid.resize(size, artm_grid::Reflow::Truncate)?;
        self.stale = true;
        self.count_archived();
        // A window is the pane's height, so a resize changes how many rows it
        // should have. Staled rather than dropped: the refresh asks for the
        // view where it already is and gets it back at the new height, which
        // keeps the user's place across a resize instead of snapping them to
        // the bottom for moving a terminal's edge.
        if let Some(v) = &mut self.scroll {
            v.stale = true;
        }
        Ok(())
    }

    /// The region a resync should ask for: this pane's whole viewport.
    #[must_use]
    pub fn resync_region(&self) -> Region {
        Region::viewport(self.grid.size())
    }
}

/// Every pane a client is mirroring, and the epoch they belong to.
#[derive(Debug, Default)]
pub struct Mirror {
    panes: BTreeMap<PaneId, PaneMirror>,
    /// The layout epoch from `Attached`. Deltas for another epoch are dropped.
    epoch: u64,
    focus: Option<PaneId>,
}

impl Mirror {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub const fn epoch(&self) -> u64 {
        self.epoch
    }

    #[must_use]
    pub const fn focus(&self) -> Option<PaneId> {
        self.focus
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.panes.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.panes.is_empty()
    }

    #[must_use]
    pub fn get(&self, pane: PaneId) -> Option<&PaneMirror> {
        self.panes.get(&pane)
    }

    pub fn get_mut(&mut self, pane: PaneId) -> Option<&mut PaneMirror> {
        self.panes.get_mut(&pane)
    }

    pub fn iter(&self) -> impl Iterator<Item = (PaneId, &PaneMirror)> + '_ {
        self.panes.iter().map(|(k, v)| (*k, v))
    }

    /// Start mirroring a pane, or keep the one already there.
    pub fn ensure(&mut self, pane: PaneId, size: Size) -> &mut PaneMirror {
        self.panes.entry(pane).or_insert_with(|| PaneMirror::new(size))
    }

    pub fn forget(&mut self, pane: PaneId) -> Option<PaneMirror> {
        if self.focus == Some(pane) {
            self.focus = None;
        }
        self.panes.remove(&pane)
    }

    /// Adopt the pane set and epoch an `Attached` reply describes.
    ///
    /// Every pane starts stale, which is what makes the following snapshots
    /// load-bearing rather than redundant.
    pub fn attached(&mut self, snapshot: &artm_proto::SessionSnapshot, epoch: u64) {
        self.epoch = epoch;
        self.focus = Some(snapshot.focus);
        let present: Vec<PaneId> = snapshot.panes.iter().map(|p| p.id).collect();
        self.panes.retain(|id, _| present.contains(id));
        for pane in &snapshot.panes {
            let m = self.panes.entry(pane.id).or_insert_with(|| PaneMirror::new(pane.size));
            m.stale = true;
        }
    }

    /// Apply one pane's snapshot.
    pub fn apply_snapshot(&mut self, pane: PaneId, snap: &Snapshot) -> Result<()> {
        self.panes.entry(pane).or_insert_with(|| PaneMirror::new(snap.size)).apply_snapshot(snap)
    }

    /// Apply a snapshot, routing it by what its region says it is.
    ///
    /// **The sign of `region.top` is the discriminator**, and that is the whole
    /// reason scrollback needed no new message: a region above the viewport is
    /// a window of history for this pane's scrolled view, and a region at or
    /// above row zero is authoritative live state for its live grid. One
    /// message, two meanings, told apart by a field that has been signed since
    /// the first commit.
    pub fn apply_any_snapshot(&mut self, pane: PaneId, snap: &Snapshot) -> Result<()> {
        let m = self.panes.entry(pane).or_insert_with(|| PaneMirror::new(snap.size));
        if snap.region.top < 0 { m.apply_window(snap) } else { m.apply_snapshot(snap) }
    }

    /// Stop drawing a pane's history and go back to the live viewport.
    ///
    /// Called where the *decision* is made rather than when the answer arrives,
    /// because the answer — a viewport snapshot — is indistinguishable from a
    /// resync. See [`PaneMirror::to_bottom`].
    pub fn to_bottom(&mut self, pane: PaneId) {
        if let Some(m) = self.panes.get_mut(&pane) {
            m.to_bottom();
        }
    }

    /// A scroll into `pane`'s history went out. See [`PaneMirror::want_window`].
    pub fn want_window(&mut self, pane: PaneId) {
        if let Some(m) = self.panes.get_mut(&pane) {
            m.want_window();
        }
    }

    /// The panes whose scrolled view the live pane has moved underneath.
    ///
    /// What to *send* for them is the caller's: a pane that has gone to the
    /// alternate screen ends its scroll rather than refreshing it, and that
    /// decision needs the loop's socket. See `Attachment::refresh_scrolled`.
    #[must_use]
    pub fn needing_scroll_refresh(&self) -> Vec<PaneId> {
        self.panes.iter().filter(|(_, m)| m.scroll_is_stale()).map(|(id, _)| *id).collect()
    }

    /// Apply a whole `FrameDelta` batch.
    ///
    /// Returns one verdict per pane in the batch, in the order they arrived, so
    /// a caller can tell "nothing changed" from "three panes diverged" without
    /// inspecting the mirror afterwards.
    pub fn apply_frame(
        &mut self,
        epoch: u64,
        panes: &[(PaneId, GridDelta)],
        focus: PaneId,
    ) -> Result<Vec<(PaneId, Applied)>> {
        if epoch != self.epoch {
            return Ok(panes
                .iter()
                .map(|(p, _)| (*p, Applied::StaleEpoch { attached: self.epoch, got: epoch }))
                .collect());
        }
        self.focus = Some(focus);
        let mut out = Vec::with_capacity(panes.len());
        for (pane, delta) in panes {
            // A delta for a pane this client is not mirroring is not an error:
            // the daemon may have created it between `Attached` and now, and
            // the first snapshot will fill it in.
            let Some(m) = self.panes.get_mut(pane) else {
                out.push((*pane, Applied::AwaitingSnapshot));
                continue;
            };
            out.push((*pane, m.apply_delta(delta)?));
        }
        Ok(out)
    }

    /// Dispatch a daemon message that belongs to this mirror.
    ///
    /// Returns `None` for a message that is not about grid content, so a caller
    /// can hand everything it pumped to one place and deal with the remainder.
    pub fn handle(
        &mut self,
        msg: &artm_proto::DaemonMsg,
    ) -> Result<Option<Vec<(PaneId, Applied)>>> {
        use artm_proto::DaemonMsg as M;
        match msg {
            M::Attached { session, epoch } => {
                self.attached(session, *epoch);
                Ok(Some(Vec::new()))
            }
            M::Snapshot { pane, grid } => {
                self.apply_any_snapshot(*pane, grid)?;
                Ok(Some(vec![(*pane, Applied::Ok)]))
            }
            M::FrameDelta { epoch, panes, focus } => {
                self.apply_frame(*epoch, panes, *focus).map(Some)
            }
            M::PaneExit { pane, .. } => {
                // The pane's last content stays on screen: a run that failed is
                // a thing you want to read, not a hole.
                if let Some(m) = self.panes.get_mut(pane) {
                    m.stale = false;
                }
                Ok(Some(Vec::new()))
            }
            M::PaneBell { pane } => {
                if let Some(m) = self.panes.get_mut(pane) {
                    m.bell = true;
                }
                Ok(Some(Vec::new()))
            }
            _ => Ok(None),
        }
    }

    /// Panes that must be resynced, with the region to ask for.
    #[must_use]
    pub fn needing_snapshot(&self) -> Vec<(PaneId, Region)> {
        self.panes.iter().filter(|(_, m)| m.stale).map(|(id, m)| (*id, m.resync_region())).collect()
    }

    /// The requests that resync everything stale.
    ///
    /// Built here rather than at the call site so the gating is in one place:
    /// `RequestSnapshot` needs `SCROLLBACK`, and a client that did not
    /// negotiate it has no way to recover a diverged pane at all — which is
    /// worth knowing, not worth papering over.
    #[must_use]
    pub fn resync_requests(&self) -> Vec<artm_proto::ClientMsg> {
        self.needing_snapshot()
            .into_iter()
            .map(|(pane, region)| artm_proto::ClientMsg::RequestSnapshot { pane, region })
            .collect()
    }

    /// Whether anything at all is drawable.
    #[must_use]
    pub fn any_primed(&self) -> bool {
        self.panes.values().any(PaneMirror::is_primed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use artm_core::{Key, Rect};
    use artm_proto::{DaemonMsg, PaneSummary, SessionSnapshot, SessionSummary};

    const SCREEN: Size = Size::new(40, 8);

    fn pane(n: u32) -> PaneId {
        PaneId::from_parts(n, 1)
    }

    /// A stand-in for the daemon's grid: fed real bytes, so a delta is made the
    /// way the daemon makes one rather than hand-assembled.
    fn producer(size: Size) -> Grid {
        Grid::new(size, Limits::default())
    }

    fn session(panes: &[(PaneId, Size)], focus: PaneId) -> SessionSnapshot {
        SessionSnapshot {
            summary: SessionSummary {
                id: artm_core::SessionId::from_parts(1, 1),
                name: "s".into(),
                workspace: artm_core::WorkspaceId::from_parts(1, 1),
                worktree: None,
                panes: u32::try_from(panes.len()).unwrap(),
                windows: 1,
                attached: 1,
                run_states: Vec::new(),
                created_ms: 0,
                last_activity_ms: 0,
                memory_bytes: 0,
            },
            panes: panes
                .iter()
                .map(|(id, size)| PaneSummary {
                    id: *id,
                    window: artm_core::WindowId::from_parts(1, 1),
                    title: String::new(),
                    size: *size,
                    rect: Rect::new(0, 0, size.cols, size.rows),
                    run: None,
                    state: None,
                    exited: None,
                })
                .collect(),
            focus,
            active_window: artm_core::WindowId::from_parts(1, 1),
        }
    }

    fn text_of(grid: &Grid, row: i64) -> String {
        grid.line_text(row).unwrap_or_default().trim_end().to_owned()
    }

    // ---- the central guarantee ----

    /// The whole point of the module: bytes fed to a daemon-side grid, turned
    /// into a delta, applied here, reproduce the producer's screen.
    #[test]
    fn a_delta_applied_to_a_mirror_reproduces_the_producers_screen() {
        let mut daemon = producer(SCREEN);
        daemon.feed(b"hello\r\nworld\x1b[1mbold\x1b[0m");

        let mut mirror = PaneMirror::new(SCREEN);
        mirror.apply_snapshot(&daemon.snapshot(Region::viewport(SCREEN))).unwrap();
        daemon.feed(b"\r\nmore output");
        let delta = daemon.take_delta();

        assert_eq!(mirror.apply_delta(&delta).unwrap(), Applied::Ok);
        assert_eq!(
            mirror.grid().snapshot(Region::viewport(SCREEN)),
            daemon.snapshot(Region::viewport(SCREEN)),
            "the mirror diverged from the producer after one delta"
        );
    }

    /// A stream of deltas, not just one: the sequence has to chain, because
    /// each delta's `base_seq` is the previous one's result.
    #[test]
    fn a_sequence_of_deltas_chains_without_drift() {
        let mut daemon = producer(SCREEN);
        let mut mirror = PaneMirror::new(SCREEN);
        mirror.apply_snapshot(&daemon.snapshot(Region::viewport(SCREEN))).unwrap();

        for i in 0..20u32 {
            daemon.feed(format!("line {i}\r\n").as_bytes());
            let delta = daemon.take_delta();
            assert_eq!(mirror.apply_delta(&delta).unwrap(), Applied::Ok, "delta {i}");
        }
        // Everything a delta carries, and deliberately not `dropped`.
        //
        // `dropped` counts rows this grid has evicted from its *own*
        // scrollback, and the two sides are built to disagree about it: the
        // daemon's grid retains a configured budget of history, this mirror's
        // is `Limits::tiny()` because scrollback does not live on the client.
        // Charging scrollback for its grapheme arena made that comment true
        // for the first time — before it, a mirror silently held up to one
        // chunk of rows nothing wanted — so a mirror now evicts where a
        // producer does not, and the counter diverges by design. The client's
        // own gap marker comes from `PaneMirror::dropped`, which is set from
        // the daemon's snapshot rather than from this grid.
        let (here, there) = (
            mirror.grid().snapshot(Region::viewport(SCREEN)),
            daemon.snapshot(Region::viewport(SCREEN)),
        );
        assert_eq!(here.rows, there.rows, "twenty chained deltas drifted");
        assert_eq!(here.cursor, there.cursor, "the cursor drifted");
        assert_eq!(here.modes, there.modes, "the modes drifted");
        assert_eq!(here.size, there.size, "the size drifted");
        assert_eq!(here.seq, there.seq, "the sequence drifted");
        assert!(!mirror.is_stale());
    }

    /// The scroll op is why a streaming agent is cheap, and it is also the op
    /// most likely to be applied differently on the two sides.
    #[test]
    fn scrolling_output_arrives_as_a_scroll_and_still_matches() {
        let mut daemon = producer(SCREEN);
        let mut mirror = PaneMirror::new(SCREEN);
        mirror.apply_snapshot(&daemon.snapshot(Region::viewport(SCREEN))).unwrap();

        // More lines than the screen has rows, so the region genuinely scrolls.
        daemon.feed(b"a\r\nb\r\nc\r\nd\r\ne\r\nf\r\ng\r\nh\r\ni\r\nj\r\nk\r\n");
        let delta = daemon.take_delta();
        assert!(
            delta.ops.iter().any(|o| matches!(o, GridOp::ScrollRegion { .. })),
            "this test is only meaningful if the delta actually carries a scroll: {:?}",
            delta.ops
        );
        assert_eq!(mirror.apply_delta(&delta).unwrap(), Applied::Ok);
        assert_eq!(
            mirror.grid().snapshot(Region::viewport(SCREEN)),
            daemon.snapshot(Region::viewport(SCREEN))
        );
    }

    #[test]
    fn a_delta_that_went_through_the_codec_applies_identically() {
        let mut daemon = producer(SCREEN);
        let mut mirror = PaneMirror::new(SCREEN);
        mirror.apply_snapshot(&daemon.snapshot(Region::viewport(SCREEN))).unwrap();
        daemon.feed(b"through the wire\x1b[31m red\x1b[0m");

        // Through the real codec, because postcard's lack of self-description
        // is the half of the wire with teeth.
        let codec = artm_proto::PostcardCodec;
        let mut bytes = Vec::new();
        artm_proto::MessageCodec::encode(&codec, &daemon.take_delta(), &mut bytes).unwrap();
        let delta: GridDelta = artm_proto::MessageCodec::decode(&codec, &bytes).unwrap();

        assert_eq!(mirror.apply_delta(&delta).unwrap(), Applied::Ok);
        assert_eq!(text_of(mirror.grid(), 0), "through the wire red");
    }

    // ---- the refusals ----

    /// The invariant that makes the delta design safe: a gap in the sequence
    /// stops the stream rather than corrupting the screen.
    #[test]
    fn a_delta_whose_base_does_not_match_is_refused_and_asks_for_a_snapshot() {
        let mut daemon = producer(SCREEN);
        let mut mirror = PaneMirror::new(SCREEN);
        mirror.apply_snapshot(&daemon.snapshot(Region::viewport(SCREEN))).unwrap();

        daemon.feed(b"first");
        let first = daemon.take_delta();
        daemon.feed(b"second");
        let second = daemon.take_delta();

        // The daemon dropped `first` under backpressure. `second` must not be
        // applied to a grid that never saw `first`.
        let verdict = mirror.apply_delta(&second).unwrap();
        assert!(
            matches!(verdict, Applied::Diverged { .. }),
            "a delta for the wrong base must be refused, got {verdict:?}"
        );
        assert!(verdict.needs_resync());
        assert!(mirror.is_stale());
        assert_eq!(
            text_of(mirror.grid(), 0),
            "",
            "nothing may have been applied from the refused delta"
        );
        drop(first);
    }

    #[test]
    fn a_stale_mirror_refuses_every_further_delta_until_a_snapshot_arrives() {
        let mut mirror = PaneMirror::new(SCREEN);
        let mut daemon = producer(SCREEN);
        daemon.feed(b"x");
        assert_eq!(
            mirror.apply_delta(&daemon.take_delta()).unwrap(),
            Applied::AwaitingSnapshot,
            "a mirror that has never been snapshotted must not accept a delta"
        );
        assert!(!mirror.is_primed(), "an unprimed pane must not be drawn as empty content");

        let mut daemon = producer(SCREEN);
        daemon.feed(b"authoritative");
        mirror.apply_snapshot(&daemon.snapshot(Region::viewport(SCREEN))).unwrap();
        assert!(mirror.is_primed() && !mirror.is_stale());
        assert_eq!(text_of(mirror.grid(), 0), "authoritative");
    }

    #[test]
    fn an_empty_delta_is_not_an_error_and_does_not_break_the_sequence() {
        let mut daemon = producer(SCREEN);
        let mut mirror = PaneMirror::new(SCREEN);
        mirror.apply_snapshot(&daemon.snapshot(Region::viewport(SCREEN))).unwrap();
        let empty = daemon.take_delta();
        assert!(empty.is_empty(), "an idle grid must produce an empty delta");
        assert_eq!(mirror.apply_delta(&empty).unwrap(), Applied::Empty);
        assert!(!mirror.is_stale(), "an idle tick must not mark a pane stale");

        daemon.feed(b"then this");
        assert_eq!(mirror.apply_delta(&daemon.take_delta()).unwrap(), Applied::Ok);
    }

    /// artm-tests pins this at the grid level; here it is pinned through the
    /// client's own path, because the client is where the resize race actually
    /// happens.
    #[test]
    fn a_delta_for_a_larger_screen_degrades_rather_than_failing() {
        let big = Size::new(60, 10);
        let small = Size::new(10, 3);

        let mut daemon = producer(big);
        let mut mirror = PaneMirror::new(small);
        mirror.apply_snapshot(&daemon.snapshot(Region::viewport(big))).unwrap();
        daemon.feed(b"a line long enough to overflow a narrow client by a wide margin");

        let verdict = mirror.apply_delta(&daemon.take_delta()).unwrap();
        assert_eq!(verdict, Applied::Ok, "an oversized delta must clip, not be refused");
    }

    #[test]
    fn a_snapshot_for_a_larger_screen_is_adopted_rather_than_rejected() {
        let big = Size::new(60, 10);
        let mut daemon = producer(big);
        daemon.feed(b"the daemon is authoritative about geometry");

        let mut mirror = PaneMirror::new(Size::new(10, 3));
        mirror.apply_snapshot(&daemon.snapshot(Region::viewport(big))).unwrap();
        assert!(!mirror.is_stale());
        assert_eq!(text_of(mirror.grid(), 0), "the daemon is authoritative about geometry");
    }

    #[test]
    fn a_local_resize_marks_the_pane_stale_because_the_daemon_decides_geometry() {
        let mut daemon = producer(SCREEN);
        daemon.feed(b"before");
        let mut mirror = PaneMirror::new(SCREEN);
        mirror.apply_snapshot(&daemon.snapshot(Region::viewport(SCREEN))).unwrap();

        mirror.resize_local(Size::new(20, 4)).unwrap();
        assert!(mirror.is_stale(), "a client must not draw a reflow no daemon produced");
        assert_eq!(mirror.resync_region(), Region::viewport(Size::new(20, 4)));
    }

    #[test]
    fn a_bell_is_reported_once_rather_than_on_every_frame() {
        let mut daemon = producer(SCREEN);
        let mut mirror = PaneMirror::new(SCREEN);
        mirror.apply_snapshot(&daemon.snapshot(Region::viewport(SCREEN))).unwrap();
        daemon.feed(b"ding\x07");
        mirror.apply_delta(&daemon.take_delta()).unwrap();
        assert!(mirror.take_bell());
        assert!(!mirror.take_bell(), "the bell must not ring again on the next frame");
    }

    #[test]
    fn the_dropped_row_count_from_a_snapshot_is_kept_so_a_gap_can_be_drawn() {
        let mut daemon = Grid::new(Size::new(10, 2), Limits::tiny());
        // Enough rows to fill a scrollback *chunk*, not merely to pass
        // `Limits::tiny`'s row budget. Eviction is chunk-granular and never
        // drops the newest chunk, so a grid that has scrolled forty lines has
        // dropped nothing however tight its limits are, and this test used to
        // assert against a snapshot whose `dropped` was flatly zero.
        for i in 0..600 {
            daemon.feed(format!("row {i}\r\n").as_bytes());
        }
        let snap = daemon.snapshot(Region::viewport(Size::new(10, 2)));
        assert!(snap.dropped > 0, "this test needs the producer to have evicted rows");
        let mut mirror = PaneMirror::new(Size::new(10, 2));
        mirror.apply_snapshot(&snap).unwrap();
        assert_eq!(mirror.dropped_rows(), snap.dropped);
    }

    // ---- the multi-pane mirror ----

    #[test]
    fn attaching_adopts_the_pane_set_and_leaves_every_pane_stale() {
        let mut m = Mirror::new();
        let s = session(&[(pane(1), SCREEN), (pane(2), SCREEN)], pane(2));
        m.attached(&s, 7);
        assert_eq!(m.epoch(), 7);
        assert_eq!(m.len(), 2);
        assert_eq!(m.focus(), Some(pane(2)));
        assert_eq!(m.needing_snapshot().len(), 2, "attach is followed by snapshots, not preceded");
        assert!(!m.any_primed());
    }

    #[test]
    fn reattaching_forgets_panes_the_daemon_no_longer_has() {
        let mut m = Mirror::new();
        m.attached(&session(&[(pane(1), SCREEN), (pane(2), SCREEN)], pane(1)), 1);
        m.attached(&session(&[(pane(2), SCREEN)], pane(2)), 2);
        assert_eq!(m.len(), 1);
        assert!(m.get(pane(1)).is_none(), "a closed pane must not keep being mirrored");
    }

    /// The epoch exists so a delta that crossed a layout rebuild is not applied
    /// to panes that have moved.
    #[test]
    fn a_frame_delta_from_another_epoch_is_discarded() {
        let mut m = Mirror::new();
        m.attached(&session(&[(pane(1), SCREEN)], pane(1)), 5);
        let mut daemon = producer(SCREEN);
        m.apply_snapshot(pane(1), &daemon.snapshot(Region::viewport(SCREEN))).unwrap();
        daemon.feed(b"from the old epoch");

        let verdicts = m.apply_frame(4, &[(pane(1), daemon.take_delta())], pane(1)).unwrap();
        assert_eq!(verdicts, vec![(pane(1), Applied::StaleEpoch { attached: 5, got: 4 })]);
        assert_eq!(text_of(m.get(pane(1)).unwrap().grid(), 0), "");
        assert!(!m.get(pane(1)).unwrap().is_stale(), "a stale epoch is not a reason to resync");
    }

    #[test]
    fn a_frame_delta_for_a_pane_not_yet_mirrored_waits_for_its_snapshot() {
        let mut m = Mirror::new();
        m.attached(&session(&[(pane(1), SCREEN)], pane(1)), 1);
        let mut daemon = producer(SCREEN);
        daemon.feed(b"new pane");
        let verdicts = m.apply_frame(1, &[(pane(9), daemon.take_delta())], pane(1)).unwrap();
        assert_eq!(verdicts, vec![(pane(9), Applied::AwaitingSnapshot)]);
    }

    #[test]
    fn a_frame_delta_updates_focus_so_the_cursor_follows_the_daemon() {
        let mut m = Mirror::new();
        m.attached(&session(&[(pane(1), SCREEN), (pane(2), SCREEN)], pane(1)), 1);
        let mut daemon = producer(SCREEN);
        m.apply_snapshot(pane(2), &daemon.snapshot(Region::viewport(SCREEN))).unwrap();
        daemon.feed(b"typed here");
        m.apply_frame(1, &[(pane(2), daemon.take_delta())], pane(2)).unwrap();
        assert_eq!(m.focus(), Some(pane(2)));
    }

    /// The end-to-end shape of a real attach: `Attached`, then snapshots, then
    /// deltas — driven through `handle` exactly as the client's loop will.
    #[test]
    fn the_whole_attach_sequence_leaves_every_pane_fresh_and_drawable() {
        let mut m = Mirror::new();
        let mut left = producer(SCREEN);
        let mut right = producer(SCREEN);
        left.feed(b"the roster");
        right.feed(b"the shell");

        let msgs = vec![
            DaemonMsg::Attached {
                session: Box::new(session(&[(pane(1), SCREEN), (pane(2), SCREEN)], pane(2))),
                epoch: 3,
            },
            DaemonMsg::Snapshot {
                pane: pane(1),
                grid: Box::new(left.snapshot(Region::viewport(SCREEN))),
            },
            DaemonMsg::Snapshot {
                pane: pane(2),
                grid: Box::new(right.snapshot(Region::viewport(SCREEN))),
            },
        ];
        for msg in &msgs {
            assert!(m.handle(msg).unwrap().is_some(), "{msg:?} should belong to the mirror");
        }
        assert!(m.needing_snapshot().is_empty(), "snapshots must clear staleness");
        assert!(m.any_primed());

        right.feed(b"\r\n$ ");
        let frame = DaemonMsg::FrameDelta {
            epoch: 3,
            panes: vec![(pane(2), right.take_delta())],
            focus: pane(2),
        };
        let verdicts = m.handle(&frame).unwrap().unwrap();
        assert_eq!(verdicts, vec![(pane(2), Applied::Ok)]);
        assert_eq!(text_of(m.get(pane(2)).unwrap().grid(), 0), "the shell");
        assert_eq!(text_of(m.get(pane(2)).unwrap().grid(), 1), "$");
    }

    #[test]
    fn a_message_that_is_not_about_grid_content_is_left_to_the_caller() {
        let mut m = Mirror::new();
        assert!(m.handle(&DaemonMsg::Detached).unwrap().is_none());
        assert!(m.handle(&DaemonMsg::Pong { token: 1 }).unwrap().is_none());
    }

    #[test]
    fn a_diverged_pane_turns_into_exactly_one_snapshot_request() {
        let mut m = Mirror::new();
        m.attached(&session(&[(pane(1), SCREEN), (pane(2), SCREEN)], pane(1)), 1);
        let mut a = producer(SCREEN);
        let b = producer(SCREEN);
        m.apply_snapshot(pane(1), &a.snapshot(Region::viewport(SCREEN))).unwrap();
        m.apply_snapshot(pane(2), &b.snapshot(Region::viewport(SCREEN))).unwrap();
        assert!(m.resync_requests().is_empty());

        a.feed(b"lost");
        let _dropped = a.take_delta();
        a.feed(b"arrived");
        m.apply_frame(1, &[(pane(1), a.take_delta())], pane(1)).unwrap();

        let reqs = m.resync_requests();
        assert_eq!(reqs.len(), 1, "only the diverged pane needs resyncing");
        match &reqs[0] {
            artm_proto::ClientMsg::RequestSnapshot { pane, region } => {
                assert_eq!(*pane, PaneId::from_parts(1, 1));
                assert_eq!(*region, Region::viewport(SCREEN));
            }
            other => panic!("expected RequestSnapshot, got {other:?}"),
        }
    }

    #[test]
    fn a_pane_that_exited_keeps_its_last_screen_rather_than_going_blank() {
        let mut m = Mirror::new();
        m.attached(&session(&[(pane(1), SCREEN)], pane(1)), 1);
        let mut daemon = producer(SCREEN);
        daemon.feed(b"error: the build failed");
        m.apply_snapshot(pane(1), &daemon.snapshot(Region::viewport(SCREEN))).unwrap();
        m.handle(&DaemonMsg::PaneExit { pane: pane(1), code: Some(1), signal: None }).unwrap();
        assert_eq!(text_of(m.get(pane(1)).unwrap().grid(), 0), "error: the build failed");
        assert!(m.needing_snapshot().is_empty(), "an exited pane does not need resyncing");
    }

    #[test]
    fn a_pane_bell_reaches_the_pane_it_names() {
        let mut m = Mirror::new();
        m.attached(&session(&[(pane(1), SCREEN)], pane(1)), 1);
        m.handle(&DaemonMsg::PaneBell { pane: pane(1) }).unwrap();
        assert!(m.get_mut(pane(1)).unwrap().take_bell());
    }

    // ---- windows of history ----

    /// A mirror with one pane and a producer that has printed `lines` lines,
    /// so there is history on the daemon's side to ask for.
    fn with_history(lines: usize) -> (Mirror, Grid) {
        let mut m = Mirror::new();
        m.attached(&session(&[(pane(1), SCREEN)], pane(1)), 1);
        let mut daemon = producer(SCREEN);
        for i in 0..lines {
            daemon.feed(format!("line {i}\r\n").as_bytes());
        }
        m.apply_snapshot(pane(1), &daemon.snapshot(Region::viewport(SCREEN))).unwrap();
        // The client has asked to scroll: every test here is about the window
        // that answers it.
        m.want_window(pane(1));
        (m, daemon)
    }

    /// Apply the damage a fixture's own setup produced, so what a test measures
    /// afterwards is what the test did.
    ///
    /// `with_history` feeds the producer before the client's first snapshot and
    /// never takes a delta, so the first delta out of it carries sixty lines of
    /// accumulated scrolling. Leaving it in the measurement would have the
    /// absolute frame jump by a screenful on the first assertion.
    fn drain(m: &mut Mirror, daemon: &mut Grid) {
        m.apply_frame(1, &[(pane(1), daemon.take_delta())], pane(1)).unwrap();
    }

    fn window(daemon: &Grid, back: i64) -> Snapshot {
        let rows = i64::from(SCREEN.rows);
        daemon.snapshot_window(
            Region { top: -back, bot: rows - back, left: 0, right: SCREEN.cols },
            SCREEN.rows,
        )
    }

    /// The client half of gap 3: a window of history is held and drawn in
    /// place of the live pane, while the live pane goes on being correct
    /// underneath it.
    #[test]
    fn a_window_of_history_is_drawn_instead_of_the_live_pane() {
        let (mut m, daemon) = with_history(60);
        m.handle(&DaemonMsg::Snapshot { pane: pane(1), grid: Box::new(window(&daemon, 8)) })
            .unwrap();

        let p = m.get(pane(1)).unwrap();
        assert!(p.is_scrolled());
        assert_eq!(p.scroll_view().unwrap().offset(), 8, "eight rows above the live bottom");
        assert_eq!(
            text_of(p.visible_grid(), 0),
            daemon.line_text(-8).unwrap_or_default().trim_end(),
            "the drawn grid's first row is the line the window starts at"
        );
        assert_eq!(
            text_of(p.grid(), 0),
            daemon.line_text(0).unwrap_or_default().trim_end(),
            "and the live grid is untouched, so leaving the window costs no round trip"
        );
    }

    /// A resync is a fact about the live rows. If a viewport snapshot cleared
    /// the window, a dropped delta would silently throw the user back to the
    /// bottom in the middle of reading something.
    #[test]
    fn a_viewport_snapshot_does_not_put_a_scrolled_client_back_at_the_bottom() {
        let (mut m, mut daemon) = with_history(60);
        m.handle(&DaemonMsg::Snapshot { pane: pane(1), grid: Box::new(window(&daemon, 8)) })
            .unwrap();
        daemon.feed(b"\r\nmore output");
        m.handle(&DaemonMsg::Snapshot {
            pane: pane(1),
            grid: Box::new(daemon.snapshot(Region::viewport(SCREEN))),
        })
        .unwrap();
        assert!(m.get(pane(1)).unwrap().is_scrolled(), "the user's place survives a resync");
        assert!(!m.get(pane(1)).unwrap().is_stale(), "and the live grid was still refreshed");
    }

    /// A pane printing under a window stales it, and the refresh asks for
    /// "where I already am" rather than naming a row the client would have to
    /// compute — the daemon holds the position, so only it can be right.
    #[test]
    fn a_delta_under_a_window_stales_it_and_the_refresh_asks_for_the_same_place() {
        let (mut m, mut daemon) = with_history(60);
        m.handle(&DaemonMsg::Snapshot { pane: pane(1), grid: Box::new(window(&daemon, 8)) })
            .unwrap();
        assert!(m.needing_scroll_refresh().is_empty(), "a fresh window needs nothing");

        daemon.feed(b"\r\nand more");
        let verdicts = m.apply_frame(1, &[(pane(1), daemon.take_delta())], pane(1)).unwrap();
        assert_eq!(verdicts, vec![(pane(1), Applied::Ok)], "the delta must land, not diverge");

        assert!(m.get(pane(1)).unwrap().scroll_is_stale());
        assert!(m.get(pane(1)).unwrap().is_scrolled(), "stale is not gone: it is still drawn");
        assert_eq!(m.needing_scroll_refresh(), vec![pane(1)]);

        m.handle(&DaemonMsg::Snapshot { pane: pane(1), grid: Box::new(window(&daemon, 8)) })
            .unwrap();
        assert!(m.needing_scroll_refresh().is_empty(), "and the answer settles it");
    }

    #[test]
    fn going_back_to_the_bottom_is_a_local_decision_and_takes_effect_at_once() {
        let (mut m, daemon) = with_history(60);
        m.handle(&DaemonMsg::Snapshot { pane: pane(1), grid: Box::new(window(&daemon, 8)) })
            .unwrap();
        m.to_bottom(pane(1));
        assert!(!m.get(pane(1)).unwrap().is_scrolled());
        assert!(m.needing_scroll_refresh().is_empty());
    }

    /// A window still in flight when the user went back to the bottom answers
    /// a scroll they have abandoned. Adopting it put the pane back into
    /// history and left it frozen there.
    #[test]
    fn a_window_arriving_after_the_user_went_to_the_bottom_is_dropped() {
        let (mut m, daemon) = with_history(60);
        m.to_bottom(pane(1));
        m.handle(&DaemonMsg::Snapshot { pane: pane(1), grid: Box::new(window(&daemon, 8)) })
            .unwrap();
        assert!(!m.get(pane(1)).unwrap().is_scrolled(), "the late window must not be adopted");

        // Asking again is what makes the next window wanted.
        m.want_window(pane(1));
        m.handle(&DaemonMsg::Snapshot { pane: pane(1), grid: Box::new(window(&daemon, 8)) })
            .unwrap();
        assert!(m.get(pane(1)).unwrap().is_scrolled());
    }

    // ---- the absolute line frame ----

    /// The frame copy mode's cursor is anchored in. If this regresses, a cursor
    /// parked on a line of output moves onto a different line every time the
    /// shell prints, without anybody having pressed a key.
    #[test]
    fn a_window_keeps_the_absolute_line_it_was_served_at_while_the_pane_prints() {
        let (mut m, mut daemon) = with_history(60);
        drain(&mut m, &mut daemon);
        m.handle(&DaemonMsg::Snapshot { pane: pane(1), grid: Box::new(window(&daemon, 8)) })
            .unwrap();
        let before = m.get(pane(1)).unwrap().scroll_view().unwrap().top_line();
        let origin = m.get(pane(1)).unwrap().scrolled_lines();

        // Three more lines print. The window's rows did not change; its pane
        // coordinates did, by exactly three.
        daemon.feed(b"a\r\nb\r\nc\r\n");
        m.apply_frame(1, &[(pane(1), daemon.take_delta())], pane(1)).unwrap();

        let p = m.get(pane(1)).unwrap();
        assert_eq!(
            p.scroll_view().unwrap().top_line(),
            before,
            "the window's content did not move, so its anchor must not have"
        );
        assert_eq!(
            p.scrolled_lines(),
            origin + 3,
            "three lines left the viewport, so the frame's origin moved by three"
        );
        // Which is the whole point: the same absolute line is still that row.
        assert_eq!(p.visible_top_line(), before);
    }

    /// The other half: a refresh re-serves the same content at new pane
    /// coordinates, and the anchor has to come out the same.
    #[test]
    fn a_cursor_survives_a_refresh_of_the_window_underneath_it() {
        let (mut m, mut daemon) = with_history(60);
        drain(&mut m, &mut daemon);
        m.handle(&DaemonMsg::Snapshot { pane: pane(1), grid: Box::new(window(&daemon, 8)) })
            .unwrap();
        let p = m.get(pane(1)).unwrap();
        let anchored = p.scroll_view().unwrap().top_line() + 2;
        let text = p.visible_grid().line_text(2).unwrap_or_default();

        // The pane prints two lines and the window is asked for again at the
        // place it already was, which is two rows further back in pane
        // coordinates.
        daemon.feed(b"x\r\ny\r\n");
        m.apply_frame(1, &[(pane(1), daemon.take_delta())], pane(1)).unwrap();
        m.handle(&DaemonMsg::Snapshot { pane: pane(1), grid: Box::new(window(&daemon, 10)) })
            .unwrap();

        let p = m.get(pane(1)).unwrap();
        let view = p.scroll_view().unwrap();
        assert_eq!(view.top_line(), p.visible_top_line());
        let row = anchored - view.top_line();
        assert_eq!(
            p.visible_grid().line_text(row).unwrap_or_default(),
            text,
            "the line the cursor was anchored to must still hold the same text"
        );
    }

    /// A pane that has printed a window's worth has carried the old rows out of
    /// the window, and a cursor anchored to one of them is off the screen
    /// rather than quietly somewhere else.
    #[test]
    fn a_cursor_below_the_window_has_fallen_off_the_history() {
        let (mut m, daemon) = with_history(60);
        m.handle(&DaemonMsg::Snapshot { pane: pane(1), grid: Box::new(window(&daemon, 8)) })
            .unwrap();
        let anchored = m.get(pane(1)).unwrap().scroll_view().unwrap().top_line();

        // The view goes to the newest window there is; the anchored line is
        // older than its first row.
        m.handle(&DaemonMsg::Snapshot { pane: pane(1), grid: Box::new(window(&daemon, 1)) })
            .unwrap();
        let view = m.get(pane(1)).unwrap().scroll_view().unwrap();
        assert!(
            anchored < view.top_line(),
            "the anchor is above the window now: {anchored} < {}",
            view.top_line()
        );
    }

    #[test]
    fn a_live_pane_reports_the_frame_the_viewport_sits_in() {
        let (mut m, mut daemon) = with_history(0);
        assert_eq!(m.get(pane(1)).unwrap().visible_top_line(), 0, "nothing has scrolled yet");
        for i in 0..12 {
            daemon.feed(format!("row {i}\r\n").as_bytes());
        }
        m.apply_frame(1, &[(pane(1), daemon.take_delta())], pane(1)).unwrap();
        let p = m.get(pane(1)).unwrap();
        assert!(p.scrolled_lines() > 0, "a screenful of output scrolled rows away");
        assert_eq!(p.visible_top_line(), p.scrolled_lines());
        assert_eq!(p.visible_rows(), SCREEN.rows);
    }

    #[test]
    fn forgetting_the_focused_pane_clears_the_focus() {
        let mut m = Mirror::new();
        m.attached(&session(&[(pane(1), SCREEN)], pane(1)), 1);
        assert_eq!(m.focus(), Some(pane(1)));
        m.forget(pane(1));
        assert_eq!(m.focus(), None);
        assert!(m.is_empty());
    }
}
