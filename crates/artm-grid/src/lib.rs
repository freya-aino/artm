//! Terminal emulation for artm.
//!
//! The same [`Grid`] type runs on both sides of the wire: the daemon feeds it PTY
//! bytes, the client feeds it [`GridDelta`]s. Because producing and applying a
//! delta go through the same primitives in this crate, the two cannot disagree
//! about what a delta means — which is the property that makes delta transport
//! safe. See this crate's `SPEC.md`.

pub mod cell;
pub mod damage;
pub mod delta;
pub mod grid;
pub mod perform;
pub mod row;
pub mod scrollback;

pub use cell::{Attrs, Cell, CellText, Color, GraphemeArena, Underline};
pub use damage::{Damage, ScrollDelta};
pub use delta::{Cursor, CursorShape, GridDelta, GridOp, ModeFlags, Snapshot, SnapshotRow};
pub use grid::{Grid, MAX_WINDOW_ROWS, Reflow};
pub use perform::Unhandled;
pub use row::{Row, RowDamage, Run};
pub use scrollback::{Limits, ScrollRow, Scrollback, truncation_marker};
