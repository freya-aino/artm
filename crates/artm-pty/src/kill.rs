//! The escalation ladder a closing pane's children are ended with.
//!
//! Three rungs — `SIGHUP`, then `SIGTERM`, then `SIGKILL` — each with its own
//! grace. The whole module is safe: `rustix::process::{kill_process,
//! kill_process_group, test_kill_process}` cover the signalling and the
//! liveness probe, and finding the stragglers is ordinary file I/O against
//! `/proc`. Nothing here is `unsafe` and nothing here may become `unsafe`;
//! `scripts/check-unsafe.sh` pins the project's count at the one `pre_exec`
//! closure in [`crate::spawn`].
//!
//! Three details are the substance, and each of them is a bug somebody has
//! already had:
//!
//! 1. **The process group is tried first and the `/proc` scan is the
//!    fallback.** A child that `setsid` made a session and group leader takes
//!    its whole tree down with one `killpg`, which is the overwhelmingly common
//!    case and costs one syscall. But a grandchild that called `setpgid` — or
//!    was orphaned and re-parented to init — has *left* the group while staying
//!    in the session, and `killpg` misses it entirely. So the later rungs walk
//!    `/proc` for this session's members and signal by pid anything whose pgid
//!    is no longer the pane's. The walk is paid only when a rung has already
//!    failed to end the pane, not on every close.
//! 2. **Liveness treats `EPERM` as alive.** `kill(pid, 0)` answering `EPERM`
//!    means the process exists and this uid may not signal it — a setuid child
//!    is still a child. Reading that as "gone" is how a survivor gets skipped
//!    by the sweep that was supposed to find it.
//! 3. **A reaped child is never probed.** [`Ladder::reaped`] is set the moment
//!    the `pidfd` watcher collects a status, and a spent ladder sends nothing
//!    and reads nothing. This is what keeps the common close — a shell that
//!    honours `SIGHUP` immediately — at one syscall with no `/proc` walk at
//!    all, and it is the reason the probe cannot race a recycled pid: artm
//!    stops asking about a pid before `waitpid` makes that number reusable.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use artm_core::Result;

use crate::supervisor::Signal;

/// Where a real sweep reads its process table from.
pub const PROC: &str = "/proc";

/// One rung of the ladder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rung {
    /// The hangup a terminal's own children expect, and the only rung an
    /// interactive shell normally needs.
    Hup,
    /// What a program that trapped `SIGHUP` to keep working still honours.
    Term,
    /// Nothing survives it, and nothing above it exists.
    Kill,
}

impl Rung {
    /// The signal this rung sends.
    #[must_use]
    pub const fn signal(self) -> Signal {
        match self {
            Self::Hup => Signal::Hup,
            Self::Term => Signal::Term,
            Self::Kill => Signal::Kill,
        }
    }

    /// The next rung, or `None` at the end.
    #[must_use]
    pub const fn next(self) -> Option<Self> {
        match self {
            Self::Hup => Some(Self::Term),
            Self::Term => Some(Self::Kill),
            Self::Kill => None,
        }
    }

    /// Whether this rung pays for the `/proc` sweep.
    ///
    /// `SIGHUP` does not: it is the first thing a close sends and the pane is
    /// almost always gone before the grace runs out, so walking the process
    /// table there would be a cost paid on every close for a case that has not
    /// happened yet. Every rung after it has watched a signal fail, which is
    /// the evidence that something escaped the group.
    #[must_use]
    pub const fn sweeps(self) -> bool {
        !matches!(self, Self::Hup)
    }
}

/// The state of one pane's escalation.
///
/// `Ladder::start` reports the rung to send immediately; the rest arrive from
/// [`Ladder::take_due`] as their graces expire. The clock is passed in rather
/// than read, so the whole ladder is testable without sleeping and without
/// forking.
#[derive(Debug, Clone)]
pub struct Ladder {
    /// The rung not yet sent. `None` once `SIGKILL` has gone out.
    next: Option<Rung>,
    next_at: Instant,
    step: Duration,
    reaped: bool,
}

