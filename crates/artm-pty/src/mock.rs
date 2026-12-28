//! A scripted supervisor for tests.
//!
//! Exists so the session, daemon and agent layers can be tested without forking.
//! That matters most for the agentic classifiers: feeding a recorded transcript
//! through a mock pane is how harness state detection becomes reviewable instead
//! of a matter of opinion.

use std::collections::VecDeque;
use std::time::Duration;

use artm_core::{Error, Result, Size, SlotMap};

use crate::supervisor::{ExitStatus, PtyConfig, PtyHandle, PtySupervisor, Signal};

#[derive(Debug, Default)]
struct MockEntry {
    /// Chunks handed out one per `read`, so tests can control batching — which is
    /// what exercises escape sequences split across reads.
    output: VecDeque<Vec<u8>>,
    /// Everything written to the child, for assertions about what artm sent.
    input: Vec<u8>,
    exit_after_drain: Option<ExitStatus>,
    exited: Option<ExitStatus>,
    size: Size,
    signals: Vec<Signal>,
    argv: Vec<std::ffi::OsString>,
    /// The cgroup leaf this child was told to join, which a mock cannot
    /// actually join. Recorded so a caller's test can assert that the leaf
    /// reached the spawn at all: the whole value of joining before `exec` is
    /// lost if the daemon forgets to pass it, and that is a mistake no real
    /// run would report.
    cgroup: Option<std::path::PathBuf>,
    /// What `foreground_pgrp` reports. Defaults to the shell's own pid, i.e.
    /// "nothing is running", which is the state a test usually wants.
    fg_pgrp: i32,
    /// Group-targeted signals, as `(pgid, signal)`, so a test can assert that a
    /// turn was interrupted without the shell being touched.
    pgrp_signals: Vec<(i32, Signal)>,
}

/// A supervisor that forks nothing.
#[derive(Debug, Default)]
pub struct MockSupervisor {
    slots: SlotMap<PtyHandle, MockEntry>,
    /// Scripts consumed by successive `spawn` calls, oldest first.
    scripts: VecDeque<Script>,
    /// Fail the next `spawn` with this error.
    pub fail_next_spawn: Option<String>,
    /// Background jobs a test has declared, for [`PtySupervisor::watch_job`].
    /// Behind a `RefCell` because `watch_job` takes `&self`, as the real one
    /// does, and still has to remember the pipe it handed out.
    jobs: std::cell::RefCell<Vec<MockJob>>,
    /// The most one `read` hands over, whatever the caller's buffer.
    ///
    /// A real pty master returns about 4 KiB per read however large the
    /// buffer is, so "a read shorter than my buffer" does not mean "nothing
    /// more is waiting". Without a cap the mock hands over whole chunks, and a
    /// reader that stopped at the first short read looked correct.
    pub read_cap: Option<usize>,
    /// Let `reap` report a scripted exit while output is still buffered.
    ///
    /// The kernel's order: a child can exit, and be reaped, before anybody has
    /// read what it wrote to the pty. By default the mock only reports an exit
    /// once its output is drained, which hid a reader that closed the pty on
    /// reap with the child's last output still in it.
    pub reap_before_drain: bool,
}

/// A pretend job. Its "pidfd" is the read end of a pipe whose write ends the
/// mock holds; ending the job drops them, so the read end reports hang-up
/// exactly as a pidfd reports exit.
#[derive(Debug)]
struct MockJob {
    leader: i32,
    pgid: i32,
    parent: i32,
    alive: bool,
    writers: Vec<std::os::fd::OwnedFd>,
}

/// What a mock child will do.
#[derive(Debug, Clone, Default)]
pub struct Script {
    pub chunks: Vec<Vec<u8>>,
    pub exit: Option<ExitStatus>,
}

impl Script {
    /// One chunk of output, then exit 0.
    #[must_use]
    pub fn say(text: impl AsRef<[u8]>) -> Self {
        Self {
            chunks: vec![text.as_ref().to_vec()],
            exit: Some(ExitStatus { code: Some(0), signal: None }),
        }
    }

    /// Output chunks with no exit: the child stays alive, like a REPL.
    #[must_use]
    pub fn stream(chunks: impl IntoIterator<Item = Vec<u8>>) -> Self {
        Self { chunks: chunks.into_iter().collect(), exit: None }
    }

    #[must_use]
    pub fn exiting(mut self, code: i32) -> Self {
        self.exit = Some(ExitStatus { code: Some(code), signal: None });
        self
    }
}

impl MockSupervisor {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Queue what the next spawned child will do.
    pub fn push_script(&mut self, s: Script) {
        self.scripts.push_back(s);
    }

