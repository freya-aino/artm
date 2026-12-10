//! Shared vocabulary for artm: ids, geometry, errors, and two data structures the
//! daemon's event loop depends on for correctness.
//!
//! This crate performs no I/O and makes no syscalls. Everything here is pure data
//! and pure logic, so it is cheap to test and cheap to depend on.

pub mod error;
pub mod geom;
pub mod ids;
pub mod slotmap;
pub mod task;
pub mod token;

pub use error::{Error, Result};
pub use geom::{Dir, Pos, Rect, Region, Size};
pub use ids::{
    CacheRootId, ClientId, PaneId, RunId, SessionId, WindowId, WorkspaceId, WorktreeId,
};
pub use slotmap::{Key, SlotMap};
pub use task::{Confidence, OutcomeClass, TaskState, Urgency};
pub use token::{EpollToken, TokenKind};