impl Ladder {
    /// Begin a ladder. The caller sends the returned rung at once.
    ///
    /// `grace` is the budget from the first signal to `SIGKILL`, split evenly
    /// between the two waits. A short grace is deliberate: the point of the
    /// ladder is to give a well-behaved child time to flush and exit, not to
    /// wait out one that has decided not to.
    #[must_use]
    pub fn start(now: Instant, grace: Duration) -> (Self, Rung) {
        let step = grace / 2;
        (Self { next: Some(Rung::Term), next_at: now + step, step, reaped: false }, Rung::Hup)
    }

    /// Record that the child's status has been collected.
    ///
    /// After this the ladder sends nothing and probes nothing. Detail 3.
    pub fn reaped(&mut self) {
        self.reaped = true;
        self.next = None;
    }

    /// Whether the ladder has anything left to do.
    #[must_use]
    pub const fn spent(&self) -> bool {
        self.next.is_none()
    }

    /// When [`Self::take_due`] would next yield a rung, so a caller can arm a
    /// timer instead of polling.
    #[must_use]
    pub fn deadline(&self) -> Option<Instant> {
        self.next.map(|_| self.next_at)
    }

    /// The rung due at `now`, if any, advancing the ladder past it.
    pub fn take_due(&mut self, now: Instant) -> Option<Rung> {
        if self.reaped || now < self.next_at {
            return None;
        }
        let rung = self.next?;
        self.next = rung.next();
        self.next_at = now + self.step;
        Some(rung)
    }
}

/// One process as the sweep sees it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Member {
    pub pid: i32,
    pub pgid: i32,
}

/// What a ladder needs from the operating system.
///
/// A trait so the ladder's rungs, graces and sweep decisions are covered by
/// tests that neither fork nor signal anything — `AGENT.md`'s standing
/// preference, and the only way to test "`EPERM` counts as alive" at all
/// without a setuid helper binary.
pub trait Reach: std::fmt::Debug {
    /// Signal a whole process group.
    fn group(&mut self, pgid: i32, sig: Signal) -> Result<()>;

    /// Signal one process, for a straggler that left the group.
    fn one(&mut self, pid: i32, sig: Signal) -> Result<()>;

    /// `kill(pid, 0)`, with `EPERM` meaning **alive**.
    fn alive(&self, pid: i32) -> bool;

    /// Every process in session `sid`, with the group each is in.
    fn session_members(&self, sid: i32) -> Vec<Member>;
}

/// What one rung reached.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Delivery {
    /// Whether the group signal was accepted.
    pub group: bool,
    /// Stragglers signalled by pid because they had left the group.
    pub strays: Vec<i32>,
}

/// Advance one pane's ladder: the single entry point an owner calls on a tick.
///
/// Returns `None` when there is nothing to do — which is every tick of every
/// pane that has already been reaped, and that is the point. The reaped check
/// lives **here**, in front of both the signal and the probe, rather than in
/// each caller: a caller that forgets it signals a pid the kernel has already
/// handed to somebody else.
pub fn escalate(
    ladder: &mut Ladder,
    reach: &mut dyn Reach,
    sid: i32,
    now: Instant,
) -> Option<(Rung, Delivery)> {
    let rung = ladder.take_due(now)?;
    Some((rung, deliver(reach, rung, sid)))
}

/// Send one rung: the group first, then the stragglers if this rung sweeps.
///
/// `sid` is both the pane's session id and its process group id, because
/// `setsid` in `pre_exec` made the child the leader of both.
pub fn deliver(reach: &mut dyn Reach, rung: Rung, sid: i32) -> Delivery {
    let sig = rung.signal();
    let group = reach.group(sid, sig).is_ok();
    if !rung.sweeps() {
        return Delivery { group, strays: Vec::new() };
    }
    // Only now, and only because the rung before this one did not end the
    // pane: the members of this session that are no longer in its group, and
    // that `killpg` therefore never touched.
    let mut strays = Vec::new();
    for m in reach.session_members(sid) {
        if m.pgid == sid || m.pid == sid {
            continue;
        }
        if reach.alive(m.pid) && reach.one(m.pid, sig).is_ok() {
            strays.push(m.pid);
        }
    }
    Delivery { group, strays }
}

/// Signals and probes the real kernel.
#[derive(Debug, Clone)]
pub struct SysReach {
    proc_root: PathBuf,
}

impl Default for SysReach {
    fn default() -> Self {
        Self::new(Path::new(PROC))
    }
}

