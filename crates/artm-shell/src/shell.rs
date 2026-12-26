//! The shell a run works in, and the state machine that turns it into turns.
//!
//! Everything here is synchronous: byte slices in, events out, plus the
//! `PtySupervisor` seam for writing. No timers, no executor, no I/O of its own
//! beyond the turn script and the spill log. That is what lets the transcript
//! tests drive a whole multi-turn session with no runtime at all, and what keeps
//! the runtime choice reversible — the async driver is a thin wrapper, and an
//! epoll driver would be a different thin wrapper over the same core.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use artm_core::{ClientId, Confidence, Error, Result};
use std::os::fd::{AsFd as _, BorrowedFd, OwnedFd};

use artm_pty::{ExitStatus, PtyHandle, PtySupervisor, Signal};

use crate::budget::Budget;
use crate::capture::Capture;
use crate::ctl::{Actor, Record, ShellIds};
use crate::decode::{Decoder, Event};
use crate::framing::{Framing, Mark, RcParams, ShellNonce, TurnSeq, render_rc};
use crate::jobs::{
    DetachedJob, JobId, JobOutcome, JobPolicy, JobState, RULE_MAX_DETACHED, RULE_MAX_LIFETIME,
};
use crate::lease::{Holder, HumanEntry, HumanInterlude};
use crate::spill::SpillLog;
use crate::turn::{InterruptLevel, SUSPEND_BYTE, TurnIntent, TurnOutcome, TurnRequest, TurnText};

/// Timings that are policy rather than mechanism.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShellConfig {
    /// How long a command may sit with no output and a foreign foreground
    /// process group before artm concludes it is blocked on terminal input.
    pub stdin_grace: Duration,
    /// How long each rung of the interrupt ladder is given before escalating.
    pub interrupt_step: Duration,
    /// Consecutive prompts with no mark before artm declares framing degraded.
    pub degrade_after_prompts: u32,
    pub jobs: JobPolicy,
    /// Whether pids the shell reports are host pids — true only when the
    /// sandbox shares the host's PID namespace
    /// (`SandboxProfile::host_pids_visible`).
    ///
    /// `false`, the default, is the safe reading: under an isolated PID
    /// namespace a job's pid is a number in somebody else's numbering, and
    /// signalling it from the host could reach an unrelated process. With it
    /// off, artm never watches or signals a detached job by pid, and learns the
    /// shell's own process group from the terminal rather than from the shell.
    pub host_pids: bool,
}

impl Default for ShellConfig {
    fn default() -> Self {
        Self {
            stdin_grace: Duration::from_secs(10),
            interrupt_step: Duration::from_secs(2),
            // Three, not one: a single prompt can legitimately miss a mark while
            // a tool like direnv is mid-rewrite of PROMPT_COMMAND.
            degrade_after_prompts: 3,
            jobs: JobPolicy::default(),
            host_pids: false,
        }
    }
}

/// Everything needed to start a shell, with the on-disk setup already done.
#[derive(Debug, Clone)]
pub struct ShellPlan {
    /// Where the rc, the control FIFO, turn scripts and logs live.
    pub dir: PathBuf,
    pub ctl_path: PathBuf,
    pub rc_path: PathBuf,
    pub budget: Budget,
    pub config: ShellConfig,
    pub nonce: ShellNonce,
    pub cols: u16,
}

impl ShellPlan {
    /// Write the rc file and create the control FIFO.
    ///
    /// Separate from [`AgentShell::attach`] on purpose: this is the only part
    /// that touches the filesystem, so a test can drive the whole state machine
    /// without it.
    pub fn prepare(
        dir: impl Into<PathBuf>,
        user_rc: Option<&Path>,
        budget: Budget,
        config: ShellConfig,
        cols: u16,
    ) -> Result<Self> {
        let dir = dir.into();
        std::fs::create_dir_all(&dir)?;
        let ctl_path = dir.join("ctl");
        let rc_path = dir.join("rc");
        let nonce = ShellNonce::generate()?;

        let rc =
            render_rc(&RcParams { nonce: &nonce, artm_dir: &dir, ctl_path: &ctl_path, user_rc });
        // The directory is writable from inside the sandbox, so a relaunch may
        // find a symlink planted at `rc`. Never write through it.
        crate::spill::write_private(&rc_path, rc.as_bytes(), 0o600)?;

        Ok(Self { dir, ctl_path, rc_path, budget, config, nonce, cols })
    }

    /// `argv` for the shell itself. The caller wraps this in a sandbox.
    #[must_use]
    pub fn bash_argv(&self) -> Vec<std::ffi::OsString> {
        vec![
            "bash".into(),
            // No profile: the rc file sources the user's own rc itself, in the
            // order the integration needs.
            "--noprofile".into(),
            "--rcfile".into(),
            self.rc_path.clone().into(),
            // Interactive, because job control is what the detach mechanism
            // rests on and a non-interactive bash has none.
            "-i".into(),
        ]
    }
}

