//! What one client's mirror holds, and what it has not been told yet.
//!
//! ## Commit on send, not on compute
//!
//! A [`GridDelta`] is valid only against the grid state its `base_seq` names,
//! and `artm`'s mirror refuses one whose `base_seq` is not its own `seq`. So
//! the question "which delta may this client be sent" is really "where is this
//! client's baseline", and the daemon used to have no answer: the baseline was
//! the pane's own `Grid::seq`, advanced by `take_delta` once per tick for
//! everybody at once. A client that could not be handed that frame had no way
//! back other than a snapshot — which is to say artm answered a slow client by
//! sending it *more* bytes than the frame it could not take.
//!
//! This type is the answer instead. Each client has its own baseline per pane,
//! and **the baseline advances only when a frame has been accepted for
//! sending** ([`ClientFrames::committed`]). A frame that could not be queued
//! leaves the baseline exactly where it was, so the ops stay pending and the
//! next frame this client receives is a correct delta from the last frame it
//! really has. A slow client is therefore *coalesced*: it misses intermediate
//! frames and every frame it gets applies cleanly. Nothing is resynced for
//! being slow.
//!
//! The refusal path is deliberately **nothing at all** — there is no
//! `refused()` method to call, because leaving the state alone is the whole
//! behaviour, and a path that has no code cannot have a bug in it.
//!
//! ## Why merging ops is sound, and where it stops
//!
//! Applying delta *A* then delta *B* and applying `A.ops ++ B.ops` are the same
//! thing: `Grid::apply` is a fold over ops with no state but the grid. So two
//! consecutive frames coalesce by concatenation, with the earlier frame's
//! `base_seq` kept — which is the client's baseline, which is what it is
//! waiting at.
//!
//! Concatenation alone would be a memory leak wearing a correctness argument: a
//! pane producing 100 MB/s with a client that never drains would grow this
//! struct without bound, and "a stalled client must never grow the daemon's
//! memory" is the requirement the whole backpressure design exists for. So the
//! accumulation is capped at [`PENDING_WEIGHT_MAX`], and beyond it the pending
//! ops are thrown away and the pane is marked for a **repaint**: a delta
//! carrying every row of the current viewport, built by [`repaint`].
//!
//! A repaint is valid from *any* baseline — it clears the screen and writes it
//! — so it is still a delta from this client's own `base_seq`, still travels on
//! the render lane, and is still applied rather than refused by the mirror.
//! That is the difference from a resync, and it is not a word game: a resync is
//! a `Snapshot`, which resets the client's sequence, cannot be coalesced with
//! anything, and is the message a client asks for when it has decided its
//! mirror is wrong. A client that is merely behind never needs one.
//!
//! What a client's lag therefore costs the daemon is bounded by its screen,
//! not by how long it was away.

use std::collections::BTreeMap;

use artm_core::{PaneId, Region, Size};
use artm_grid::{Grid, GridDelta, GridOp};

/// How many bytes of pending ops one pane may accumulate for one client before
/// they are discarded in favour of repainting that pane's viewport.
///
/// The bound exists so that a client's lag costs a screen and not a stream;
/// the particular number is chosen as "comfortably more than a screen of a
/// large pane, comfortably less than anything worth calling a buffer". A
/// 400×100 pane repaints for roughly 160 KiB by [`GridDelta::weight`]'s
/// reckoning, so 256 KiB lets an ordinary burst coalesce op-by-op — which is
/// cheaper and exact — while a client that has been away for a second gets one
/// repaint instead of a second of history.
pub const PENDING_WEIGHT_MAX: usize = 256 * 1024;

/// One pane, as one client holds it.
#[derive(Debug, Clone, Default)]
struct PaneFrames {
    /// The `seq` this client's mirror of the pane is at. `None` until the
    /// first frame or snapshot establishes one.
    baseline: Option<u64>,
    /// Ops computed for this client and not yet accepted for sending.
    pending: Vec<GridOp>,
    /// Set when the pending ops were discarded for exceeding
    /// [`PENDING_WEIGHT_MAX`]: this pane owes a repaint rather than a replay.
    repaint: bool,
}

impl PaneFrames {
    fn owes_anything(&self) -> bool {
        self.repaint || !self.pending.is_empty()
    }
}

/// Every pane this client is behind on, and where its mirror stands.
#[derive(Debug, Clone, Default)]
pub struct ClientFrames {
    panes: BTreeMap<PaneId, PaneFrames>,
    /// The focus the last staged frame carried, which is what a frame built
    /// from pending ops reports.
    focus: Option<PaneId>,
}