impl SysReach {
    /// A reach that scans `proc_root` for session members.
    #[must_use]
    pub fn new(proc_root: &Path) -> Self {
        Self { proc_root: proc_root.to_path_buf() }
    }
}

/// Turn `kill(pid, 0)`'s answer into a liveness verdict.
///
/// Only `ESRCH` means gone. `EPERM` means the process is there and this uid
/// may not signal it, which is still a child of this pane and still something
/// the sweep must count — detail 2. Anything else is read as alive too,
/// because a sweep that guesses "gone" from an errno it did not expect skips
/// the survivor it exists to find.
#[must_use]
pub fn alive_from(answer: std::result::Result<(), rustix::io::Errno>) -> bool {
    !matches!(answer, Err(rustix::io::Errno::SRCH))
}

/// Parse one `/proc/<pid>/stat` line into a [`Member`].
///
/// Field 2 is the executable name in parentheses and may itself contain spaces
/// and parentheses, so the split is at the **last** `)` rather than by
/// whitespace. After it come state, ppid, pgrp and session.
#[must_use]
pub fn member_from_stat(line: &str) -> Option<(Member, i32)> {
    let pid: i32 = line.split(' ').next()?.parse().ok()?;
    let rest = &line[line.rfind(')')? + 1..];
    let mut fields = rest.split_whitespace();
    let _state = fields.next()?;
    let _ppid = fields.next()?;
    let pgid: i32 = fields.next()?.parse().ok()?;
    let sid: i32 = fields.next()?.parse().ok()?;
    Some((Member { pid, pgid }, sid))
}

impl Reach for SysReach {
    fn group(&mut self, pgid: i32, sig: Signal) -> Result<()> {
        let pid = rustix::process::Pid::from_raw(pgid)
            .ok_or_else(|| artm_core::Error::NotFound("pgid 0".into()))?;
        rustix::process::kill_process_group(pid, crate::linux::raw_signal(sig))
            .map_err(|e| artm_core::Error::Io(e.into()))
    }

    fn one(&mut self, pid: i32, sig: Signal) -> Result<()> {
        let p = rustix::process::Pid::from_raw(pid)
            .ok_or_else(|| artm_core::Error::NotFound("pid 0".into()))?;
        rustix::process::kill_process(p, crate::linux::raw_signal(sig))
            .map_err(|e| artm_core::Error::Io(e.into()))
    }

    fn alive(&self, pid: i32) -> bool {
        match rustix::process::Pid::from_raw(pid) {
            None => false,
            Some(p) => alive_from(rustix::process::test_kill_process(p)),
        }
    }

    fn session_members(&self, sid: i32) -> Vec<Member> {
        let Ok(entries) = std::fs::read_dir(&self.proc_root) else {
            tracing::warn!(root = %self.proc_root.display(), "no process table to sweep");
            return Vec::new();
        };
        let mut found = Vec::new();
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            if !name.bytes().all(|b| b.is_ascii_digit()) {
                continue;
            }
            // A pid that exits between the readdir and the read is the normal
            // case, not an error: it is one fewer thing to signal.
            let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else { continue };
            if let Some((member, member_sid)) = member_from_stat(stat.trim_end())
                && member_sid == sid
            {
                found.push(member);
            }
        }
        found
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    /// A `Reach` over a fixed process table: no fork, no signal, no `/proc`.
    #[derive(Debug, Default)]
    struct FakeReach {
        members: Vec<Member>,
        /// Pids this uid may not signal, which `kill(pid, 0)` answers `EPERM`
        /// for and which must still count as alive.
        unsignallable: Vec<i32>,
        dead: Vec<i32>,
        sent: RefCell<Vec<(&'static str, i32, Signal)>>,
        probed: RefCell<Vec<i32>>,
    }

    impl FakeReach {
        fn log(&self) -> Vec<(&'static str, i32, Signal)> {
            self.sent.borrow().clone()
        }
    }

    impl Reach for FakeReach {
        fn group(&mut self, pgid: i32, sig: Signal) -> Result<()> {
            self.sent.borrow_mut().push(("group", pgid, sig));
            Ok(())
        }

        fn one(&mut self, pid: i32, sig: Signal) -> Result<()> {
            self.sent.borrow_mut().push(("one", pid, sig));
            Ok(())
        }

