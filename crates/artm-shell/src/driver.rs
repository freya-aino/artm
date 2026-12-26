//! The thin async driver, behind the `tokio` feature.
//!
//! Everything in the rest of this crate is synchronous on purpose: a state
//! machine over byte slices plus the `PtySupervisor` seam, with no timers, no
//! executor and no I/O of its own. This module is the other half of that split.
//! It does exactly what the core refuses to do:
//!
//! - **read**, from the PTY and from the control FIFO, and hand the bytes to
//!   [`AgentShell::on_pty_bytes`] and [`AgentShell::on_ctl_line`] unexamined;
//! - **write**, waiting for writability rather than failing on `WouldBlock`;
//! - **wait**, owning the three timers the core deliberately does not: the turn
//!   deadlines behind [`AgentShell::next_deadline`], the short read-coalescing
//!   window, and the poll interval for a detached job artm cannot get a `pidfd`
//!   for.
//!
//! It makes no decisions and emits no events of its own. Every [`ShellEvent`] a
//! caller sees came out of the core, which is the property that keeps the
//! runtime choice reversible: an `epoll` driver would be a different wrapper of
//! the same size over the same core, and the transcript suite would not notice.
//!
//! **Nothing here requires `Send`.** artmd runs tokio's current-thread scheduler
//! with a `LocalSet` because every crate below it owns its state behind
//! `&mut self` with no locking; a multi-threaded scheduler would force
//! `Send + 'static` on every task and therefore a mutex around session state.
//! The driver holds `!Send` state (the shell, its decoder, its capture buffers)
//! and takes the supervisor as a per-call `&mut dyn`, so one `spawn_local` task
//! per shell is all it needs and the invariant is never put under pressure.
//!
//! ```ignore
//! let local = tokio::task::LocalSet::new();
//! local.spawn_local(async move {
//!     let mut driver = ShellDriver::attach(&sup, shell, ctl, DriverConfig::default())?;
//!     driver.run(&mut sup, &mut |e| tracing::info!(?e, "shell event")).await
//! });
//! ```

use std::future::{Future, poll_fn};
use std::os::fd::{AsFd, OwnedFd};
use std::task::Poll;
use std::time::{Duration, Instant};

use artm_core::{Error, Result};
use artm_pty::{ExitStatus, PtySupervisor};
use tokio::io::Interest;
use tokio::io::unix::AsyncFd;

use crate::jobs::JobId;
use crate::shell::{AgentShell, ShellEvent};

/// Timings and sizes that belong to the I/O layer rather than to the core.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DriverConfig {
    /// The PTY read buffer. One read per wakeup, repeated until the kernel says
    /// it has nothing left or `drain_cap` is reached.
    pub read_buf: usize,
    /// The most PTY bytes one wakeup will consume before giving the deadlines,
    /// the control channel and every other task on the `LocalSet` a turn.
    ///
    /// Without it a command like `yes` keeps the PTY permanently readable, the
    /// drain never sees `WouldBlock`, and nothing else ever runs: the turn's
    /// deadline never fires, so it is never interrupted or detached, and every
    /// other shell in the daemon stalls with it.
    pub drain_cap: usize,
    /// How long to keep draining a burst of output before handing the batch of
    /// events to the caller.
    ///
    /// A command's output arrives as dozens of small reads; without a window
    /// here each one costs a round trip through the caller. The window is
    /// abandoned the moment the batch contains something nobody should wait for
    /// — a turn ending, the shell breaking — so it buys coalescing without
    /// buying latency. Zero disables it.
    pub read_coalesce: Duration,
    /// How often to re-check a detached job that artm could not open a `pidfd`
    /// for, which is what happens when the sandbox gave the job its own PID
    /// namespace.
    pub job_poll: Duration,
}

impl Default for DriverConfig {
    fn default() -> Self {
        Self {
            read_buf: 64 * 1024,
            // Four reads' worth: big enough that ordinary output still drains
            // in one go, small enough that a flood yields within milliseconds.
            drain_cap: 256 * 1024,
            // Two milliseconds: far below the time any human or model notices,
            // far above the gap between two reads of one command's output.
            read_coalesce: Duration::from_millis(2),
            job_poll: Duration::from_secs(1),
        }
    }
}

/// A control line longer than this is not a control line. The core's parser
/// degrades the framing when a record will not parse, which is the right answer
/// for a FIFO somebody else has written garbage into.
const MAX_CTL_LINE: usize = 64 * 1024;

/// What artm is watching a detached job through.
#[derive(Debug)]
struct JobWatch {
    job: JobId,
    /// The group leader, for the polling fallback.
    pid: Option<i32>,
    /// A `pidfd`, which becomes readable when the job exits. `None` when
    /// [`PtySupervisor::watch_pid`] was unsupported.
    fd: Option<AsyncFd<OwnedFd>>,
}

/// Why the driver woke up. The select resolves to one of these and nothing
/// else, so that acting on it needs `&mut self` and the select does not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Wake {
    Pty,
    Ctl,
    Job(JobId),
    JobPoll,
    Deadline,
}

