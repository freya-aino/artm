//! The artm daemon: the loop that uses the other fourteen crates.
//!
//! Every crate below this one was complete and had no consumer. This one is the
//! consumer, and almost everything it does is somebody else's decision applied
//! at the one place where all the information is in scope — the same shape
//! `artm-run` has, one level up.
//!
//! ## The split this crate is built around
//!
//! [`Daemon`] is a **state machine with no I/O**. It owns every piece of
//! mutable state — the session registry, the client table, the run table — and
//! its two entry points are pure in the sense that matters:
//!
//! ```text
//! handle(client, msg, now_ms) -> Vec<Out>
//! tick(now_ms)                -> Vec<Out>
//! ```
//!
//! An [`Out`] is a message addressed to one client. Nothing in [`Daemon`]
//! writes to a socket, opens a file, or asks the clock what time it is. The
//! reasons are the same ones the rest of the workspace gives for the same
//! discipline, and one more that is specific to a daemon: the interesting
//! behaviour here is *fan-out* — who gets told what, and who must not be told —
//! and a fan-out bug is invisible in a test that can only see one connection.
//! [`Daemon::handle`] returning an addressed list means a test asserts on the
//! whole fan-out at once.
//!
//! [`serve`] is the other half: the tokio loop that owns the listener, the
//! connections and the clock, and does nothing a test would want to inspect.
//!
//! ## What is not here, and why
//!
//! The event loop is **tokio's current-thread scheduler**, not the hand-written
//! `epoll` loop this crate's `SPEC.md` describes. That is
//! [ADR-0033](../../SPEC.md#adr-0033--tokios-current-thread-scheduler-with-a-localset),
//! which supersedes ADR-0011: a run makes an HTTPS call to a model provider and
//! `reqwest` is not something one `epoll` loop drives. The substance of the old
//! rule survives — **one thread owns all mutable state and there is no
//! locking** — because the scheduler is current-thread and every task that
//! touches state is `spawn_local`.
//!
//! One consequence is visible and worth stating plainly: **ptys are drained on
//! the frame tick rather than woken by `epoll`**. A pane's output cannot reach a
//! client faster than the tick in any case, so registering each master fd buys
//! latency a client cannot observe, at the cost of the fd-registration dance on
//! every pane create and close. What it costs instead is one `read` per live
//! pane per tick that usually returns `EAGAIN`. See `README.md` for the measured
//! shape of that trade and for what would change the answer.

pub mod addwt;
pub mod cgroup;
pub mod changes;
pub mod clients;
pub mod conn;
pub mod daemon;
pub mod eager;
pub mod foreground;
pub mod frames;
pub mod hooks;
pub mod lanes;
pub mod lock;
pub mod notify;
pub mod persist;
pub mod provider;
pub mod remove;
pub mod runs;
pub mod serve;
pub mod worktrees;

pub use addwt::{Adder, InlineAdder, RealAdder};
pub use changes::{NoSampler, RealSampler, Sampler};
pub use clients::{ClientState, ClientTable};
pub use conn::{Connection, peer_is_us};
pub use daemon::{Daemon, Out};
pub use frames::ClientFrames;
pub use lanes::{Lanes, Push};
pub use lock::SingleInstance;
pub use provider::{Prober, RealProber, RefusingProber};
pub use remove::{RealRemover, RefusingRemover, Remover};
pub use runs::{RunRecord, RunTable};
pub use worktrees::{WorktreeRecord, WorktreeTable};

/// What `--version` reports and what the handshake offers as the daemon
/// version: the package version and the build identity, `0.1.3+<id>`.
///
/// The `+<id>` is what lets a client notice it is driving a daemon from
/// another build -- both report the same package version across every commit
/// of a release. The id comes from the build script artmd shares with artm
/// (`crates/artm/build.rs`); the comparison is `artm::build::compare`.
pub const DAEMON_VERSION: &str = concat!(env!("CARGO_PKG_VERSION"), "+", env!("ARTM_BUILD_ID"));