    /// Everything artm has written to this child.
    #[must_use]
    pub fn written(&self, h: PtyHandle) -> Option<&[u8]> {
        Some(self.slots.get(h)?.input.as_slice())
    }

    /// Signals artm has sent to this child.
    #[must_use]
    pub fn signals(&self, h: PtyHandle) -> Option<&[Signal]> {
        Some(self.slots.get(h)?.signals.as_slice())
    }

    /// Group-targeted signals, as `(pgid, signal)`.
    ///
    /// Distinct from [`Self::signals`] on purpose: interrupting the command a
    /// shell is running and killing the shell itself are the two outcomes the
    /// detach ladder must never confuse, and the assertion should be able to
    /// tell them apart.
    #[must_use]
    pub fn pgrp_signals(&self, h: PtyHandle) -> Option<&[(i32, Signal)]> {
        Some(self.slots.get(h)?.pgrp_signals.as_slice())
    }

    /// Pretend a command is in the foreground of this PTY.
    pub fn set_foreground_pgrp(&mut self, h: PtyHandle, pgid: i32) {
        if let Some(e) = self.slots.get_mut(h) {
            e.fg_pgrp = pgid;
        }
    }

    #[must_use]
    pub fn argv(&self, h: PtyHandle) -> Option<&[std::ffi::OsString]> {
        Some(self.slots.get(h)?.argv.as_slice())
    }

    #[must_use]
    pub fn size(&self, h: PtyHandle) -> Option<Size> {
        Some(self.slots.get(h)?.size)
    }

    /// The cgroup leaf this child was told to join. See [`PtyConfig::cgroup`].
    #[must_use]
    pub fn cgroup(&self, h: PtyHandle) -> Option<&std::path::Path> {
        self.slots.get(h)?.cgroup.as_deref()
    }

    /// Append output a test wants the pane to produce later.
    pub fn feed_output(&mut self, h: PtyHandle, bytes: impl AsRef<[u8]>) -> Result<()> {
        let e = self.slots.get_mut(h).ok_or_else(|| Error::NotFound(format!("{h:?}")))?;
        e.output.push_back(bytes.as_ref().to_vec());
        Ok(())
    }

    /// Declare a background job, as `(leader, pgid, parent)`, that
    /// [`PtySupervisor::watch_job`] will confirm.
    pub fn add_job(&self, leader: i32, pgid: i32, parent: i32) {
        self.jobs.borrow_mut().push(MockJob {
            leader,
            pgid,
            parent,
            alive: true,
            writers: Vec::new(),
        });
    }

    /// The job led by `leader` exits: every pidfd handed out for it becomes
    /// readable, and it can no longer be confirmed or signalled.
    pub fn end_job(&self, leader: i32) {
        for j in self.jobs.borrow_mut().iter_mut().filter(|j| j.leader == leader) {
            j.alive = false;
            j.writers.clear();
        }
    }

    /// Make the child exit now.
    pub fn force_exit(&mut self, h: PtyHandle, status: ExitStatus) -> Result<()> {
        let e = self.slots.get_mut(h).ok_or_else(|| Error::NotFound(format!("{h:?}")))?;
        e.exit_after_drain = Some(status);
        Ok(())
    }
}

impl PtySupervisor for MockSupervisor {
    fn spawn(&mut self, cfg: &PtyConfig) -> Result<PtyHandle> {
        if let Some(msg) = self.fail_next_spawn.take() {
            return Err(Error::Io(std::io::Error::other(msg)));
        }
        cfg.program()?;
        let script = self.scripts.pop_front().unwrap_or_default();
        let h = self.slots.insert(MockEntry {
            output: script.chunks.into_iter().collect(),
            input: Vec::new(),
            exit_after_drain: script.exit,
            exited: None,
            size: cfg.size,
            signals: Vec::new(),
            argv: cfg.argv.clone(),
            cgroup: cfg.cgroup.clone(),
            fg_pgrp: 0,
            pgrp_signals: Vec::new(),
        });
        // Default the foreground group to the child's own pid: "at a prompt,
        // nothing running", which is the state a test almost always wants.
        if let Some(pid) = self.pid(h)
            && let Some(e) = self.slots.get_mut(h)
        {
            e.fg_pgrp = pid;
        }
        Ok(h)
    }

    fn read(&mut self, h: PtyHandle, buf: &mut [u8]) -> Result<usize> {
        let cap = self.read_cap.unwrap_or(usize::MAX);
        let e = self.slots.get_mut(h).ok_or_else(|| Error::NotFound(format!("{h:?}")))?;
        match e.output.pop_front() {
            Some(chunk) => {
                let n = chunk.len().min(buf.len()).min(cap);
                buf[..n].copy_from_slice(&chunk[..n]);
                if n < chunk.len() {
                    // Short buffer: keep the remainder for the next read.
                    e.output.push_front(chunk[n..].to_vec());
                }
                Ok(n)
            }
            // Drained. A child with an exit status now reports EOF; one without
            // stays alive and simply has nothing to say.
            None if e.exit_after_drain.is_some() => {
                e.exited = e.exit_after_drain;
                Ok(0)
            }
            None => Err(Error::WouldBlock),
        }
    }