/// One shell's I/O, driven on a current-thread runtime.
#[derive(Debug)]
pub struct ShellDriver {
    shell: AgentShell,
    /// A duplicate of the PTY controller fd, used only for readiness. The bytes
    /// themselves still come through [`PtySupervisor::read`], so the driver
    /// never has an opinion about how a PTY is read.
    pty: AsyncFd<OwnedFd>,
    ctl: AsyncFd<OwnedFd>,
    cfg: DriverConfig,
    buf: Vec<u8>,
    ctl_buf: Vec<u8>,
    /// A control line that arrived split across two reads.
    partial: Vec<u8>,
    jobs: Vec<JobWatch>,
    stopped: bool,
    /// The last drain stopped at `drain_cap` rather than at `WouldBlock`, so
    /// there are bytes the reactor will not announce again: its readiness was
    /// cleared before the drain. The next step reads without waiting.
    pty_pending: bool,
    /// The previous step acted on a due deadline. A deadline that is due and
    /// stays due must not shut out the PTY and the control channel, so a due
    /// deadline jumps the queue only every other step.
    last_was_deadline: bool,
}

impl ShellDriver {
    /// Wrap a shell the supervisor has already spawned.
    ///
    /// Must be called from inside the runtime: the two fds are registered with
    /// its reactor here.
    ///
    /// `ctl` is the read end of the control FIFO, which
    /// [`crate::ctl::open_fifo`] creates and opens with the flags this needs.
    pub fn attach(
        sup: &dyn PtySupervisor,
        shell: AgentShell,
        ctl: OwnedFd,
        cfg: DriverConfig,
    ) -> Result<Self> {
        let master = sup.master_fd(shell.handle()).ok_or_else(|| {
            Error::Unsupported(
                "this PtySupervisor exposes no controller fd, so the driver has nothing to \
                 wait on; drive the core directly instead"
                    .into(),
            )
        })?;
        // A dup shares the file description, so readiness on the copy is
        // readiness on the original. It also resolves an ownership problem that
        // would otherwise shape the API: `master_fd` borrows the supervisor
        // immutably and `read` borrows it mutably, so a driver holding a
        // borrowed fd could never read through the seam it was handed.
        let pty = master.try_clone_to_owned().map_err(Error::Io)?;
        Self::with_fds(shell, pty, ctl, cfg)
    }

    /// Wrap a shell whose readiness fd the caller supplies.
    ///
    /// The seam [`Self::attach`] is built on, and the one the driver's own tests
    /// use: a pipe stands in for the PTY, so the read path is exercised over a
    /// real fd with no fork and no terminal anywhere near the test.
    pub fn with_fds(
        shell: AgentShell,
        pty: OwnedFd,
        ctl: OwnedFd,
        cfg: DriverConfig,
    ) -> Result<Self> {
        set_nonblocking(&pty)?;
        set_nonblocking(&ctl)?;
        Ok(Self {
            shell,
            pty: register(pty, Interest::READABLE | Interest::WRITABLE)?,
            ctl: register(ctl, Interest::READABLE)?,
            buf: vec![0u8; cfg.read_buf.max(1024)],
            ctl_buf: vec![0u8; 8192],
            partial: Vec::with_capacity(256),
            jobs: Vec::new(),
            cfg,
            stopped: false,
            pty_pending: false,
            last_was_deadline: false,
        })
    }

    #[must_use]
    pub const fn shell(&self) -> &AgentShell {
        &self.shell
    }

    /// The core, for everything the driver does not do: dispatching a turn,
    /// interrupting one, taking and releasing the human lease.
    ///
    /// Deliberately not wrapped. A driver that re-exported `dispatch` would be a
    /// second place for the dispatch rules to live.
    pub fn shell_mut(&mut self) -> &mut AgentShell {
        &mut self.shell
    }

    /// Stop after the current step. [`Self::run`] returns.
    pub fn stop(&mut self) {
        self.stopped = true;
    }

    #[must_use]
    pub const fn is_stopped(&self) -> bool {
        self.stopped
    }

