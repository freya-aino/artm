//! The real supervisor.

use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::process::Child;
use std::time::{Duration, Instant};

use artm_core::{Error, Result, Size, SlotMap};
use rustix::process::{Pid, PidfdFlags};

use crate::kill::{Ladder, Reach, SysReach};
use crate::spawn::{self, io_err_nonblock};
use crate::supervisor::{ExitStatus, PtyConfig, PtyHandle, PtySupervisor, Signal};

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
    kill: Option<Ladder>,
    size: Size,
}

/// PTYs and children, over `rustix`.
#[derive(Debug)]
pub struct LinuxPtySupervisor {
    slots: SlotMap<PtyHandle, Entry>,
    /// How the escalation ladder signals and probes. Injectable so the sweep
    /// can be pointed at a fixture process table in a test; see [`crate::kill`].
    reach: Box<dyn Reach>,
}

impl Default for LinuxPtySupervisor {
    fn default() -> Self {
        Self::new()
    }
}

impl LinuxPtySupervisor {
    #[must_use]
    pub fn new() -> Self {
        Self { slots: SlotMap::default(), reach: Box::new(SysReach::default()) }
    }

    /// The same supervisor with a different view of the process table.
    #[must_use]
    pub fn with_reach(mut self, reach: Box<dyn Reach>) -> Self {
        self.reach = reach;
        self
    }

    fn entry(&self, h: PtyHandle) -> Result<&Entry> {
        self.slots.get(h).ok_or_else(|| Error::NotFound(format!("{h:?}")))
    }

    fn entry_mut(&mut self, h: PtyHandle) -> Result<&mut Entry> {
        self.slots.get_mut(h).ok_or_else(|| Error::NotFound(format!("{h:?}")))
    }

    /// The soonest moment [`PtySupervisor::escalate_kills`] would do something,
    /// so the daemon can arm its timer instead of polling.
    #[must_use]
    pub fn next_kill_deadline(&self) -> Option<Instant> {
        self.slots
            .values()
            .filter(|e| e.exited.is_none())
            .filter_map(|e| e.kill.as_ref().and_then(Ladder::deadline))
            .min()
    }

    /// Handles whose children have exited but whose status has not been collected.
    pub fn pending_reaps(&self) -> impl Iterator<Item = PtyHandle> + '_ {
        self.slots.iter().filter(|(_, e)| e.exited.is_none()).map(|(h, _)| h)
    }
}

