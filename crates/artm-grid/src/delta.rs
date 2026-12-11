//! What the daemon sends and the client applies.
//!
//! artm transports *grid deltas*, not raw terminal bytes. The decisive reason is
//! coalescing: a pane producing 100 MB/s yields 60 viewport deltas per second
//! rather than 100 MB/s on the socket, because a delta is always computed from
//! current grid state rather than queued per write. See
//! this crate's `SPEC.md`, where ADR-0005 records the decision.
//!
//! Both sides use the same code to produce and apply these ops, so apply
//! semantics are identical by construction rather than by agreement.

use artm_core::{Pos, Region, Size};
use serde::{Deserialize, Serialize};

use crate::row::Run;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CursorShape {
    #[default]
    Block,
    Underline,
    Bar,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cursor {
    pub pos: Pos,
    pub shape: CursorShape,
    pub visible: bool,
}

impl Default for Cursor {
    fn default() -> Self {
        Self { pos: Pos::default(), shape: CursorShape::Block, visible: true }
    }
}

bitflags::bitflags! {
    /// Terminal modes that affect how a client must render or encode input.
    ///
    /// These are forwarded rather than interpreted: a pane running a full-screen
    /// TUI needs its mouse and keyboard modes to reach the real terminal, and they
    /// must be re-emitted on reattach.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
    #[serde(transparent)]
    pub struct ModeFlags: u32 {
        /// DECAWM, mode 7. On by default in a fresh terminal.
        const AUTOWRAP          = 1 << 0;
        /// DECOM, mode 6: cursor addressing is relative to the scroll region.
        const ORIGIN            = 1 << 1;
        /// Mode 1049 / 1047: the alternate screen is active.
        const ALT_SCREEN        = 1 << 2;
        /// Mode 2004: input is wrapped in paste markers.
        const BRACKETED_PASTE   = 1 << 3;
        /// Mode 1000.
        const MOUSE_CLICK       = 1 << 4;
        /// Mode 1002.
        const MOUSE_DRAG        = 1 << 5;
        /// Mode 1003.
        const MOUSE_MOTION      = 1 << 6;
        /// Mode 1006: SGR-encoded mouse reports.
        const MOUSE_SGR         = 1 << 7;
        /// Mode 1004: focus in/out reporting.
        const FOCUS_EVENT       = 1 << 8;
        /// DECCKM, mode 1: cursor keys send SS3 rather than CSI.
        const APP_CURSOR_KEYS   = 1 << 9;
        /// Keypad application mode.
        const APP_KEYPAD        = 1 << 10;
        /// Mode 2026: synchronized output.
        const SYNC_OUTPUT       = 1 << 11;
    }
}

impl ModeFlags {
    /// A freshly reset terminal: autowrap on, everything else off.
    #[must_use]
    pub const fn initial() -> Self {
        Self::AUTOWRAP
    }

    #[must_use]
    pub const fn any_mouse(self) -> bool {
        self.intersects(Self::MOUSE_CLICK.union(Self::MOUSE_DRAG).union(Self::MOUSE_MOTION))
    }
}

/// One change to a grid.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum GridOp {
    Resize(Size),
    /// Clear the viewport and reset the cursor. Also used as the safe fallback
    /// when a batch contained changes too tangled to express incrementally.
    ClearAll,
    /// Shift rows `[top, bot)` by `n` (positive scrolls up, revealing rows at the
    /// bottom).
    ///
    /// This op is why a streaming agent is cheap: a thousand lines of output is
    /// one `ScrollRegion` plus the newly exposed rows, not a thousand full-row
    /// repaints.
    ScrollRegion {
        top: u16,
        bot: u16,
        n: i16,
    },
    /// Replace `runs` starting at `(row, col)`.
    Row {
        row: u16,
        col: u16,
        runs: Vec<Run>,
    },
    Cursor(Cursor),
    Modes(ModeFlags),
    Title(String),
    Bell,
}

/// A batch of ops, valid only against the grid state identified by `base_seq`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GridDelta {
    /// The producing grid's sequence number before these ops were applied.
    pub base_seq: u64,
    pub ops: Vec<GridOp>,
}

impl GridDelta {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.ops.is_empty()
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.ops.len()
    }

    /// Rough encoded size, for the daemon's write budget.
    #[must_use]
    pub fn weight(&self) -> usize {
        self.ops
            .iter()
            .map(|op| match op {
                GridOp::Row { runs, .. } => 8 + runs.len() * std::mem::size_of::<Run>(),
                GridOp::Title(t) => 8 + t.len(),
                _ => 16,
            })
            .sum()
    }
}

/// One row of a snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotRow {
    pub runs: Vec<Run>,
    pub wrapped: bool,
}

/// A complete, self-contained picture of a region.
///
/// Snapshots are the authoritative half of the protocol: deltas may be dropped
/// under backpressure, but a snapshot always re-establishes truth. They are also
/// what a freshly attaching client receives — the current viewport only, never a
/// replay of the whole transcript.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snapshot {
    pub size: Size,
    pub region: Region,
    pub rows: Vec<SnapshotRow>,
    pub cursor: Cursor,
    pub modes: ModeFlags,
    pub title: String,
    /// Scrollback rows evicted so far, so the client can render a gap marker.
    pub dropped: u64,
    pub seq: u64,
}

impl Snapshot {
    /// Rough encoded size.
    #[must_use]
    pub fn weight(&self) -> usize {
        self.title.len()
            + self.rows.iter().map(|r| r.runs.len() * std::mem::size_of::<Run>()).sum::<usize>()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initial_modes_have_autowrap_only() {
        let m = ModeFlags::initial();
        assert!(m.contains(ModeFlags::AUTOWRAP));
        assert!(!m.contains(ModeFlags::ALT_SCREEN));
        assert!(!m.any_mouse());
    }

    #[test]
    fn any_mouse_detects_each_tracking_mode() {
        for m in [ModeFlags::MOUSE_CLICK, ModeFlags::MOUSE_DRAG, ModeFlags::MOUSE_MOTION] {
            assert!(m.any_mouse(), "{m:?} should count as mouse tracking");
        }
        assert!(!ModeFlags::MOUSE_SGR.any_mouse(), "SGR is an encoding, not tracking");
    }

    #[test]
    fn delta_weight_grows_with_payload() {
        let small = GridDelta { base_seq: 0, ops: vec![GridOp::Bell] };
        let big = GridDelta {
            base_seq: 0,
            ops: vec![GridOp::Row {
                row: 0,
                col: 0,
                runs: vec![Run::new(1, crate::cell::Cell::BLANK); 50],
            }],
        };
        assert!(big.weight() > small.weight());
        assert!(small.len() == 1 && !small.is_empty());
    }

    #[test]
    fn cursor_defaults_to_a_visible_block() {
        let c = Cursor::default();
        assert!(c.visible);
        assert_eq!(c.shape, CursorShape::Block);
    }
}