    /// Wait for the next thing to happen and let the core handle it.
    ///
    /// Returns the events the core produced, which may be empty: output that
    /// completes no turn is an ordinary wakeup.
    pub async fn step(&mut self, sup: &mut dyn PtySupervisor) -> Result<Vec<ShellEvent>> {
        let mut out = Vec::new();
        if self.stopped {
            return Ok(out);
        }

        let deadline = self.shell.next_deadline();
        let poll_jobs = self
            .jobs
            .iter()
            .any(|j| j.fd.is_none() && j.pid.is_some())
            .then_some(self.cfg.job_poll);

        let due = deadline.is_some_and(|d| d <= Instant::now());
        let wake = if due && !self.last_was_deadline {
            // Checked before anything else can be read, so a flood of output
            // cannot hold a due deadline off: `yes` is still interrupted,
            // escalated and detached on time.
            Wake::Deadline
        } else if self.pty_pending {
            Wake::Pty
        } else {
            // Only immutable borrows in here, so the branches can be written
            // without fighting the handler's `&mut self`.
            let pty = &self.pty;
            let ctl = &self.ctl;
            let jobs = &self.jobs;
            tokio::select! {
                biased;
                r = pty.readable() => {
                    // Cleared before the drain, not after: the drain runs to
                    // `WouldBlock`, so clearing first can only cost a spurious
                    // wakeup, while clearing afterwards can lose bytes that
                    // arrived mid-drain.
                    r.map_err(Error::Io)?.clear_ready();
                    Wake::Pty
                }
                r = ctl.readable() => {
                    r.map_err(Error::Io)?.clear_ready();
                    Wake::Ctl
                }
                job = job_exited(jobs) => Wake::Job(job),
                () = after(poll_jobs) => Wake::JobPoll,
                () = at(deadline) => Wake::Deadline,
            }
        };

        self.last_was_deadline = wake == Wake::Deadline;
        match wake {
            Wake::Pty => {
                self.drain_pty(sup, &mut out)?;
                self.coalesce(sup, &mut out).await?;
                // However much was read, let the rest of the `LocalSet` run
                // before reading more.
                tokio::task::yield_now().await;
            }
            Wake::Ctl => {
                // The shell writes a turn's end mark to the PTY before it
                // writes the end record to the FIFO. Reading the PTY first
                // keeps that order, so the record is never judged against
                // a mark that is merely still in the kernel's buffer.
                self.drain_pty(sup, &mut out)?;
                if !self.stopped {
                    self.drain_ctl(sup, &mut out)?;
                }
            }
            Wake::Job(job) => self.job_exited(job, &mut out),
            Wake::JobPoll => self.poll_unwatched_jobs(&mut out),
            Wake::Deadline => out.extend(self.shell.on_deadline(sup, Instant::now())?),
        }

        self.track_jobs(&out);
        Ok(out)
    }

    /// Step until the shell breaks or [`Self::stop`] is called.
    ///
    /// `on_event` is `FnMut` rather than a channel so the caller decides how
    /// events leave: artmd publishes them, a test collects them, and neither
    /// shape is baked in here.
    pub async fn run(
        &mut self,
        sup: &mut dyn PtySupervisor,
        on_event: &mut dyn FnMut(ShellEvent),
    ) -> Result<()> {
        while !self.stopped {
            for e in self.step(sup).await? {
                // A broken shell is terminal: there is nothing left to read and
                // the caller has to relaunch. The event goes out first, so the
                // reason reaches them.
                let fatal = matches!(e, ShellEvent::Broken { .. });
                on_event(e);
                if fatal {
                    self.stopped = true;
                }
            }
        }
        Ok(())
    }

    /// Write to the shell, waiting for writability instead of failing.
    ///
    /// The core writes its own short fixed lines synchronously, which cannot
    /// fill a PTY's input buffer. A human's paste can, and dropping half of it
    /// would be worse than waiting.
    pub async fn write_input(
        &mut self,
        sup: &mut dyn PtySupervisor,
        bytes: &[u8],
    ) -> Result<usize> {
        let h = self.shell.handle();
        let mut rest = bytes;
        while !rest.is_empty() {
            match sup.write(h, rest) {
                Ok(0) => return Err(Error::Capacity("the shell accepted no input".into())),
                Ok(n) => rest = &rest[n..],
                Err(e) if e.is_would_block() => {
                    self.pty.writable().await.map_err(Error::Io)?.clear_ready();
                }
                Err(e) => return Err(e),
            }
        }
        Ok(bytes.len())
    }

    // --------------------------------------------------------------- reading

    /// Read until the PTY has nothing left or `drain_cap` bytes have been read,
    /// feeding every chunk straight through.
    ///
    /// Stopping at the cap sets `pty_pending`, because the reactor's readiness
    /// was cleared before the drain and will not be re-announced for bytes that
    /// were already there.
    fn drain_pty(&mut self, sup: &mut dyn PtySupervisor, out: &mut Vec<ShellEvent>) -> Result<()> {
        let h = self.shell.handle();
        let cap = self.cfg.drain_cap.max(1);
        let mut taken = 0usize;
        self.pty_pending = false;
        loop {
            if taken >= cap {
                self.pty_pending = true;
                return Ok(());
            }
            match sup.read(h, &mut self.buf) {
                Ok(0) => {
                    // The child closed the terminal. Nothing more will ever
                    // arrive, so this is reported once and the driver stops.
                    self.stopped = true;
                    out.push(ShellEvent::Broken { reason: "the shell closed its terminal".into() });
                    return Ok(());
                }
                Ok(n) => {
                    taken = taken.saturating_add(n);
                    let evs = self.shell.on_pty_bytes(&self.buf[..n], Instant::now());
                    out.extend(evs);
                }
                Err(e) if e.is_would_block() => return Ok(()),
                Err(e) => return Err(e),
            }
        }
    }

