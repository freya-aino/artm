//! Sessions, windows, panes and the layout tree.
//!
//! Pure data and pure logic: this crate makes no syscalls and performs no I/O. It
//! holds an opaque [`artm_pty::PtyHandle`] per pane but never calls through it,
//! which is what lets the layout algebra be property-tested exhaustively without
//! forking a single process.

pub mod layout;
pub mod pane;
pub mod registry;
pub mod session;

pub use layout::{Axis, Child, LayoutTree};
pub use pane::{Pane, PaneKind, PaneSet, ViewKind};
pub use registry::{NewSession, Registry};
pub use session::{Session, Window};