/// Map artm's signal vocabulary onto rustix's.
pub(crate) fn raw_signal(sig: Signal) -> rustix::process::Signal {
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
                // The flag the whole ladder short-circuits on: from here the
                // pane is never signalled and never probed again, because the
                // pid is the kernel's to hand out.
                if let Some(k) = &mut e.kill {
                    k.reaped();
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
        let (ladder, first) = Ladder::start(Instant::now(), grace);
        let pid = {
            let e = self.entry_mut(h)?;
            // An already-reaped child is not signalled at all, not even once.
            if e.exited.is_some() {
                return Ok(());
            }
            e.kill = Some(ladder);
            e.pid
        };
        tracing::info!(?h, pid, ?grace, ?first, "killing pane tree: HUP, then TERM, then KILL");
        // The first rung is the group and nothing else: no `/proc` walk on a
        // close that is about to succeed. See [`crate::kill`].
        if crate::kill::deliver(self.reach.as_mut(), first, pid).group {
            Ok(())
        } else {
            Err(Error::NotFound(format!("{h:?}: pgid {pid} refused a hangup")))
        }
    }

    fn escalate_kills(&mut self, now: Instant) {
        let due: Vec<(PtyHandle, i32)> = self
            .slots
            .iter()
            .filter(|(_, e)| e.exited.is_none())
            .filter(|(_, e)| {
                e.kill.as_ref().is_some_and(|k| k.deadline().is_some_and(|d| now >= d))
            })
            .map(|(h, e)| (h, e.pid))
            .collect();
        for (h, pid) in due {
            // The ladder owns the reaped check, so this cannot signal a pid
            // whose status has already been collected.
            let Some(mut ladder) = self.slots.get(h).and_then(|e| e.kill.clone()) else { continue };
            if let Some((rung, got)) =
                crate::kill::escalate(&mut ladder, self.reach.as_mut(), pid, now)
            {
                tracing::debug!(
                    ?h,
                    pid,
                    ?rung,
                    group = got.group,
                    strays = ?got.strays,
                    "escalating kill"
                );
            }
            if let Ok(e) = self.entry_mut(h) {
                e.kill = Some(ladder);
            }
        }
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

    fn watch_job(&self, leader: i32, pgid: i32, parent: i32) -> Result<OwnedFd> {
        let fd = self.watch_pid(leader)?;
        // Read after the pidfd is open, and checked against it afterwards: if
        // the pidfd's process is still alive once the stat has been read, it
        // held `leader` throughout, so the stat was its own.
        let (ppid, pgrp) = proc_parent_and_group(leader)
            .ok_or_else(|| Error::NotFound(format!("no readable /proc/{leader}/stat")))?;
        if ppid != parent || pgrp != pgid {
            return Err(Error::Refused(format!(
                "pid {leader} has parent {ppid} and group {pgrp}, not the job's \
                 {parent} and {pgid}; it is not the job the shell reported"
            )));
        }
        if crate::supervisor::has_exited(fd.as_fd()) {
            return Err(Error::NotFound(format!("job leader {leader} has already exited")));
        }
        Ok(fd)
    }

    fn signal_job(
        &mut self,
        h: PtyHandle,
        leader: BorrowedFd<'_>,
        pgid: i32,
        sig: Signal,
    ) -> Result<()> {
        let _ = self.entry(h)?;
        if crate::supervisor::has_exited(leader) {
            return Err(Error::NotFound("the job's leader has exited".into()));
        }
        // Through the pidfd first: this cannot reach any process but the one
        // it was opened on, and it fails if that process is gone.
        rustix::process::pidfd_send_signal(leader, raw_signal(sig))
            .map_err(|e| Error::NotFound(format!("the job's leader is gone: {e}")))?;
        let pid = Pid::from_raw(pgid).ok_or_else(|| Error::NotFound("pgid 0".into()))?;
        match rustix::process::kill_process_group(pid, raw_signal(sig)) {
            // The leader was the whole group, or the group emptied since.
            Ok(()) | Err(rustix::io::Errno::SRCH) => Ok(()),
            Err(e) => Err(Error::Io(e.into())),
        }
    }

    fn len(&self) -> usize {
        self.slots.len()
    }
}

/// `ppid` and `pgrp` from `/proc/<pid>/stat`.
///
/// The command name is the second field, in parentheses, and may itself contain
/// spaces and parentheses, so parsing starts after the **last** `)`.
fn proc_parent_and_group(pid: i32) -> Option<(i32, i32)> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    parse_stat_parent_and_group(&stat)
}