    /// Keep draining a burst for up to `read_coalesce`, so one command's output
    /// costs one batch rather than forty.
    async fn coalesce(
        &mut self,
        sup: &mut dyn PtySupervisor,
        out: &mut Vec<ShellEvent>,
    ) -> Result<()> {
        if self.cfg.read_coalesce.is_zero() {
            return Ok(());
        }
        let until = Instant::now() + self.cfg.read_coalesce;
        while !self.stopped && !out.iter().any(urgent) {
            let now = Instant::now();
            if now >= until || self.shell.next_deadline().is_some_and(|d| d <= now) {
                return Ok(());
            }
            let more = if self.pty_pending {
                // Bytes already waiting that the reactor will not announce.
                true
            } else {
                let pty = &self.pty;
                match tokio::time::timeout(until - now, pty.readable()).await {
                    Ok(Ok(mut g)) => {
                        g.clear_ready();
                        true
                    }
                    Ok(Err(e)) => return Err(Error::Io(e)),
                    // The burst is over, which is the common case and not an
                    // error: the window exists to be allowed to expire.
                    Err(_elapsed) => false,
                }
            };
            if !more {
                return Ok(());
            }
            self.drain_pty(sup, out)?;
        }
        Ok(())
    }

    /// Read control records, reassembling a line split across two reads.
    fn drain_ctl(&mut self, sup: &mut dyn PtySupervisor, out: &mut Vec<ShellEvent>) -> Result<()> {
        loop {
            let n = match rustix::io::read(self.ctl.get_ref().as_fd(), &mut self.ctl_buf[..]) {
                // The FIFO is opened read-write precisely so this never
                // happens: a read-only reader sees EOF every time the shell's
                // last writer closes.
                Ok(0) => return Ok(()),
                Ok(n) => n,
                Err(rustix::io::Errno::INTR) => continue,
                Err(e) if e == rustix::io::Errno::AGAIN || e == rustix::io::Errno::WOULDBLOCK => {
                    return Ok(());
                }
                Err(e) => return Err(Error::Io(std::io::Error::from(e))),
            };
            for i in 0..n {
                let b = self.ctl_buf[i];
                if b == b'\n' {
                    // Disjoint fields: the record is read out of `partial` while
                    // the shell is borrowed mutably.
                    let evs = self.shell.on_ctl_line(sup, &self.partial, Instant::now());
                    out.extend(evs);
                    self.partial.clear();
                } else if self.partial.len() < MAX_CTL_LINE {
                    self.partial.push(b);
                }
            }
        }
    }

    // ------------------------------------------------------------------ jobs

    /// Start or stop watching jobs, from the events the core just produced.
    fn track_jobs(&mut self, events: &[ShellEvent]) {
        for e in events {
            match e {
                ShellEvent::JobDetached { job, leader, .. } => {
                    // The core confirmed and kept a pidfd if it could; a dup of
                    // it is what is waited on here. Nothing in the driver opens
                    // a pidfd by number, so nothing here can be fooled by a
                    // recycled pid.
                    let fd = self.shell.job_fd(*job).and_then(|fd| {
                        fd.try_clone_to_owned()
                            .map_err(Error::Io)
                            .and_then(|fd| register(fd, Interest::READABLE))
                            .inspect_err(|error| {
                                tracing::warn!(%job, %error, "could not register a job pidfd");
                            })
                            .ok()
                    });
                    // Without one, a host pid is polled through `/proc` -- for
                    // its status only, never to signal it. `leader` is `None`
                    // when the pids are not host pids, so a job in an isolated
                    // PID namespace is never polled by a number that means
                    // something else here; it stays live until the lifetime
                    // policy abandons it.
                    let pid = if fd.is_none() && self.shell.host_pids() { *leader } else { None };
                    if fd.is_none() && pid.is_none() {
                        tracing::info!(%job, "detached job cannot be watched from the host");
                    }
                    self.jobs.push(JobWatch { job: *job, pid, fd });
                }
                ShellEvent::JobFinished(job, _) => self.jobs.retain(|w| w.job != *job),
                _ => {}
            }
        }
    }

    /// Tell the core a job ended.
    ///
    /// The status is unknown and is reported as unknown. A detached job is
    /// bash's child, not artm's, so there is no status to collect — the job's
    /// log is the result, and inventing an exit code here would be worse than
    /// admitting the exit is all artm saw.
    fn job_exited(&mut self, job: JobId, out: &mut Vec<ShellEvent>) {
        self.jobs.retain(|w| w.job != job);
        let unknown = ExitStatus { code: None, signal: None };
        out.extend(self.shell.on_job_exit(job, unknown, Instant::now()));
    }

    /// Re-check the jobs with no `pidfd` behind them.
    ///
    /// `/proc/<pid>` rather than a signal, because artm is not the job's parent
    /// and must not have to guess at permissions. The caveat is pid reuse: a
    /// recycled pid makes a finished job look live, which the lifetime policy
    /// ends rather than leaving forever. That is the right direction to fail in
    /// — the opposite error would report a running job as finished.
    fn poll_unwatched_jobs(&mut self, out: &mut Vec<ShellEvent>) {
        let gone: Vec<JobId> = self
            .jobs
            .iter()
            .filter(|w| w.fd.is_none())
            .filter(|w| {
                w.pid.is_some_and(|pid| !std::path::Path::new(&format!("/proc/{pid}")).exists())
            })
            .map(|w| w.job)
            .collect();
        for job in gone {
            self.job_exited(job, out);
        }
    }
}