/// Something the shell noticed.
#[derive(Debug, Clone)]
pub enum ShellEvent {
    /// The first prompt arrived; turns may be dispatched.
    Ready,
    TurnBegan(TurnSeq),
    TurnEnded(TurnSeq, TurnOutcome),
    /// A job was backgrounded. The driver should watch `leader` with a pidfd.
    JobDetached {
        job: JobId,
        pgid: Option<i32>,
        leader: Option<i32>,
    },
    JobFinished(JobId, JobOutcome),
    /// A human ran something in this shell.
    HumanCommand(HumanEntry),
    Cwd(PathBuf),
    /// A command is waiting on terminal input. The state the product exists to
    /// surface, and here it is observed rather than guessed.
    AwaitingStdin {
        seq: TurnSeq,
    },
    /// The framing channels stopped agreeing. Turns still complete, at reduced
    /// confidence, and this says why.
    FramingDegraded {
        reason: String,
    },
    /// The shell is unusable and must be relaunched.
    Broken {
        reason: String,
    },
}

/// A turn in flight.
#[derive(Debug)]
struct ActiveTurn {
    seq: TurnSeq,
    started: Instant,
    async_after: Option<Duration>,
    capture: Capture,
    /// Open between the start and end marks. Only bytes inside it are the
    /// turn's output; the echo of artm's own dispatch line falls outside.
    fence: bool,
    saw_start_mark: bool,
    /// The exit status the in-band mark reported, for cross-checking the
    /// control channel.
    mark_exit: Option<i32>,
    log: Option<SpillLog>,
    last_output: Instant,
    /// Set once the ladder has been started, so an outcome can say so.
    interrupted_with: Option<InterruptLevel>,
    interrupt_at: Option<Instant>,
    /// The highest rung the ladder may climb to for this turn. `Kill` unless
    /// the caller set one with [`AgentShell::interrupt_up_to`].
    interrupt_ceiling: InterruptLevel,
    /// True once artm has asked for a detach and is waiting for the end record.
    detaching: bool,
    /// Reported to the model: this turn's text may contain a job's output.
    contaminated_by: Vec<JobId>,
    stdin_reported: bool,
}

/// What a human did while they held the shell.
#[derive(Debug, Default)]
struct HumanAccum {
    entries: Vec<HumanEntry>,
    pending: Option<String>,
    cwd_at_acquire: Option<PathBuf>,
    env_at_acquire: u64,
    since: Option<Instant>,
}

/// One run's shell.
#[derive(Debug)]
pub struct AgentShell {
    handle: PtyHandle,
    decoder: Decoder,
    plan: ShellPlan,
    /// bash's own `$$` and process group, as the rc reported them on a prompt
    /// record — in the shell's PID namespace, which is the host's only when
    /// [`ShellConfig::host_pids`] says so.
    shell_ids: Option<ShellIds>,
    /// The shell's process group **as the host sees it**, which is what
    /// `foreground_pgrp` returns: when the PTY's foreground group is this,
    /// nothing is running, and it is the one group artm must never signal.
    ///
    /// Not `PtySupervisor::pid`: under a sandbox that is the launcher's pid,
    /// not bash's, so the guard built on it never matched. With host pids it is
    /// the group the rc reported; otherwise it is the terminal's foreground
    /// group sampled at a prompt record with no turn running, when bash itself
    /// holds the terminal. `None` until learned, and while it is `None` artm
    /// signals no process group at all.
    shell_pgrp: Option<i32>,
    /// A pidfd per detached job whose leader was confirmed alive and as
    /// described when it was opened. A job is only ever signalled through one
    /// of these.
    job_fds: Vec<(JobId, OwnedFd)>,

    holder: Holder,
    at_prompt: bool,
    ready: bool,
    next_seq: u64,
    active: Option<ActiveTurn>,

    jobs: Vec<DetachedJob>,
    next_job: u64,
    /// A job id allocated at detach, waiting for the `J` record to identify it.
    awaiting_job: Option<JobId>,

    cwd: Option<PathBuf>,
    env_hash: u64,

    /// Framing watchdog: prompts seen with no mark alongside them.
    prompts_without_mark: u32,
    saw_prompt_mark: bool,
    degraded: bool,

    human: HumanAccum,
    /// Whether the run was blocked on a question when a human took the shell,
    /// so releasing it returns to `Blocked` rather than to `Nobody`.
    human_was_blocked: bool,
    /// A job that has been suspended and still needs `bg` typed at it.
    pending_background: Option<JobId>,
    events: VecDeque<ShellEvent>,
}

impl AgentShell {
    /// Wrap an already-spawned shell.
    ///
    /// Takes the handle rather than spawning, so tests drive the state machine
    /// over `MockSupervisor` and production wraps a sandboxed bash, with no
    /// difference in behaviour between them.
    ///
    /// `sup` is no longer consulted for the shell's pid — see `shell_pgrp` —
    /// and is kept so the call sites read the same.
    #[must_use]
    pub fn attach(_sup: &dyn PtySupervisor, handle: PtyHandle, plan: ShellPlan) -> Self {
        Self {
            handle,
            // The decoder is the only thing that needs the framing: it is the
            // one place terminal bytes are interpreted.
            decoder: Decoder::new(Some(Framing::new(plan.nonce.clone()))),
            shell_ids: None,
            shell_pgrp: None,
            job_fds: Vec::new(),
            plan,
            holder: Holder::Nobody,
            at_prompt: false,
            ready: false,
            next_seq: 1,
            active: None,
            jobs: Vec::new(),
            next_job: 1,
            awaiting_job: None,
            cwd: None,
            env_hash: 0,
            prompts_without_mark: 0,
            saw_prompt_mark: false,
            degraded: false,
            human: HumanAccum::default(),
            human_was_blocked: false,
            pending_background: None,
            events: VecDeque::new(),
        }
    }