        fn alive(&self, pid: i32) -> bool {
            self.probed.borrow_mut().push(pid);
            if self.unsignallable.contains(&pid) {
                // The EPERM path, spelled through the same mapping production
                // uses rather than hard-coded to `true`.
                return alive_from(Err(rustix::io::Errno::PERM));
            }
            !self.dead.contains(&pid)
        }

        fn session_members(&self, _sid: i32) -> Vec<Member> {
            self.members.clone()
        }
    }

    const GRACE: Duration = Duration::from_millis(200);

    /// The common close: a shell honours `SIGHUP`, the `pidfd` watcher reaps
    /// it, and nothing further is sent. If this regresses every pane close
    /// starts costing a `SIGTERM` and a `SIGKILL` to a pid that has already
    /// been recycled by somebody else's process.
    #[test]
    fn the_ladder_stops_at_the_first_rung_a_child_honours() {
        let now = Instant::now();
        let (mut ladder, first) = Ladder::start(now, GRACE);
        assert_eq!(first, Rung::Hup);
        ladder.reaped();
        assert!(ladder.spent(), "a reaped child has no rungs left");
        assert_eq!(ladder.take_due(now + GRACE * 10), None, "and none arrive later either");
        assert_eq!(ladder.deadline(), None, "so the daemon arms no timer for it");
    }

    /// A child that traps `SIGHUP` and `SIGTERM` reaches `SIGKILL`, and the
    /// graces are the ones the caller asked for. If this regresses a pane that
    /// will not die is never killed and the slot leaks with the child in it.
    #[test]
    fn a_child_that_ignores_hup_and_term_is_killed_after_the_graces() {
        let now = Instant::now();
        let (mut ladder, first) = Ladder::start(now, GRACE);
        assert_eq!(first, Rung::Hup);
        assert_eq!(ladder.take_due(now), None, "TERM is not due until the grace is up");
        assert_eq!(ladder.deadline(), Some(now + GRACE / 2));

        let at_term = now + GRACE / 2;
        assert_eq!(ladder.take_due(at_term), Some(Rung::Term));
        assert_eq!(ladder.take_due(at_term), None, "one rung per grace, not a burst");

        let at_kill = at_term + GRACE / 2;
        assert_eq!(ladder.take_due(at_kill), Some(Rung::Kill));
        assert!(ladder.spent(), "and nothing comes after SIGKILL");
        assert_eq!(ladder.take_due(at_kill + GRACE * 10), None);
    }

    /// Detail 3. If this regresses the ladder signals and probes a pid after
    /// `waitpid` has released the number, which is how a multiplexer kills a
    /// process it has never heard of.
    #[test]
    fn an_already_reaped_child_is_never_signalled_or_probed() {
        let now = Instant::now();
        let (mut ladder, _) = Ladder::start(now, GRACE);
        ladder.reaped();
        let mut reach =
            FakeReach { members: vec![Member { pid: 900, pgid: 900 }], ..FakeReach::default() };
        // Through the real entry point, at a moment both graces have passed.
        assert!(escalate(&mut ladder, &mut reach, 900, now + GRACE * 4).is_none());
        assert!(reach.log().is_empty(), "nothing was sent");
        assert!(reach.probed.borrow().is_empty(), "and nothing was probed");
    }

    /// The same entry point on a pane that is *not* reaped does escalate, so
    /// the test above is measuring the flag and not a broken `escalate`.
    #[test]
    fn a_live_pane_does_escalate_through_the_same_entry_point() {
        let now = Instant::now();
        let (mut ladder, _) = Ladder::start(now, GRACE);
        let mut reach = FakeReach::default();
        let (rung, got) =
            escalate(&mut ladder, &mut reach, 900, now + GRACE).expect("a live pane's TERM is due");
        assert_eq!(rung, Rung::Term);
        assert!(got.group);
    }

    /// Detail 1, the reason the scan exists at all: a grandchild that called
    /// `setpgid` is in the session but not the group, so `killpg` never
    /// reaches it. If this regresses an agent's orphaned build job survives
    /// the pane that started it and keeps writing to a closed pty.
    #[test]
    fn a_grandchild_that_left_the_process_group_is_still_found() {
        let mut reach = FakeReach {
            members: vec![
                Member { pid: 500, pgid: 500 }, // the pane's own leader
                Member { pid: 501, pgid: 500 }, // still in the group
                Member { pid: 777, pgid: 777 }, // escaped: its own group now
            ],
            ..FakeReach::default()
        };
        let got = deliver(&mut reach, Rung::Term, 500);
        assert!(got.group);
        assert_eq!(got.strays, vec![777], "only the escapee is signalled by pid");
        assert_eq!(
            reach.log(),
            vec![("group", 500, Signal::Term), ("one", 777, Signal::Term)],
            "the group comes first and the walk is the fallback"
        );
    }