/// Events the coalescing window must never sit on.
fn urgent(e: &ShellEvent) -> bool {
    matches!(
        e,
        ShellEvent::Ready
            | ShellEvent::TurnEnded(..)
            | ShellEvent::AwaitingStdin { .. }
            | ShellEvent::Broken { .. }
    )
}

/// Readable means exited, for every job artm got a `pidfd` for.
///
/// Hand-rolled rather than reached for from `futures`: polling a handful of
/// `AsyncFd`s is six lines, and the alternative is a dependency this crate
/// otherwise has no use for.
fn job_exited(jobs: &[JobWatch]) -> impl Future<Output = JobId> + '_ {
    poll_fn(move |cx| {
        for w in jobs {
            if let Some(fd) = w.fd.as_ref()
                && fd.poll_read_ready(cx).is_ready()
            {
                return Poll::Ready(w.job);
            }
        }
        Poll::Pending
    })
}

/// Sleep until `deadline`, or never.
async fn at(deadline: Option<Instant>) {
    match deadline {
        Some(t) => tokio::time::sleep_until(tokio::time::Instant::from_std(t)).await,
        None => std::future::pending().await,
    }
}

/// Sleep for `every`, or never.
async fn after(every: Option<Duration>) {
    match every {
        Some(d) => tokio::time::sleep(d).await,
        None => std::future::pending().await,
    }
}

/// Register an owned fd with the runtime's reactor.
///
/// `AsyncFd::with_interest` is deprecated in favour of `register_with_interest`,
/// which is `unsafe` because it accepts any `AsRawFd` and cannot know the fd
/// stays open. This crate's lints **forbid** `unsafe`, so the deprecated safe
/// constructor is the only door available — and the condition the new one asks
/// the caller to promise is satisfied here by construction: the argument is an
/// `OwnedFd`, moved into the `AsyncFd`, which therefore holds the only handle to
/// it for exactly as long as it is registered.
///
/// If this ever has to change, it changes in one function.
#[allow(deprecated)]
fn register(fd: OwnedFd, interest: Interest) -> Result<AsyncFd<OwnedFd>> {
    AsyncFd::with_interest(fd, interest).map_err(Error::Io)
}