    #[must_use]
    pub const fn handle(&self) -> PtyHandle {
        self.handle
    }

    #[must_use]
    pub const fn holder(&self) -> Holder {
        self.holder
    }

    #[must_use]
    pub const fn is_ready(&self) -> bool {
        self.ready
    }

    /// Whether the shell is back at a prompt, which is what [`Self::dispatch`]
    /// requires.
    ///
    /// Not the same moment a turn ends: the end record comes from the command's
    /// own trap and the prompt record from `PROMPT_COMMAND` after it, so for a
    /// short while after [`ShellEvent::TurnEnded`] the shell is finished and
    /// not yet at rest. A caller about to dispatch again waits for this.
    #[must_use]
    pub const fn at_prompt(&self) -> bool {
        self.at_prompt
    }

    /// The shell's process group as the host sees it, once learned.
    #[must_use]
    pub const fn shell_pgrp(&self) -> Option<i32> {
        self.shell_pgrp
    }

    /// Whether the shell's pids are host pids. See [`ShellConfig::host_pids`].
    #[must_use]
    pub const fn host_pids(&self) -> bool {
        self.plan.config.host_pids
    }

    /// The confirmed pidfd for a detached job, for a driver to wait on. `None`
    /// for a job artm could not confirm, which is never signalled.
    #[must_use]
    pub fn job_fd(&self, job: JobId) -> Option<BorrowedFd<'_>> {
        self.job_fds.iter().find(|(j, _)| *j == job).map(|(_, fd)| fd.as_fd())
    }

    fn forget_job_fd(&mut self, job: JobId) {
        self.job_fds.retain(|(j, _)| *j != job);
    }

    #[must_use]
    pub fn cwd(&self) -> Option<&Path> {
        self.cwd.as_deref()
    }

    pub fn jobs(&self) -> impl Iterator<Item = &DetachedJob> {
        self.jobs.iter()
    }

    #[must_use]
    pub fn live_jobs(&self) -> usize {
        self.jobs.iter().filter(|j| j.is_live()).count()
    }

    /// The live-jobs note prepended to a turn's result.
    ///
    /// Every turn carries it, so a job that never finishes stays visible instead
    /// of being forgotten after the turn that spawned it.
    #[must_use]
    pub fn jobs_preamble(&self, now: Instant) -> String {
        let live: Vec<_> = self.jobs.iter().filter(|j| j.is_live()).collect();
        if live.is_empty() {
            return String::new();
        }
        let mut s = String::new();
        for j in live {
            s.push_str(&j.preamble_line(now));
            s.push('\n');
        }
        s
    }

    fn take_events(&mut self) -> Vec<ShellEvent> {
        self.events.drain(..).collect()
    }

    // ------------------------------------------------------------- dispatch

    /// Run a turn.
    ///
    /// Only [`TurnIntent::Command`] reaches here: a question or a completion
    /// never touches the shell, which is what makes them free of any interlock.
    pub fn dispatch(
        &mut self,
        sup: &mut dyn PtySupervisor,
        req: &TurnRequest,
        now: Instant,
    ) -> Result<TurnSeq> {
        let TurnIntent::Command { command, async_after } = &req.intent else {
            return Err(Error::Refused("only a command intent is dispatched to the shell".into()));
        };
        if !self.holder.agent_may_dispatch() {
            return Err(Error::Refused(format!("the shell is held by {}", self.holder)));
        }
        if !self.at_prompt {
            // Typing a turn into a full-screen program, or into a half-finished
            // line, is how a shell gets wedged. Wait instead.
            return Err(Error::Refused("the shell is not at a prompt".into()));
        }
        if self.active.is_some() {
            return Err(Error::Refused("a turn is already running".into()));
        }

        let seq = TurnSeq(self.next_seq);
        self.next_seq += 1;

        // The command goes to a file, never over the PTY. Written then renamed,
        // so bash can never source a half-written script. The directory is
        // writable from inside the sandbox and the names are predictable, so
        // neither the create nor the rename may follow a planted symlink.
        let final_path = self.plan.dir.join(Framing::turn_script_name(seq));
        let tmp_path = self.plan.dir.join(format!("{}.tmp", Framing::turn_script_name(seq)));
        crate::spill::write_private(&tmp_path, command.as_bytes(), 0o600)?;
        crate::spill::rename_within(&tmp_path, &final_path)?;

        let log = SpillLog::create(
            self.plan.dir.join(format!("turn.{seq}.txt")),
            self.plan.budget.spill_bytes,
        )
        .ok();

        let line = Framing::dispatch_line(seq);
        write_all(sup, self.handle, line.as_bytes())?;

        self.at_prompt = false;
        self.holder = Holder::Agent { seq, deadline: async_after.map(|d| now + d) };
        self.active = Some(ActiveTurn {
            seq,
            started: now,
            async_after: *async_after,
            capture: Capture::new(req.budget),
            fence: false,
            saw_start_mark: false,
            mark_exit: None,
            log,
            last_output: now,
            interrupted_with: None,
            interrupt_at: None,
            interrupt_ceiling: InterruptLevel::Kill,
            detaching: false,
            contaminated_by: self.jobs.iter().filter(|j| j.is_live()).map(|j| j.id).collect(),
            stdin_reported: false,
        });
        self.events.push_back(ShellEvent::TurnBegan(seq));
        Ok(seq)
    }

    /// Mark the run as waiting on the human. The shell itself stays free.
    pub fn block(&mut self) {
        if !self.holder.is_agent() {
            self.holder = Holder::Blocked;
        }
    }

    /// The question was answered; the shell is ordinary again.
    pub fn unblock(&mut self) {
        if matches!(self.holder, Holder::Blocked) {
            self.holder = Holder::Nobody;
        }
    }

    // --------------------------------------------------------------- inputs

    /// Feed bytes read from the PTY.
    pub fn on_pty_bytes(&mut self, bytes: &[u8], now: Instant) -> Vec<ShellEvent> {
        // Decoded once, in stream order. The marks that open and close the fence
        // are acted on *inside* the closure, at their own position in the
        // stream: the mark that opens a turn's output and the first byte of that
        // output routinely arrive in the same read, so deferring the flip to the
        // end of the chunk would lose the start of every turn. Prompt marks need
        // `&mut self`, so those alone are deferred.
        let mut prompt_marks = Vec::new();
        let mut emitted = Vec::new();

        if let Some(t) = self.active.as_mut() {
            t.capture.begin_batch();
            let seq = t.seq;
            let cap = &mut t.capture;
            let fence = &mut t.fence;
            let saw_start = &mut t.saw_start_mark;
            let mark_exit = &mut t.mark_exit;

            self.decoder.feed(bytes, &mut |e| match e {
                Event::Mark(Mark::OutputStart { seq: s }) if s == seq => {
                    *fence = true;
                    *saw_start = true;
                }
                Event::Mark(Mark::OutputEnd { seq: s, exit }) if s == seq => {
                    *fence = false;
                    *mark_exit = Some(exit);
                }
                Event::Mark(m) => prompt_marks.push(m),
                other => {
                    if *fence {
                        cap.push(other);
                    }
                }
            });

            if !t.capture.emitted().is_empty() {
                t.last_output = now;
                emitted = t.capture.emitted().to_vec();
            }
            if let Some(l) = t.log.as_mut() {
                l.append(&emitted);
            }
        } else {
            // No turn running, but the prompt marks still matter: they are how
            // artm knows the shell is at rest and may be dispatched to.
            self.decoder.feed(bytes, &mut |e| {
                if let Event::Mark(m) = e {
                    prompt_marks.push(m);
                }
            });
        }

        for m in prompt_marks {
            self.on_mark(m, now);
        }
        self.take_events()
    }

    fn on_mark(&mut self, m: Mark, _now: Instant) {
        match m {
            Mark::PromptStart => {
                self.saw_prompt_mark = true;
                self.at_prompt = true;
            }
            Mark::PromptEnd => {}
            // A fence mark that reaches here belongs to no running turn: a
            // stale mark from a turn that was abandoned, which is precisely
            // what putting the sequence number in the mark is for.
            Mark::OutputStart { seq } | Mark::OutputEnd { seq, .. } => {
                tracing::debug!(?seq, "fence mark for an inactive turn");
            }
        }
    }

    /// Feed one line from the control FIFO.
    ///
    /// Takes the supervisor because completing a turn can require writing: a
    /// suspended command has to be backgrounded, and leaving it stopped would
    /// mean a job that is invisible, idle and holding its resources.
    pub fn on_ctl_line(
        &mut self,
        sup: &mut dyn PtySupervisor,
        line: &[u8],
        now: Instant,
    ) -> Vec<ShellEvent> {
        match crate::ctl::parse(line) {
            Ok(r) => self.on_record(sup, r, now),
            Err(e) => {
                // Never guessed at: a malformed record degrades the framing
                // rather than inventing a status.
                self.degrade(format!("unreadable control record: {e}"));
            }
        }
        if let Some(job) = self.pending_background.take() {
            let line = Framing::background_line(job);
            if let Err(e) = write_all(sup, self.handle, line.as_bytes()) {
                tracing::warn!(%job, error = %e, "could not background a suspended job");
            }
        }
        self.take_events()
    }

    fn on_record(&mut self, sup: &mut dyn PtySupervisor, r: Record, now: Instant) {
        match r {
            Record::Prompt { cwd, env_hash, shell, .. } => {
                self.at_prompt = true;
                if shell.is_some() {
                    self.shell_ids = shell;
                }
                if self.shell_pgrp.is_none() {
                    self.shell_pgrp = self.learn_shell_pgrp(sup);
                }
                if !self.ready {
                    self.ready = true;
                    self.holder = Holder::Nobody;
                    self.events.push_back(ShellEvent::Ready);
                }
                if self.cwd.as_deref() != Some(cwd.as_path()) {
                    self.cwd = Some(cwd.clone());
                    self.events.push_back(ShellEvent::Cwd(cwd));
                }
                self.env_hash = env_hash;

                // A human's command finishes at the next prompt, which is where
                // its exit status becomes knowable.
                self.close_human_entry(None);

                // Watchdog: a prompt that arrived without a mark means somebody
                // else owns PS1 now.
                if self.saw_prompt_mark {
                    self.prompts_without_mark = 0;
                } else {
                    self.prompts_without_mark += 1;
                    if self.prompts_without_mark >= self.plan.config.degrade_after_prompts {
                        self.degrade(
                            "prompts are arriving with no artm mark; something in the shell \
                             has taken over PS1 (direnv, starship, conda and powerline all do)"
                                .into(),
                        );
                    }
                }
                self.saw_prompt_mark = false;

                // A turn whose end record never came, but whose shell is back at
                // a prompt, is over and artm cannot say how.
                if let Some(t) = self.active.as_ref()
                    && (t.saw_start_mark || t.mark_exit.is_some())
                {
                    let reason = "the shell returned to a prompt without an end record".into();
                    self.finish_turn(None, false, Some(reason), now);
                }
            }
            Record::Began { seq, actor, command } => {
                self.at_prompt = false;
                if actor == Actor::Human {
                    // Close the previous one first: records arrive per command,
                    // and the exit status lands at the following prompt.
                    self.close_human_entry(None);
                    self.human.pending = command;
                }
                let _ = seq;
            }
            Record::Ended { seq, exit, stopped } => {
                let is_current = self.active.as_ref().is_some_and(|t| t.seq == seq);
                if is_current {
                    self.finish_turn(Some(exit), stopped, None, now);
                } else {
                    // An end record for a turn artm is not running: a stale
                    // record from an abandoned turn, which is exactly what the
                    // sequence number is in the record for.
                    tracing::debug!(?seq, "end record for an inactive turn");
                }
            }
            Record::Job { pgid, leader, .. } => {
                if let Some(id) = self.awaiting_job.take() {
                    // Host pids only. Under an isolated PID namespace these
                    // numbers name processes in another numbering, and nothing
                    // keyed on them may leave this function.
                    let (pgid, leader) = if self.plan.config.host_pids {
                        (Some(pgid), Some(leader))
                    } else {
                        (None, None)
                    };
                    if let (Some(pg), Some(ld), Some(parent)) =
                        (pgid, leader, self.shell_ids.map(|i| i.pid))
                    {
                        match sup.watch_job(ld, pg, parent) {
                            Ok(fd) => self.job_fds.push((id, fd)),
                            Err(error) => {
                                // Exited already, or not the process the shell
                                // described. Either way it is never signalled.
                                tracing::info!(%id, %error, "detached job not confirmed");
                            }
                        }
                    }
                    if let Some(j) = self.jobs.iter_mut().find(|j| j.id == id) {
                        j.pgid = pgid;
                        j.leader = leader;
                    }
                    self.events.push_back(ShellEvent::JobDetached { job: id, pgid, leader });
                }
            }
        }
    }

    /// The shell's process group in host terms. See `shell_pgrp`.
    fn learn_shell_pgrp(&self, sup: &dyn PtySupervisor) -> Option<i32> {
        if self.plan.config.host_pids
            && let Some(pgid) = self.shell_ids.and_then(|i| i.pgid)
        {
            return Some(pgid);
        }
        // A prompt record with no turn in flight: bash has taken the terminal
        // back and is about to read a line, so the foreground group is its own.
        // A wrong sample can only name a command's group, which then is never
        // signalled -- the safe direction to be wrong in.
        if self.active.is_some() {
            return None;
        }
        sup.foreground_pgrp(self.handle).ok().filter(|g| *g > 0)
    }

    /// A detached job exited, as reported by the driver's pidfd.
    pub fn on_job_exit(&mut self, job: JobId, st: ExitStatus, _now: Instant) -> Vec<ShellEvent> {
        self.forget_job_fd(job);
        if let Some(j) = self.jobs.iter_mut().find(|j| j.id == job)
            && j.is_live()
        {
            j.state = JobState::Done(JobOutcome::Finished(st));
            self.events.push_back(ShellEvent::JobFinished(job, JobOutcome::Finished(st)));
        }
        self.take_events()
    }

    // ------------------------------------------------------------ deadlines

    /// When this shell next needs attention.
    #[must_use]
    pub fn next_deadline(&self) -> Option<Instant> {
        let mut out: Option<Instant> = None;
        let mut take = |t: Instant| {
            out = Some(out.map_or(t, |c: Instant| c.min(t)));
        };

        if let Some(t) = self.active.as_ref() {
            if let Some(at) = t.interrupt_at {
                take(at);
            } else if let Some(d) = t.async_after
                && !t.detaching
            {
                take(t.started + d);
            }
            if !t.stdin_reported {
                take(t.last_output + self.plan.config.stdin_grace);
            }
        }
        for j in self.jobs.iter().filter(|j| j.is_live()) {
            take(j.started + self.plan.config.jobs.max_lifetime);
        }
        out
    }

    /// Act on whatever is now due.
    pub fn on_deadline(
        &mut self,
        sup: &mut dyn PtySupervisor,
        now: Instant,
    ) -> Result<Vec<ShellEvent>> {
        self.expire_jobs(sup, now);

        // Escalate an interrupt that did not take.
        let escalate = self.active.as_ref().and_then(|t| {
            t.interrupt_at
                .filter(|at| *at <= now)
                .and(t.interrupted_with)
                .map(|l| (l, t.interrupt_ceiling))
        });
        if let Some((level, ceiling)) = escalate {
            match level.escalate() {
                Some(next) if next <= ceiling => match self.send_interrupt(sup, next, now) {
                    Ok(()) => {}
                    // A rung artm may not take -- the foreground group is the
                    // shell's own, or the shell's group is unknown -- is
                    // skipped, not fatal: the ladder carries on to its end (or
                    // its ceiling) and reports the shell broken, rather than
                    // erroring out of the driver or signalling bash. A command
                    // that has really ended sends its end record within the
                    // step, which ends the turn first.
                    Err(Error::Refused(why)) => {
                        tracing::warn!(?next, %why, "interrupt rung skipped");
                        if let Some(t) = self.active.as_mut() {
                            t.interrupted_with = Some(next);
                            t.interrupt_at = Some(now + self.plan.config.interrupt_step);
                        }
                    }
                    Err(e) => return Err(e),
                },
                // At the ceiling the caller set: the ladder stops here and the
                // command is left to end on its own.
                Some(_) => {
                    tracing::info!(?ceiling, "the interrupt ladder reached its ceiling");
                    if let Some(t) = self.active.as_mut() {
                        t.interrupt_at = None;
                    }
                }
                None => {
                    // The ladder is exhausted and the shell never came back.
                    let reason = "the command survived SIGKILL and the shell never \
                                  returned to a prompt"
                        .to_owned();
                    self.finish_turn(None, false, Some(reason.clone()), now);
                    self.events.push_back(ShellEvent::Broken { reason });
                }
            }
            return Ok(self.take_events());
        }

        // Detach a command that outlived its declared timeout.
        let due = self.active.as_ref().is_some_and(|t| {
            !t.detaching
                && t.interrupted_with.is_none()
                && t.async_after.is_some_and(|d| t.started + d <= now)
        });
        if due {
            self.begin_detach(sup, now)?;
            return Ok(self.take_events());
        }

        // A command sitting silent with somebody else's process group in the
        // foreground is waiting for input on the terminal.
        self.check_stdin_block(sup, now);
        Ok(self.take_events())
    }

    fn check_stdin_block(&mut self, sup: &mut dyn PtySupervisor, now: Instant) {
        let Some(t) = self.active.as_ref() else { return };
        if t.stdin_reported || t.detaching || t.interrupted_with.is_some() {
            return;
        }
        if now.saturating_duration_since(t.last_output) < self.plan.config.stdin_grace {
            return;
        }
        // The shell's own group in the foreground means nothing is running, so
        // this is a framing problem rather than a blocked read.
        let fg = sup.foreground_pgrp(self.handle).ok();
        let running = match (fg, self.shell_pgrp) {
            (Some(fg), Some(shell)) => fg != shell,
            // Without the information, do not claim to know.
            _ => return,
        };
        if running {
            let seq = t.seq;
            if let Some(t) = self.active.as_mut() {
                t.stdin_reported = true;
            }
            self.events.push_back(ShellEvent::AwaitingStdin { seq });
        }
    }

    /// End every job past its lifetime.
    ///
    /// A job is signalled only through the pidfd confirmed when it detached,
    /// and only while that pidfd says its leader is alive: a group id is a
    /// number, and once the leader is gone the number can belong to anybody.
    /// A job that cannot be signalled that way is abandoned rather than
    /// reported killed.
    fn expire_jobs(&mut self, sup: &mut dyn PtySupervisor, now: Instant) {
        let max = self.plan.config.jobs.max_lifetime;
        let expired: Vec<(JobId, Option<i32>)> = self
            .jobs
            .iter()
            .filter(|j| j.is_live() && j.elapsed(now) >= max)
            .map(|j| (j.id, j.pgid))
            .collect();
        for (id, pgid) in expired {
            let signalled = match (self.job_fd(id), pgid) {
                (Some(fd), Some(pgid)) => sup
                    .signal_job(self.handle, fd, pgid, Signal::Term)
                    .inspect_err(|error| {
                        tracing::info!(%id, %error, "expired job not signalled");
                    })
                    .is_ok(),
                _ => false,
            };
            let outcome = if signalled {
                JobOutcome::KilledByPolicy { rule: RULE_MAX_LIFETIME }
            } else {
                JobOutcome::Abandoned { rule: RULE_MAX_LIFETIME }
            };
            if let Some(j) = self.jobs.iter_mut().find(|j| j.id == id) {
                j.state = JobState::Done(outcome.clone());
            }
            self.forget_job_fd(id);
            self.events.push_back(ShellEvent::JobFinished(id, outcome));
        }
    }

    /// Suspend the running command so it can be backgrounded.
    fn begin_detach(&mut self, sup: &mut dyn PtySupervisor, now: Instant) -> Result<()> {
        if self.live_jobs() >= self.plan.config.jobs.max_detached {
            // Refuse the detach and interrupt instead: a shell with a dozen
            // background writers produces turns nobody can read.
            tracing::info!(rule = RULE_MAX_DETACHED, "detach refused; interrupting");
            return self.send_interrupt(sup, InterruptLevel::Int, now);
        }
        if let Some(t) = self.active.as_mut() {
            t.detaching = true;
        }
        // Reaches only the foreground process group, so the command stops and
        // the shell carries on to emit its end record and draw a prompt.
        write_all(sup, self.handle, &[SUSPEND_BYTE])?;
        Ok(())
    }

    /// Start the interrupt ladder at `level`, and let [`Self::on_deadline`]
    /// escalate it no higher than `ceiling`.
    ///
    /// For a caller with a configured ceiling (`shell.interrupt_max`): the
    /// first rung is `level`, each later one comes `interrupt_step` after the
    /// last, and the ladder stops at `ceiling` rather than climbing to
    /// `SIGKILL`. `level` above `ceiling` is clamped to it.
    pub fn interrupt_up_to(
        &mut self,
        sup: &mut dyn PtySupervisor,
        level: InterruptLevel,
        ceiling: InterruptLevel,
    ) -> Result<Vec<ShellEvent>> {
        if let Some(t) = self.active.as_mut() {
            t.interrupt_ceiling = ceiling;
        }
        self.interrupt(sup, level.min(ceiling))
    }

    /// Start or advance the interrupt ladder.
    pub fn interrupt(
        &mut self,
        sup: &mut dyn PtySupervisor,
        level: InterruptLevel,
    ) -> Result<Vec<ShellEvent>> {
        let now = Instant::now();
        self.send_interrupt(sup, level, now)?;
        Ok(self.take_events())
    }

    fn send_interrupt(
        &mut self,
        sup: &mut dyn PtySupervisor,
        level: InterruptLevel,
        now: Instant,
    ) -> Result<()> {
        match level.control_byte() {
            // A keystroke is delivered by the tty driver to the foreground
            // group only, so the shell itself is never touched.
            Some(b) => write_all(sup, self.handle, &[b])?,
            None => {
                let Some(shell) = self.shell_pgrp else {
                    return Err(Error::Refused(
                        "the shell's own process group is not known yet, so no group \
                         is signalled"
                            .into(),
                    ));
                };
                let fg = sup.foreground_pgrp(self.handle)?;
                if fg == shell {
                    // Signalling this would kill the shell and every turn's
                    // accumulated state with it.
                    return Err(Error::Refused(
                        "refusing to signal the shell's own process group".into(),
                    ));
                }
                let sig = if level == InterruptLevel::Kill { Signal::Kill } else { Signal::Term };
                sup.signal_pgrp(self.handle, fg, sig)?;
            }
        }
        if let Some(t) = self.active.as_mut() {
            t.interrupted_with = Some(level);
            t.interrupt_at = Some(now + self.plan.config.interrupt_step);
        }
        Ok(())
    }

    // ----------------------------------------------------------- completion

    fn finish_turn(
        &mut self,
        ctl_exit: Option<i32>,
        stopped: bool,
        lost: Option<String>,
        now: Instant,
    ) {
        let Some(t) = self.active.take() else { return };
        let seq = t.seq;
        let wall = now.saturating_duration_since(t.started);

        let mut confidence = t.capture.confidence();
        let mut lost = lost;

        // Cross-check the two channels. Disagreement is reported, never
        // averaged: an exit status artm is unsure of is worse than one it admits
        // it could not read.
        if let (Some(mark), Some(ctl)) = (t.mark_exit, ctl_exit)
            && mark != ctl
            && !stopped
        {
            lost = Some(format!(
                "the in-band mark reported exit {mark} and the control channel \
                 reported exit {ctl}"
            ));
        }
        if !t.saw_start_mark && ctl_exit.is_some() {
            self.degrade("a turn completed with no in-band marks at all".into());
            confidence = Confidence::Low;
        }
        // The output opened and the control channel says the turn ended, but
        // the mark that closes the output never arrived: something in the
        // stream swallowed it -- an unterminated escape, say -- and whatever it
        // swallowed with it is missing from the text. Not `Certain`.
        if t.saw_start_mark && t.mark_exit.is_none() && ctl_exit.is_some() {
            tracing::debug!(?seq, "turn ended with no end mark");
            confidence = Confidence::Low;
        }
        if lost.is_some() || self.degraded {
            confidence = Confidence::Low;
        }

        let source = t.capture.source();
        let mut log = t.log;
        if let Some(l) = log.as_mut() {
            l.flush();
        }
        let (log_path, log_truncated) =
            log.as_ref().map_or((None, false), |l| (Some(l.path().to_owned()), l.truncated()));
        let bytes = t.capture.total_bytes();
        let (body, elided) = t.capture.finish(log_path.clone(), log_truncated);

        let text = TurnText {
            source,
            confidence,
            body,
            elided,
            log_path,
            contaminated_by: t.contaminated_by,
            cols_at_capture: self.plan.cols,
        };

        self.holder = Holder::Nobody;

        let outcome = if let Some(reason) = lost {
            TurnOutcome::FramingLost { reason, text }
        } else if stopped {
            // A stopped job must never be left stopped: invisible, holding
            // resources, and producing nothing.
            let id = JobId(self.next_job);
            self.next_job += 1;
            self.jobs.push(DetachedJob {
                id,
                seq,
                pgid: None,
                leader: None,
                started: t.started,
                state: JobState::Running,
                log_path: text.log_path.clone(),
                bytes,
            });
            self.awaiting_job = Some(id);
            self.pending_background = Some(id);
            let after = t.async_after.unwrap_or(wall);
            TurnOutcome::Detached { job: id, text, after }
        } else if let Some(level) = t.interrupted_with {
            let (signal, note) = match level {
                InterruptLevel::Int => (2, "the command was interrupted"),
                InterruptLevel::Quit => (3, "the command would not stop and was sent SIGQUIT"),
                InterruptLevel::Term => (15, "the command would not stop and was terminated"),
                InterruptLevel::Kill => (9, "the command would not stop and was killed"),
            };
            TurnOutcome::Interrupted { signal, text, note }
        } else {
            TurnOutcome::Finished { exit: ctl_exit.unwrap_or(-1), text, wall }
        };
        self.events.push_back(ShellEvent::TurnEnded(seq, outcome));
    }

    fn degrade(&mut self, reason: String) {
        if !self.degraded {
            self.degraded = true;
            self.events.push_back(ShellEvent::FramingDegraded { reason });
        }
    }

    #[must_use]
    pub const fn is_degraded(&self) -> bool {
        self.degraded
    }

    // ---------------------------------------------------------- human lease

    /// Take the shell for a human.
    ///
    /// Refused while a turn is running: the caller interrupts first, explicitly,
    /// so nobody takes over a running command by accident.
    pub fn acquire_human(&mut self, client: ClientId, now: Instant) -> Result<()> {
        match self.holder {
            Holder::Agent { seq, .. } => {
                Err(Error::Refused(format!("turn {seq} is running; interrupt it first")))
            }
            Holder::Human { client: c, .. } if c != client => {
                Err(Error::Refused("another client holds this shell".into()))
            }
            _ => {
                let was_blocked = matches!(self.holder, Holder::Blocked);
                self.human = HumanAccum {
                    entries: Vec::new(),
                    pending: None,
                    cwd_at_acquire: self.cwd.clone(),
                    env_at_acquire: self.env_hash,
                    since: Some(now),
                };
                self.human_was_blocked = was_blocked;
                self.holder = Holder::Human { client, since: now };
                Ok(())
            }
        }
    }

    /// Forward a human's keystrokes.
    ///
    /// A non-holder is refused rather than merged. A visible error is
    /// recoverable; a keystroke spliced into a running turn is not.
    pub fn human_input(
        &mut self,
        sup: &mut dyn PtySupervisor,
        client: ClientId,
        bytes: &[u8],
    ) -> Result<usize> {
        if !self.holder.human_may_write(client) {
            return Err(Error::Refused(format!(
                "the shell is held by {}; take it over first",
                self.holder
            )));
        }
        sup.write(self.handle, bytes)
    }

    /// Hand the shell back, and describe what happened while it was yours.
    pub fn release_human(&mut self, sup: &mut dyn PtySupervisor, now: Instant) -> HumanInterlude {
        let since = self.human.since.take();
        self.close_human_entry(None);

        // Clear whatever half-typed line is sitting at the prompt before the
        // agent types into it. The cost is a visible ^C, which is cheaper than
        // dispatching a turn into unknown readline state.
        let _ = write_all(sup, self.handle, &[0x03]);

        let cwd_changed = match (&self.human.cwd_at_acquire, &self.cwd) {
            (Some(before), Some(after)) if before != after => Some(after.clone()),
            (None, Some(after)) => Some(after.clone()),
            _ => None,
        };
        let interlude = HumanInterlude {
            entries: std::mem::take(&mut self.human.entries),
            cwd_changed,
            env_changed: self.human.env_at_acquire != 0
                && self.human.env_at_acquire != self.env_hash,
            elapsed: since.map_or(Duration::ZERO, |s| now.saturating_duration_since(s)),
        };
        self.holder = if self.human_was_blocked { Holder::Blocked } else { Holder::Nobody };
        self.human = HumanAccum::default();
        interlude
    }

    fn close_human_entry(&mut self, exit: Option<i32>) {
        if let Some(command) = self.human.pending.take() {
            let e = HumanEntry { command, exit, output: String::new() };
            self.events.push_back(ShellEvent::HumanCommand(e.clone()));
            self.human.entries.push(e);
        }
    }
}

/// Write everything, looping over short writes.
fn write_all(sup: &mut dyn PtySupervisor, h: PtyHandle, mut buf: &[u8]) -> Result<()> {
    while !buf.is_empty() {
        let n = sup.write(h, buf)?;
        if n == 0 {
            return Err(Error::Capacity("the shell accepted no input".into()));
        }
        buf = &buf[n..];
    }
    Ok(())
}
