//! The PTY seam.
//!
//! Everything above this trait is testable without forking: [`crate::MockSupervisor`]
//! replays scripted byte streams, which is how the session and agent layers get
//! tested without a real child process.

use std::ffi::OsString;
use std::os::fd::{BorrowedFd, OwnedFd};
use std::path::PathBuf;
use std::time::Duration;

use artm_core::{Error, Key, Result, Size};

/// A handle to one PTY and its child.
///
/// Packs a slot and generation exactly as [`artm_core::ids`] do, so a handle for
/// a dead pane cannot address the pane that recycled its slot.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct PtyHandle(u64);

impl Key for PtyHandle {
    fn from_parts(slot: u32, generation: u16) -> Self {
        Self((u64::from(generation) << 32) | (u64::from(slot) + 1))
    }

    fn slot(self) -> u32 {
        #[allow(clippy::cast_possible_truncation)]
        let low = (self.0 & 0xffff_ffff) as u32;
        low - 1
    }

    fn generation(self) -> u16 {
        #[allow(clippy::cast_possible_truncation)]
        let g = (self.0 >> 32) as u16;
        g
    }
}

impl std::fmt::Debug for PtyHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "pty:{}@{}", self.slot(), self.generation())
    }
}

impl std::fmt::Display for PtyHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "pty:{}", self.slot())
    }
}

/// How to launch a child on a PTY.
#[derive(Debug, Clone)]
pub struct PtyConfig {
    /// Program and arguments. `argv[0]` is the program to execute.
    pub argv: Vec<OsString>,
    pub cwd: PathBuf,
    /// Variables to set. These are *added to* the daemon's environment; see
    /// `env_clear` to start from nothing instead.
    pub env: Vec<(OsString, OsString)>,
    /// Start from an empty environment rather than inheriting the daemon's.
    pub env_clear: bool,
    pub size: Size,
    /// What to advertise as `TERM`.
    ///
    /// Conservative on purpose: until artm ships its own terminfo entry, claiming
    /// more than `xterm-256color` makes children emit sequences we do not yet
    /// implement.
    pub term: String,
    /// A cgroup v2 directory this child joins **before** it execs anything.
    ///
    /// Membership is inherited, so a bound written after the child has forked
    /// does not cover what it already started — the failure that looks like it
    /// worked. Writing the pid from the parent, after `spawn` returns, has
    /// exactly that race. So the child joins itself: `spawn_child` opens
    /// `<dir>/cgroup.procs` before the fork and the `pre_exec` closure writes
    /// `0` to it, which cgroup v2 reads as *the writing process*, at a moment
    /// when the writing process has no descendants at all.
    ///
    /// Who decides what goes in it is `artmd`'s
    /// ([ADR-0039](../../../SPEC.md)); what this crate owes is the ordering.
    pub cgroup: Option<PathBuf>,
}

impl PtyConfig {
    /// A config running `program` with no arguments in `cwd`.
    #[must_use]
    pub fn new(program: impl Into<OsString>, cwd: impl Into<PathBuf>, size: Size) -> Self {
        Self {
            argv: vec![program.into()],
            cwd: cwd.into(),
            env: Vec::new(),
            env_clear: false,
            size,
            term: "xterm-256color".to_owned(),
            cgroup: None,
        }
    }

    #[must_use]
    pub fn arg(mut self, a: impl Into<OsString>) -> Self {
        self.argv.push(a.into());
        self
    }

    #[must_use]
    pub fn env_var(mut self, k: impl Into<OsString>, v: impl Into<OsString>) -> Self {
        self.env.push((k.into(), v.into()));
        self
    }

    /// Join this cgroup v2 leaf before exec. See [`Self::cgroup`].
    #[must_use]
    pub fn cgroup(mut self, dir: impl Into<PathBuf>) -> Self {
        self.cgroup = Some(dir.into());
        self
    }

    /// The program to execute, or an error if `argv` is empty.
    pub fn program(&self) -> Result<&OsString> {
        self.argv.first().ok_or_else(|| artm_core::Error::Config("PtyConfig.argv is empty".into()))
    }
}

/// How a child ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExitStatus {
    pub code: Option<i32>,
    pub signal: Option<i32>,
}

impl ExitStatus {
    #[must_use]
    pub const fn ok(&self) -> bool {
        matches!(self.code, Some(0))
    }

    /// The shell convention: `128 + signal` for a signalled child.
    #[must_use]
    pub fn shell_code(&self) -> i32 {
        match (self.code, self.signal) {
            (Some(c), _) => c,
            (None, Some(s)) => 128 + s,
            _ => 0,
        }
    }
}

