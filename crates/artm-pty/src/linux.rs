//! The real supervisor.

use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::process::Child;
use std::time::{Duration, Instant};

use artm_core::{Error, Result, Size, SlotMap};
use rustix::process::{Pid, PidfdFlags};

use crate::spawn::{self, io_err_nonblock};
use crate::supervisor::{ExitStatus, PtyConfig, PtyHandle, PtySupervisor, Signal};

/// What the next escalation step will send. `kill_tree` sends `SIGHUP`
/// immediately, so the first pending stage is already `Term`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KillStage {
    Term,
    Kill,
    Done,
}

#[derive(Debug)]
struct Kill {
    stage: KillStage,
    next_at: Instant,
    step: Duration,
}

#[derive(Debug)]
struct Entry {
    controller: OwnedFd,
    /// `None` only if `pidfd_open` failed, in which case exit can only be
    /// detected by polling `reap` — which is what `artmd` does on its frame
    /// tick regardless, and what a caller watching this fd falls back to.
    pidfd: Option<OwnedFd>,
    child: Child,
    pid: i32,
    exited: Option<ExitStatus>,
    kill: Option<Kill>,
    size: Size,
}

/// PTYs and children, over `rustix`.
#[derive(Debug, Default)]
pub struct LinuxPtySupervisor {
    slots: SlotMap<PtyHandle, Entry>,
}

impl LinuxPtySupervisor {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn entry(&self, h: PtyHandle) -> Result<&Entry> {
        self.slots.get(h).ok_or_else(|| Error::NotFound(format!("{h:?}")))
    }

    fn entry_mut(&mut self, h: PtyHandle) -> Result<&mut Entry> {
        self.slots.get_mut(h).ok_or_else(|| Error::NotFound(format!("{h:?}")))
    }

    /// Advance any in-progress kill escalations.
    ///
    /// Called from the daemon's timer tick rather than by blocking inside
    /// `kill_tree`, because a grace period must not stall the event loop.
    pub fn escalate_kills(&mut self, now: Instant) {
        let mut pending: Vec<(PtyHandle, KillStage, i32)> = Vec::new();
        for (h, e) in self.slots.iter() {
            if e.exited.is_some() {
                continue;
            }
            if let Some(k) = &e.kill
                && k.stage != KillStage::Done
                && now >= k.next_at
            {
                pending.push((h, k.stage, e.pid));
            }
        }
        for (h, stage, pid) in pending {
            let (sig, next) = match stage {
                KillStage::Term => (Signal::Term, KillStage::Kill),
                _ => (Signal::Kill, KillStage::Done),
            };
            tracing::debug!(?h, pid, ?sig, "escalating kill");
            let _ = send_signal(pid, sig);
            if let Ok(e) = self.entry_mut(h)
                && let Some(k) = &mut e.kill
            {
                k.stage = next;
                k.next_at = now + k.step;
            }
        }
    }

    /// The soonest moment [`Self::escalate_kills`] would do something, so the
    /// daemon can arm its timer instead of polling.
    #[must_use]
    pub fn next_kill_deadline(&self) -> Option<Instant> {
        self.slots
            .values()
            .filter(|e| e.exited.is_none())
            .filter_map(|e| e.kill.as_ref())
            .filter(|k| k.stage != KillStage::Done)
            .map(|k| k.next_at)
            .min()
    }

    /// Handles whose children have exited but whose status has not been collected.
    pub fn pending_reaps(&self) -> impl Iterator<Item = PtyHandle> + '_ {
        self.slots.iter().filter(|(_, e)| e.exited.is_none()).map(|(h, _)| h)
    }
}

/// Map artm's signal vocabulary onto rustix's.
fn raw_signal(sig: Signal) -> rustix::process::Signal {
    use rustix::process::Signal as S;
    match sig {
        Signal::Int => S::INT,
        Signal::Term => S::TERM,
        Signal::Hup => S::HUP,
        Signal::Kill => S::KILL,
        Signal::Quit => S::QUIT,
        Signal::Cont => S::CONT,
        Signal::Winch => S::WINCH,
    }
}

fn send_signal(pid: i32, sig: Signal) -> Result<()> {
    let s = raw_signal(sig);
    let pid = Pid::from_raw(pid).ok_or_else(|| Error::NotFound("pid 0".into()))?;
    // The child is a session and process-group leader thanks to `setsid`, so its
    // pid is also its pgid: signalling the group reaches the agent's own children.
    rustix::process::kill_process_group(pid, s).map_err(|e| Error::Io(e.into()))
}

