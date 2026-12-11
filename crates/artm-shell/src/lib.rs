//! The bash turn harness: one persistent shell per run, framed so that a turn
//! is a fact rather than an inference.
//!
//! An agent's only tool is bash. Each turn it returns a structured decision, and
//! when that decision is a command, this crate runs it in the run's own
//! long-lived shell and hands back clean text. Four ideas run through it:
//!
//! - **Command text never crosses the PTY.** artm writes the command to a file
//!   and types one short fixed line that sources it. A canonical-mode terminal
//!   line is capped at 4096 bytes, quoting a model's command correctly is
//!   impossible in general, and an unclosed quote typed at a prompt wedges the
//!   shell forever. A file has none of those problems. See [`framing`].
//! - **Framing rides three channels, each doing what it is best at.** Output
//!   boundaries are nonce-signed OSC 133 marks, invisible in the rendered pane;
//!   exit status and cwd come out of band over a control FIFO, immune to a
//!   corrupted terminal; the model's text comes from a parallel capture.
//!   Where the channels disagree the turn says so rather than guessing. See
//!   [`ctl`] and [`capture`].
//! - **The shell is shared with a human, by design.** The middle pane attaches
//!   you to the agent's actual shell, so ownership is a lease and your
//!   keystrokes are never silently interleaved with a turn. See [`lease`].
//! - **The decision logic is synchronous.** Everything here is a state machine
//!   over byte slices plus the `PtySupervisor` seam: no timers, no executor, no
//!   I/O of its own. The async driver is a thin wrapper, so the transcript tests
//!   run with no runtime at all and the runtime choice stays reversible. It
//!   lives in the `driver` module, behind the `tokio` feature, and does nothing but read,
//!   write and wait: every event it hands back came out of the core.
//!
//! There is no security boundary between a command and its framing — the command
//! *is* the shell, and can forge any mark it likes. The boundary is the sandbox,
//! around both. The nonce defends against accidental collision, which is the
//! threat that actually occurs.

pub mod budget;
pub mod capture;
pub mod ctl;
#[cfg(feature = "tokio")]
pub mod driver;
pub mod decode;
pub mod framing;
pub mod jobs;
pub mod lease;
pub mod shell;
pub mod spill;
pub mod turn;

pub use budget::{Budget, Elision};
pub use capture::{Capture, TextSource};
#[cfg(feature = "tokio")]
pub use driver::{DriverConfig, ShellDriver};
pub use ctl::{Actor, CtlError, Record};
pub use decode::{Decoder, Event};
pub use jobs::{DetachedJob, JobId, JobOutcome, JobPolicy, JobState};
pub use lease::{Holder, HumanEntry, HumanInterlude};
pub use shell::{AgentShell, ShellConfig, ShellEvent, ShellPlan};
pub use turn::{InterruptLevel, TurnIntent, TurnOutcome, TurnRequest, TurnText};
pub use framing::{Framing, Mark, RcParams, ShellNonce, TurnSeq, render_rc};