impl std::fmt::Display for ExitStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match (self.code, self.signal) {
            (Some(c), _) => write!(f, "exit {c}"),
            (None, Some(s)) => write!(f, "signal {s}"),
            _ => f.write_str("unknown"),
        }
    }
}

/// Signals artm sends to children.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Signal {
    /// Interrupt. What a harness's `kill_signal` usually is, because agent CLIs
    /// treat it as "stop what you are doing" rather than "die".
    Int,
    Term,
    Hup,
    Kill,
    Quit,
    Cont,
    Winch,
}

/// Owning PTYs and supervising their children.
///
/// Every method is non-blocking. `read` and `write` return
/// [`artm_core::Error::WouldBlock`] rather than blocking, because they are called
/// from the daemon's single-threaded event loop where blocking would stall every
/// other pane.
pub trait PtySupervisor: std::fmt::Debug {
    /// Allocate a PTY and fork a child onto it.
    fn spawn(&mut self, cfg: &PtyConfig) -> Result<PtyHandle>;

    /// Read available output. `Ok(0)` means end of file: the child closed the tty.
    fn read(&mut self, h: PtyHandle, buf: &mut [u8]) -> Result<usize>;

    /// Write input to the child. May be a short write.
    fn write(&mut self, h: PtyHandle, buf: &[u8]) -> Result<usize>;

    /// Tell the child its window changed. Also delivers `SIGWINCH`.
    fn resize(&mut self, h: PtyHandle, size: Size) -> Result<()>;

    /// The PTY controller fd, for registering for read readiness.
    fn master_fd(&self, h: PtyHandle) -> Option<std::os::fd::BorrowedFd<'_>>;

    /// The child's pidfd, for registering for read readiness.
    ///
    /// This is why artm needs no `SIGCHLD` handler: child exit becomes an ordinary
    /// readable fd, which removes the whole async-signal-safety problem.
    fn exit_fd(&self, h: PtyHandle) -> Option<std::os::fd::BorrowedFd<'_>>;

    /// Collect the child's status if it has exited. `Ok(None)` means still running.
    fn reap(&mut self, h: PtyHandle) -> Result<Option<ExitStatus>>;

    /// Send a signal to the child's process group.
    fn signal(&mut self, h: PtyHandle, sig: Signal) -> Result<()>;

    /// Escalate `SIGHUP` to `SIGTERM` to `SIGKILL` over `grace`, then release the
    /// slot. Targets the process group, so an agent's own children die too.
    ///
    /// This sends only the **first** rung. The rest arrive from
    /// [`Self::escalate_kills`], because a grace period that blocked here would
    /// stall every other pane on the daemon's one thread.
    fn kill_tree(&mut self, h: PtyHandle, grace: Duration) -> Result<()>;

    /// Advance every in-progress [`Self::kill_tree`] whose grace has expired.
    ///
    /// **A caller that never calls this gets `SIGHUP` and nothing else**, which
    /// is a pane close that silently leaves a child behind whenever that child
    /// trapped the hangup. `artmd` calls it from the frame tick, which is 60 Hz
    /// and therefore finer than the ladder's graces; `artm-shell`'s driver has
    /// its own ladder and does not use this one.
    ///
    /// The default is a no-op so that a supervisor with no real processes
    /// behind it — the mock, and the recording doubles in `artmd`'s tests —
    /// need not pretend to have a clock.
    fn escalate_kills(&mut self, _now: std::time::Instant) {}

    /// The child's pid, for `/proc` sampling.
    fn pid(&self, h: PtyHandle) -> Option<i32>;

    /// Drop all state for a handle. The child must already be reaped.
    fn close(&mut self, h: PtyHandle) -> Result<()>;

    /// The process group currently in the foreground of this PTY.
    ///
    /// This is how the shell harness distinguishes "a command is running" from
    /// "the shell is sitting at a prompt" without trusting the byte stream: if
    /// the foreground group is the shell itself, nothing is running.
    fn foreground_pgrp(&self, _h: PtyHandle) -> Result<i32> {
        Err(Error::Unsupported("foreground_pgrp".into()))
    }

    /// Signal one process group on this PTY, rather than the child's own.
    ///
    /// Needed to interrupt the command a shell is running without touching the
    /// shell: killing the shell would cost every turn's accumulated state.
    fn signal_pgrp(&mut self, _h: PtyHandle, _pgid: i32, _sig: Signal) -> Result<()> {
        Err(Error::Unsupported("signal_pgrp".into()))
    }