impl PtySupervisor for LinuxPtySupervisor {
    fn spawn(&mut self, cfg: &PtyConfig) -> Result<PtyHandle> {
        let pair = spawn::open_pty(cfg.size)?;
        let child = spawn::spawn_child(cfg, &pair.user)?;
        // Dropping the user side in the parent is essential: while the parent
        // holds it open, reads on the controller never report EOF, so a pane whose
        // child exited would appear to hang forever.
        drop(pair.user);

        let pid = i32::try_from(child.id()).unwrap_or(-1);
        let pidfd = Pid::from_raw(pid)
            .and_then(|p| rustix::process::pidfd_open(p, PidfdFlags::empty()).ok());
        if pidfd.is_none() {
            tracing::warn!(pid, "pidfd_open failed; exit will be detected by polling");
        }

        let h = self.slots.insert(Entry {
            controller: pair.controller,
            pidfd,
            child,
            pid,
            exited: None,
            kill: None,
            size: cfg.size,
        });
        tracing::info!(?h, pid, argv = ?cfg.argv, "spawned pane child");
        Ok(h)
    }

    fn read(&mut self, h: PtyHandle, buf: &mut [u8]) -> Result<usize> {
        let e = self.entry(h)?;
        // EIO on a PTY controller means the child side is gone; report it as EOF
        // rather than as an error, because that is what it means here.
        match rustix::io::read(e.controller.as_fd(), buf) {
            Ok(n) => Ok(n),
            Err(err) if err == rustix::io::Errno::IO => Ok(0),
            Err(err) => Err(io_err_nonblock(err)),
        }
    }

    fn write(&mut self, h: PtyHandle, buf: &[u8]) -> Result<usize> {
        let e = self.entry(h)?;
        rustix::io::write(e.controller.as_fd(), buf).map_err(io_err_nonblock)
    }

    fn resize(&mut self, h: PtyHandle, size: Size) -> Result<()> {
        let e = self.entry_mut(h)?;
        if e.size == size {
            return Ok(());
        }
        spawn::set_winsize(e.controller.as_fd(), size)?;
        e.size = size;
        Ok(())
    }

