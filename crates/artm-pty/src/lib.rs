//! PTY allocation and child supervision.
//!
//! This is the riskiest code in artm and the only place with `unsafe`: one
//! `pre_exec` closure in [`spawn`]. Everything else is safe `rustix`, whose
//! `linux_raw` backend issues syscalls directly from Rust rather than through
//! libc bindings artm would have to write and audit.
//!
//! That used to carry a stronger claim — that artm links no C at all. The
//! zero-C invariant was retired with ADR-0034 and the binary links `libc` by
//! two routes today; what survives, and what this crate still relies on, is
//! that artm's *own* syscalls are Rust.
//!
//! Two design choices are worth knowing before reading further:
//!
//! - **Exit is an fd, not a signal.** Each child gets a `pidfd`, which becomes
//!   readable when it exits, and [`supervisor::PtySupervisor::exit_fd`] hands it
//!   out so a caller can register it for readiness like any other descriptor —
//!   so artm needs no `SIGCHLD` handler and inherits none of the
//!   async-signal-safety problems that come with one. `artm-shell`'s driver
//!   registers it; `artmd` reaps on its frame tick instead.
//! - **Every call is non-blocking.** `read` and `write` return
//!   [`artm_core::Error::WouldBlock`] rather than blocking, because they run on
//!   the one thread that owns all of the daemon's mutable state.

pub mod kill;
pub mod linux;
pub mod mock;
pub mod spawn;
pub mod supervisor;

pub use kill::{Ladder, Reach, Rung, SysReach};
pub use linux::LinuxPtySupervisor;
pub use mock::{MockSupervisor, Script};
pub use spawn::{PtyPair, get_winsize, open_pty, set_winsize};
pub use supervisor::{ExitStatus, PtyConfig, PtyHandle, PtySupervisor, Signal, has_exited};
