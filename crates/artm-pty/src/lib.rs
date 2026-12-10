//! PTY allocation and child supervision.
//!
//! This is the riskiest code in artm and the only place with `unsafe`: one
//! `pre_exec` closure in [`spawn`]. Everything else is safe `rustix`, whose
//! `linux_raw` backend issues syscalls directly from Rust — so artm links no C.
//!
//! Two design choices are worth knowing before reading further:
//!
//! - **Exit is an fd, not a signal.** Each child gets a `pidfd`, which becomes
//!   readable when it exits. The daemon registers it with `epoll` like any other
//!   descriptor, so artm needs no `SIGCHLD` handler and inherits none of the
//!   async-signal-safety problems that come with one.
//! - **Every call is non-blocking.** `read` and `write` return
//!   [`artm_core::Error::WouldBlock`] rather than blocking, because they run on
//!   the daemon's single event-loop thread.

pub mod linux;
pub mod mock;
pub mod spawn;
pub mod supervisor;

pub use linux::LinuxPtySupervisor;
pub use mock::{MockSupervisor, Script};
pub use spawn::{PtyPair, get_winsize, open_pty, set_winsize};
pub use supervisor::{ExitStatus, PtyConfig, PtyHandle, PtySupervisor, Signal};
