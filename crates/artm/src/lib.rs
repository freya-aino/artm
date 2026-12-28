//! The artm client: the CLI, the client half of the wire protocol, and the
//! workbench of panes.
//!
//! Four decisions shape this crate, each with a consequence worth knowing
//! before reading further.
//!
//! - **The protocol half is a seam, not a socket.** Everything from the
//!   handshake to the delta stream is written against [`transport::Duplex`], a
//!   blocking byte channel, and the real one is a `UnixStream`. It was written
//!   that way before `artmd` existed, against [`transport::loopback`]'s
//!   in-process peer, and the seam stayed after the daemon arrived: a loopback
//!   peer whose reads return `WouldBlock` when it has said nothing exercises
//!   the partial-read and silent-peer paths a live socket only reaches under
//!   load. `crates/artmd/tests/socket.rs` drives the same code over a real
//!   socket.
//! - **The wire-to-compositor path is the point.** [`mirror`] applies an
//!   arriving [`Snapshot`](artm_grid::Snapshot) or
//!   [`GridDelta`](artm_grid::GridDelta) to a local [`Grid`](artm_grid::Grid)
//!   and [`paint`] drives [`Compositor`](artm_term::Compositor) from those
//!   grids. Before this crate, nothing in the workspace did that: artm-term
//!   declared artm-proto and used nothing from it. ADR-0013's two deliberate
//!   diff stages — grid delta on the wire, compositor diff locally — now have
//!   both stages wired to each other.
//! - **A delta whose `base_seq` does not match is refused, not applied.** The
//!   grid's own `apply` is deliberately tolerant about geometry, and this crate
//!   keeps that: a delta for a bigger screen degrades. It is not tolerant about
//!   sequence, because applying a delta to the wrong base is how a client's
//!   screen silently stops matching the daemon's. See [`mirror::Applied`].
//! - **A selection is the client's, and so is the clipboard.** [`select`] is
//!   the model — anchor, head, phase, and the arithmetic over them — and the
//!   attach loop is its driver; the highlight is
//!   [`Compositor::restyle`](artm_term::Compositor::restyle) over the frame
//!   already composed, and the text reaches the user's machine as an OSC 52,
//!   which is the only clipboard mechanism that works over ssh with no display
//!   at either end. Nothing replies to an OSC 52, so artm reports what it
//!   sent rather than that the clipboard was set.
//! - **Copy mode's cursor is an absolute line, not a row.** [`copy`] is that
//!   model — a cursor, the motions over it, three selection shapes and a search
//!   — and the reason it is absolute is that the window a client reads shifts
//!   under it: `region.top` and `region.bot` both move down by one every time
//!   the shell prints a line, so a cursor stored as a row index would slide
//!   onto different text while standing still. [`mirror`] counts the rows that
//!   leave the live viewport and the translation between the two frames lives
//!   in one place, which is what makes "the cursor survives a refresh"
//!   structural rather than hopeful. A keyboard selection and a mouse
//!   selection are one field for the same kind of reason: they measure in
//!   different units, so both being live is a state worth making
//!   unrepresentable. The search in there reads no keys — [`prompt`] is the
//!   only line editor in this crate and `/` hands it an `Intent` — which is
//!   what let the matcher be finished and tested before anything could type a
//!   pattern into it.
//! - **Nothing here writes to `stdout()`.** Plain text goes through
//!   [`out::Output`], which owns a duplicate of fd 1; composed frames go
//!   through artm-term's backend. A test uses `Output::buffer()` and asserts on
//!   what would have been written.
//!
//! See `SPEC.md` for the to-be state and `README.md` for what is actually
//! built.

pub mod attach;
pub mod build;
pub mod cli;
pub mod client;
pub mod copy;
pub mod dash;
pub mod form;
pub mod gitref;
pub mod help;
pub mod keys;
pub mod line;
pub mod mirror;
pub mod out;
pub mod paint;
pub mod pending;
pub mod picker;
pub mod prompt;
pub mod select;
pub mod spaces;
pub mod status;
pub mod transport;
pub mod tree;
pub mod views;
pub mod workbench;

pub use attach::{Attachment, Driver, Exit, Overlay, Terminal, Wake};
// artm-term's, re-exported because `Attachment::new` takes a `TermCaps` and
// `Attachment::run` takes a `RenderBackend`: a caller cannot drive the attach
// loop without naming both, and `NullBackend` is how one drives it in a test
// without a terminal anywhere near it.
pub use artm_term::{NullBackend, RenderBackend, TermCaps};
pub use client::{Client, Handshake};
pub use copy::{Cursor, Motion, Shape, Visual};
pub use dash::Watcher;
pub use keys::{Dispatch, InputRouter};
pub use mirror::{Applied, Mirror, PaneMirror};
pub use out::Output;
pub use paint::Painter;
pub use picker::{Choice, Picked, Picker};
pub use prompt::Prompt;
pub use select::{Phase, Selection};
pub use spaces::{Space, Spaces};
pub use status::{Roster, RosterEntry};
pub use transport::{Duplex, Loopback, Peer, loopback};
pub use tree::{AgentTree, Node, Row};
pub use views::{EVENT_LOG_CAP, EventLog};
pub use workbench::{PaneRole, Workbench};

/// What `--version` reports, and what the handshake offers as the client
/// version: `0.1.3+<id>`, the package version and this build's identity. The
/// daemon logs it, so a bug report names a build; [`build::compare`] is what
/// holds it against the daemon's.
pub const CLIENT_VERSION: &str = concat!(env!("CARGO_PKG_VERSION"), "+", env!("ARTM_BUILD_ID"));