/// `AsyncFd` requires it, and a blocking fd in this loop would stall every other
/// shell in the daemon.
fn set_nonblocking(fd: &OwnedFd) -> Result<()> {
    let flags = rustix::fs::fcntl_getfl(fd).map_err(|e| Error::Io(std::io::Error::from(e)))?;
    rustix::fs::fcntl_setfl(fd, flags | rustix::fs::OFlags::NONBLOCK)
        .map_err(|e| Error::Io(std::io::Error::from(e)))
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::cell::RefCell;
    use std::path::PathBuf;
    use std::rc::Rc;

    use artm_core::{Key, Size};
    use artm_pty::{PtyConfig, PtyHandle, Signal};

    use crate::budget::Budget;
    use crate::framing::{ShellNonce, TurnSeq};
    use crate::shell::{ShellConfig, ShellPlan};
    use crate::turn::{TurnIntent, TurnOutcome, TurnRequest};

    const NONCE: &str = "0123456789abcdef0123456789abcdef";

    /// A scratch directory removed on drop. The house pattern: never a fixed
    /// path, always cleaned up even when the test panics.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(tag: &str) -> Self {
            let n = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos());
            let p = std::env::temp_dir().join(format!("artm-drv-{tag}-{}-{n}", std::process::id()));
            std::fs::create_dir_all(&p).expect("scratch dir");
            Self(p)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// A supervisor whose PTY is one end of a pipe.
    ///
    /// Not a second `MockSupervisor`: the point is that readiness and data are
    /// the same object, so the driver's read loop is exercised against real
    /// `EAGAIN` from a real fd. Nothing is forked and no terminal exists.
    #[derive(Debug)]
    struct PipeSupervisor {
        read: OwnedFd,
        written: Vec<u8>,
        fg: i32,
    }

    impl PipeSupervisor {
        fn new(read: OwnedFd) -> Self {
            Self { read, written: Vec::new(), fg: 4242 }
        }
    }

    impl PtySupervisor for PipeSupervisor {
        fn spawn(&mut self, _cfg: &PtyConfig) -> Result<PtyHandle> {
            Ok(PtyHandle::from_parts(0, 1))
        }

        fn read(&mut self, _h: PtyHandle, buf: &mut [u8]) -> Result<usize> {
            match rustix::io::read(self.read.as_fd(), buf) {
                Ok(n) => Ok(n),
                Err(e) if e == rustix::io::Errno::AGAIN || e == rustix::io::Errno::WOULDBLOCK => {
                    Err(Error::WouldBlock)
                }
                Err(e) => Err(Error::Io(std::io::Error::from(e))),
            }
        }

        fn write(&mut self, _h: PtyHandle, buf: &[u8]) -> Result<usize> {
            self.written.extend_from_slice(buf);
            Ok(buf.len())
        }

        fn resize(&mut self, _h: PtyHandle, _size: Size) -> Result<()> {
            Ok(())
        }

        fn master_fd(&self, _h: PtyHandle) -> Option<std::os::fd::BorrowedFd<'_>> {
            Some(self.read.as_fd())
        }

        fn exit_fd(&self, _h: PtyHandle) -> Option<std::os::fd::BorrowedFd<'_>> {
            None
        }

        fn reap(&mut self, _h: PtyHandle) -> Result<Option<ExitStatus>> {
            Ok(None)
        }

        fn signal(&mut self, _h: PtyHandle, _sig: Signal) -> Result<()> {
            Ok(())
        }

        fn kill_tree(&mut self, _h: PtyHandle, _grace: Duration) -> Result<()> {
            Ok(())
        }

        fn pid(&self, _h: PtyHandle) -> Option<i32> {
            Some(4242)
        }

        fn close(&mut self, _h: PtyHandle) -> Result<()> {
            Ok(())
        }

        fn foreground_pgrp(&self, _h: PtyHandle) -> Result<i32> {
            Ok(self.fg)
        }

        fn signal_pgrp(&mut self, _h: PtyHandle, _pgid: i32, _sig: Signal) -> Result<()> {
            Ok(())
        }

        fn len(&self) -> usize {
            1
        }
    }

    /// The driver, a pipe standing in for the PTY, and a pipe standing in for
    /// the control FIFO.
    struct Rig {
        _scratch: Scratch,
        sup: PipeSupervisor,
        driver: ShellDriver,
        pty_in: OwnedFd,
        ctl_in: OwnedFd,
        events: Vec<ShellEvent>,
    }

    impl Rig {
        fn new(tag: &str, cfg: DriverConfig) -> Self {
            let scratch = Scratch::new(tag);
            let (pty_r, pty_w) = rustix::pipe::pipe().expect("pipe");
            let (ctl_r, ctl_w) = rustix::pipe::pipe().expect("pipe");

            let mut sup = PipeSupervisor::new(
                pty_r.try_clone().expect("dup the pty read end for the supervisor"),
            );
            let handle = sup
                .spawn(&PtyConfig::new("bash", &scratch.0, Size { rows: 24, cols: 80 }))
                .expect("spawn");
            let plan = ShellPlan {
                dir: scratch.0.clone(),
                ctl_path: scratch.0.join("ctl"),
                rc_path: scratch.0.join("rc"),
                budget: Budget::default(),
                config: ShellConfig::default(),
                nonce: ShellNonce::for_test(NONCE),
                cols: 80,
            };
            let shell = AgentShell::attach(&sup, handle, plan);
            let driver = ShellDriver::with_fds(shell, pty_r, ctl_r, cfg).expect("driver");

            Self {
                _scratch: scratch,
                sup,
                driver,
                pty_in: pty_w,
                ctl_in: ctl_w,
                events: Vec::new(),
            }
        }

        fn pty(&mut self, bytes: &[u8]) {
            let mut rest = bytes;
            while !rest.is_empty() {
                let n = rustix::io::write(self.pty_in.as_fd(), rest).expect("write pty");
                rest = &rest[n..];
            }
        }

        fn ctl(&mut self, line: &str) {
            let s = format!("{line}\n");
            self.ctl_bytes(s.as_bytes());
        }

        /// Raw bytes down the control channel, which is how a record split
        /// across two reads is arranged.
        fn ctl_bytes(&mut self, bytes: &[u8]) {
            let mut rest = bytes;
            while !rest.is_empty() {
                let n = rustix::io::write(self.ctl_in.as_fd(), rest).expect("write ctl");
                rest = &rest[n..];
            }
        }

        /// One step, with a hard ceiling so a wrong test hangs the test rather
        /// than the suite.
        async fn step(&mut self) {
            let evs = tokio::time::timeout(Duration::from_secs(5), self.driver.step(&mut self.sup))
                .await
                .expect("the driver stepped within five seconds")
                .expect("step");
            self.events.extend(evs);
        }

        /// Step until `pred` holds, or fail.
        async fn until(&mut self, what: &str, pred: impl Fn(&[ShellEvent]) -> bool) {
            for _ in 0..64 {
                if pred(&self.events) {
                    return;
                }
                self.step().await;
            }
            panic!("never saw {what}; events: {:?}", self.events);
        }

        fn typed(&self) -> String {
            String::from_utf8_lossy(&self.sup.written).into_owned()
        }

        fn last_outcome(&self) -> Option<&TurnOutcome> {
            self.events.iter().rev().find_map(|e| match e {
                ShellEvent::TurnEnded(_, o) => Some(o),
                _ => None,
            })
        }

        fn prompt(&mut self) {
            self.pty(format!("\x1b]133;A;artm={NONCE}\x07artm:~$ \x1b]133;B\x07").as_bytes());
            let cwd = self._scratch.0.display().to_string();
            self.ctl(&format!("A 0 human '{cwd}' 12345"));
        }

        fn dispatch(&mut self, command: &str, async_after: Option<Duration>) -> TurnSeq {
            let req = TurnRequest {
                intent: TurnIntent::Command { command: command.into(), async_after },
                description: "a turn".into(),
                budget: Budget::default(),
            };
            self.driver.shell_mut().dispatch(&mut self.sup, &req, Instant::now()).expect("dispatch")
        }
    }

    #[tokio::test]
    async fn the_driver_feeds_the_pty_and_the_control_fifo_to_the_same_core() {
        let mut r = Rig::new("turn", DriverConfig::default());
        r.prompt();
        r.until("ready", |e| e.iter().any(|e| matches!(e, ShellEvent::Ready))).await;
        assert!(r.driver.shell().is_ready());

        let seq = r.dispatch("echo hi", None);
        assert_eq!(r.typed(), format!(" __artm_turn {seq}\n"), "one short line, no command text");

        r.pty(format!("\x1b]133;C;artm={NONCE}:{seq}\x07hi\n").as_bytes());
        r.pty(format!("\x1b]133;D;0;artm={NONCE}:{seq}\x07").as_bytes());
        r.ctl(&format!("E {seq} 0 -"));
        r.until("the turn to end", |e| e.iter().any(|e| matches!(e, ShellEvent::TurnEnded(..))))
            .await;

        match r.last_outcome() {
            Some(TurnOutcome::Finished { exit, text, .. }) => {
                assert_eq!(*exit, 0);
                assert_eq!(text.body, "hi\n");
            }
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test]
    async fn the_driver_owns_the_turn_deadline_the_core_refuses_to_own() {
        // The core computes `next_deadline` and acts on `on_deadline`, and never
        // sleeps. This is the half that sleeps.
        let mut r = Rig::new("deadline", DriverConfig::default());
        r.prompt();
        r.until("ready", |e| e.iter().any(|e| matches!(e, ShellEvent::Ready))).await;

        let seq = r.dispatch("sleep 60", Some(Duration::from_millis(50)));
        r.pty(format!("\x1b]133;C;artm={NONCE}:{seq}\x07starting\n").as_bytes());
        r.step().await;
        assert!(!r.typed().contains('\x1a'), "nothing is suspended before the deadline");

        // No sleep in the test: the next step blocks on the driver's own timer,
        // which is the thing under test.
        r.step().await;
        assert!(
            r.typed().contains('\x1a'),
            "the deadline fired and the foreground group was suspended: {:?}",
            r.typed()
        );
    }

    #[tokio::test]
    async fn a_flood_of_output_cannot_hold_off_a_due_deadline() {
        // `yes` keeps the PTY readable forever. The drain stops at its cap, and
        // a due deadline is acted on before any more is read, so the command
        // is still detached on time.
        let cfg = DriverConfig {
            read_buf: 1024,
            drain_cap: 4096,
            read_coalesce: Duration::ZERO,
            ..DriverConfig::default()
        };
        let mut r = Rig::new("flood", cfg);
        r.prompt();
        r.until("ready", |e| e.iter().any(|e| matches!(e, ShellEvent::Ready))).await;

        let seq = r.dispatch("yes", Some(Duration::from_millis(20)));
        r.pty(format!("\x1b]133;C;artm={NONCE}:{seq}\x07").as_bytes());
        // Far more than one drain's worth, and less than a pipe's capacity so
        // the write cannot block the test.
        r.pty(&b"y\n".repeat(24 * 1024));
        r.step().await;
        assert!(r.driver.pty_pending, "the drain stopped at its cap with bytes left");
        assert!(!r.typed().contains('\x1a'));

        tokio::time::sleep(Duration::from_millis(30)).await;
        r.step().await;
        assert!(
            r.typed().contains('\x1a'),
            "the very next step acted on the deadline, flood or not: {:?}",
            r.typed()
        );
        assert!(r.driver.pty_pending, "with the flood still unread");

        // And the flood is still read afterwards, without a new wakeup.
        r.step().await;
        assert!(!r.driver.last_was_deadline);
    }

    #[tokio::test]
    async fn a_control_record_split_across_two_reads_is_still_one_record() {
        // The FIFO has no framing of its own; a record is a line, and a line can
        // arrive in as many reads as the kernel feels like.
        let mut r = Rig::new("split", DriverConfig::default());
        let cwd = r._scratch.0.display().to_string();
        r.ctl_bytes(format!("A 0 human '{cwd}").as_bytes());
        r.step().await;
        assert!(!r.driver.shell().is_ready(), "half a record is not a prompt");

        r.ctl_bytes(b"' 12345\n");
        r.until("ready", |e| e.iter().any(|e| matches!(e, ShellEvent::Ready))).await;
        assert_eq!(r.driver.shell().cwd(), Some(std::path::Path::new(&cwd)));
    }

    #[tokio::test]
    async fn the_shell_closing_its_terminal_is_reported_as_broken_and_stops_the_driver() {
        let mut r = Rig::new("eof", DriverConfig::default());
        r.prompt();
        r.until("ready", |e| e.iter().any(|e| matches!(e, ShellEvent::Ready))).await;

        // Drop every writer: the next read is EOF, which for a PTY means the
        // child closed the terminal.
        let Rig { pty_in, .. } = &mut r;
        let dead = std::mem::replace(pty_in, rustix::pipe::pipe().expect("pipe").1);
        drop(dead);

        let mut ran = false;
        r.driver
            .run(&mut r.sup, &mut |e| {
                ran = true;
                r.events.push(e);
            })
            .await
            .expect("run");
        assert!(ran, "run delivered the event before returning");
        assert!(
            r.events.iter().any(|e| matches!(e, ShellEvent::Broken { .. })),
            "events: {:?}",
            r.events
        );
        assert!(r.driver.is_stopped());
    }

    #[tokio::test]
    async fn an_oversized_control_record_is_truncated_rather_than_growing_a_buffer() {
        // A FIFO anybody in the sandbox can write to must not be able to make
        // artm allocate without bound. The record is written in pipe-sized
        // pieces, with a step between each, because a single write of this much
        // would block on the pipe itself.
        let mut r = Rig::new("huge", DriverConfig::default());
        let chunk = vec![b'x'; 8 * 1024];
        r.ctl_bytes(b"Z ");
        for _ in 0..12 {
            r.ctl_bytes(&chunk);
            r.step().await;
        }
        r.ctl_bytes(b"\n");
        r.until("the framing to degrade", |e| {
            e.iter().any(|e| matches!(e, ShellEvent::FramingDegraded { .. }))
        })
        .await;
        // 96 KiB went in; at most MAX_CTL_LINE of it was ever held.
        assert!(
            r.driver.partial.capacity() <= MAX_CTL_LINE + 8 * 1024,
            "the line buffer grew to {}",
            r.driver.partial.capacity()
        );
    }

    #[tokio::test]
    async fn the_driver_runs_on_a_local_set_and_needs_no_send() {
        // artmd's whole shape rests on this: every crate below it owns its state
        // behind `&mut self` with no locking, which only survives if the tasks
        // driving that state are allowed to be `!Send`.
        let local = tokio::task::LocalSet::new();
        let seen: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
        let sink = Rc::clone(&seen);

        local
            .run_until(async move {
                let mut r = Rig::new("localset", DriverConfig::default());
                let handle = tokio::task::spawn_local(async move {
                    // `Rc` in the task is the proof: this future is not `Send`,
                    // and nothing in the driver's API asked it to be.
                    r.prompt();
                    for _ in 0..8 {
                        let evs = r.driver.step(&mut r.sup).await.expect("step");
                        for e in &evs {
                            sink.borrow_mut().push(format!("{e:?}"));
                        }
                        if r.driver.shell().is_ready() {
                            break;
                        }
                    }
                });
                handle.await.expect("the local task finished");
            })
            .await;

        assert!(
            seen.borrow().iter().any(|e| e.contains("Ready")),
            "the shell came up inside the LocalSet: {:?}",
            seen.borrow()
        );
    }

    #[tokio::test]
    async fn input_too_large_for_one_write_is_written_in_full() {
        let mut r = Rig::new("write", DriverConfig::default());
        let big = vec![b'x'; 128 * 1024];
        let n = r.driver.write_input(&mut r.sup, &big).await.expect("write");
        assert_eq!(n, big.len());
        assert_eq!(r.sup.written.len(), big.len());
    }

    #[tokio::test]
    async fn a_supervisor_with_no_controller_fd_is_refused_with_a_reason() {
        // `MockSupervisor` is one: the transcript tests drive the core directly
        // and need no fd at all. Saying so beats a panic at attach time.
        let scratch = Scratch::new("nofd");
        let mut sup = artm_pty::MockSupervisor::new();
        let handle = sup
            .spawn(&PtyConfig::new("bash", &scratch.0, Size { rows: 24, cols: 80 }))
            .expect("spawn");
        let plan = ShellPlan {
            dir: scratch.0.clone(),
            ctl_path: scratch.0.join("ctl"),
            rc_path: scratch.0.join("rc"),
            budget: Budget::default(),
            config: ShellConfig::default(),
            nonce: ShellNonce::for_test(NONCE),
            cols: 80,
        };
        let shell = AgentShell::attach(&sup, handle, plan);
        let (ctl, _w) = rustix::pipe::pipe().expect("pipe");
        let err = ShellDriver::attach(&sup, shell, ctl, DriverConfig::default())
            .expect_err("no controller fd");
        assert!(matches!(err, Error::Unsupported(ref m) if m.contains("controller fd")), "{err}");
    }
}
