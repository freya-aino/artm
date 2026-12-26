//! Ephemeral per-run isolation: the bubblewrap argv builder and its backends.
//!
//! `artm-shell` says it plainly: *"There is no security boundary between a
//! command and its framing — the command IS the shell, and can forge any mark it
//! likes. The boundary is the sandbox, around both."* This crate is that
//! boundary. A model writes a command, artm runs it in a bash shell it framed,
//! and everything that stops the command from reading `~/.ssh` or writing
//! outside its worktree happens here.
//!
//! Four ideas run through it:
//!
//! - **The argv builder is a pure function.** A [`SandboxProfile`] of
//!   declarative data plus a snapshot of the parent [`Environment`] goes in and
//!   a complete `bwrap` argument list comes out, with no I/O and no spawning.
//!   See [`argv::build_argv`], whose exact output is pinned by golden tests —
//!   an argv is an encoding promised to another process, which is what this
//!   project pins.
//! - **A profile that would expose something it must not is refused.** The rails
//!   in [`rails::check_profile`] are a pure function of the profile plus
//!   observed filesystem facts, they report **all** applicable refusals at once,
//!   and each [`Refusal`] names the rule that produced it — the same shape, and
//!   deliberately the same vocabulary, as `artm-worktree`'s `check_removable`.
//! - **Isolation degrades honestly or not at all.** `bwrap` is probed, its
//!   version gated, and its absence reported as
//!   [`artm_core::Error::Unsupported`] naming exactly what is missing. The
//!   fallback [`NullSandbox`] cannot be constructed without a reason string, so
//!   nothing can quietly end up unsandboxed.
//! - **The environment is allow-listed, never inherited.** The daemon's
//!   environment holds the provider API key. See [`profile::EnvPolicy`] and
//!   rules 5 and 6.
//!
//! # Launching
//!
//! The run's shell is not spawned by this crate: [`SandboxBackend::plan`]
//! returns a [`LaunchSpec`] whose argv `artm-pty` puts on a pty, wrapping the
//! argv `artm-shell`'s `ShellPlan::bash_argv` produced. [`SandboxBackend::run`]
//! and [`SandboxBackend::spawn`] exist for the one-shot calls artm makes on its
//! own behalf, and a failure to build the sandbox comes back as
//! [`artm_core::Error::Subprocess`] carrying `bwrap`'s stderr — the only thing
//! that ever explains a failed bind.
//!
//! See `SPEC.md` beside this file for the twelve rules, the default profile, and
//! ADR-0016 on why the default sandbox does **not** get its own PID namespace.

pub mod argv;
pub mod backend;
pub mod profile;
pub mod rails;

pub use argv::{build_argv, render_argv};
pub use backend::{
    BwrapSandbox, Captured, LaunchSpec, MIN_BWRAP_VERSION, NullSandbox, Probe, Requirement,
    SandboxBackend, StdioPolicy, bwrap_version_ok, detect, detect_with, parse_bwrap_version,
};
pub use profile::{
    Bind, BindMode, DevPolicy, EnvPolicy, Environment, Mask, Network, PidPolicy, ProcPolicy,
    SandboxProfile, Supervision, TmpPolicy,
};
pub use rails::{HostShare, PathFacts, ProfileContext, Refusal, check_profile, refusal_error};