fn parse_stat_parent_and_group(stat: &str) -> Option<(i32, i32)> {
    let after = &stat[stat.rfind(')')? + 1..];
    let mut f = after.split_ascii_whitespace();
    let _state = f.next()?;
    let ppid = f.next()?.parse().ok()?;
    let pgrp = f.next()?.parse().ok()?;
    Some((ppid, pgrp))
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

    /// A `Reach` that signals nothing and records everything, over a fixed
    /// process table shared with the test that installed it.
    ///
    /// The pane's child is real — an `Entry` needs a real `Child` and a real
    /// pid — but the *process table* is a fixture, because the alternative is
    /// a grandchild that must survive `SIGHUP` and `SIGTERM` in order to be
    /// looked for, which is a process this suite would have to leave running.
    #[derive(Debug, Clone)]
    struct FixtureReach {
        /// A session member that has left the pane's process group. An
        /// implausible pid on purpose: nothing here ever signals anything, but
        /// a number that cannot name a real process makes that structural.
        stray: i32,
        sent: std::rc::Rc<std::cell::RefCell<Vec<(i32, Signal, bool)>>>,
        probed: std::rc::Rc<std::cell::RefCell<Vec<i32>>>,
    }

    impl FixtureReach {
        const STRAY: i32 = 0x7fff_fffe;

        fn new() -> Self {
            Self {
                stray: Self::STRAY,
                sent: std::rc::Rc::default(),
                probed: std::rc::Rc::default(),
            }
        }
    }

    impl crate::kill::Reach for FixtureReach {
        fn group(&mut self, pgid: i32, sig: Signal) -> Result<()> {
            self.sent.borrow_mut().push((pgid, sig, true));
            Ok(())
        }
        fn one(&mut self, pid: i32, sig: Signal) -> Result<()> {
            self.sent.borrow_mut().push((pid, sig, false));
            Ok(())
        }
        fn alive(&self, pid: i32) -> bool {
            self.probed.borrow_mut().push(pid);
            true
        }
        fn session_members(&self, sid: i32) -> Vec<crate::kill::Member> {
            vec![
                crate::kill::Member { pid: sid, pgid: sid },
                crate::kill::Member { pid: self.stray, pgid: self.stray },
            ]
        }
    }

    /// The ladder's rungs, in order, as the supervisor actually delivers them:
    /// the group alone on `SIGHUP`, and the group *plus* the straggler on every
    /// rung after it. If this regresses, an agent's orphaned build job outlives
    /// the pane that started it, because `killpg` never reached it.
    #[test]
    fn the_ladder_sends_the_group_first_and_sweeps_only_after_a_rung_has_failed() {
        let reach = FixtureReach::new();
        let mut sup = LinuxPtySupervisor::new().with_reach(Box::new(reach.clone()));
        // A child that ignores both polite rungs, so the ladder runs its length.
        // It is never really signalled — this `Reach` sends nothing — so the
        // pane is ended by `close` at the end, as the slot's own invariant.
        let cfg = PtyConfig::new("/bin/sh", "/tmp", Size::new(20, 5))
            .arg("-c")
            .arg("trap '' HUP TERM; while :; do sleep 0.05; done");
        let h = sup.spawn(&cfg).unwrap();
        let pid = sup.pid(h).expect("a live pane has a pid");

        let now = Instant::now();
        sup.kill_tree(h, Duration::from_millis(200)).unwrap();
        assert_eq!(
            *reach.sent.borrow(),
            vec![(pid, Signal::Hup, true)],
            "the first rung is the group alone"
        );
        assert!(reach.probed.borrow().is_empty(), "and it walks no process table");

        sup.escalate_kills(now);
        assert_eq!(reach.sent.borrow().len(), 1, "nothing is due before the grace is up");

        // Comfortably past each 100 ms step: `Ladder::start` reads its own
        // `Instant::now()` inside `kill_tree`, a moment after `now` was taken,
        // so a deadline asserted at exactly `now + step` is a race.
        sup.escalate_kills(now + Duration::from_millis(300));
        sup.escalate_kills(now + Duration::from_millis(600));
        assert_eq!(
            *reach.sent.borrow(),
            vec![
                (pid, Signal::Hup, true),
                (pid, Signal::Term, true),
                (FixtureReach::STRAY, Signal::Term, false),
                (pid, Signal::Kill, true),
                (FixtureReach::STRAY, Signal::Kill, false),
            ],
            "HUP, then TERM and KILL each with the fallback behind them"
        );
        assert_eq!(
            *reach.probed.borrow(),
            vec![FixtureReach::STRAY, FixtureReach::STRAY],
            "only the escapee is probed; the leader's liveness is the reaped flag"
        );
        assert!(sup.next_kill_deadline().is_none(), "the ladder is spent");

        // `close` is what actually ends this child: nothing above sent it a
        // real signal, and a test must not leave a `sleep` loop behind.
        sup.close(h).unwrap();
    }

    /// A pane whose child has already been reaped is not signalled at all —
    /// neither by `kill_tree` nor by any later tick. If this regresses the
    /// daemon signals a pid `waitpid` has released, which is to say whichever
    /// process the kernel next gave that number to.
    #[test]
    fn an_already_reaped_child_is_not_signalled_by_kill_tree_or_the_tick() {
        let reach = FixtureReach::new();
        let mut sup = LinuxPtySupervisor::new().with_reach(Box::new(reach.clone()));
        let cfg = PtyConfig::new("/bin/sh", "/tmp", Size::new(20, 5)).arg("-c").arg("exit 0");
        let h = sup.spawn(&cfg).unwrap();
        wait_for_exit(&mut sup, h);

        // A no-op that still reports success: what the caller wanted has
        // happened, and saying otherwise would make every ordinary close an
        // error in the daemon's log.
        sup.kill_tree(h, Duration::from_millis(10)).unwrap();
        assert!(sup.next_kill_deadline().is_none(), "no ladder was started");
        sup.escalate_kills(Instant::now() + Duration::from_secs(60));
        assert!(reach.sent.borrow().is_empty(), "nothing was signalled");
        assert!(reach.probed.borrow().is_empty(), "and nothing was probed");
        sup.close(h).unwrap();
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

    #[test]
    fn a_stat_line_is_parsed_after_the_last_parenthesis() {
        assert_eq!(parse_stat_parent_and_group("42 (bash) S 7 42 42 0"), Some((7, 42)));
        // A command name may contain both spaces and parentheses.
        assert_eq!(parse_stat_parent_and_group("42 (a) b (c) S 7 9 9 0"), Some((7, 9)));
        assert_eq!(parse_stat_parent_and_group("garbage"), None);
    }

    #[test]
    fn a_job_is_watched_only_when_it_is_the_process_described_and_signalled_only_while_alive() {
        use std::os::unix::process::CommandExt as _;

        let mut sup = LinuxPtySupervisor::new();
        // Any live handle: `signal_job` refuses a stale one.
        let pane = sup
            .spawn(&PtyConfig::new("/bin/sh", "/tmp", Size::new(20, 5)).arg("-c").arg("sleep 5"))
            .unwrap();

        // A child of this test in a process group of its own, so signalling
        // that group can reach nothing else.
        let mut child = std::process::Command::new("/bin/sh")
            .args(["-c", "sleep 30"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .process_group(0)
            .spawn()
            .expect("spawn sleep");
        let pid = i32::try_from(child.id()).unwrap();
        let me = i32::try_from(std::process::id()).unwrap();

        assert!(
            matches!(sup.watch_job(pid, pid + 1, me), Err(Error::Refused(_))),
            "the wrong group is not this job"
        );
        assert!(
            matches!(sup.watch_job(pid, pid, me + 1), Err(Error::Refused(_))),
            "the wrong parent is not this job"
        );
        let fd = sup.watch_job(pid, pid, me).expect("the job as described");

        sup.signal_job(pane, fd.as_fd(), pid, Signal::Kill).expect("signalled while alive");
        let st = child.wait().expect("wait");
        assert!(!st.success(), "the job died of the signal: {st:?}");

        // Exited and reaped: its pid is free to be reused, and nothing is sent.
        assert!(
            matches!(sup.signal_job(pane, fd.as_fd(), pid, Signal::Kill), Err(Error::NotFound(_))),
            "a dead leader's group is never signalled by number"
        );
        assert!(sup.watch_job(pid, pid, me).is_err(), "a reaped job cannot be confirmed");

        sup.kill_tree(pane, Duration::from_millis(100)).unwrap();
        sup.escalate_kills(Instant::now() + Duration::from_secs(1));
        wait_for_exit(&mut sup, pane);
        sup.close(pane).unwrap();
    }
}