impl ClientFrames {
    /// Add a pane's freshly computed delta to what this client is owed.
    ///
    /// The delta is the *pane's*, computed once per tick for every client, so
    /// its own `base_seq` is the producing grid's and is used only to seed a
    /// baseline that nothing has established yet — which is exactly the
    /// behaviour artm had before per-client baselines existed, for the one case
    /// where there is nothing better to say.
    pub fn stage(&mut self, pane: PaneId, delta: &GridDelta) {
        if delta.is_empty() {
            return;
        }
        let entry = self.panes.entry(pane).or_default();
        if entry.baseline.is_none() {
            entry.baseline = Some(delta.base_seq);
        }
        if entry.repaint {
            // Already owed in full; replaying ops on top of a repaint would be
            // paying twice for the same screen.
            return;
        }
        entry.pending.extend_from_slice(&delta.ops);
        let weight = GridDelta { base_seq: 0, ops: std::mem::take(&mut entry.pending) };
        if weight.weight() > PENDING_WEIGHT_MAX {
            entry.repaint = true;
        } else {
            entry.pending = weight.ops;
        }
    }

    /// Record which pane the session is focused on, for a frame built later.
    pub fn note_focus(&mut self, focus: PaneId) {
        self.focus = Some(focus);
    }

    /// Whether this client is owed a frame at all.
    #[must_use]
    pub fn owes_frame(&self) -> bool {
        self.panes.values().any(PaneFrames::owes_anything)
    }

    /// The frame this client is owed, as a delta from *its* baseline.
    ///
    /// `grid_of` supplies the live grid for a pane that owes a repaint; a pane
    /// it cannot answer for is left out, because a pane that has gone is not a
    /// pane whose screen anybody is waiting for.
    ///
    /// Nothing is consumed: the pending ops and the baselines survive until
    /// [`Self::committed`] says the frame was accepted. That split is this
    /// module's reason for existing.
    pub fn frame<'g>(
        &self,
        grid_of: impl Fn(PaneId) -> Option<&'g Grid>,
    ) -> Option<(Vec<(PaneId, GridDelta)>, PaneId)> {
        let focus = self.focus?;
        let mut panes = Vec::new();
        for (id, p) in &self.panes {
            if !p.owes_anything() {
                continue;
            }
            let base_seq = p.baseline.unwrap_or(0);
            if p.repaint {
                let Some(grid) = grid_of(*id) else { continue };
                panes.push((*id, repaint(grid, base_seq)));
            } else {
                panes.push((*id, GridDelta { base_seq, ops: p.pending.clone() }));
            }
        }
        if panes.is_empty() { None } else { Some((panes, focus)) }
    }

    /// Adopt a frame that has been accepted for sending.
    ///
    /// Each pane's baseline advances by exactly one, because that is what
    /// `Grid::apply` does to the receiving mirror's `seq`, and what it was owed
    /// is now paid.
    pub fn committed(&mut self, panes: &[PaneId]) {
        for id in panes {
            if let Some(p) = self.panes.get_mut(id) {
                p.pending.clear();
                p.repaint = false;
                p.baseline = Some(p.baseline.unwrap_or(0).saturating_add(1));
            }
        }
    }

    /// Adopt a snapshot that has been accepted for sending.
    ///
    /// A snapshot is authoritative, so it *replaces* the baseline rather than
    /// advancing it, and whatever was pending for that pane is a description of
    /// a screen the client is about to be given outright.
    pub fn snapshotted(&mut self, pane: PaneId, seq: u64) {
        let entry = self.panes.entry(pane).or_default();
        entry.baseline = Some(seq);
        entry.pending.clear();
        entry.repaint = false;
    }

    /// Forget a pane, which has gone.
    pub fn forget(&mut self, pane: PaneId) {
        self.panes.remove(&pane);
    }

    /// Forget everything, which is what a detach means.
    pub fn clear(&mut self) {
        self.panes.clear();
        self.focus = None;
    }

    /// This client's baseline for a pane, for tests and for the log.
    #[must_use]
    pub fn baseline(&self, pane: PaneId) -> Option<u64> {
        self.panes.get(&pane).and_then(|p| p.baseline)
    }
}

/// Every row of a grid's viewport as a delta from `base_seq`.
///
/// The ops are what `Grid::take_delta` emits when damage says the whole pane
/// changed — `ClearAll`, then each non-empty row — which is what makes this
/// valid from any baseline at all: it does not describe a change, it describes
/// the screen. `Modes` and `Title` go unconditionally rather than on damage,
/// because the client this is built for has demonstrably missed frames and
/// there is no record of which.
#[must_use]
pub fn repaint(grid: &Grid, base_seq: u64) -> GridDelta {
    let size: Size = grid.size();
    let snap = grid.snapshot(Region::viewport(size));
    let mut ops = vec![GridOp::ClearAll];
    for (i, row) in snap.rows.iter().enumerate() {
        if row.runs.is_empty() {
            continue;
        }
        let Ok(r) = u16::try_from(i) else { break };
        ops.push(GridOp::Row { row: r, col: 0, runs: row.runs.clone() });
    }
    ops.push(GridOp::Modes(snap.modes));
    ops.push(GridOp::Title(snap.title.clone()));
    ops.push(GridOp::Cursor(snap.cursor));
    GridDelta { base_seq, ops }
}

#[cfg(test)]
mod tests {
    use super::*;
    use artm_core::Key as _;

    fn pane() -> PaneId {
        PaneId::from_parts(0, 1)
    }