    fn write(&mut self, h: PtyHandle, buf: &[u8]) -> Result<usize> {
        let e = self.slots.get_mut(h).ok_or_else(|| Error::NotFound(format!("{h:?}")))?;
        e.input.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn resize(&mut self, h: PtyHandle, size: Size) -> Result<()> {
        let e = self.slots.get_mut(h).ok_or_else(|| Error::NotFound(format!("{h:?}")))?;
        e.size = size;
        Ok(())
    }

    fn master_fd(&self, _h: PtyHandle) -> Option<std::os::fd::BorrowedFd<'_>> {
        None
    }

    fn exit_fd(&self, _h: PtyHandle) -> Option<std::os::fd::BorrowedFd<'_>> {
        None
    }

    fn reap(&mut self, h: PtyHandle) -> Result<Option<ExitStatus>> {
        let early = self.reap_before_drain;
        let e = self.slots.get_mut(h).ok_or_else(|| Error::NotFound(format!("{h:?}")))?;
        if e.exited.is_none() && (e.output.is_empty() || early) {
            e.exited = e.exit_after_drain;
        }
        Ok(e.exited)
    }

    fn signal(&mut self, h: PtyHandle, sig: Signal) -> Result<()> {
        let e = self.slots.get_mut(h).ok_or_else(|| Error::NotFound(format!("{h:?}")))?;
        e.signals.push(sig);
        if sig == Signal::Kill {
            e.exited = Some(ExitStatus { code: None, signal: Some(9) });
        }
        Ok(())
    }

    fn kill_tree(&mut self, h: PtyHandle, _grace: Duration) -> Result<()> {
        self.signal(h, Signal::Hup)?;
        self.signal(h, Signal::Kill)
    }

    fn pid(&self, h: PtyHandle) -> Option<i32> {
        // A stable fake pid derived from the slot, so tests can assert on it.
        Some(i32::try_from(artm_core::Key::slot(h)).unwrap_or(-1) + 1000)
    }

    fn close(&mut self, h: PtyHandle) -> Result<()> {
        self.slots.remove(h).map(|_| ()).ok_or_else(|| Error::NotFound(format!("{h:?}")))
    }

    fn foreground_pgrp(&self, h: PtyHandle) -> Result<i32> {
        let e = self.slots.get(h).ok_or_else(|| Error::NotFound("pty handle".into()))?;
        Ok(e.fg_pgrp)
    }

    fn signal_pgrp(&mut self, h: PtyHandle, pgid: i32, sig: Signal) -> Result<()> {
        let e = self.slots.get_mut(h).ok_or_else(|| Error::NotFound("pty handle".into()))?;
        e.pgrp_signals.push((pgid, sig));
        Ok(())
    }

    fn watch_job(&self, leader: i32, pgid: i32, parent: i32) -> Result<std::os::fd::OwnedFd> {
        let mut jobs = self.jobs.borrow_mut();
        let j = jobs
            .iter_mut()
            .find(|j| j.leader == leader && j.alive)
            .ok_or_else(|| Error::NotFound(format!("no live job led by {leader}")))?;
        if j.pgid != pgid || j.parent != parent {
            return Err(Error::Refused(format!("pid {leader} is not the job described")));
        }
        let (r, w) = rustix::pipe::pipe().map_err(|e| Error::Io(e.into()))?;
        j.writers.push(w);
        Ok(r)
    }

    fn signal_job(
        &mut self,
        h: PtyHandle,
        leader: std::os::fd::BorrowedFd<'_>,
        pgid: i32,
        sig: Signal,
    ) -> Result<()> {
        if crate::supervisor::has_exited(leader) {
            return Err(Error::NotFound("the job's leader has exited".into()));
        }
        let e = self.slots.get_mut(h).ok_or_else(|| Error::NotFound("pty handle".into()))?;
        e.pgrp_signals.push((pgid, sig));
        Ok(())
    }

    fn len(&self) -> usize {
        self.slots.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> PtyConfig {
        PtyConfig::new("/bin/false", "/tmp", Size::new(80, 24))
    }

    #[test]
    fn scripted_output_is_delivered_chunk_by_chunk() {
        let mut sup = MockSupervisor::new();
        sup.push_script(Script::stream([b"first".to_vec(), b"second".to_vec()]));
        let h = sup.spawn(&cfg()).unwrap();

        let mut buf = [0u8; 64];
        let n = sup.read(h, &mut buf).unwrap();
        assert_eq!(&buf[..n], b"first");
        let n = sup.read(h, &mut buf).unwrap();
        assert_eq!(&buf[..n], b"second");
        assert!(sup.read(h, &mut buf).unwrap_err().is_would_block(), "a live child just waits");
    }

    #[test]
    fn a_short_buffer_leaves_the_remainder_for_the_next_read() {
        let mut sup = MockSupervisor::new();
        sup.push_script(Script::stream([b"abcdef".to_vec()]));
        let h = sup.spawn(&cfg()).unwrap();
        let mut buf = [0u8; 2];
        assert_eq!(sup.read(h, &mut buf).unwrap(), 2);
        assert_eq!(&buf, b"ab");
        assert_eq!(sup.read(h, &mut buf).unwrap(), 2);
        assert_eq!(&buf, b"cd");
    }

    #[test]
    fn an_exiting_script_reports_eof_then_a_status() {
        let mut sup = MockSupervisor::new();
        sup.push_script(Script::say("done").exiting(7));
        let h = sup.spawn(&cfg()).unwrap();
        let mut buf = [0u8; 64];
        assert!(sup.read(h, &mut buf).unwrap() > 0);
        assert_eq!(sup.read(h, &mut buf).unwrap(), 0, "drained means EOF");
        assert_eq!(sup.reap(h).unwrap(), Some(ExitStatus { code: Some(7), signal: None }));
    }

    #[test]
    fn writes_and_signals_are_recorded_for_assertions() {
        let mut sup = MockSupervisor::new();
        let h = sup.spawn(&cfg()).unwrap();
        sup.write(h, b"hello").unwrap();
        sup.write(h, b" world").unwrap();
        assert_eq!(sup.written(h).unwrap(), b"hello world");
        sup.signal(h, Signal::Int).unwrap();
        assert_eq!(sup.signals(h).unwrap(), &[Signal::Int]);
    }

    #[test]
    fn kill_tree_escalates_to_kill_and_sets_the_status() {
        let mut sup = MockSupervisor::new();
        let h = sup.spawn(&cfg()).unwrap();
        sup.kill_tree(h, Duration::from_millis(1)).unwrap();
        assert_eq!(sup.signals(h).unwrap(), &[Signal::Hup, Signal::Kill]);
        assert_eq!(sup.reap(h).unwrap().unwrap().signal, Some(9));
    }

    #[test]
    fn spawn_failure_can_be_injected() {
        let mut sup = MockSupervisor::new();
        sup.fail_next_spawn = Some("no such harness".into());
        assert!(sup.spawn(&cfg()).is_err());
        assert!(sup.spawn(&cfg()).is_ok(), "only the next spawn fails");
    }

    #[test]
    fn a_read_cap_makes_reads_short_with_more_still_waiting() {
        let mut sup = MockSupervisor { read_cap: Some(3), ..MockSupervisor::default() };
        sup.push_script(Script::stream([b"abcdefg".to_vec()]));
        let h = sup.spawn(&cfg()).unwrap();
        let mut buf = [0u8; 64];
        assert_eq!(sup.read(h, &mut buf).unwrap(), 3, "short, though the buffer is not full");
        assert_eq!(&buf[..3], b"abc");
        assert_eq!(sup.read(h, &mut buf).unwrap(), 3);
        assert_eq!(sup.read(h, &mut buf).unwrap(), 1);
        assert!(sup.read(h, &mut buf).unwrap_err().is_would_block());
    }

    #[test]
    fn reap_before_drain_reports_an_exit_with_output_still_buffered() {
        let mut sup = MockSupervisor { reap_before_drain: true, ..MockSupervisor::default() };
        sup.push_script(Script::say("last words").exiting(3));
        let h = sup.spawn(&cfg()).unwrap();
        assert_eq!(sup.reap(h).unwrap(), Some(ExitStatus { code: Some(3), signal: None }));
        let mut buf = [0u8; 64];
        let n = sup.read(h, &mut buf).unwrap();
        assert_eq!(&buf[..n], b"last words", "the output is still there to be read");
        assert_eq!(sup.read(h, &mut buf).unwrap(), 0, "and then EOF");
    }

    #[test]
    fn test_output_can_be_appended_after_spawn() {
        let mut sup = MockSupervisor::new();
        let h = sup.spawn(&cfg()).unwrap();
        sup.feed_output(h, b"later").unwrap();
        let mut buf = [0u8; 16];
        let n = sup.read(h, &mut buf).unwrap();
        assert_eq!(&buf[..n], b"later");
    }
}
