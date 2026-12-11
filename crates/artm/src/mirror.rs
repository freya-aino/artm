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
        }
    }

    #[must_use]
    pub const fn grid(&self) -> &Grid {
        &self.grid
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
            return Ok(panes.iter().map(|(p, _)| (*p, Applied::StaleEpoch {
                attached: self.epoch,
                got: epoch,
            })).collect());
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
    pub fn handle(&mut self, msg: &artm_proto::DaemonMsg) -> Result<Option<Vec<(PaneId, Applied)>>> {
        use artm_proto::DaemonMsg as M;
        match msg {
            M::Attached { session, epoch } => {
                self.attached(session, *epoch);
                Ok(Some(Vec::new()))
            }
            M::Snapshot { pane, grid } => {
                self.apply_snapshot(*pane, grid)?;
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
        self.panes
            .iter()
            .filter(|(_, m)| m.stale)
            .map(|(id, m)| (*id, m.resync_region()))
            .collect()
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
        assert_eq!(
            mirror.grid().snapshot(Region::viewport(SCREEN)),
            daemon.snapshot(Region::viewport(SCREEN)),
            "twenty chained deltas drifted"
        );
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