    fn master_fd(&self, h: PtyHandle) -> Option<BorrowedFd<'_>> {
        Some(self.slots.get(h)?.controller.as_fd())
    }

    fn exit_fd(&self, h: PtyHandle) -> Option<BorrowedFd<'_>> {
        Some(self.slots.get(h)?.pidfd.as_ref()?.as_fd())
    }

    fn reap(&mut self, h: PtyHandle) -> Result<Option<ExitStatus>> {
        let e = self.entry_mut(h)?;
        if let Some(status) = e.exited {
            return Ok(Some(status));
        }
        // `try_wait` is a non-blocking `waitpid`. The pidfd tells the event loop
        // *when* to call this; std does the collecting.
        match e.child.try_wait().map_err(Error::Io)? {
            None => Ok(None),
            Some(status) => {
                use std::os::unix::process::ExitStatusExt;
                let st = ExitStatus { code: status.code(), signal: status.signal() };
                e.exited = Some(st);
                if let Some(k) = &mut e.kill {
                    k.stage = KillStage::Done;
                }
                tracing::info!(?h, pid = e.pid, %st, "pane child exited");
                Ok(Some(st))
            }
        }
    }

    fn signal(&mut self, h: PtyHandle, sig: Signal) -> Result<()> {
        let e = self.entry(h)?;
        if e.exited.is_some() {
            return Ok(());
        }
        send_signal(e.pid, sig)
    }

    fn kill_tree(&mut self, h: PtyHandle, grace: Duration) -> Result<()> {
        let now = Instant::now();
        // Half the grace to TERM, the other half to KILL.
        let step = grace / 2;
        let pid = {
            let e = self.entry_mut(h)?;
            if e.exited.is_some() {
                return Ok(());
            }
            e.kill = Some(Kill { stage: KillStage::Term, next_at: now + step, step });
            e.pid
        };
        tracing::info!(?h, pid, ?grace, "killing pane tree: HUP, then TERM, then KILL");
        send_signal(pid, Signal::Hup)
    }

    fn pid(&self, h: PtyHandle) -> Option<i32> {
        Some(self.slots.get(h)?.pid)
    }

    fn close(&mut self, h: PtyHandle) -> Result<()> {
        match self.slots.remove(h) {
            Some(mut e) => {
                if e.exited.is_none() {
                    // Never leave an orphan behind: an unreaped child whose slot
                    // is being dropped gets killed and waited for.
                    tracing::warn!(?h, pid = e.pid, "closing a pane with a live child; killing it");
                    let _ = send_signal(e.pid, Signal::Kill);
                    let _ = e.child.wait();
                }
                Ok(())
            }
            None => Err(Error::NotFound(format!("{h:?}"))),
        }
    }

    fn foreground_pgrp(&self, h: PtyHandle) -> Result<i32> {
        let e = self.entry(h)?;
        // The controller side answers for the whole terminal, so this is the
        // group that would receive a ^C typed into this pane right now.
        let pgid = rustix::termios::tcgetpgrp(e.controller.as_fd())
            .map_err(|err| Error::Io(err.into()))?;
        Ok(pgid.as_raw_nonzero().get())
    }

    fn signal_pgrp(&mut self, h: PtyHandle, pgid: i32, sig: Signal) -> Result<()> {
        // Prove the handle is live before signalling: a recycled slot must not
        // let a stale pgid be signalled through a new pane.
        let _ = self.entry(h)?;
        let pid = Pid::from_raw(pgid).ok_or_else(|| Error::NotFound("pgid 0".into()))?;
        rustix::process::kill_process_group(pid, raw_signal(sig))
            .map_err(|err| Error::Io(err.into()))
    }

    fn watch_pid(&self, pid: i32) -> Result<OwnedFd> {
        let p = Pid::from_raw(pid).ok_or_else(|| Error::NotFound("pid 0".into()))?;
        rustix::process::pidfd_open(p, PidfdFlags::empty()).map_err(|e| {
            // The usual cause is a PID namespace: the job is real but invisible
            // from here, so the caller must fall back rather than assume death.
            Error::Unsupported(format!("pidfd_open({pid}) failed: {e}"))
        })
    }

    fn len(&self) -> usize {
        self.slots.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use artm_core::Key;
    use std::os::fd::AsRawFd;

    fn wait_for_exit(sup: &mut LinuxPtySupervisor, h: PtyHandle) -> ExitStatus {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(st) = sup.reap(h).expect("reap should not error") {
                return st;
            }
            assert!(Instant::now() < deadline, "child did not exit in time");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Drain a pane until EOF, so output written just before exit is not lost.
    fn drain(sup: &mut LinuxPtySupervisor, h: PtyHandle, for_: Duration) -> Vec<u8> {
        let mut out = Vec::new();
        let deadline = Instant::now() + for_;
        let mut buf = [0u8; 4096];
        while Instant::now() < deadline {
            match sup.read(h, &mut buf) {
                Ok(0) => break,
                Ok(n) => out.extend_from_slice(&buf[..n]),
                Err(e) if e.is_would_block() => std::thread::sleep(Duration::from_millis(5)),
                Err(e) => panic!("read failed: {e}"),
            }
        }
        out
    }

    /// A cgroup v2 leaf of this test's own, removed when it goes out of scope.
    ///
    /// Built *below* whatever cgroup this process is in rather than beside it,
    /// so it cannot collide with a leaf a running `artmd` owns — a test that
    /// removed a live agent's cgroup would be a far worse bug than the one it
    /// was checking for. `None` where the host delegates nothing, which is a
    /// container or a cgroup v1 machine, and a skipped test rather than a
    /// failed one.
    struct TestLeaf {
        subtree: std::path::PathBuf,
        leaf: std::path::PathBuf,
    }

    impl TestLeaf {
        fn new() -> Option<Self> {
            let own = std::fs::read_to_string("/proc/self/cgroup")
                .ok()?
                .lines()
                .find_map(|l| l.strip_prefix("0::").map(str::to_owned))?;
            let dir = std::path::Path::new("/sys/fs/cgroup").join(own.trim_start_matches('/'));
            // The parent is the one that delegates to its children: on a
            // systemd user session this process's own scope delegates nothing
            // and the slice above it delegates everything. In the container
            // this test is meant to run in, `artmd` has already moved itself
            // into a leaf of the namespace root, so the parent is that root.
            let base = dir.parent()?.to_path_buf();
            let delegated = std::fs::read_to_string(base.join("cgroup.subtree_control")).ok()?;
            if !delegated.split_whitespace().any(|c| c == "pids") {
                return None;
            }
            let subtree = base.join(format!("artm-pty-test-{}", std::process::id()));
            std::fs::create_dir(&subtree).ok()?;
            // A cgroup with no member processes may enable controllers for its
            // children; one with members may not, which is why the test builds
            // its own level rather than using `base` directly.
            std::fs::write(subtree.join("cgroup.subtree_control"), b"+pids").ok()?;
            let leaf = subtree.join("artm.run-test");
            std::fs::create_dir(&leaf).ok()?;
            Some(Self { subtree, leaf })
        }
    }

    impl Drop for TestLeaf {
        fn drop(&mut self) {
            let _ = std::fs::write(self.leaf.join("cgroup.kill"), b"1");
            // The kernel tears a killed cgroup down asynchronously, so the
            // first `rmdir` can lose a race the test does not care about.
            for _ in 0..50 {
                if std::fs::remove_dir(&self.leaf).is_ok() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            let _ = std::fs::remove_dir(&self.subtree);
        }
    }

    /// The claim the whole cgroup mechanism rests on, and the only test that
    /// can make it: a child is a member of the leaf **it never joined itself**,
    /// because the `pre_exec` closure put it there before `execve`. Everything
    /// the child goes on to spawn inherits that membership, which is why a
    /// bound written here covers a build the model starts ten minutes later.
    ///
    /// A pid written from the parent after `spawn` returns would pass a weaker
    /// version of this test and still be wrong: the window between `exec` and
    /// the write is one in which a child's own children escape.
    ///
    /// **`#[ignore]`d, and run only through `crates/artmd/ci/cgroup-tests.sh`,
    /// which runs it in a container.** It writes into the real cgroup tree, and
    /// on a developer's machine that is the tree holding their terminal. The
    /// test is careful — a nested subtree of its own, named after this process
    /// — and care is not the standard this repository holds a test to when the
    /// thing it touches is the session the suite was started from.
    #[test]
    #[ignore = "writes into the real cgroup tree; run crates/artmd/ci/cgroup-tests.sh"]
    fn a_child_joins_the_cgroup_it_was_given_before_it_execs() {
        let Some(leaf) = TestLeaf::new() else {
            // No delegated subtree on this host: nothing to join.
            return;
        };
        let mut sup = LinuxPtySupervisor::new();
        let cfg = PtyConfig::new("/bin/sh", "/tmp", Size::new(80, 10))
            .arg("-c")
            // The shell's own cgroup, and a child of the shell's, so the test
            // asserts inheritance rather than only membership.
            .arg("cat /proc/self/cgroup; (cat /proc/self/cgroup)")
            .cgroup(&leaf.leaf);
        let h = sup.spawn(&cfg).expect("spawn with a cgroup");

        let out = String::from_utf8_lossy(&drain(&mut sup, h, Duration::from_secs(5))).into_owned();
        let name = leaf
            .leaf
            .file_name()
            .and_then(std::ffi::OsStr::to_str)
            .expect("the leaf has a name")
            .to_owned();
        assert_eq!(
            out.matches(&name).count(),
            2,
            "the exec'd shell and its own child are both in {name}: {out:?}"
        );
        assert_eq!(wait_for_exit(&mut sup, h).code, Some(0));
    }

    /// A cgroup that does not exist is a spawn that fails, not a child that
    /// starts unbounded. The daemon is the only thing that can decide what an
    /// unbounded run costs, and it cannot decide it if the child is already
    /// running.
    #[test]
    fn a_cgroup_that_cannot_be_opened_fails_the_spawn() {
        let mut sup = LinuxPtySupervisor::new();
        let cfg = PtyConfig::new("/bin/sh", "/tmp", Size::new(40, 10))
            .arg("-c")
            .arg("echo this must not run")
            .cgroup("/sys/fs/cgroup/artm-no-such-leaf-exists");
        let e = sup.spawn(&cfg).expect_err("no leaf, no child");
        assert_eq!(sup.len(), 0, "and nothing was forked: {e}");
    }

    #[test]
    fn spawns_a_child_captures_output_and_reports_its_exit_code() {
        let mut sup = LinuxPtySupervisor::new();
        let cfg = PtyConfig::new("/bin/sh", "/tmp", Size::new(40, 10))
            .arg("-c")
            .arg("echo hello; exit 3");
        let h = sup.spawn(&cfg).expect("spawn should work");
        assert_eq!(sup.len(), 1);

        let out = drain(&mut sup, h, Duration::from_secs(5));
        let text = String::from_utf8_lossy(&out);
        assert!(text.contains("hello"), "expected 'hello' in {text:?}");

        let st = wait_for_exit(&mut sup, h);
        assert_eq!(st.code, Some(3), "exit code must be reported");
        assert_eq!(st.signal, None);

        // Reaping twice is idempotent rather than an error.
        assert_eq!(sup.reap(h).unwrap(), Some(st));
        sup.close(h).unwrap();
        assert!(sup.is_empty());
    }

    /// The property that makes job control work inside a pane.
    #[test]
    fn child_is_a_session_leader_with_the_pty_as_its_controlling_terminal() {
        let mut sup = LinuxPtySupervisor::new();
        // `tcgetsid 0` would need a helper binary; ask the shell instead. `ps -o
        // sid=` reports the session id, which must equal the child's own pid for
        // a session leader.
        let cfg = PtyConfig::new("/bin/sh", "/tmp", Size::new(40, 10))
            .arg("-c")
            .arg("echo sid=$(ps -o sid= -p $$ | tr -d ' ') pid=$$ tty=$(tty)");
        let h = sup.spawn(&cfg).unwrap();
        let out = drain(&mut sup, h, Duration::from_secs(5));
        let text = String::from_utf8_lossy(&out);
        wait_for_exit(&mut sup, h);

        let sid = text
            .split_whitespace()
            .find_map(|w| w.strip_prefix("sid="))
            .and_then(|v| v.parse::<i32>().ok())
            .unwrap_or_else(|| panic!("no sid in {text:?}"));
        let pid = text
            .split_whitespace()
            .find_map(|w| w.strip_prefix("pid="))
            .and_then(|v| v.parse::<i32>().ok())
            .unwrap_or_else(|| panic!("no pid in {text:?}"));
        assert_eq!(sid, pid, "setsid must make the child its own session leader");
        assert!(
            text.contains("/dev/pts/"),
            "TIOCSCTTY must give the child a controlling terminal, got {text:?}"
        );
        sup.close(h).unwrap();
    }

    #[test]
    fn writing_to_the_child_is_echoed_back_through_the_line_discipline() {
        let mut sup = LinuxPtySupervisor::new();
        // Via /bin/sh rather than /bin/cat: only /bin/sh is guaranteed by POSIX,
        // and distributions such as NixOS ship no /bin/cat at all.
        let cfg = PtyConfig::new("/bin/sh", "/tmp", Size::new(40, 10)).arg("-c").arg("cat");
        let h = sup.spawn(&cfg).unwrap();
        sup.write(h, b"ping\n").unwrap();

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut acc = Vec::new();
        let mut buf = [0u8; 1024];
        while Instant::now() < deadline && !String::from_utf8_lossy(&acc).contains("ping") {
            match sup.read(h, &mut buf) {
                Ok(n) if n > 0 => acc.extend_from_slice(&buf[..n]),
                _ => std::thread::sleep(Duration::from_millis(5)),
            }
        }
        assert!(String::from_utf8_lossy(&acc).contains("ping"));
        sup.kill_tree(h, Duration::from_millis(100)).unwrap();
        sup.escalate_kills(Instant::now() + Duration::from_secs(1));
        wait_for_exit(&mut sup, h);
        sup.close(h).unwrap();
    }

    #[test]
    fn exit_fd_is_a_pidfd_suitable_for_epoll() {
        let mut sup = LinuxPtySupervisor::new();
        let cfg = PtyConfig::new("/bin/sh", "/tmp", Size::new(20, 5)).arg("-c").arg("exit 0");
        let h = sup.spawn(&cfg).unwrap();
        let fd = sup.exit_fd(h).expect("pidfd should be available on Linux 5.3+");
        assert!(fd.as_raw_fd() >= 0);

        // The pidfd becomes readable on exit, which is how the daemon learns about
        // it without a SIGCHLD handler.
        let mut fds = [rustix::event::PollFd::new(&fd, rustix::event::PollFlags::IN)];
        let n =
            rustix::event::poll(&mut fds, Some(&rustix::fs::Timespec { tv_sec: 5, tv_nsec: 0 }))
                .expect("poll should work");
        assert_eq!(n, 1, "pidfd must become readable when the child exits");

        let st = wait_for_exit(&mut sup, h);
        assert_eq!(st.code, Some(0));
        sup.close(h).unwrap();
    }

    #[test]
    fn resize_reaches_the_child() {
        let mut sup = LinuxPtySupervisor::new();
        let cfg = PtyConfig::new("/bin/sh", "/tmp", Size::new(80, 24))
            .arg("-c")
            // Wait for SIGWINCH, then report the new size.
            .arg("trap 'echo got=$(stty size </dev/tty | tr \" \" x)' WINCH; sleep 3 & wait");
        let h = sup.spawn(&cfg).unwrap();
        std::thread::sleep(Duration::from_millis(400));
        sup.resize(h, Size::new(132, 50)).unwrap();

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut acc = Vec::new();
        let mut buf = [0u8; 1024];
        while Instant::now() < deadline && !String::from_utf8_lossy(&acc).contains("got=") {
            match sup.read(h, &mut buf) {
                Ok(n) if n > 0 => acc.extend_from_slice(&buf[..n]),
                _ => std::thread::sleep(Duration::from_millis(10)),
            }
        }
        let text = String::from_utf8_lossy(&acc);
        assert!(text.contains("50x132"), "child should see the new size, got {text:?}");
        sup.kill_tree(h, Duration::from_millis(50)).unwrap();
        sup.escalate_kills(Instant::now() + Duration::from_secs(1));
        let _ = wait_for_exit(&mut sup, h);
        sup.close(h).unwrap();
    }

    #[test]
    fn kill_tree_escalates_and_stops_an_ignoring_child() {
        let mut sup = LinuxPtySupervisor::new();
        // Ignores HUP and TERM, so only SIGKILL will stop it.
        let cfg = PtyConfig::new("/bin/sh", "/tmp", Size::new(20, 5))
            .arg("-c")
            .arg("trap '' HUP TERM; while :; do sleep 0.05; done");
        let h = sup.spawn(&cfg).unwrap();
        std::thread::sleep(Duration::from_millis(300));

        sup.kill_tree(h, Duration::from_millis(200)).unwrap();
        assert!(sup.next_kill_deadline().is_some(), "an escalation should be pending");

        let deadline = Instant::now() + Duration::from_secs(10);
        let st = loop {
            sup.escalate_kills(Instant::now());
            if let Some(st) = sup.reap(h).unwrap() {
                break st;
            }
            assert!(Instant::now() < deadline, "escalation failed to kill the child");
            std::thread::sleep(Duration::from_millis(20));
        };
        assert_eq!(st.signal, Some(9), "a child ignoring HUP and TERM must be KILLed");
        assert!(sup.next_kill_deadline().is_none(), "no escalation should remain");
        sup.close(h).unwrap();
    }

    #[test]
    fn reads_report_eof_once_the_child_is_gone() {
        let mut sup = LinuxPtySupervisor::new();
        let cfg = PtyConfig::new("/bin/sh", "/tmp", Size::new(20, 5)).arg("-c").arg("exit 0");
        let h = sup.spawn(&cfg).unwrap();
        wait_for_exit(&mut sup, h);

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut buf = [0u8; 64];
        loop {
            match sup.read(h, &mut buf) {
                Ok(0) => break,
                Ok(_) => {}
                Err(e) if e.is_would_block() => std::thread::sleep(Duration::from_millis(5)),
                Err(e) => panic!("unexpected read error: {e}"),
            }
            assert!(Instant::now() < deadline, "never saw EOF after the child exited");
        }
        sup.close(h).unwrap();
    }

    #[test]
    fn a_stale_handle_is_rejected_rather_than_hitting_a_recycled_pane() {
        let mut sup = LinuxPtySupervisor::new();
        let cfg = PtyConfig::new("/bin/sh", "/tmp", Size::new(20, 5)).arg("-c").arg("exit 0");
        let old = sup.spawn(&cfg).unwrap();
        wait_for_exit(&mut sup, old);
        sup.close(old).unwrap();

        let new = sup.spawn(&cfg).unwrap();
        assert_eq!(new.slot(), old.slot(), "the slot should be reused");
        let mut buf = [0u8; 8];
        assert!(
            matches!(sup.read(old, &mut buf), Err(Error::NotFound(_))),
            "a stale handle must not read from the pane that took its slot"
        );
        assert!(sup.master_fd(old).is_none());
        wait_for_exit(&mut sup, new);
        sup.close(new).unwrap();
    }

    #[test]
    fn operations_on_an_unknown_handle_report_not_found() {
        let mut sup = LinuxPtySupervisor::new();
        let bogus = PtyHandle::from_parts(42, 1);
        assert!(matches!(sup.reap(bogus), Err(Error::NotFound(_))));
        assert!(matches!(sup.close(bogus), Err(Error::NotFound(_))));
        assert!(sup.exit_fd(bogus).is_none());
        assert!(sup.pid(bogus).is_none());
    }
}