    /// A pidfd for an arbitrary pid, for watching a backgrounded job.
    ///
    /// Same mechanism as [`Self::exit_fd`], pointed at a process artm did not
    /// spawn: job completion becomes an ordinary readable fd. Returns
    /// `Unsupported` where the pid is not visible, which is what happens if the
    /// sandbox was built with its own PID namespace.
    fn watch_pid(&self, _pid: i32) -> Result<std::os::fd::OwnedFd> {
        Err(Error::Unsupported("watch_pid".into()))
    }

    /// A pidfd for a backgrounded job's leader, handed out only once the
    /// process behind it is **confirmed** to be the one the shell described.
    ///
    /// A pid is a number, and by the time a control record naming it is read the
    /// job may have exited, been reaped and had its pid recycled. So the pidfd
    /// is opened first and the claim checked afterwards: `leader` must be in
    /// process group `pgid` and be a child of `parent` (the shell), and the
    /// pidfd must still report it alive after that check — which proves the
    /// check read the process the pidfd holds. Any mismatch is an error, and the
    /// job is then never signalled by number.
    ///
    /// Only meaningful where the pids are host pids; inside a separate PID
    /// namespace there is nothing to confirm against.
    fn watch_job(&self, _leader: i32, _pgid: i32, _parent: i32) -> Result<OwnedFd> {
        Err(Error::Unsupported("watch_job".into()))
    }

    /// Signal a job's process group, but only while its leader — held by a
    /// pidfd from [`Self::watch_job`] — is still alive.
    ///
    /// While the leader lives its pid, and so the group id equal to it, cannot
    /// be reused, so a group named by number is the job's and nobody else's.
    /// The leader is signalled through the pidfd, which no pid reuse can
    /// redirect, and then the rest of its group. A leader that has exited is
    /// `NotFound` and nothing is signalled.
    fn signal_job(
        &mut self,
        _h: PtyHandle,
        _leader: BorrowedFd<'_>,
        _pgid: i32,
        _sig: Signal,
    ) -> Result<()> {
        Err(Error::Unsupported("signal_job".into()))
    }

    /// Live PTYs.
    fn len(&self) -> usize;

    fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Whether a pidfd — or anything pollable standing in for one — reports its
/// process gone, without blocking.
///
/// An error while polling counts as gone: this answers "may I still signal the
/// process behind it?", and the safe answer to a question that could not be
/// asked is no.
#[must_use]
pub fn has_exited(fd: BorrowedFd<'_>) -> bool {
    let mut fds = [rustix::event::PollFd::new(&fd, rustix::event::PollFlags::IN)];
    let zero = rustix::fs::Timespec { tv_sec: 0, tv_nsec: 0 };
    !matches!(rustix::event::poll(&mut fds, Some(&zero)), Ok(0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handle_roundtrips_parts_and_detects_recycling() {
        let a = PtyHandle::from_parts(5, 1);
        assert_eq!((a.slot(), a.generation()), (5, 1));
        let b = PtyHandle::from_parts(5, 2);
        assert_ne!(a, b, "a recycled slot must yield a different handle");
        assert_eq!(a.to_string(), "pty:5");
        assert_eq!(format!("{a:?}"), "pty:5@1");
    }

    #[test]
    fn exit_status_follows_shell_conventions() {
        assert_eq!(ExitStatus { code: Some(0), signal: None }.shell_code(), 0);
        assert_eq!(ExitStatus { code: Some(3), signal: None }.shell_code(), 3);
        assert_eq!(ExitStatus { code: None, signal: Some(2) }.shell_code(), 130);
        assert!(ExitStatus { code: Some(0), signal: None }.ok());
        assert!(!ExitStatus { code: Some(1), signal: None }.ok());
        assert_eq!(ExitStatus { code: Some(3), signal: None }.to_string(), "exit 3");
        assert_eq!(ExitStatus { code: None, signal: Some(9) }.to_string(), "signal 9");
    }

    #[test]
    fn config_builder_assembles_argv_and_env() {
        let c = PtyConfig::new("/bin/sh", "/tmp", Size::new(80, 24))
            .arg("-c")
            .arg("echo hi")
            .env_var("FOO", "bar");
        assert_eq!(c.argv.len(), 3);
        assert_eq!(c.program().unwrap(), "/bin/sh");
        assert_eq!(c.env, vec![("FOO".into(), "bar".into())]);
        assert_eq!(c.term, "xterm-256color");
    }

    #[test]
    fn empty_argv_is_a_config_error_not_a_panic() {
        let mut c = PtyConfig::new("x", "/tmp", Size::new(1, 1));
        c.argv.clear();
        assert!(c.program().is_err());
    }
}