    /// Detail 1's other half: the first rung pays no `/proc` walk, because the
    /// overwhelming majority of closes are over before the grace expires. If
    /// this regresses every pane close walks the whole process table.
    #[test]
    fn the_first_rung_signals_the_group_and_scans_nothing() {
        let mut reach =
            FakeReach { members: vec![Member { pid: 777, pgid: 777 }], ..FakeReach::default() };
        let got = deliver(&mut reach, Rung::Hup, 500);
        assert_eq!(got.strays, Vec::<i32>::new());
        assert_eq!(reach.log(), vec![("group", 500, Signal::Hup)]);
        assert!(reach.probed.borrow().is_empty(), "no liveness probe on the cheap path");
        assert!(!Rung::Hup.sweeps() && Rung::Term.sweeps() && Rung::Kill.sweeps());
    }

    /// Detail 2. A setuid child answers `kill(pid, 0)` with `EPERM`, and a
    /// sweep that reads that as "gone" skips the one survivor it was looking
    /// for. If this regresses, so does the sweep.
    #[test]
    fn eperm_counts_as_alive_because_a_child_you_cannot_signal_is_still_a_child() {
        assert!(alive_from(Ok(())));
        assert!(alive_from(Err(rustix::io::Errno::PERM)), "EPERM is alive");
        assert!(!alive_from(Err(rustix::io::Errno::SRCH)), "only ESRCH is gone");
        assert!(alive_from(Err(rustix::io::Errno::INVAL)), "an unexpected errno is not a death");

        let mut reach = FakeReach {
            members: vec![Member { pid: 777, pgid: 777 }, Member { pid: 888, pgid: 888 }],
            unsignallable: vec![777],
            dead: vec![888],
            ..FakeReach::default()
        };
        let got = deliver(&mut reach, Rung::Kill, 500);
        assert_eq!(got.strays, vec![777], "the unsignallable one is still swept");
    }

    /// The parse that the sweep rests on, against the shape `/proc` really
    /// produces: a comm field with spaces and a bracket in it.
    #[test]
    fn a_stat_line_is_parsed_even_when_the_command_name_has_brackets_in_it() {
        let line = "4242 (my ) prog) S 1 4200 4100 34816 4200 4194304 0";
        let (member, sid) = member_from_stat(line).expect("a well-formed stat line");
        assert_eq!(member, Member { pid: 4242, pgid: 4200 });
        assert_eq!(sid, 4100);
        assert_eq!(member_from_stat("nonsense"), None, "a bad line is skipped, not a panic");
        assert_eq!(member_from_stat(""), None);
    }

    /// The real scan, over a fixture directory rather than the host's
    /// `/proc` — which is what makes it deterministic and safe to run beside
    /// other agents' processes.
    #[test]
    fn the_scan_finds_this_sessions_members_and_ignores_everything_else() {
        let root = std::env::temp_dir().join(format!("artm-pty-proc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let write = |pid: i32, pgid: i32, sid: i32| {
            let dir = root.join(pid.to_string());
            std::fs::create_dir_all(&dir).expect("fixture dir");
            std::fs::write(dir.join("stat"), format!("{pid} (sh) S 1 {pgid} {sid} 0 0\n"))
                .expect("fixture stat");
        };
        write(500, 500, 500);
        write(501, 500, 500);
        write(777, 777, 500);
        write(900, 900, 900);
        std::fs::create_dir_all(root.join("sys")).expect("a non-numeric entry");

        let reach = SysReach::new(&root);
        let mut found = reach.session_members(500);
        found.sort_by_key(|m| m.pid);
        assert_eq!(
            found,
            vec![
                Member { pid: 500, pgid: 500 },
                Member { pid: 501, pgid: 500 },
                Member { pid: 777, pgid: 777 },
            ],
            "session 500's members, and not session 900's"
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
