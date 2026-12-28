//! Shared vocabulary for artm: ids, geometry, errors, task state, and the
//! generational slot map the daemon's correctness depends on.
//!
//! This crate performs no I/O and makes no syscalls. Everything here is pure data
//! and pure logic, so it is cheap to test and cheap to depend on.

pub mod error;
pub mod geom;
pub mod ids;
pub mod slotmap;
pub mod task;

pub use error::{Error, Result};
pub use geom::{Dir, Pos, Rect, Region, Size};
pub use ids::{ClientId, PaneId, RunId, SessionId, WindowId, WorkspaceId, WorktreeId};
pub use slotmap::{Key, SlotMap};
pub use task::{Confidence, OutcomeClass, TaskState, Urgency};