    fn grid(text: &str) -> Grid {
        let mut g = Grid::with_size(Size::new(20, 4));
        g.feed(text.as_bytes());
        g
    }

    /// The property the whole module exists for: a frame that was not accepted
    /// leaves the baseline alone, so the *next* frame is a delta from what the
    /// client actually has rather than from what the daemon wished it had.
    #[test]
    fn a_frame_that_was_not_committed_leaves_the_baseline_and_the_ops_alone() {
        let mut f = ClientFrames::default();
        f.note_focus(pane());
        let mut g = grid("one");
        f.stage(pane(), &g.take_delta());
        let (first, _) = f.frame(|_| Some(&g)).expect("a frame is owed");
        assert_eq!(first[0].1.base_seq, 0, "the client's mirror is at zero");

        // The send was refused, which is not a method call: nothing happens.
        g.feed(b"two");
        f.stage(pane(), &g.take_delta());
        let (second, _) = f.frame(|_| Some(&g)).expect("still owed");
        assert_eq!(second[0].1.base_seq, 0, "the baseline did not move");
        assert!(
            second[0].1.ops.len() > first[0].1.ops.len(),
            "and the missed frame's ops are still in it"
        );
        assert_eq!(&second[0].1.ops[..first[0].1.ops.len()], &first[0].1.ops[..], "in order");
    }

    /// Committing is what advances a client's mirror, by exactly the one step
    /// `Grid::apply` takes it.
    #[test]
    fn committing_a_frame_advances_the_baseline_by_one_and_clears_what_was_owed() {
        let mut f = ClientFrames::default();
        f.note_focus(pane());
        let mut g = grid("one");
        f.stage(pane(), &g.take_delta());
        let (frame, _) = f.frame(|_| Some(&g)).expect("a frame is owed");
        assert_eq!(frame.len(), 1, "one pane changed");
        f.committed(&[pane()]);
        assert_eq!(f.baseline(pane()), Some(1));
        assert!(!f.owes_frame(), "nothing is owed once it has been sent");
        assert!(f.frame(|_| Some(&g)).is_none());
    }

    /// A merged frame must apply to a real mirror, which is the only assertion
    /// that proves the coalescing is more than plausible.
    #[test]
    fn three_coalesced_frames_apply_cleanly_to_a_mirror_that_missed_two() {
        let mut f = ClientFrames::default();
        f.note_focus(pane());
        let mut producer = grid("");
        // The client's mirror, at the producer's starting point.
        let mut mirror = Grid::with_size(Size::new(20, 4));
        for text in ["first\r\n", "second\r\n", "third"] {
            producer.feed(text.as_bytes());
            f.stage(pane(), &producer.take_delta());
        }
        let (frame, _) = f.frame(|_| Some(&producer)).expect("a frame is owed");
        mirror.apply(&frame[0].1).expect("a coalesced delta applies");
        f.committed(&[pane()]);
        assert_eq!(f.baseline(pane()), Some(1), "three frames coalesced into one step");
        assert_eq!(
            mirror.snapshot(Region::viewport(mirror.size())).rows,
            producer.snapshot(Region::viewport(producer.size())).rows,
            "the client that missed two frames is looking at the right screen"
        );
    }

    /// Unbounded coalescing would be a memory leak with a correctness
    /// argument attached, so past the cap the ops are dropped for a repaint —
    /// which is still a delta from this client's own baseline.
    #[test]
    fn a_client_that_never_drains_costs_a_screen_rather_than_a_stream() {
        let mut f = ClientFrames::default();
        f.note_focus(pane());
        let mut producer = Grid::with_size(Size::new(80, 24));
        let mut mirror = Grid::with_size(Size::new(80, 24));
        for i in 0..4000 {
            producer.feed(format!("line {i} of a great deal of output\r\n").as_bytes());
            f.stage(pane(), &producer.take_delta());
        }
        let (frame, _) = f.frame(|_| Some(&producer)).expect("a frame is owed");
        assert!(
            frame[0].1.weight() <= PENDING_WEIGHT_MAX,
            "the frame is bounded by the screen: {}",
            frame[0].1.weight()
        );
        assert_eq!(frame[0].1.base_seq, 0, "and it is still a delta from the client's baseline");
        mirror.apply(&frame[0].1).expect("a repaint applies like any other delta");
        assert_eq!(
            mirror.snapshot(Region::viewport(mirror.size())).rows,
            producer.snapshot(Region::viewport(producer.size())).rows,
            "and it leaves the client looking at the current screen"
        );
    }

    /// A snapshot is the one thing that moves a baseline somewhere other than
    /// forward by one, because it is the message that replaces the screen.
    #[test]
    fn a_snapshot_replaces_the_baseline_and_cancels_what_was_pending() {
        let mut f = ClientFrames::default();
        f.note_focus(pane());
        let mut g = grid("one");
        f.stage(pane(), &g.take_delta());
        assert!(f.owes_frame());
        f.snapshotted(pane(), 97);
        assert_eq!(f.baseline(pane()), Some(97));
        assert!(!f.owes_frame(), "the pending ops described a screen it has now been given");
    }
}
