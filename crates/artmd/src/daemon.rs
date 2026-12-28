//! The state machine: every piece of mutable state, and no I/O at all.
//!
//! One thread owns this. There is no locking anywhere in it, and nothing in it
//! reads a clock — `now_ms` arrives as an argument, the way it does in
//! `artm-run`'s decisions, `artm-shell`'s core and `artm-worktree`'s rails.
//!
//! ## Fan-out is the thing worth testing
//!
//! [`Daemon::handle`] and [`Daemon::tick`] return a list of [`Out`]s, each
//! addressed to one client. That shape is the point: the hard questions in a
//! daemon are *who is told* and *who must not be told* — the second client
//! attached to a session, the monitoring client that negotiated no
//! `SCROLLBACK`, the client whose socket has stopped draining — and none of
//! them is visible in a test that can only see one connection.
//!
//! The feature check is applied once, centrally, in `Daemon::deliver`: a
//! message a client did not negotiate is dropped there rather than at each of
//! the fourteen sites that could produce one. Under postcard an unnegotiated
//! message is not ignorable by the peer — it mis-decodes — so this is a
//! correctness filter, not a politeness.

use std::collections::{BTreeMap, VecDeque};

use artm_core::{
    ClientId, Confidence, Key, OutcomeClass, PaneId, Region, Result, RunId, SessionId, Size,
    TaskState, WindowId, WorkspaceId,
};
use artm_grid::{GridDelta, Limits};
use artm_proto::{
    ClientCaps, ClientMsg, DaemonMsg, DetachReason, ErrorCode, Event, LayoutOp, Negotiated,
    PaneSummary, Payload, Reason, RunAction, RunEvent, ScrollTarget, SessionSnapshot,
    SessionSummary, Subscription,
};
use artm_pty::{PtyConfig, PtySupervisor, Signal};
use artm_session::{Axis, NewSession, Pane, PaneKind, Registry};

use crate::clients::{ClientState, ClientTable, ScrollAnchor};
use crate::provider::Prober;
use crate::runs::{RunRecord, RunTable};

/// One message, addressed to one client.
#[derive(Debug, Clone, PartialEq)]
pub struct Out {
    pub to: ClientId,
    pub msg: DaemonMsg,
}

/// What a message, once it has been accepted for sending, says about the
/// receiving client's mirror.
///
/// Read off the message *before* it is handed to a lane, so that committing
/// what was sent costs a pane id and a sequence number rather than a clone of a
/// grid. It exists at all because the commit happens at the transport — see
/// [`Daemon::committed`] and [`crate::frames`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Adopt {
    /// Nothing in this message describes a pane's screen.
    Nothing,
    /// A delta per pane: each of these clients' baselines advances by one.
    Frame(Vec<PaneId>),
    /// An authoritative screen: this pane's baseline becomes `seq`.
    Snapshot { pane: PaneId, seq: u64 },
}

impl Adopt {
    #[must_use]
    pub fn of(msg: &DaemonMsg) -> Self {
        match msg {
            DaemonMsg::FrameDelta { panes, .. } => {
                Self::Frame(panes.iter().map(|(p, _)| *p).collect())
            }
            // Only a snapshot of the live viewport: a window of history is
            // drawn in place of the live grid and leaves the mirror's sequence
            // where it was. The sign of `region.top` is the discriminator, as
            // `artm-proto` specifies.
            DaemonMsg::Snapshot { pane, grid } if grid.region.top >= 0 => {
                Self::Snapshot { pane: *pane, seq: grid.seq }
            }
            _ => Self::Nothing,
        }
    }

    /// The panes this message was carrying, for the refusal path.
    #[must_use]
    pub fn panes(&self) -> &[PaneId] {
        match self {
            Self::Frame(panes) => panes,
            Self::Nothing | Self::Snapshot { .. } => &[],
        }
    }
}

/// How much may be queued for one client before a snapshot it is owed waits
/// for room.
///
/// **This is no longer the backpressure policy**, and the change is the point.
/// It used to be the threshold above which the daemon stopped sending a client
/// deltas and sent it a full grid instead — which answered a client that was
/// too slow to take a frame by sending it more bytes than the frame. A slow
/// client is now *coalesced* against its own baseline ([`crate::frames`]) and
/// the lane that bounds it is [`crate::lanes`]. What is left for this number is
/// the one case where a big authoritative message is genuinely owed: it waits
/// until the socket has taken enough of the backlog to be worth sending into.
///
/// The requirement behind both is unchanged and is `artm-proto`'s: a pane
/// producing 100 MB/s must not be able to make the daemon's memory a function
/// of how slowly one client reads its socket.
pub const CLIENT_QUEUE_BUDGET: usize = 4 * 1024 * 1024;

/// How long a pane's child gets to die before it is killed outright.
///
/// A constant rather than a configuration key, because there is no key for it:
/// `artm-config` has `shell.stdin_grace`, which is how long a *turn* is given
/// to read stdin, and spending it here would be a different thing wearing the
/// same number. `artm-pty`'s escalation ladder does the rest.
pub const KILL_GRACE: std::time::Duration = std::time::Duration::from_secs(2);

/// How often the foreground watch looks at each shell pane's pty.
///
/// Four times a second: an agent's row appearing a quarter-second after you
/// pressed Enter is not noticeably late, and each look is one `tcgetpgrp` per
/// shell pane plus a `/proc` read only when something other than the shell has
/// the terminal.
pub const FOREGROUND_POLL_MS: u64 = 250;

/// How long a reattach's winsize nudge holds the shrunken size.
///
/// Long enough for a child to act on the first `SIGWINCH` before the second
/// arrives — a child that coalesces the pair sees one size change and repaints
/// once, which is also the outcome we want — and short enough that a user
/// never sees the missing row. It is spent on the frame tick, not on any
/// pane's I/O path; see `Daemon::nudge_winsize` and this crate's SPEC.
pub const NUDGE_MS: u64 = 50;

/// How many bytes one pane's pty is read for on one tick.
///
/// A budget, not a single read: a pane is read until its pty would block or
/// this much has gone by, whichever is first. 1 MiB at 60 Hz is 60 MB/s per
/// pane, past what any terminal can show, and small enough that one pane
/// spewing output does not delay every other pane and the frame behind it.
pub const PTY_TICK_BUDGET: usize = 1024 * 1024;

/// How much of a reaped child's remaining output is read before its pty is
/// closed.
///
/// Bounded so a pty whose other end is still held open by a grandchild that
/// keeps writing cannot keep the loop reading; large enough for any final
/// burst a process prints on its way out.
pub const PTY_EXIT_DRAIN: usize = 16 * 1024 * 1024;

/// The largest terminal a client may ask for, in columns.
///
/// A client's size is a number off the wire that becomes allocations in every
/// pane of a session: a single `Resize` to 65535×65535 asked the daemon for
/// tens of gigabytes. Sizes past these bounds are **clamped**, not refused —
/// a client on an absurdly large terminal gets a session that fits in its
/// top-left corner rather than an error it can do nothing about. No real
/// terminal comes near either number.
pub const MAX_COLS: u16 = 1000;

/// The largest terminal a client may ask for, in rows. See [`MAX_COLS`].
pub const MAX_ROWS: u16 = 500;

/// Clamp a client-supplied size to [`MAX_COLS`] × [`MAX_ROWS`].
#[must_use]
pub fn clamp_client_size(size: Size) -> Size {
    Size::new(size.cols.min(MAX_COLS), size.rows.min(MAX_ROWS))
}

/// How many events are kept for a subscriber that resumes with `since_seq`.
///
/// Bounded, because a monitoring client that never reconnects must not cost
/// unbounded memory. A subscriber asking for a sequence older than the oldest
/// retained event is told the truth by getting what is left, which is the same
/// degradation a dropped delta gets: the newest state, not a silent gap.
pub const JOURNAL_CAPACITY: usize = 4096;

/// What one pane's child is forked from.
///
/// A struct rather than eight arguments, which is the shape the compiler asked
/// for the moment the cgroup leaf joined the list — and the better shape
/// anyway: `cgroup: None` at a call site now says *this pane is not a run*
/// rather than being the seventh `None` in a row.
/// What [`Daemon::launch_harness`] needs, named rather than positional.
/// A harness spawn whose worktree is being made off the loop.
///
/// Everything [`Daemon::worktree_added`] needs to finish the request, copied
/// when it arrived. The harness is held by name and looked up again on
/// completion, so a reload in between starts what the configuration says then
/// or refuses by name.
#[derive(Debug, Clone)]
struct PendingAdd {
    client: ClientId,
    session: SessionId,
    harness: String,
    label: Option<String>,
    /// Carried across the add so the harness starts on it once the worktree
    /// exists.
    task: Option<String>,
    /// The option values asked for, carried across the add like the task.
    options: Vec<(String, String)>,
}

/// What a `SpawnHarness` or a `SpawnHarnessTask` asked for, past the client.
#[derive(Clone, Copy)]
struct SpawnAsk<'a> {
    session: SessionId,
    harness: &'a str,
    label: Option<&'a str>,
    branch: Option<&'a str>,
    /// `None` for a plain `SpawnHarness`, and for a task with no words in it.
    task: Option<&'a str>,
    /// Option values from a `SpawnWith`; empty for the older spawns, which
    /// get the harness's defaults.
    options: &'a [(String, String)],
}

struct Launch<'a> {
    client: ClientId,
    session: SessionId,
    spec: &'a artm_config::schema::HarnessSpec,
    label: Option<&'a str>,
    /// Substituted into the harness's `task_args`; see
    /// [`artm_config::HarnessSpec::argv_with_task`].
    task: Option<&'a str>,
    /// Laid over the harness's option defaults; see
    /// [`artm_config::HarnessSpec::argv_with`].
    options: &'a [(String, String)],
    cwd: &'a std::path::Path,
    size: Size,
    worktree: Option<artm_core::WorktreeId>,
    run_dir: Option<std::path::PathBuf>,
    now_ms: u64,
}

struct Spawn<'a> {
    session: SessionId,
    pane: PaneId,
    size: Size,
    cwd: &'a std::path::Path,
    argv: &'a [std::ffi::OsString],
    env: &'a [(String, String)],
    /// The run's cgroup leaf, which a harness gets and a person's own shell
    /// does not.
    cgroup: Option<&'a std::path::Path>,
}

/// The `[[harness]]` entry for artm's own agent, as a refused spawn prints it
/// to a daemon with none configured. Mirrors `docs/examples/harness.toml`.
const FIRST_HARNESS: &str = "[[harness]]\n\
                             name = \"artm-agent\"\n\
                             command = [\"artm-agent\", \"--no-worktree\"]\n\
                             report = \"native\"\n\
                             worktree = true\n\
                             task_args = [\"--task\", \"{task}\"]\n";

/// A restart that is waiting for the old child to die.
///
/// A pane holds one pty, so a restart cannot fork the replacement until the
/// thing it is replacing is reaped — and reaping happens on a later tick, in
/// [`Daemon::drain_pane`], not inside the `RunControl` that asked. So the
/// request is recorded here and applied by [`Daemon::pane_exited`]. The
/// alternative was to spawn into a *new* pane, which would leave the old one
/// sitting there with a dead agent in it and quietly make "restart" mean "spawn
/// another"; this way the pane, and therefore the window the user is looking
/// at, is the one that comes back.
///
/// What it carries is a *name*, not a command: the argv is read out of
/// `[[harness]]` again at respawn time, so a configuration reloaded by `SIGHUP`
/// between the kill and the exit is honoured rather than shadowed by a copy
/// taken earlier.
#[derive(Debug, Clone)]
struct PendingRestart {
    session: SessionId,
    pane: PaneId,
    /// The `[[harness]]` entry to run again.
    harness: String,
    /// The option values the run it replaces was started with, so a restart
    /// runs the same model at the same effort.
    options: Vec<(String, String)>,
    label: Option<String>,
    /// The worktree the old run had, reused rather than remade: the work is in
    /// it, and artm makes a worktree because somebody asked for one.
    worktree: Option<artm_core::WorktreeId>,
    /// The run being replaced, for the log and for the event a client reads.
    previous: RunId,
}

/// A client blocked in `artm wait`.
#[derive(Debug, Clone)]
struct Waiting {
    client: ClientId,
    run: Option<RunId>,
    label: Option<String>,
    state: Option<TaskState>,
    deadline_ms: Option<u64>,
}

/// Everything the daemon owns.
pub struct Daemon {
    /// The current configuration. Replaced wholesale by a reload, never
    /// patched, which is what makes `SIGHUP` safe mid-session.
    pub cfg: artm_config::Loaded,
    pub reg: Registry,
    pub clients: ClientTable,
    pub runs: RunTable,
    sup: Box<dyn PtySupervisor>,
    /// How the provider probe is made, which is all this daemon has left to do
    /// with a model at all. See [`crate::provider`].
    prober: Box<dyn Prober>,
    /// Every worktree this daemon made. See [`crate::worktrees`].
    worktrees: crate::worktrees::WorktreeTable,
    /// How a worktree is removed, which is the one destructive thing this
    /// daemon does and therefore the one with a seam of its own. See
    /// [`crate::remove`].
    remover: Box<dyn crate::remove::Remover>,
    /// How a worktree's changes are sampled. A seam for the reason the remover
    /// is one — the work forks `git` and this struct does no I/O — and the
    /// default samples nothing. See [`crate::changes`].
    sampler: Box<dyn crate::changes::Sampler>,
    /// The run's cgroup leaf: the host lever ADR-0039 puts in this daemon,
    /// injected for the same reason the remover and the git backend are. See
    /// [`crate::cgroup`].
    cgroups: Box<dyn crate::cgroup::RunCgroups>,
    /// Leaves to reclaim once their kill ladder has had its grace.
    ///
    /// `(run, not before this millisecond)`. Killing a session removes the
    /// session record, so the panes in it are never drained again and
    /// [`Self::close_cgroup`] never fires for them — their leaves would be left
    /// for the next daemon's sweep, which is how a reclamation mechanism
    /// becomes a leak. Waiting out [`KILL_GRACE`] rather than reclaiming at
    /// once is the difference between an agent that gets its `SIGHUP` and one
    /// that is `SIGKILL`ed by membership a moment after being asked politely.
    cgroup_reclaim: Vec<(RunId, u64)>,
    /// Hook points reached and not yet run. See [`crate::hooks`].
    ///
    /// A queue rather than a call, because a hook is a subprocess with a
    /// timeout and this struct does no I/O: `serve` drains it and runs each one
    /// on a blocking thread.
    pending_hooks: Vec<crate::hooks::Dispatch>,
    /// Notification commands to run, drained by `serve` like the hooks.
    ///
    /// **The half of `[notify]` that survives detachment**, which is the half
    /// that matters most: a notification you get when no client is attached is
    /// the whole reason `notify.command` is a command and not an escape
    /// sequence. The client's half -- the bell and an OSC to the terminal the
    /// user is in front of -- is in `artm::attach`, and the two are wanted
    /// together rather than one instead of the other.
    pending_notifications: Vec<crate::notify::Job>,
    /// When the last notification command was started, for `min_interval`.
    notified_ms: u64,
    /// Transitions swallowed by `min_interval` since the last one that was not,
    /// for `notify.coalesce`.
    coalesced: u32,
    /// Restarts whose old child has not been reaped yet. See
    /// [`PendingRestart`]. At most one per pane, because a second restart of a
    /// pane that is already restarting is the same request said twice.
    pending_restarts: Vec<PendingRestart>,
    /// How a worktree gets made, injected for the same reason the launcher is:
    /// it is the one thing in here that reaches for another program, and a test
    /// must be able to drive both answers without a repository.
    git: Box<dyn artm_worktree::GitBackend>,
    /// Who runs `git worktree add`: on a blocking thread in production, inline
    /// through [`Self::git`] in tests. See [`crate::addwt`].
    adder: Box<dyn crate::addwt::Adder>,
    /// Harness spawns waiting on their worktree, by ticket.
    pending_adds: BTreeMap<u64, PendingAdd>,
    next_ticket: u64,
    /// Incremented whenever the daemon's view of a session is rebuilt, so a
    /// delta computed against the old layout is discarded rather than applied
    /// to the new one.
    epoch: u64,
    /// The area each session is laid out in, by the last size a client set.
    ///
    /// A record rather than an inference: see [`Self::area_of`] for what
    /// inferring it from a pane's grid cost.
    areas: BTreeMap<SessionId, Size>,
    /// The resize a client has asked for and the frame tick has not applied —
    /// **a slot per session, not a queue**.
    ///
    /// A client dragging a window edge emits a resize per mouse event, and
    /// each one applied on arrival costs a grid reallocation in every pane, an
    /// epoch bump and an authoritative snapshot to every attached client. A
    /// queue would pay all of that for every intermediate size nobody will ever
    /// see; dropping the storm would leave the session at a size the client is
    /// not. A slot does neither: the last size written before the next tick is
    /// the one applied, and the sizes between it and the first are discarded
    /// unread. Argued in this crate's `SPEC.md`, under session geometry; no ADR
    /// is claimed for it, because an ADR number is a shared allocation and this
    /// pass is one of several landing on one base.
    pending_size: BTreeMap<SessionId, Size>,
    /// Reattached sessions owed a `SIGWINCH` nudge, as `(session, restore at
    /// this millisecond)`. See [`Self::nudge_winsize`].
    winch_nudge: Vec<(SessionId, u64)>,
    seq: u64,
    journal: VecDeque<Event>,
    waits: Vec<Waiting>,
    shutting_down: bool,
    /// When the daemon last had a session, for `daemon.idle_shutdown`.
    idle_since_ms: Option<u64>,
    /// What the foreground watch reads other processes through. See
    /// [`crate::foreground`].
    procs: Box<dyn crate::foreground::Procs>,
    /// When the foreground watch last ran, for [`FOREGROUND_POLL_MS`].
    foreground_polled_ms: u64,
}

/// Where a [`ScrollTarget`] lands, in rows above the live bottom.
///
/// Pure arithmetic over four numbers, kept out of [`Daemon::scroll`] so the
/// cases that matter — the top, the bottom, a pane with no history, a count
/// that would overflow — are testable without a pane, a client or a grid.
///
/// Clamped to `[0, retained]` at the end, once, which is the invariant every
/// caller depends on: a target can name any row it likes and the answer is
/// always a row this pane still holds. Negative counts reach into scrollback,
/// which is [`ScrollTarget`]'s own convention.
#[must_use]
const fn scroll_offset(to: ScrollTarget, current: u64, rows: u16, retained: u64) -> u64 {
    let here = current as i64;
    let want = match to {
        ScrollTarget::Bottom => 0,
        ScrollTarget::Top => retained as i64,
        // Saturating rather than wrapping: a client is free to send
        // `Lines(i32::MIN)` and the honest reading of it is "as far as you go".
        ScrollTarget::Lines(n) => here.saturating_sub(n as i64),
        ScrollTarget::Pages(n) => {
            let page = if rows == 0 { 1 } else { rows as i64 };
            here.saturating_sub((n as i64).saturating_mul(page))
        }
        ScrollTarget::Row(r) => r.saturating_neg(),
    };
    let max = retained as i64;
    if want < 0 {
        0
    } else if want > max {
        retained
    } else {
        want.unsigned_abs()
    }
}

impl std::fmt::Debug for Daemon {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Daemon")
            .field("sessions", &self.reg.len())
            .field("clients", &self.clients.len())
            .field("runs", &self.runs.len())
            .field("epoch", &self.epoch)
            .field("seq", &self.seq)
            .field("shutting_down", &self.shutting_down)
            .finish_non_exhaustive()
    }
}

impl Daemon {
    #[must_use]
    pub fn new(
        cfg: artm_config::Loaded,
        sup: Box<dyn PtySupervisor>,
        prober: Box<dyn Prober>,
        now_ms: u64,
    ) -> Self {
        Self::with_git(cfg, sup, prober, Box::new(artm_worktree::worktree::GitCli::new()), now_ms)
    }

    /// For a test that must choose what `git` says.
    pub fn with_git(
        cfg: artm_config::Loaded,
        sup: Box<dyn PtySupervisor>,
        prober: Box<dyn Prober>,
        git: Box<dyn artm_worktree::GitBackend>,
        now_ms: u64,
    ) -> Self {
        Self {
            cfg,
            reg: Registry::new(),
            clients: ClientTable::new(),
            runs: RunTable::new(),
            sup,
            prober,
            worktrees: crate::worktrees::WorktreeTable::new(),
            // Replaced by `with_remover` where a real one is wanted. The
            // default refuses, which is the right default for the only
            // operation here that deletes something: a daemon that was never
            // given a remover removes nothing.
            remover: Box::new(crate::remove::RefusingRemover),
            // Replaced by `with_sampler` where a real one is wanted. The
            // default samples nothing, which reports every worktree's changes
            // as unknown — the honest answer for a daemon that was never given
            // a way to ask git anything.
            sampler: Box::new(crate::changes::NoSampler),
            // Replaced by `with_cgroups` on a real host. The default bounds
            // nothing, which is the right default for a mechanism whose
            // failure mode is killing processes in somebody else's cgroup: a
            // daemon that was never handed a subtree touches none.
            cgroups: Box::new(crate::cgroup::NoLeaves::default()),
            cgroup_reclaim: Vec::new(),
            pending_hooks: Vec::new(),
            pending_notifications: Vec::new(),
            notified_ms: 0,
            coalesced: 0,
            pending_restarts: Vec::new(),
            git,
            adder: Box::new(crate::addwt::InlineAdder),
            pending_adds: BTreeMap::new(),
            next_ticket: 0,
            epoch: 1,
            areas: BTreeMap::new(),
            pending_size: BTreeMap::new(),
            winch_nudge: Vec::new(),
            seq: 0,
            journal: VecDeque::new(),
            waits: Vec::new(),
            shutting_down: false,
            idle_since_ms: Some(now_ms),
            // Replaced by `with_procs` in `main`. The default sees nothing, so
            // a daemon that was never given `/proc` detects no agent.
            procs: Box::new(crate::foreground::NoProcs),
            foreground_polled_ms: 0,
        }
    }

    #[must_use]
    pub const fn epoch(&self) -> u64 {
        self.epoch
    }

    #[must_use]
    pub const fn seq(&self) -> u64 {
        self.seq
    }

    #[must_use]
    pub const fn is_shutting_down(&self) -> bool {
        self.shutting_down
    }

    /// Admit a client whose handshake succeeded.
    pub fn admit(&mut self, negotiated: Negotiated, version: String, now_ms: u64) -> ClientId {
        self.clients.insert(ClientState::new(negotiated, version, now_ms))
    }

    /// Forget a client that hung up.
    ///
    /// A crash and a clean detach are indistinguishable here on purpose: the
    /// session survives either way, which is the reason the daemon exists.
    pub fn forget(&mut self, client: ClientId, now_ms: u64) -> Vec<Out> {
        let was = self.clients.remove(client);
        self.waits.retain(|w| w.client != client);
        let mut out = Vec::new();
        if let Some(session) = was.and_then(|c| c.attached) {
            self.reg.detach_client(client);
            out.extend(self.publish(
                Payload::SessionDetached { session, clients: self.clients.attach_count(session) },
                now_ms,
            ));
        }
        out
    }

    /// Begin shutting down: refuse new clients and stop the serve loop.
    ///
    /// What happens to the children is `daemon.on_exit`'s decision, applied by
    /// [`Self::stop_children`], not here: a client asking the daemon to stop
    /// and the daemon deciding what to do with an hour of agent state are two
    /// different questions.
    pub fn begin_shutdown(&mut self, now_ms: u64) -> Vec<Out> {
        self.shutting_down = true;
        self.publish(Payload::DaemonStopping, now_ms)
    }

    /// Apply `daemon.on_exit` to every pane's child.
    ///
    /// `Keep` is the default and does nothing at all: the children are
    /// reparented and keep running, because losing an hour of agent work to a
    /// daemon restart would be worse than leaving an orphan.
    pub fn stop_children(&mut self) {
        if self.cfg.config.daemon.on_exit != artm_config::schema::DaemonExitPolicy::Hup {
            return;
        }
        for (_, session) in self.reg.iter_mut() {
            for pane in session.panes.values() {
                if let Some(h) = pane.pty
                    && let Err(e) = self.sup.signal(h, Signal::Hup)
                {
                    tracing::warn!(pane = %pane.id, error = %e, "could not hang up a pane");
                }
            }
        }
    }

    /// Whether the daemon has been idle past `daemon.idle_shutdown`.
    #[must_use]
    pub fn idle_expired(&self, now_ms: u64) -> bool {
        let limit = self.cfg.config.daemon.idle_shutdown;
        if limit.is_never() {
            return false;
        }
        match self.idle_since_ms {
            None => false,
            Some(since) => now_ms.saturating_sub(since) >= limit.as_millis(),
        }
    }

    /// Handle one client message.
    ///
    /// Never returns `Err`: a request the daemon cannot serve comes back to
    /// that client as `DaemonMsg::Error` with a code a script can branch on and
    /// a sentence a human can read. An error returned here would have to be
    /// turned into exactly that by the caller, one layer further from the
    /// information.
    pub fn handle(&mut self, client: ClientId, msg: &ClientMsg, now_ms: u64) -> Vec<Out> {
        if self.clients.get(client).is_none() {
            tracing::warn!(?client, "a message arrived for a client that is not in the table");
            return Vec::new();
        }
        let out = match msg {
            ClientMsg::Hello { .. } => self.reply(
                client,
                DaemonMsg::Error {
                    code: ErrorCode::InvalidRequest,
                    text: "the handshake is over; a second Hello is a protocol error".into(),
                },
            ),
            ClientMsg::Ping { token } => self.reply(client, DaemonMsg::Pong { token: *token }),
            ClientMsg::ListSessions => {
                let list = self.summaries();
                self.reply(client, DaemonMsg::SessionList(list))
            }
            ClientMsg::ListSessionPaths => {
                let paths = self.session_paths();
                self.reply(client, DaemonMsg::SessionPaths(paths))
            }
            ClientMsg::ReportAgentState { token, report } => {
                self.report_agent_state(client, token, report, now_ms)
            }
            ClientMsg::CheckedAgentReport { token, source, seq, identity, says } => {
                self.checked_agent_report(client, token, source, *seq, identity, says, now_ms)
            }
            ClientMsg::ListAgents => {
                // Said out loud rather than left to `deliver`, which would drop
                // the `AgentList` and leave the client waiting for an answer
                // that was never going to arrive. An `Error` rides no feature
                // bit, so this one always lands.
                if self.allows(client, artm_proto::Features::AGENT_STATE) {
                    let agents = self.agents();
                    self.reply(client, DaemonMsg::AgentList(agents))
                } else {
                    self.fail(
                        client,
                        ErrorCode::FeatureNotNegotiated,
                        "this connection did not negotiate AGENT_STATE, so the daemon cannot \
                         answer with an AgentList: the client would mis-decode it rather than \
                         ignore it",
                    )
                }
            }
            ClientMsg::ListAgentNotes => {
                // Refused out loud, as `ListAgents` is, for the same reason.
                if self.allows(client, artm_proto::Features::AGENT_NOTES) {
                    let notes = self.agent_notes();
                    self.reply(client, DaemonMsg::AgentNotes(notes))
                } else {
                    self.fail(
                        client,
                        ErrorCode::FeatureNotNegotiated,
                        "this connection did not negotiate AGENT_NOTES, so the daemon cannot \
                         answer with AgentNotes: the client would mis-decode it rather than \
                         ignore it",
                    )
                }
            }
            ClientMsg::ReportAgentTokens { token, tokens } => {
                self.report_agent_tokens(client, token, *tokens)
            }
            ClientMsg::ListAgentTokens => {
                // Refused out loud, as `ListAgents` is, for the same reason.
                if self.allows(client, artm_proto::Features::AGENT_TOKENS) {
                    let tokens = self.agent_tokens();
                    self.reply(client, DaemonMsg::AgentTokens(tokens))
                } else {
                    self.fail(
                        client,
                        ErrorCode::FeatureNotNegotiated,
                        "this connection did not negotiate AGENT_TOKENS, so the daemon cannot \
                         answer with AgentTokens: the client would mis-decode it rather than \
                         ignore it",
                    )
                }
            }
            ClientMsg::ListWorktrees => {
                // The same out-loud refusal as `ListAgents`, for the same
                // reason: a `WorktreeList` the delivery filter dropped is a
                // client waiting for an answer that was never going to come.
                if self.allows(client, artm_proto::Features::WORKTREE_ADMIN) {
                    let worktrees = self.worktree_summaries();
                    self.reply(client, DaemonMsg::WorktreeList { worktrees, removal: None })
                } else {
                    self.fail(
                        client,
                        ErrorCode::FeatureNotNegotiated,
                        "this connection did not negotiate WORKTREE_ADMIN, so the daemon cannot \
                         answer with a WorktreeList",
                    )
                }
            }
            ClientMsg::ListWorktreeChanges => {
                // The same out-loud refusal as `ListWorktrees`: a client owed
                // an answer must be told, not left waiting on a message the
                // delivery filter dropped.
                if self.allows(client, artm_proto::Features::WORKTREE_CHANGES) {
                    let changes = self.worktree_changes();
                    self.reply(client, DaemonMsg::WorktreeChanges(changes))
                } else {
                    self.fail(
                        client,
                        ErrorCode::FeatureNotNegotiated,
                        "this connection did not negotiate WORKTREE_CHANGES, so the daemon \
                         cannot answer with a WorktreeChanges",
                    )
                }
            }
            ClientMsg::RemoveWorktree { worktree, include_adopted } => {
                self.remove_worktree(client, *worktree, *include_adopted)
            }
            ClientMsg::SpawnHarness { session, harness, label, branch } => self.spawn_harness(
                client,
                SpawnAsk {
                    session: *session,
                    harness,
                    label: label.as_deref(),
                    branch: branch.as_deref(),
                    task: None,
                    options: &[],
                },
                now_ms,
            ),
            ClientMsg::SpawnHarnessTask { session, harness, label, branch, task } => {
                if self.allows(client, artm_proto::Features::SPAWN_TASK) {
                    self.spawn_harness(
                        client,
                        SpawnAsk {
                            session: *session,
                            harness,
                            label: label.as_deref(),
                            branch: branch.as_deref(),
                            // A task with no words in it is no task, which is
                            // a spawn every harness can serve.
                            task: Some(task.as_str()).filter(|t| !t.trim().is_empty()),
                            options: &[],
                        },
                        now_ms,
                    )
                } else {
                    self.fail(
                        client,
                        ErrorCode::FeatureNotNegotiated,
                        "this connection did not negotiate SPAWN_TASK, so the daemon will not \
                         start a harness with a task for it",
                    )
                }
            }
            ClientMsg::SpawnWith { session, harness, label, branch, task, options } => {
                if self.allows(client, artm_proto::Features::SPAWN_OPTIONS) {
                    self.spawn_harness(
                        client,
                        SpawnAsk {
                            session: *session,
                            harness,
                            label: label.as_deref(),
                            branch: branch.as_deref(),
                            task: task.as_deref().filter(|t| !t.trim().is_empty()),
                            options,
                        },
                        now_ms,
                    )
                } else {
                    self.fail(
                        client,
                        ErrorCode::FeatureNotNegotiated,
                        "this connection did not negotiate SPAWN_OPTIONS, so the daemon will not \
                         start a harness with options for it",
                    )
                }
            }
            ClientMsg::CreateSession { name, cwd, size, branch, from_ref } => self.create_session(
                client,
                name.as_deref(),
                cwd.as_deref(),
                // Clamped here, at the boundary, like every size a client
                // sends: see `MAX_COLS`.
                clamp_client_size(*size),
                branch.as_deref(),
                from_ref.as_deref(),
                now_ms,
            ),
            ClientMsg::Attach { session, caps, passthrough } => {
                let caps = ClientCaps { size: clamp_client_size(caps.size), ..*caps };
                self.attach(client, *session, caps, *passthrough, now_ms)
            }
            ClientMsg::Detach => self.detach(client, now_ms),
            ClientMsg::KillSession { session } => self.kill_session(client, *session, now_ms),
            ClientMsg::KillServer => {
                let mut out = self.reply(client, DaemonMsg::Detached);
                out.extend(self.begin_shutdown(now_ms));
                out
            }
            ClientMsg::Input { pane, bytes } => self.input(client, *pane, bytes),
            ClientMsg::Resize { size } => self.resize(client, clamp_client_size(*size), now_ms),
            ClientMsg::SetLayout { window, op } => self.set_layout(client, *window, op, now_ms),
            ClientMsg::Scroll { pane, to } => self.scroll(client, *pane, *to),
            ClientMsg::RequestSnapshot { pane, region } => self.snapshot(client, *pane, *region),
            ClientMsg::Subscribe(sub) => self.subscribe(client, sub, now_ms),
            ClientMsg::Unsubscribe => {
                if let Some(c) = self.clients.get_mut(client) {
                    c.subscription = None;
                    c.pending_events.clear();
                }
                Vec::new()
            }
            // The daemon drives no agents any more: a harness is a process,
            // and `SpawnHarness` starts one. The refusal names the way in
            // rather than what is missing, because nothing is missing — this is
            // the shape the product has now.
            ClientMsg::SpawnRun { .. } => self.fail(
                client,
                ErrorCode::InvalidRequest,
                "this daemon runs no turn loop of its own: an agent is a process with its own \
                 worktree, its own sandbox and its own chat. `artm agent spawn <harness>` starts \
                 one, and `[[harness]]` in the configuration names it.",
            ),
            ClientMsg::RunControl { run, action } => self.run_control(client, *run, action, now_ms),
            ClientMsg::CheckProvider { probe } => self.check_provider(client, *probe),
            ClientMsg::Wait { run, label, state, timeout_ms } => {
                self.wait(client, *run, label.as_deref(), *state, *timeout_ms, now_ms)
            }
        };
        self.deliver(out)
    }

    /// Drop anything a client did not negotiate.
    fn deliver(&self, out: Vec<Out>) -> Vec<Out> {
        out.into_iter()
            .filter(|o| match self.clients.get(o.to) {
                None => false,
                Some(c) => {
                    let ok = c.allows(&o.msg);
                    if !ok {
                        tracing::debug!(
                            to = ?o.to,
                            required = ?o.msg.required_feature(),
                            "a message was dropped because its feature bit was not negotiated"
                        );
                    }
                    ok
                }
            })
            .collect()
    }

    fn reply(&self, to: ClientId, msg: DaemonMsg) -> Vec<Out> {
        vec![Out { to, msg }]
    }

    fn fail(&self, to: ClientId, code: ErrorCode, text: impl Into<String>) -> Vec<Out> {
        self.reply(to, DaemonMsg::Error { code, text: text.into() })
    }

    // ---- sessions ----

    fn summaries(&self) -> Vec<SessionSummary> {
        self.reg
            .iter()
            .map(|(id, _)| self.summary(id))
            .collect::<Option<Vec<_>>>()
            .unwrap_or_default()
    }

    /// Where each session's work is, for a client that labels a session by its
    /// folder.
    ///
    /// A path whose bytes are not UTF-8 is left out rather than lossily
    /// converted: the client renders this and never opens it, and a label with
    /// a replacement character in it names nothing a user would recognise. The
    /// session is then drawn under its name, which is the honest fallback.
    fn session_paths(&self) -> Vec<artm_proto::SessionPath> {
        self.reg
            .iter()
            .filter_map(|(id, s)| {
                Some(artm_proto::SessionPath { session: id, cwd: s.cwd.to_str()?.to_owned() })
            })
            .collect()
    }

    fn summary(&self, id: SessionId) -> Option<SessionSummary> {
        let s = self.reg.get(id)?;
        Some(SessionSummary {
            id,
            name: s.name.clone(),
            workspace: s.workspace,
            worktree: s.worktree,
            panes: u32::try_from(s.panes.len()).unwrap_or(u32::MAX),
            windows: u32::try_from(s.windows.len()).unwrap_or(u32::MAX),
            attached: self.clients.attach_count(id),
            run_states: self.runs.state_counts(id),
            created_ms: s.created_ms,
            last_activity_ms: s.last_activity_ms,
            memory_bytes: s.memory_bytes(),
        })
    }

    fn snapshot_of(&self, id: SessionId) -> Option<SessionSnapshot> {
        let s = self.reg.get(id)?;
        let window = s.window()?;
        let area = self.area_of(id)?;
        let rects = window.rects(area, s.zoomed);
        let panes = s
            .panes
            .iter()
            .map(|(pid, p)| PaneSummary {
                id: pid,
                window: p.window,
                title: p.title().to_owned(),
                size: p.grid.size(),
                rect: rects
                    .iter()
                    .find(|(r, _)| *r == pid)
                    .map_or(artm_core::Rect::new(0, 0, 0, 0), |(_, rect)| *rect),
                run: p.run,
                state: p.run.and_then(|r| self.runs.get(r)).map(|r| r.state),
                exited: p.exit.map(|e| e.shell_code()),
            })
            .collect();
        Some(SessionSnapshot {
            summary: self.summary(id)?,
            panes,
            focus: s.focus()?,
            active_window: window.id,
        })
    }

    /// The area a session's layout is laid out in.
    ///
    /// The last size [`Self::apply_size`] was given, which is the size the
    /// attaching client's terminal set. The daemon decides geometry — a client
    /// applies what it is sent rather than its own arithmetic — so this is the
    /// authoritative answer and a client that disagrees is wrong.
    ///
    /// It used to be inferred from the *first* pane's grid, which is the whole
    /// area only until something splits: after one split that pane's grid is
    /// half the screen, so the next operation laid the session out in half the
    /// terminal and the one after that in a quarter. The size is now recorded
    /// where it arrives instead of being read back out of a consequence of
    /// itself. The old inference survives as the fallback for a session no
    /// client has sized yet — a restored one, whose panes' grids are the only
    /// record of the size anything was ever shown at.
    fn area_of(&self, id: SessionId) -> Option<artm_core::Rect> {
        let s = self.reg.get(id)?;
        let size = match self.areas.get(&id) {
            Some(size) => *size,
            None => s.panes.values().next().map(|p| p.grid.size())?,
        };
        Some(artm_core::Rect::new(0, 0, size.cols, size.rows))
    }

    fn limits(&self) -> Limits {
        // Both caps, because the row cap alone does not bound memory: see
        // `artm-grid`'s scrollback module. `as_usize` saturates rather than
        // wrapping on a 32-bit build.
        Limits {
            max_rows: self.cfg.config.ui.scrollback_lines,
            max_bytes: self.cfg.config.ui.scrollback_bytes_max.as_usize(),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn create_session(
        &mut self,
        client: ClientId,
        name: Option<&str>,
        cwd: Option<&str>,
        size: Size,
        branch: Option<&str>,
        from_ref: Option<&str>,
        now_ms: u64,
    ) -> Vec<Out> {
        if branch.is_some() || from_ref.is_some() {
            return self.fail(
                client,
                ErrorCode::InvalidRequest,
                "this daemon does not create worktrees yet: `branch` and `from_ref` would need \
                 artm-worktree's create path wired to session creation, and it is not. Create \
                 the worktree yourself and pass its path as `cwd`.",
            );
        }
        if size.cols == 0 || size.rows == 0 {
            return self.fail(
                client,
                ErrorCode::InvalidRequest,
                format!("a session cannot be {}x{}", size.cols, size.rows),
            );
        }
        let cwd = cwd.map_or_else(
            || std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("/")),
            std::path::PathBuf::from,
        );
        let limits = self.limits();
        let spec = NewSession {
            name: name.map(ToOwned::to_owned),
            workspace: WorkspaceId::from_parts(0, 1),
            worktree: None,
            cwd: cwd.clone(),
            size,
            now_ms,
        };
        let pane_cwd = cwd.clone();
        let created = self.reg.create(spec, |id, window| {
            Pane::new(id, window, PaneKind::Shell, size, pane_cwd, limits)
        });
        let session = match created {
            Ok(id) => id,
            Err(e) => return self.fail(client, ErrorCode::AlreadyExists, e.to_string()),
        };
        self.idle_since_ms = None;

        // The pty comes after the session exists, so a spawn failure leaves a
        // session with a dead pane rather than a half-created session: the
        // registry's invariant is one window with one pane, and unwinding that
        // on an exec failure would mean a second code path for a case the user
        // sees as "the shell did not start".
        let pane_id = self
            .reg
            .get(session)
            .and_then(artm_session::Session::focus)
            .expect("a new session has one pane");
        let mut out = Vec::new();
        if let Err(e) = self.spawn_shell(session, pane_id, size, &cwd) {
            tracing::error!(error = %e, "the session's shell did not start");
            out.extend(self.fail(client, ErrorCode::Internal, e.to_string()));
            return out;
        }

        let name = self.reg.get(session).map(|s| s.name.clone()).unwrap_or_default();
        out.extend(self.publish(
            Payload::SessionCreated { session, name, workspace: WorkspaceId::from_parts(0, 1) },
            now_ms,
        ));
        out.extend(self.publish(Payload::PaneCreated { pane: pane_id, session }, now_ms));
        match self.snapshot_of(session) {
            Some(snap) => {
                out.extend(self.reply(
                    client,
                    DaemonMsg::Attached { session: Box::new(snap), epoch: self.epoch },
                ))
            }
            None => out.extend(self.fail(client, ErrorCode::Internal, "the session vanished")),
        }
        // Queued after the reply is built, which is also the order it happens
        // in: the session exists and its client has been told. A
        // `session.post_create` hook cannot prevent a session, only accompany
        // one — see [`crate::hooks`].
        self.queue_hook("session.post_create", session, &cwd, None);
        out
    }

    /// Install the thing that performs removals.
    ///
    /// A builder rather than a constructor parameter because the real remover
    /// needs two channels that `main` owns, and because every test that does
    /// not remove anything should not have to mention one.
    #[must_use]
    pub fn with_remover(mut self, remover: Box<dyn crate::remove::Remover>) -> Self {
        self.remover = remover;
        self
    }

    /// Give this daemon a way to make worktrees off the loop thread.
    ///
    /// The default makes them inline through the injected git backend, which
    /// is what a test with a scripted `git` wants and what production must not
    /// do: `git worktree add` on a large repository is seconds of every
    /// session in the daemon standing still.
    #[must_use]
    pub fn with_adder(mut self, adder: Box<dyn crate::addwt::Adder>) -> Self {
        self.adder = adder;
        self
    }

    /// The channel finished worktree adds arrive on, for `serve` to read.
    /// `None` for an adder that answers inline.
    pub fn take_worktree_completions(
        &mut self,
    ) -> Option<tokio::sync::mpsc::UnboundedReceiver<crate::addwt::Added>> {
        self.adder.completions()
    }

    /// Give this daemon a way to sample what is in its worktrees.
    ///
    /// A builder for [`Self::with_remover`]'s reason: the real sampler needs a
    /// channel that `main` owns, and a test that is not about the poll should
    /// not have to mention one. Without it every worktree's changes stay
    /// unknown, which is a thing the whole mechanism can express.
    #[must_use]
    pub fn with_sampler(mut self, sampler: Box<dyn crate::changes::Sampler>) -> Self {
        self.sampler = sampler;
        self
    }

    /// Give this daemon a cgroup subtree to build run leaves in.
    ///
    /// Separate from `new` because discovering one reads `/proc` and
    /// `/sys/fs/cgroup`, and [`Self::new`] does no I/O. `main` discovers it,
    /// says in the log what it found, and hands it over; every test keeps
    /// [`crate::cgroup::NoLeaves`].
    #[must_use]
    pub fn with_cgroups(mut self, cgroups: Box<dyn crate::cgroup::RunCgroups>) -> Self {
        tracing::info!(cgroups = %cgroups.describe(), "run bounds");
        self.cgroups = cgroups;
        self
    }

    /// Give this daemon a way to see other processes, which turns on the
    /// foreground watch: see [`crate::foreground`].
    #[must_use]
    pub fn with_procs(mut self, procs: Box<dyn crate::foreground::Procs>) -> Self {
        self.procs = procs;
        self
    }

    /// Remove run cgroups that belong to no run this daemon knows about.
    ///
    /// Called once at startup, after `restore`: a daemon that died without
    /// reclaiming left leaves behind, and they are the one thing in this
    /// mechanism that accumulates. Returns how many went, for the log.
    pub fn sweep_cgroups(&mut self) -> usize {
        // Every run that is not over, which after `restore` means every agent
        // that might still be running. A run this daemon has concluded has no
        // claim on a leaf — and the sweep refuses to remove an occupied one
        // anyway, which is what makes passing a list assembled from a state
        // file safe.
        let live: Vec<RunId> = self.runs.iter().filter(|r| !r.is_over()).map(|r| r.id).collect();
        self.cgroups.sweep(&live)
    }

    // ---- worktrees ----

    /// Every worktree this daemon knows of, for `artm worktree ls`.
    fn worktree_summaries(&self) -> Vec<artm_proto::WorktreeSummary> {
        self.worktrees
            .iter()
            .map(|r| artm_proto::WorktreeSummary {
                id: r.worktree.id,
                path: r.path().display().to_string(),
                repo: r.repo.display().to_string(),
                branch: r.worktree.branch.clone(),
                created_by_artm: r.worktree.origin.eligible_for_auto_prune(),
                in_use_by: u32::try_from(self.sessions_inside(r.path())).unwrap_or(u32::MAX),
            })
            .collect()
    }

    /// What each sampled worktree has in it.
    ///
    /// **A worktree that has not been sampled is left out.** That is the whole
    /// of how an unknown crosses the wire: there is no `Option` on
    /// [`artm_proto::WorktreeChanged`] for a client to mistake for a zero, and
    /// a client holding a map keyed by id simply never learns of the ones that
    /// are absent. `SessionPaths` omits a session whose directory the daemon
    /// cannot name for the same reason.
    fn worktree_changes(&self) -> Vec<artm_proto::WorktreeChanged> {
        self.worktrees
            .iter()
            .filter_map(|r| {
                r.changes.map(|c| artm_proto::WorktreeChanged {
                    worktree: r.worktree.id,
                    uncommitted: c.uncommitted,
                    commits: c.commits,
                })
            })
            .collect()
    }

    /// Start whatever samples are due, if anybody could be shown the answer.
    ///
    /// Called from [`Self::tick`], which is the only clock this daemon has. The
    /// first bound in [`crate::changes`] is here rather than in the sampler:
    /// **nobody watching, nothing sampled.** A daemon left running overnight
    /// with no client attached forks no `git` at all, and the moment a client
    /// that negotiated the bit connects, the first sweep goes out.
    fn poll_worktrees(&mut self, now_ms: u64) {
        if self.worktrees.is_empty() {
            return;
        }
        let watched = self
            .clients
            .iter()
            .any(|(_, c)| c.negotiated.allows(artm_proto::Features::WORKTREE_CHANGES));
        if !watched {
            return;
        }
        let jobs = self.worktrees.due_for_sampling(
            now_ms,
            crate::changes::POLL_INTERVAL_MS,
            crate::changes::MAX_PER_SWEEP,
        );
        if jobs.is_empty() {
            return;
        }
        let ids: Vec<artm_core::WorktreeId> = jobs.iter().map(|j| j.worktree).collect();
        if let Err(e) = self.sampler.sample(jobs) {
            // The sweep marked them out; a sampler that refused never will
            // report back, so the flags are cleared here or they are stuck
            // forever and the worktree is never sampled again.
            tracing::debug!(error = %e, "a worktree sweep was refused");
            for id in ids {
                self.worktrees
                    .sampled(crate::changes::Sample { worktree: id, changes: None }, now_ms);
            }
        }
    }

    /// Absorb a finished sample. Called by `serve` from the blocking half.
    pub fn worktree_sampled(&mut self, sample: crate::changes::Sample, now_ms: u64) {
        self.worktrees.sampled(sample, now_ms);
    }

    /// How many sessions have a pane working inside a path.
    ///
    /// By session rather than by pane, because that is what the refusal says:
    /// "two sessions are working in it" is actionable, and "five panes" invites
    /// the question of which sessions they are in. A pane whose cwd is the
    /// worktree *or anything below it* counts — a shell that has `cd`-ed into a
    /// subdirectory is still working in the worktree.
    fn sessions_inside(&self, path: &std::path::Path) -> usize {
        self.reg
            .iter()
            .filter(|(_, s)| s.panes.values().any(|p| crate::worktrees::is_inside(&p.cwd, path)))
            .count()
    }

    /// Remove one worktree, if every rail agrees.
    ///
    /// What happens here is only the part that needs this daemon's state: the
    /// record, how many sessions are working in it, and the configured root.
    /// Sampling git, running `worktree.pre_remove` and deleting anything
    /// happens in [`crate::remove`], off this thread, because all three block.
    fn remove_worktree(
        &mut self,
        client: ClientId,
        worktree: artm_core::WorktreeId,
        include_adopted: bool,
    ) -> Vec<Out> {
        if !self.allows(client, artm_proto::Features::WORKTREE_ADMIN) {
            return self.fail(
                client,
                ErrorCode::FeatureNotNegotiated,
                "this connection did not negotiate WORKTREE_ADMIN, so it may not ask for a \
                 worktree to be removed",
            );
        }
        let Some(record) = self.worktrees.get(worktree) else {
            return self.fail(
                client,
                ErrorCode::NotFound,
                format!(
                    "no worktree {worktree}. `artm worktree ls` lists the ones this daemon made; \
                     one it did not make is git's to remove."
                ),
            );
        };
        let cfg = &self.cfg.config.worktree;
        let job = crate::remove::Job {
            worktree: record.worktree.clone(),
            repo: record.repo.clone(),
            root: cfg.root.clone().unwrap_or_else(|| self.cfg.paths.worktree_root()),
            active_sessions: self.sessions_inside(record.path()),
            include_adopted,
            hooks: self.cfg.config.hook.clone(),
            now_ms: record.worktree.last_seen_ms,
        };
        match self.remover.remove(client, job) {
            // The answer arrives on the deferred channel, so nothing goes out
            // now: exactly one reply either way, the same contract the provider
            // probe keeps.
            Ok(()) => Vec::new(),
            Err(e) => self.fail(client, ErrorCode::Refused, e.to_string()),
        }
    }

    /// Learn that a removal finished, and forget the record if it succeeded.
    ///
    /// Called by `serve` when the blocking half reports back. A refused removal
    /// changes nothing here, because nothing changed on disk.
    pub fn worktree_removed(&mut self, outcome: crate::remove::Outcome) {
        if outcome.removed {
            self.worktrees.forget(outcome.worktree);
        }
    }

    /// The worktree listing, for a reply `serve` is completing.
    ///
    /// The removing thread cannot build this: the table is this struct's, and a
    /// listing assembled from a copy would answer with state the thread does
    /// not own.
    #[must_use]
    pub fn worktree_listing(&self) -> Vec<artm_proto::WorktreeSummary> {
        self.worktree_summaries()
    }

    /// Note that a hook point was reached, for `serve` to run off-thread.
    ///
    /// Everything the hook may name is copied in here, while the session is in
    /// scope, because the thread that runs it cannot ask this struct anything.
    fn queue_hook(
        &mut self,
        point: &'static str,
        session: SessionId,
        worktree: &std::path::Path,
        branch: Option<&str>,
    ) {
        // Nothing is queued when nothing is configured, so the common case
        // allocates nothing and `serve` has nothing to drain.
        if !self.cfg.config.hook.iter().any(|h| h.on == point) {
            return;
        }
        let name = self.reg.get(session).map_or_else(String::new, |s| s.name.clone());
        self.pending_hooks.push(crate::hooks::Dispatch::new(
            point,
            artm_run::HookVars {
                run_id: String::new(),
                session: name,
                worktree: worktree.to_path_buf(),
                run_dir: std::path::PathBuf::new(),
                branch: branch.unwrap_or_default().to_owned(),
                state: String::new(),
                extra: std::collections::BTreeMap::new(),
            },
        ));
    }

    /// The configured hooks, for a thread that cannot borrow this struct.
    ///
    /// A copy, and `serve` refreshes it after a reload. Small by construction:
    /// a hook is an argv and a timeout, and a configuration with more than a
    /// handful is unusual.
    #[must_use]
    pub fn hook_specs(&self) -> Vec<artm_config::schema::HookSpec> {
        self.cfg.config.hook.clone()
    }

    /// Hook points reached since this was last called.
    ///
    /// `serve` calls it after every message. Taking rather than borrowing is
    /// what keeps a hook from running twice when two messages arrive in one
    /// wake.
    pub fn take_hooks(&mut self) -> Vec<crate::hooks::Dispatch> {
        std::mem::take(&mut self.pending_hooks)
    }

    /// Notification commands queued since this was last called.
    ///
    /// Taken rather than borrowed, for [`Self::take_hooks`]'s reason: a
    /// notification that ran twice because two messages arrived in one wake is
    /// two desktop notifications the user has to dismiss.
    pub fn take_notifications(&mut self) -> Vec<crate::notify::Job> {
        std::mem::take(&mut self.pending_notifications)
    }

    /// The configured notification, for a thread that cannot borrow this
    /// struct. A copy, like [`Self::hook_specs`], and refreshed on reload.
    #[must_use]
    pub fn notify_config(&self) -> artm_config::schema::NotifyConfig {
        self.cfg.config.notify.clone()
    }

    /// Queue a notification command for a transition the user asked about.
    ///
    /// Called from [`Self::change_state`], which is the one place every
    /// transition passes through -- so this cannot be bypassed by a new caller
    /// the way a per-call-site check could.
    ///
    /// **`coalesce` is what `min_interval` needs to be honest.** Dropping the
    /// swallowed transitions outright would mean a user who stepped away for a
    /// minute learned about the first agent and none of the four behind it.
    /// Instead the count rides the next notification that *is* sent, as
    /// `${coalesced}`, so one notification can say "and three others".
    fn queue_notification(&mut self, ev: &artm_proto::RunEvent, now_ms: u64) {
        let artm_proto::RunEvent::StateChanged { run, to, duration_in_prev_ms, .. } = ev else {
            return;
        };
        let cfg = &self.cfg.config.notify;
        if cfg.command.is_empty() || !cfg.on.contains(to) {
            return;
        }
        let since = now_ms.saturating_sub(self.notified_ms);
        if self.notified_ms != 0 && since < cfg.min_interval.0 {
            // Counted whether or not `coalesce` is set: the count costs a `u32`
            // and a configuration reloaded to turn coalescing on mid-session
            // should not report zero for the minute before it.
            self.coalesced = self.coalesced.saturating_add(1);
            return;
        }
        let record = self.runs.get(*run);
        let label = record.and_then(|r| r.label.clone()).unwrap_or_else(|| run.to_string());
        let session = record
            .map(|r| r.session)
            .and_then(|s| self.reg.get(s).map(|s| s.name.clone()))
            .unwrap_or_default();
        let pane = record.map_or_else(String::new, |r| r.pane.to_string());
        let coalesced = if cfg.coalesce { std::mem::take(&mut self.coalesced) } else { 0 };
        self.coalesced = 0;
        self.notified_ms = now_ms;
        self.pending_notifications.push(crate::notify::Job {
            argv: cfg.command.clone(),
            vars: crate::notify::Vars {
                session,
                pane,
                state: (*to).as_str().to_owned(),
                label,
                duration: crate::notify::human_ms(*duration_in_prev_ms),
                coalesced,
            },
            title: cfg.title.clone(),
            body: cfg.body.clone(),
        });
    }

    /// Fork a login shell onto a pty for one pane.
    fn spawn_shell(
        &mut self,
        session: SessionId,
        pane: PaneId,
        size: Size,
        cwd: &std::path::Path,
    ) -> Result<()> {
        let program = std::env::var_os("SHELL").unwrap_or_else(|| "/bin/sh".into());
        // No cgroup: a plain pane is the person's own shell, and a bound on it
        // is a bound on them. The leaf is a run's, and the commands in it are a
        // model's.
        self.spawn_program(Spawn {
            session,
            pane,
            size,
            cwd,
            argv: &[program],
            env: &[],
            cgroup: None,
        })
    }

    /// Fork a program onto a pty for one pane.
    ///
    /// `argv[0]` is the program. The environment artm exports is the same
    /// whatever the program is — a harness is told which session and which pane
    /// it is in exactly as a shell is, because the thing that reports an
    /// agent's state may be either.
    fn spawn_program(&mut self, s: Spawn<'_>) -> Result<()> {
        let Spawn { session, pane, size, cwd, argv, env, cgroup } = s;
        let Some((program, rest)) = argv.split_first() else {
            return Err(artm_core::Error::Unsupported(
                "a pane needs a program to run; this argv is empty".to_owned(),
            ));
        };
        let mut cfg = PtyConfig::new(program.clone(), cwd, size)
            // The name, not the id: it is what a user types, and it is what the
            // client compares an `attach` target against to notice that it is
            // being asked to attach to the session it is a pane of. The
            // variable's name is `artm_proto`'s rather than a literal here,
            // because the reader is in the other binary.
            .env_var(
                artm_proto::SESSION_ENV,
                self.reg.get(session).map_or(String::new(), |s| s.name.clone()),
            )
            // The token a process in this pane reports its agent's state
            // through. Minted here because only the daemon can: it names the
            // session *and* the pane, which a `PaneId` alone cannot, since
            // every session's slot map hands out the same first id.
            .env_var(artm_proto::AGENT_ENV, artm_proto::agent_token(session, pane))
            .env_var("TERM", "xterm-256color");
        for arg in rest {
            cfg = cfg.arg(arg.clone());
        }
        for (k, v) in env {
            cfg = cfg.env_var(k.clone(), v.clone());
        }
        // The child joins the leaf itself, between `fork` and `exec`, because
        // cgroup membership is inherited and a pid written from here after
        // `spawn` returns is a race the kernel will not report. See
        // `artm_pty::PtyConfig::cgroup`.
        if let Some(dir) = cgroup {
            cfg = cfg.cgroup(dir);
        }
        let handle = self.sup.spawn(&cfg)?;
        if let Some(s) = self.reg.get_mut(session)
            && let Some(p) = s.pane_mut(pane)
        {
            p.pty = Some(handle);
        }
        Ok(())
    }

    fn attach(
        &mut self,
        client: ClientId,
        session: Option<SessionId>,
        caps: ClientCaps,
        passthrough: bool,
        now_ms: u64,
    ) -> Vec<Out> {
        let Some(target) = session.or_else(|| self.reg.most_recent()) else {
            return self.fail(
                client,
                ErrorCode::NotFound,
                "there is no session to attach to; `artm new` makes one",
            );
        };
        if self.reg.get(target).is_none() {
            return self.fail(client, ErrorCode::NotFound, format!("no session {target}"));
        }

        // The client's terminal decides the geometry of the session it attaches
        // to, and the daemon then owns that decision. Any resize still sitting
        // in the slot described the screen of an attachment that is over.
        self.pending_size.remove(&target);
        let unchanged = self.areas.get(&target) == Some(&caps.size);
        let mut out = self.apply_size(target, caps.size, now_ms);
        if unchanged {
            // No geometry changed, so no `SIGWINCH` went out, so a full-screen
            // child will not repaint. Force one. See `nudge_winsize`.
            self.nudge_winsize(target, now_ms);
        }
        if let Some(s) = self.reg.get_mut(target) {
            if !s.attached.contains(&client) {
                s.attached.push(client);
            }
            s.last_activity_ms = now_ms;
        }
        if let Some(c) = self.clients.get_mut(client) {
            // An attach draws a fresh screen from the snapshots that follow it,
            // and those are the live viewport. Any view into history from a
            // previous attachment is gone with it; keeping one would have the
            // daemon believe this client is reading the past while it paints
            // the present.
            c.scroll.clear();
            // A new attachment is one of the things that genuinely resyncs:
            // the snapshots below are this client's baseline, and anything
            // pending from a previous attachment described a screen nobody is
            // looking at any more.
            c.frames.clear();
            c.attached = Some(target);
            c.caps = Some(caps);
            // Only if it was negotiated: the bit is the licence, the field is
            // the request, and a request without the licence is a client bug
            // the daemon declines rather than honours.
            c.passthrough = passthrough && c.negotiated.allows(artm_proto::Features::PASSTHROUGH);
        }
        match self.snapshot_of(target) {
            Some(snap) => {
                out.extend(self.reply(
                    client,
                    DaemonMsg::Attached { session: Box::new(snap), epoch: self.epoch },
                ))
            }
            None => return self.fail(client, ErrorCode::Internal, "the session vanished"),
        }
        // Authoritative state before any delta, so the client's mirror has a
        // base sequence to apply deltas to. Without this a client would hold a
        // grid it knows is wrong and refuse every delta that followed.
        out.extend(self.snapshot_all(client, target));
        out.extend(self.publish(
            Payload::SessionAttached {
                session: target,
                clients: self.clients.attach_count(target),
            },
            now_ms,
        ));
        out
    }

    /// Every pane of a session, as a snapshot, to one client.
    fn snapshot_all(&self, client: ClientId, session: SessionId) -> Vec<Out> {
        let Some(s) = self.reg.get(session) else { return Vec::new() };
        s.panes
            .iter()
            .map(|(id, p)| Out {
                to: client,
                msg: DaemonMsg::Snapshot {
                    pane: id,
                    grid: Box::new(p.grid.snapshot(Region::viewport(p.grid.size()))),
                },
            })
            .collect()
    }

    fn detach(&mut self, client: ClientId, now_ms: u64) -> Vec<Out> {
        let was = self.clients.get_mut(client).and_then(|c| {
            // A view into a pane's history belongs to an attachment: the next
            // `Attach` is a fresh screen, and a client that reattached onto a
            // scroll position it had forgotten about would be shown the past
            // and told nothing.
            c.scroll.clear();
            c.frames.clear();
            c.attached.take()
        });
        let mut out = self.reply(client, DaemonMsg::Detached);
        if let Some(session) = was {
            self.reg.detach_client(client);
            out.extend(self.publish(
                Payload::SessionDetached { session, clients: self.clients.attach_count(session) },
                now_ms,
            ));
        }
        out
    }

    fn kill_session(&mut self, client: ClientId, session: SessionId, now_ms: u64) -> Vec<Out> {
        if self.reg.get(session).is_none() {
            return self.fail(client, ErrorCode::NotFound, format!("no session {session}"));
        }
        let mut out =
            self.close_session(session, DetachReason::SessionKilled, Some(client), now_ms);
        // The asker's own answer, and deliberately a bare `Detached` whatever
        // it negotiated: this is the acknowledgement of a `KillSession` the
        // asker sent, not news. `artm kill` prints `killed <target>` off it.
        out.extend(self.reply(client, DaemonMsg::Detached));
        out
    }

    /// End a session, for whatever reason, and conclude everything in it.
    ///
    /// **The only teardown.** Both ways a session can end — somebody killed it
    /// ([`ClientMsg::KillSession`](artm_proto::ClientMsg::KillSession)) and it
    /// ended itself when its last pane exited ([`Self::end_if_spent`]) — come
    /// through here, because the seven things a session's end consists of are
    /// seven chances for two code paths to disagree:
    ///
    /// 1. every surviving child is killed, with the grace;
    /// 2. every run in it is **concluded with an outcome**, so a
    ///    [`ClientMsg::Wait`](artm_proto::ClientMsg::Wait) is answered rather
    ///    than left blocked on a session that no longer exists;
    /// 3. each run's cgroup leaf is queued for reclaim *after* the kill grace,
    ///    never now — see [`Self::reclaim_due_cgroups`];
    /// 4. every attached client is detached, and told why if it can hear it;
    /// 5. the session leaves the registry;
    /// 6. `areas`, `pending_size` and `winch_nudge` drop their entries, none of
    ///    which has anything left to name;
    /// 7. `idle_since_ms` is set the moment the registry empties, which is what
    ///    makes the *daemon* go away after the last session does.
    ///
    /// `except` is the client that asked, if one did: it gets a plain
    /// acknowledgement from the caller instead of being told news it already
    /// has. Nothing else about the teardown varies.
    ///
    /// Every run that is still going is concluded `Killed`. One that had
    /// already ended -- `Finished`, `Failed` or `Killed` -- keeps the outcome it
    /// ended with: killing the session it sat in afterwards is not news about
    /// the run, and concluding it again used to turn a `Success` into a
    /// `UserAbort` in the roster and the state file. Its cgroup leaf is still
    /// queued for reclamation, because a finished agent's process can still be
    /// alive and waiting to be answered.
    fn close_session(
        &mut self,
        session: SessionId,
        reason: DetachReason,
        except: Option<ClientId>,
        now_ms: u64,
    ) -> Vec<Out> {
        let handles: Vec<_> = self
            .reg
            .get(session)
            .into_iter()
            .flat_map(|s| s.panes.values().filter_map(|p| p.pty))
            .collect();
        for h in handles {
            if let Err(e) = self.sup.kill_tree(h, KILL_GRACE) {
                tracing::warn!(error = %e, "a pane's child could not be killed");
            }
        }
        let why = match reason {
            DetachReason::SessionKilled => "the session was killed",
            DetachReason::LastPaneExited { .. } => "the session's last pane exited",
        };
        let run_ids: Vec<RunId> = self.runs.in_session(session).map(|r| r.id).collect();
        let mut out = Vec::new();
        for run in run_ids {
            let ended = self.runs.get(run).is_some_and(|r| {
                matches!(r.state, TaskState::Finished | TaskState::Failed | TaskState::Killed)
            });
            if !ended {
                out.extend(self.conclude_run(
                    run,
                    TaskState::Killed,
                    why,
                    None,
                    OutcomeClass::UserAbort,
                    now_ms,
                ));
            }
            // After the ladder, not now: see `cgroup_reclaim`.
            self.cgroup_reclaim.push((
                run,
                now_ms.saturating_add(u64::try_from(KILL_GRACE.as_millis()).unwrap_or(u64::MAX)),
            ));
        }
        let detached: Vec<ClientId> = self.clients.attached_to(session).collect();
        for other in detached {
            if let Some(c) = self.clients.get_mut(other) {
                c.attached = None;
            }
            if Some(other) != except {
                // Chosen per client rather than filtered afterwards, because
                // `deliver` *drops* a message whose bit was not negotiated: a
                // peer without `DETACH_REASON` that was sent the reasoned
                // variant would be told nothing at all and sit on a session
                // that no longer exists. The fallback has to be the plain
                // message, not silence.
                let msg = if self.allows(other, artm_proto::Features::DETACH_REASON) {
                    DaemonMsg::DetachedBecause { reason }
                } else {
                    DaemonMsg::Detached
                };
                out.push(Out { to: other, msg });
            }
        }
        self.reg.remove(session);
        self.areas.remove(&session);
        // A size nobody will ever apply, and a nudge with nothing left to
        // nudge: both would otherwise name a session the registry has dropped.
        self.pending_size.remove(&session);
        self.winch_nudge.retain(|(s, _)| *s != session);
        if self.reg.is_empty() {
            self.idle_since_ms = Some(now_ms);
        }
        out.extend(self.publish(Payload::SessionClosed { session }, now_ms));
        out
    }

    // ---- panes ----

    /// A pane, resolved through the session the client is attached to.
    ///
    /// Still never through `Registry::find_pane`, and the reason changed.
    /// Pane ids used to come from a slot map *per session*, so the first pane
    /// of every session was `pane:0@1` and a search across sessions was a coin
    /// toss; they come from one registry-wide allocator now and that search
    /// would find the right pane. It is not used anyway, because resolving
    /// through the attachment is the **access check** as well as the lookup,
    /// and unique ids are not permission to name somebody else's pane. One
    /// function, so the two cannot come apart.
    fn pane_of(&self, client: ClientId, pane: PaneId) -> Option<&artm_session::Pane> {
        let session = self.clients.get(client)?.attached?;
        self.reg.get(session)?.pane(pane)
    }

    fn input(&mut self, client: ClientId, pane: PaneId, bytes: &[u8]) -> Vec<Out> {
        let Some(session) = self.clients.get(client).and_then(|c| c.attached) else {
            return self.fail(
                client,
                ErrorCode::InvalidRequest,
                "input needs an attachment: a client that is not attached has no pane to type into",
            );
        };
        // Checked against the *attached* session: see `pane_of`.
        if self.pane_of(client, pane).is_none() {
            return self.fail(
                client,
                ErrorCode::NotFound,
                format!("pane {pane} is not in the session this client is attached to"),
            );
        }
        let handle = self.reg.get(session).and_then(|s| s.pane(pane)).and_then(|p| p.pty);
        let Some(h) = handle else {
            return self.fail(
                client,
                ErrorCode::InvalidRequest,
                format!("pane {pane} has no child to type into"),
            );
        };
        let mut sent = 0;
        while sent < bytes.len() {
            match self.sup.write(h, &bytes[sent..]) {
                Ok(0) => break,
                Ok(n) => sent += n,
                Err(e) if e.is_would_block() => break,
                Err(e) => {
                    tracing::warn!(pane = %pane, error = %e, "input could not be written");
                    return self.fail(client, ErrorCode::Internal, e.to_string());
                }
            }
        }
        if sent < bytes.len() {
            // Not silent: a dropped keystroke is worse than a visible error,
            // which is the same stance the client's outbound budget takes.
            return self.fail(
                client,
                ErrorCode::Busy,
                format!("only {sent} of {} input bytes reached the pane", bytes.len()),
            );
        }
        Vec::new()
    }

    /// Apply a size to a session: its layout, its grids and its ptys.
    fn apply_size(&mut self, session: SessionId, size: Size, now_ms: u64) -> Vec<Out> {
        // Already clamped where it arrived; clamped again here because this is
        // where the allocation happens, and a path that forgot the boundary
        // must not be the one that asks for tens of gigabytes.
        let size = clamp_client_size(size);
        if size.cols == 0 || size.rows == 0 {
            return Vec::new();
        }
        if self.reg.get(session).is_none() {
            return Vec::new();
        }
        // The session's area, recorded where it arrives: every later layout
        // operation is computed in it. See `area_of`.
        self.areas.insert(session, size);
        let Some(s) = self.reg.get_mut(session) else { return Vec::new() };
        // `apply_size` resizes the grids itself and returns only the panes it
        // changed, so this is the change list and not a list to compare
        // against: re-checking `p.grid.size()` here would find every pane
        // already the right size and conclude that nothing had happened.
        let changed = s.apply_size(size);
        if changed.is_empty() {
            return Vec::new();
        }
        let mut to_resize = Vec::new();
        for (pane, pane_size) in &changed {
            if let Some(p) = s.pane_mut(*pane)
                && let Some(h) = p.pty
            {
                to_resize.push((h, *pane_size));
            }
        }
        for (h, size) in to_resize {
            // The child is told too, with SIGWINCH: a shell whose idea of the
            // terminal width is stale wraps its own output somewhere the user
            // cannot see.
            if let Err(e) = self.sup.resize(h, size) {
                tracing::warn!(error = %e, "a pty refused a resize");
            }
        }
        // A resize rebuilds the view, so every delta computed against the old
        // geometry must be discarded rather than applied to the new one.
        self.epoch = self.epoch.saturating_add(1);
        self.rebuilt(session, now_ms)
    }

    /// Record a client's new terminal size. **Latest wins, applied on the tick.**
    ///
    /// The reply is the snapshots [`Self::apply_size`] produces, and they come
    /// from the frame tick rather than from here. A resize is one of the few
    /// client messages with no synchronous answer owed — a resize to the size
    /// the session already is has always returned nothing — so a client that
    /// waited for a reply here would already be broken.
    fn resize(&mut self, client: ClientId, size: Size, _now_ms: u64) -> Vec<Out> {
        let Some(session) = self.clients.get(client).and_then(|c| c.attached) else {
            return self.fail(client, ErrorCode::InvalidRequest, "a resize needs an attachment");
        };
        if let Some(c) = self.clients.get_mut(client)
            && let Some(caps) = c.caps.as_mut()
        {
            caps.size = size;
        }
        // Overwrite rather than push: the size written last before the next
        // tick is the only one anybody will see.
        self.pending_size.insert(session, size);
        Vec::new()
    }

    /// Apply the coalesced resizes, at most one per session per tick.
    fn apply_pending_sizes(&mut self, now_ms: u64) -> Vec<Out> {
        if self.pending_size.is_empty() {
            return Vec::new();
        }
        let due: Vec<(SessionId, Size)> =
            std::mem::take(&mut self.pending_size).into_iter().collect();
        let mut out = Vec::new();
        for (session, size) in due {
            out.extend(self.apply_size(session, size, now_ms));
        }
        out
    }

    /// Make a reattaching client's children repaint, by changing the winsize
    /// and changing it back.
    ///
    /// A full-screen child — an editor, a pager, a TUI agent — draws on
    /// `SIGWINCH` and otherwise assumes its screen is still what it last drew.
    /// A client that detaches, is replaced, and reattaches at the **same** size
    /// gets no `SIGWINCH` at all, because [`Self::apply_size`] correctly finds
    /// nothing to change: the daemon's grid is right and the client paints from
    /// the snapshot, but the child never redraws, so anything it was holding
    /// off-grid is gone until the user resizes the window by hand.
    ///
    /// herdr's fix is to set rows − 1, sleep, and set them back. The sleep is
    /// the part artm cannot copy: a pause here would sit on the one thread that
    /// drains every pane, so a reattach would stall every other session's
    /// output for its duration. So the nudge is **armed** here — one
    /// `tcsetwinsize` to rows − 1 — and the restoring half runs from the frame
    /// tick [`NUDGE_MS`] later, which is a clock artm already turns. Nothing
    /// waits, and no pane's I/O path is on the path of a sleep.
    ///
    /// The daemon's own grids are deliberately untouched: this is a pair of
    /// `SIGWINCH`es aimed at the child, not a geometry change, so no epoch is
    /// bumped and no client is told anything.
    fn nudge_winsize(&mut self, session: SessionId, now_ms: u64) {
        let panes: Vec<(artm_pty::PtyHandle, Size)> = self
            .reg
            .get(session)
            .into_iter()
            .flat_map(|s| s.panes.values())
            .filter_map(|p| p.pty.map(|h| (h, p.grid.size())))
            .filter(|(_, size)| size.rows > 1)
            .collect();
        if panes.is_empty() {
            return;
        }
        for (h, size) in panes {
            if let Err(e) = self.sup.resize(h, Size::new(size.cols, size.rows - 1)) {
                tracing::debug!(error = %e, "a pane refused the reattach nudge");
            }
        }
        self.winch_nudge.retain(|(s, _)| *s != session);
        self.winch_nudge.push((session, now_ms.saturating_add(NUDGE_MS)));
    }

    /// Put back the rows [`Self::nudge_winsize`] took away.
    fn restore_nudged_winsizes(&mut self, now_ms: u64) {
        if self.winch_nudge.is_empty() {
            return;
        }
        let (due, keep): (Vec<_>, Vec<_>) =
            std::mem::take(&mut self.winch_nudge).into_iter().partition(|(_, at)| now_ms >= *at);
        self.winch_nudge = keep;
        for (session, _) in due {
            let panes: Vec<(artm_pty::PtyHandle, Size)> = self
                .reg
                .get(session)
                .into_iter()
                .flat_map(|s| s.panes.values())
                .filter_map(|p| p.pty.map(|h| (h, p.grid.size())))
                .collect();
            for (h, size) in panes {
                // Back to the grid's own size, which is the size this pane has
                // had all along: the child sees a second `SIGWINCH` and
                // repaints at the geometry it already believed in.
                if let Err(e) = self.sup.resize(h, size) {
                    tracing::debug!(error = %e, "a pane refused the restoring nudge");
                }
            }
        }
    }

    /// Tell every attached client that a session's layout is new.
    ///
    /// `Attached` again, unsolicited, because that is the message that carries
    /// the layout — and because the client's mirror responds to it by marking
    /// every pane stale and asking for snapshots, which is exactly right after
    /// a rebuild.
    fn rebuilt(&mut self, session: SessionId, _now_ms: u64) -> Vec<Out> {
        let Some(snap) = self.snapshot_of(session) else { return Vec::new() };
        let clients: Vec<ClientId> = self.clients.attached_to(session).collect();
        let mut out = Vec::new();
        for c in clients {
            out.push(Out {
                to: c,
                msg: DaemonMsg::Attached { session: Box::new(snap.clone()), epoch: self.epoch },
            });
            out.extend(self.snapshot_all(c, session));
        }
        out
    }

    fn set_layout(
        &mut self,
        client: ClientId,
        window: WindowId,
        op: &LayoutOp,
        now_ms: u64,
    ) -> Vec<Out> {
        let Some(session) = self.clients.get(client).and_then(|c| c.attached) else {
            return self.fail(
                client,
                ErrorCode::InvalidRequest,
                "a layout change needs an attachment",
            );
        };
        // Said out loud rather than left to the decoder. A client that sends a
        // window op without the bit has ignored its own negotiation, and the
        // only thing worse than refusing it is applying it and answering with
        // an `Attached` whose `active_window` the client cannot account for.
        if op.is_window_op() && !self.allows(client, artm_proto::Features::TABS) {
            return self.fail(
                client,
                ErrorCode::FeatureNotNegotiated,
                "this connection did not negotiate TABS, so this daemon will not create, \
                 select, cycle or close a window for it",
            );
        }
        let Some(area) = self.area_of(session) else {
            return self.fail(client, ErrorCode::Internal, "the session has no geometry");
        };
        let limits = self.limits();
        // Allocated before the session is borrowed, because the allocators are
        // the registry's: a window id is unique across every session this
        // daemon holds, and so is a pane id. Taking one for an op that then
        // fails costs a number out of a 32-bit slot space and buys a borrow
        // that is not split in two.
        let fresh_window = matches!(op, LayoutOp::NewWindow).then(|| self.reg.new_window_id());
        let fresh_pane = match matches!(op, LayoutOp::NewWindow | LayoutOp::Split { .. })
            .then(|| self.reg.new_pane_id())
            .transpose()
        {
            Ok(p) => p,
            Err(e) => return self.fail(client, ErrorCode::Internal, e.to_string()),
        };
        let Some(s) = self.reg.get_mut(session) else {
            return self.fail(client, ErrorCode::NotFound, "the session vanished");
        };
        if s.find_window(window).is_none() {
            return self.fail(client, ErrorCode::NotFound, format!("no window {window}"));
        }
        let mut new_pane = None;
        let mut closed: Vec<(PaneId, Option<artm_pty::PtyHandle>)> = Vec::new();
        let applied = match op {
            LayoutOp::Split { pane, dir } => {
                let cwd = s.pane(*pane).map_or_else(|| s.cwd.clone(), |p| p.cwd.clone());
                let size = s.pane(*pane).map_or(Size::new(80, 24), |p| p.grid.size());
                // A direction names an edge; a layout tree splits on an
                // axis. Left and right divide width, up and down divide
                // height, which is the whole of the translation.
                let axis = if dir.is_horizontal() { Axis::Cols } else { Axis::Rows };
                let fresh = fresh_pane.expect("allocated for exactly this op");
                let created = s.split(fresh, *pane, axis, |id, win| {
                    Pane::new(id, win, PaneKind::Shell, size, cwd.clone(), limits)
                });
                match created {
                    Some(id) => {
                        new_pane = Some((id, size, cwd));
                        true
                    }
                    None => false,
                }
            }
            LayoutOp::Close { pane } => s.close_pane(*pane, area),
            LayoutOp::Focus { pane } => {
                if s.pane(*pane).is_some() {
                    if let Some(w) = s.window_mut() {
                        w.focus = *pane;
                    }
                    true
                } else {
                    false
                }
            }
            LayoutOp::FocusDir { dir } => {
                s.window_mut().and_then(|w| w.focus_dir(area, *dir)).is_some()
            }
            LayoutOp::Zoom { pane, on } => {
                if s.pane(*pane).is_some() {
                    s.zoomed = if *on { Some(*pane) } else { None };
                    true
                } else {
                    false
                }
            }
            // The three that move a divider rather than the set of panes. Each
            // one is the window's own layout tree answering, so a pane the
            // window does not hold — one from another session included — is a
            // `false` and ends up in the refusal below, naming the op. There is
            // no separate access check because there is no path by which a
            // client reaches a layout other than the one it is attached to.
            LayoutOp::Swap { a, b } => {
                s.find_window_mut(window).is_some_and(|w| w.swap_panes(*a, *b))
            }
            LayoutOp::Resize { pane, dir, delta } => {
                s.find_window_mut(window).is_some_and(|w| w.resize_pane(area, *pane, *dir, *delta))
            }
            LayoutOp::Equalize => {
                // Not conditional: a window that is already even is even
                // afterwards, which is what `=` asked for.
                if let Some(w) = s.find_window_mut(window) {
                    w.equalize();
                }
                true
            }
            LayoutOp::NewWindow => {
                // The session's own directory, not the focused pane's: a new
                // tab is a new piece of work, and inheriting whatever directory
                // the last shell happened to have `cd`-ed into is a surprise
                // that is invisible until you run something. A split inherits,
                // because a split is a second view of the same work.
                let cwd = s.cwd.clone();
                let size = Size::new(area.w, area.h);
                let id = fresh_window.expect("allocated for exactly this op");
                let name = (s.windows.len() + 1).to_string();
                let pane = s.new_window(
                    id,
                    name,
                    fresh_pane.expect("allocated for exactly this op"),
                    |p, win| Pane::new(p, win, PaneKind::Shell, size, cwd.clone(), limits),
                );
                new_pane = Some((pane, size, cwd));
                true
            }
            LayoutOp::SelectWindow => s.select_window(window),
            LayoutOp::CycleWindow { delta } => s.cycle_window(i32::from(*delta)).is_some(),
            LayoutOp::CloseWindow => {
                // The handles are read before the panes stop existing: a
                // `Pane` owns the only record of its child, and `close_window`
                // hands back ids rather than panes precisely because ending a
                // child is the daemon's job and not artm-session's.
                let doomed: Vec<(PaneId, Option<artm_pty::PtyHandle>)> = s
                    .find_window(window)
                    .map(|w| w.layout.panes())
                    .unwrap_or_default()
                    .into_iter()
                    .map(|p| (p, s.pane(p).and_then(|pane| pane.pty)))
                    .collect();
                match s.close_window(window) {
                    Some(_) => {
                        closed = doomed;
                        true
                    }
                    None => {
                        return self.fail(
                            client,
                            ErrorCode::Refused,
                            "a session's last window is not closable: a session with nothing in \
                             it is not a state artm has a screen for, which is the same rule \
                             that refuses the last pane of the last window. `artm kill` ends a \
                             session, and it says so.",
                        );
                    }
                }
            }
        };
        if !applied {
            return self.fail(
                client,
                ErrorCode::InvalidRequest,
                format!("{op:?} did not apply to this layout"),
            );
        }
        let mut out = Vec::new();
        if let Some((pane, size, cwd)) = new_pane {
            if let Err(e) = self.spawn_shell(session, pane, size, &cwd) {
                tracing::error!(error = %e, "a new pane's shell did not start");
            }
            out.extend(self.publish(Payload::PaneCreated { pane, session }, now_ms));
        }
        // A closed window's children are ended here, the way `kill_session`
        // ends a killed session's: the pane records are gone from the registry,
        // so this is the last moment anything knows the handles existed. The
        // ladder is the supervisor's and the grace is the same one.
        for (pane, handle) in closed {
            if let Some(h) = handle
                && let Err(e) = self.sup.kill_tree(h, KILL_GRACE)
            {
                tracing::warn!(error = %e, "a closed window's child could not be killed");
            }
            self.close_cgroup(pane);
            out.extend(
                self.publish(Payload::PaneExited { pane, code: None, signal: None }, now_ms),
            );
        }
        self.epoch = self.epoch.saturating_add(1);
        // Geometry is the daemon's, so a split is followed by the sizes it
        // chose rather than by the client guessing them.
        let size = self.area_of(session).map_or(Size::new(80, 24), |a| Size::new(a.w, a.h));
        out.extend(self.apply_size(session, size, now_ms));
        out.extend(self.rebuilt(session, now_ms));
        out
    }

    /// Move one client's view of a pane, and send it what that view shows.
    ///
    /// Every target is served: `Lines`, `Pages`, `Top` and `Row` land somewhere
    /// in the retained history, `Bottom` returns to the live viewport, and the
    /// answer is always a [`DaemonMsg::Snapshot`] whose region says where the
    /// view *actually* landed. No new message and no new feature bit: a
    /// `Snapshot`'s region has always been able to name rows above the
    /// viewport, and [`artm_grid::Grid::snapshot_window`] is the bounded read
    /// that `Grid::snapshot`'s viewport clamp was documented as assuming.
    ///
    /// **Three bounds, because a page-up must not cost the history.** The
    /// window is the pane's own height; it is clamped to the oldest line the
    /// pane still retains; and `artm-grid` caps it again at
    /// [`artm_grid::MAX_WINDOW_ROWS`] whatever anybody asks for. A target that
    /// reaches past the oldest retained line is clamped rather than refused,
    /// and the client is told by the region it gets back — refusing would mean
    /// a page-up at the top of the history did nothing, which is the behaviour
    /// a terminal has.
    ///
    /// **The one refusal left** is the alternate screen. `Grid::scroll_up`
    /// archives nothing while a full-screen program is drawing, so the
    /// scrollback behind an editor is the shell's output from before the editor
    /// started. Serving that as "the rows above this pane" would hand the user
    /// a different program's screen and call it history, so a scroll into
    /// scrollback is refused while the alternate screen is up and the refusal
    /// says which program's history it would have been.
    fn scroll(&mut self, client: ClientId, pane: PaneId, to: ScrollTarget) -> Vec<Out> {
        let Some(p) = self.pane_of(client, pane) else {
            return self.fail(
                client,
                ErrorCode::NotFound,
                format!("pane {pane} is not in the session this client is attached to"),
            );
        };
        let size = p.grid.size();
        let retained = u64::try_from(p.grid.scrollback().len()).unwrap_or(u64::MAX);
        let scrolled_out = retained.saturating_add(p.grid.scrollback().dropped());
        let alt = p.grid.modes().contains(artm_grid::ModeFlags::ALT_SCREEN);
        let current = self
            .clients
            .get(client)
            .and_then(|c| c.scroll.get(&pane))
            .map_or(0, |a| a.offset(scrolled_out))
            .min(retained);
        let want = scroll_offset(to, current, size.rows, retained);
        if want > 0 && alt {
            return self.fail(
                client,
                ErrorCode::InvalidRequest,
                format!(
                    "pane {pane} is on the alternate screen, so the {retained} retained lines \
                     behind it belong to whatever ran before this program, not to this one: \
                     artm keeps one grid per pane and archives nothing while the alternate \
                     screen is up. Scroll with the program's own keys, or leave it and scroll \
                     then. `ScrollTarget::Bottom` still works."
                ),
            );
        }
        // The window is the pane's own height and moves as one: both ends shift
        // together, so what the user sees is a viewport-sized slice of the
        // transcript rather than a shrinking strip of it.
        let region = Region {
            top: -i64::try_from(want).unwrap_or(i64::MAX),
            bot: i64::from(size.rows) - i64::try_from(want).unwrap_or(i64::MAX),
            left: 0,
            right: size.cols,
        };
        let grid = if want == 0 {
            p.grid.snapshot(Region::viewport(size))
        } else {
            p.grid.snapshot_window(region, size.rows)
        };
        // Record where the view ended up, from the region that was served
        // rather than from the one that was asked for: a clamped scroll must
        // not leave the daemon believing the client is somewhere it is not.
        let served = u64::try_from(-grid.region.top.min(0)).unwrap_or(0);
        if let Some(c) = self.clients.get_mut(client) {
            if served == 0 {
                c.scroll.remove(&pane);
            } else {
                c.scroll.insert(pane, ScrollAnchor::from_offset(scrolled_out, served));
            }
        }
        self.reply(client, DaemonMsg::Snapshot { pane, grid: Box::new(grid) })
    }

    /// One region of a pane, without moving this client's view.
    ///
    /// A region at or above row zero is the live viewport and is what a resync
    /// asks for. A region reaching above it is a window of history, served
    /// through the same bounded path a scroll takes — it used to be refused
    /// because nothing could carry the answer.
    fn snapshot(&mut self, client: ClientId, pane: PaneId, region: Region) -> Vec<Out> {
        let Some(p) = self.pane_of(client, pane) else {
            return self.fail(
                client,
                ErrorCode::NotFound,
                format!("pane {pane} is not in the session this client is attached to"),
            );
        };
        if region.is_empty() {
            return self.fail(
                client,
                ErrorCode::InvalidRequest,
                format!("{region:?} is empty, so there is nothing to snapshot"),
            );
        }
        if region.top >= 0 {
            return self.reply(
                client,
                DaemonMsg::Snapshot { pane, grid: Box::new(p.grid.snapshot(region)) },
            );
        }
        // A window, capped by artm-grid rather than by the request: a client
        // asking for fifty thousand rows is answered with the newest
        // `MAX_WINDOW_ROWS` of what it asked for, and the reply's region says
        // so.
        let grid = p.grid.snapshot_window(region, artm_grid::MAX_WINDOW_ROWS);
        if grid.region.is_empty() {
            // Clamping emptied it, which means there is no history there at
            // all. Refused rather than answered with zero rows, because a
            // snapshot of nothing is indistinguishable from a pane that went
            // blank.
            return self.fail(
                client,
                ErrorCode::InvalidRequest,
                format!(
                    "pane {pane} retains {} rows above its viewport, so {region:?} names no \
                     line it still holds",
                    p.grid.scrollback().len()
                ),
            );
        }
        self.reply(client, DaemonMsg::Snapshot { pane, grid: Box::new(grid) })
    }

    // ---- events ----

    fn subscribe(&mut self, client: ClientId, sub: &Subscription, now_ms: u64) -> Vec<Out> {
        let since = sub.since_seq;
        let Some(c) = self.clients.get_mut(client) else { return Vec::new() };
        c.subscription = Some(sub.clone());
        c.coalesce_since_ms = now_ms;
        c.last_seq = since.unwrap_or(self.seq);
        c.pending_events.clear();
        // The backlog, for a monitoring client that reconnected. Sent now
        // rather than on the next tick, because a resuming subscriber asked to
        // be caught up and `coalesce_ms` is about a live stream.
        let topics = sub.topics;
        let filter = sub.filter.clone();
        let backlog: Vec<Event> = match since {
            None => Vec::new(),
            Some(seq) => self
                .journal
                .iter()
                .filter(|e| e.seq > seq && topics.contains(e.topic()) && filter.matches(e))
                .cloned()
                .collect(),
        };
        if backlog.is_empty() {
            return Vec::new();
        }
        if let Some(last) = backlog.last()
            && let Some(c) = self.clients.get_mut(client)
        {
            c.last_seq = last.seq;
        }
        vec![Out { to: client, msg: DaemonMsg::Events(backlog) }]
    }

    /// Record an event and queue it for every interested subscriber.
    ///
    /// Returns the `Out`s a *zero-coalesce* subscriber is owed immediately;
    /// everything else waits for [`Self::tick`] to close its window. An event
    /// is journalled whether or not anybody is listening, because a subscriber
    /// that connects later and asks for `since_seq` must find it.
    fn publish(&mut self, payload: Payload, now_ms: u64) -> Vec<Out> {
        self.seq = self.seq.saturating_add(1);
        let event = Event { seq: self.seq, ts_ms: now_ms, payload };
        if self.journal.len() >= JOURNAL_CAPACITY {
            self.journal.pop_front();
        }
        self.journal.push_back(event.clone());

        let topic = event.topic();
        let mut immediate = Vec::new();
        for (id, c) in self.clients.iter_mut() {
            let Some(sub) = &c.subscription else { continue };
            if !sub.topics.contains(topic) || !sub.filter.matches(&event) {
                continue;
            }
            c.pending_events.push(event.clone());
            if sub.coalesce_ms == 0 {
                immediate.push((id, std::mem::take(&mut c.pending_events)));
                c.last_seq = event.seq;
                c.coalesce_since_ms = now_ms;
            }
        }
        immediate
            .into_iter()
            .map(|(to, events)| Out { to, msg: DaemonMsg::Events(events) })
            .collect()
    }

    // ---- agents ----

    /// Start a configured harness in a new pane of a session.
    ///
    /// Three things make this different from `spawn_run`, and all three are the
    /// point. The program comes from **this daemon's** configuration rather
    /// than from the client, because a client that could hand over an argv
    /// would make the daemon a remote execution service. The pane gets a real
    /// pty, because a harness is a child process and its bytes are its own.
    /// And **focus does not move**: "into the background" is what this message
    /// means, and the agent becomes visible through the event stream the client
    /// is already subscribed to.
    ///
    /// A worktree is made unless the harness says otherwise, and a harness that
    /// asked for one and cannot have one is **refused** rather than started in
    /// the session's own directory. The isolation is the reason an agent can be
    /// left alone; starting it without, and mentioning it in a note, would be
    /// the kind of helpfulness that loses somebody's working tree.
    ///
    /// A **task** goes into the harness's `task_args` as one argument (see
    /// [`artm_config::HarnessSpec::argv_with_task`]), and a harness that has
    /// none is refused here, before a worktree is made for it. The text is
    /// never typed into the pane: keystrokes into a program nobody has seen
    /// start land wherever its cursor happens to be. With no label, the run is
    /// labelled from the task's first few words, which also names the branch.
    ///
    /// **Options** are checked here too, by the same refusal: an option the
    /// harness does not declare, or a value outside its `choices`, is
    /// refused with a sentence before anything exists. The harness's own
    /// defaults apply under whatever was asked for, so an older spawn that
    /// names no options gets them as well.
    fn spawn_harness(&mut self, client: ClientId, ask: SpawnAsk<'_>, now_ms: u64) -> Vec<Out> {
        let SpawnAsk { session, harness, label, branch, task, options } = ask;
        if !self.allows(client, artm_proto::Features::HARNESS_SPAWN) {
            return self.fail(
                client,
                ErrorCode::FeatureNotNegotiated,
                "this connection did not negotiate HARNESS_SPAWN, so the daemon will not start \
                 a harness for it",
            );
        }
        let Some(spec) = self.cfg.config.harness.iter().find(|h| h.name == harness).cloned() else {
            let known: Vec<&str> =
                self.cfg.config.harness.iter().map(|h| h.name.as_str()).collect();
            return self.fail(
                client,
                ErrorCode::NotFound,
                // With none at all, the entry that would fix it, rather than a
                // pointer to a SPEC: this is the first thing a new user's first
                // `artm agent spawn` says, and nothing else walks them to it.
                if known.is_empty() {
                    format!(
                        "no harness named {harness:?}; this daemon has none configured. artm's \
                         own agent is one entry in ~/.config/artm/config.toml:\n\n\
                         {FIRST_HARNESS}\n\
                         then `artm agent spawn artm-agent`. docs/examples/harness.toml has more."
                    )
                } else {
                    format!("no harness named {harness:?}; this daemon has {}", known.join(", "))
                },
            );
        };
        if let Err(e) = spec.argv_with(task, options) {
            return self.fail(client, ErrorCode::Refused, e);
        }
        let derived =
            label.map(ToOwned::to_owned).or_else(|| task.and_then(artm_config::label_from_task));
        let label = derived.as_deref();
        let Some(s) = self.reg.get(session) else {
            return self.fail(client, ErrorCode::NotFound, format!("no session {session}"));
        };
        let (session_cwd, session_name, size) = (
            s.cwd.clone(),
            s.name.clone(),
            s.panes.values().next().map_or(Size::new(80, 24), |p| p.grid.size()),
        );

        // The worktree first: it is the part that can fail for reasons outside
        // artm, and a pane created before it would have to be unwound.
        let wants_worktree = spec.worktree || branch.is_some();
        if wants_worktree {
            let branch = branch.map_or_else(
                || format!("artm/{}-{}", branch_stem(label, &spec.name), self.runs.next_slot()),
                ToOwned::to_owned,
            );
            let job = match self.plan_worktree(&session_cwd, &session_name, &branch) {
                Ok(job) => job,
                Err(e) => return self.refuse_worktree(client, harness, &session_cwd, &e),
            };
            // Handed off rather than run here: `git worktree add` checks out a
            // whole tree, and this thread serves every session. An adder that
            // answers at once (the tests' inline one) is finished right away;
            // the real one answers later through `serve`, and the client's
            // reply goes out then.
            let ticket = self.next_ticket;
            self.next_ticket = self.next_ticket.wrapping_add(1);
            self.pending_adds.insert(
                ticket,
                PendingAdd {
                    client,
                    session,
                    harness: harness.to_owned(),
                    label: label.map(ToOwned::to_owned),
                    task: task.map(ToOwned::to_owned),
                    options: options.to_vec(),
                },
            );
            return match self.adder.add(ticket, job, &*self.git) {
                Some(done) => self.worktree_added(done, now_ms),
                None => Vec::new(),
            };
        }

        let worktree = self.reg.get(session).and_then(|s| s.worktree);
        self.launch_harness(Launch {
            client,
            session,
            spec: &spec,
            label,
            task,
            options,
            cwd: &session_cwd,
            size,
            worktree,
            run_dir: None,
            now_ms,
        })
    }

    /// The refusal for a harness that wants a worktree and cannot have one.
    fn refuse_worktree(
        &mut self,
        client: ClientId,
        harness: &str,
        session_cwd: &std::path::Path,
        e: &dyn std::fmt::Display,
    ) -> Vec<Out> {
        self.fail(
            client,
            ErrorCode::Refused,
            format!(
                "harness {harness:?} wants a worktree of its own and this session cannot have \
                 one: {e}. Set `worktree = false` on the harness to run it in {} instead.",
                session_cwd.display()
            ),
        )
    }

    /// A worktree add finished: record it and start the harness, or tell the
    /// client why not.
    ///
    /// Called inline for an adder that answers at once, and by `serve` for one
    /// that answered later. Everything about the session is read again here
    /// rather than trusted from the request, because seconds may have passed:
    /// the session may be gone, resized, or reloaded without the harness.
    pub fn worktree_added(&mut self, done: crate::addwt::Added, now_ms: u64) -> Vec<Out> {
        let Some(pending) = self.pending_adds.remove(&done.ticket) else {
            tracing::warn!(ticket = done.ticket, "a worktree add finished for nothing pending");
            return Vec::new();
        };
        let PendingAdd { client, session, harness, label, task, options } = pending;
        let crate::addwt::Added { job, result, .. } = done;
        if let Err(e) = result {
            return self.refuse_worktree(client, &harness, &job.repo, &e);
        }
        // The worktree exists; record it before anything else can fail, so
        // `artm worktree rm` can name what git made even if the spawn below
        // is refused.
        let worktree = self.record_worktree(&job, now_ms);
        let Some(s) = self.reg.get(session) else {
            return self.fail(
                client,
                ErrorCode::NotFound,
                format!(
                    "session {session} ended while its worktree was being made; the worktree is \
                     at {} and `artm worktree ls` lists it",
                    job.path.display()
                ),
            );
        };
        let size = s.panes.values().next().map_or(Size::new(80, 24), |p| p.grid.size());
        let Some(spec) = self.cfg.config.harness.iter().find(|h| h.name == harness).cloned() else {
            return self.fail(
                client,
                ErrorCode::NotFound,
                format!("no harness named {harness:?} any more; the configuration was reloaded"),
            );
        };
        // The hook that wants to touch the worktree runs off this thread, so
        // the pane is spawned without waiting for it. A hook that must finish
        // *before* the agent starts is `run.pre_start`, which the agent's own
        // process runs inside the run's sandbox — that ordering is available
        // and this one is not, which is a distinction worth keeping rather than
        // papering over by blocking here.
        self.queue_hook("worktree.post_create", session, &job.path, Some(&job.branch));
        self.launch_harness(Launch {
            client,
            session,
            spec: &spec,
            label: label.as_deref(),
            task: task.as_deref(),
            options: &options,
            cwd: &job.path,
            size,
            // The run is in the worktree just made for it, and saying so is
            // what lets a client draw the branch under the agent's name and
            // what makes `artm worktree rm` see the worktree as in use.
            worktree: Some(worktree),
            run_dir: None,
            now_ms,
        })
    }

    /// Start a `[[harness]]` in a new pane of `session` and record it as a run:
    /// the spawning half of [`Self::spawn_harness`], shared with resuming a run
    /// the daemon lost.
    ///
    /// The run gets a directory this daemon names — `artmd-<run id>` under the
    /// runs directory — exported as [`artm_proto::RUN_DIR_ENV`], unless
    /// `run_dir` names one already: a resumed run writes where its transcript
    /// is. Either way the record keeps it, which is what lets the next `R` on
    /// this run find the conversation.
    fn launch_harness(&mut self, l: Launch<'_>) -> Vec<Out> {
        let Launch {
            client,
            session,
            spec,
            label,
            task,
            options,
            cwd,
            size,
            worktree,
            run_dir,
            now_ms,
        } = l;
        let harness = spec.name.as_str();
        // Before anything is made, so a refusal unwinds nothing. Asked again
        // rather than trusted from `spawn_harness`: a worktree add can take
        // long enough for a reload to take the harness's `task_args` -- or
        // one of its options -- away.
        let (argv, options) = match spec.argv_with(task, options).and_then(|argv| {
            spec.resolve_options(options).map(|o| (argv, o.into_iter().collect::<Vec<_>>()))
        }) {
            Ok(both) => both,
            Err(e) => return self.fail(client, ErrorCode::Refused, e),
        };
        let cwd = cwd.to_path_buf();
        // The run's id, minted before the pane because the cgroup leaf is
        // named after it and the leaf has to exist before anything is forked
        // into it. The record itself is still made after the spawn, which is
        // where it has an exit to record.
        let run = match self.mint_run() {
            Ok(run) => run,
            Err(e) => return self.fail(client, ErrorCode::Internal, e.to_string()),
        };

        // The leaf, before the pane, for the same reason the worktree is: it
        // can fail for reasons outside artm, and a pane created first would
        // have to be unwound.
        //
        // A failure here refuses the spawn **only** when the configuration
        // asked for a bound of its own. artm's own floor — `memory.oom.group`
        // and a `pids.max` ceiling — degrades to a warning, because a host
        // that delegates no controller is a container or a v1 machine, and a
        // multiplexer that refused to start agents there would be useless
        // rather than safe. A number a person wrote in their configuration is
        // a different thing: silently not applying it is the failure that
        // looks like it worked.
        let bounds = crate::cgroup::Bounds::from_config(&self.cfg.config.run);
        let leaf = match self.cgroups.open(run, &bounds) {
            Ok(dir) => Some(dir),
            Err(unbounded) => {
                if self.cfg.config.run.has_explicit_bounds() {
                    return self.fail(
                        client,
                        ErrorCode::Refused,
                        format!(
                            "harness {harness:?} was not started because the resource bounds in \
                             `[run]` cannot be applied on this host: {unbounded}. Unset \
                             run.memory_max, run.memory_swap_max, run.pids_max and \
                             run.cpu_percent to run agents unbounded here."
                        ),
                    );
                }
                tracing::warn!(
                    run = %run,
                    reason = %unbounded,
                    "this run is not bounded by a cgroup"
                );
                None
            }
        };

        let limits = self.limits();
        let pane_cwd = cwd.clone();
        // Minted before the session is borrowed, as everywhere else: the
        // allocator is the registry's, because a pane id means one thing across
        // this whole daemon.
        let fresh_pane = match self.reg.new_pane_id() {
            Ok(p) => p,
            Err(e) => {
                self.cgroups.reclaim(run);
                return self.fail(client, ErrorCode::Internal, e.to_string());
            }
        };
        let Some(s) = self.reg.get_mut(session) else {
            self.cgroups.reclaim(run);
            return self.fail(client, ErrorCode::NotFound, format!("no session {session}"));
        };
        // An ordinary pane with an extraordinary child: a harness writes real
        // bytes to a real pty, and nothing in this daemon renders into a pane.
        let window = s.windows.first().map_or_else(|| WindowId::from_parts(0, 1), |w| w.id);
        let pane =
            s.panes.insert(Pane::new(fresh_pane, window, PaneKind::Shell, size, pane_cwd, limits));
        let mut out = self.publish(Payload::PaneCreated { pane, session }, now_ms);

        let argv: Vec<std::ffi::OsString> =
            argv.into_iter().map(std::convert::Into::into).collect();
        let run_dir = run_dir.unwrap_or_else(|| self.run_dir_for(run));
        let mut env: Vec<(String, String)> =
            spec.env.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        env.push((artm_proto::RUN_DIR_ENV.to_owned(), run_dir.display().to_string()));
        let spawned = self.spawn_program(Spawn {
            session,
            pane,
            size,
            cwd: &cwd,
            argv: &argv,
            env: &env,
            cgroup: leaf.as_deref(),
        });
        if let Err(e) = spawned {
            if let Some(s) = self.reg.get_mut(session) {
                s.panes.remove(pane);
            }
            // Nothing ever joined it, so it goes now rather than waiting for a
            // sweep: a leaf per failed spawn is how a reclamation mechanism
            // becomes a leak.
            self.cgroups.reclaim(run);
            out.extend(self.fail(
                client,
                ErrorCode::Internal,
                format!("harness {harness:?} did not start: {e}"),
            ));
            return out;
        }

        // The run record now rather than on the harness's first report, so the
        // agent is in the inventory the moment it exists and carries the name
        // of the harness it came from — which an adopted pane cannot.
        self.runs.insert(RunRecord {
            id: run,
            session,
            pane,
            label: label.map(ToOwned::to_owned),
            harness: Some(spec.name.clone()),
            options,
            run_dir: Some(run_dir),
            worktree,
            state: TaskState::Starting,
            started_ms: now_ms,
            state_since_ms: now_ms,
            question: None,
            tokens: None,
            summary: None,
            stop_reason: None,
            exit_code: None,
            outcome: None,
            peak_memory: None,
            peak_pids: None,
            reporters: BTreeMap::new(),
            detected: None,
        });
        if let Some(s) = self.reg.get_mut(session)
            && let Some(p) = s.pane_mut(pane)
        {
            p.run = Some(run);
        }
        out.extend(self.publish(
            Payload::Run(RunEvent::Started {
                run,
                pane,
                label: label.map(ToOwned::to_owned),
                worktree,
            }),
            now_ms,
        ));
        // The layout changed, so every attached client needs the new geometry —
        // but the session's focus is deliberately where it was.
        out.extend(self.rebuilt(session, now_ms));
        // And the asker, who is usually not attached to anything, gets the
        // agent it just made: `rebuilt` speaks only to attached clients.
        out.extend(self.reply_with_agent(client, run));
        out
    }

    /// The run directory this daemon names for `run`.
    ///
    /// `artmd-` and the packed id: never a pid (an agent started by hand names
    /// its directory after its pid, and a packed id is at least 2^32, past any
    /// pid), and never reused, because the run-id counter survives a restart.
    fn run_dir_for(&self, run: RunId) -> std::path::PathBuf {
        self.cfg.paths.run_dir(&format!("artmd-{}", run.raw()))
    }

    /// Mint a run id whose directory does not exist yet.
    ///
    /// "Never reused" is a property of the counter, and the counter can be
    /// wrong: a lost or corrupt `state.json`, a stale write, or another daemon
    /// under a different `--session` sharing the runs directory. A run whose
    /// directory already exists would hand the agent an old run's transcript,
    /// and the agent would resume a conversation that is not its own. So the
    /// directory is checked here — one `stat` per mint, the only file-system
    /// question this struct asks on the loop — and an id whose directory
    /// exists is skipped, which bumps the counter past it.
    ///
    /// Bounded, so a runs directory full of stale names cannot spin the loop:
    /// [`Self::floor_run_counter_from_disk`] at startup is what keeps the
    /// bound from ever mattering.
    fn mint_run(&mut self) -> Result<RunId> {
        const TRIES: u32 = 4096;
        for _ in 0..TRIES {
            let run = self.runs.next_id();
            let dir = self.run_dir_for(run);
            if !dir.exists() {
                return Ok(run);
            }
            tracing::warn!(
                %run,
                dir = %dir.display(),
                "a run directory with this id already exists; skipping the id rather than reusing it"
            );
        }
        Err(artm_core::Error::Capacity(format!(
            "{TRIES} consecutive run ids already have a directory under {}",
            self.cfg.paths.runs_dir().display()
        )))
    }

    /// Raise the run counter past every `artmd-*` directory on disk.
    ///
    /// Called at startup after [`Self::restore`]. With a good state file it
    /// changes nothing; with a lost or corrupt one it is what stops the next
    /// run from landing in an old run's directory. Returns the floor it found.
    pub fn floor_run_counter_from_disk(&mut self) -> u32 {
        let floor = crate::persist::run_slot_floor(&self.cfg.paths.runs_dir());
        self.runs.restore_slot(floor);
        floor
    }

    /// Work out the worktree an agent would get, without making it.
    ///
    /// The pure half of making one: the path from the configured template.
    /// The `git` half runs through [`crate::addwt`], off this thread.
    fn plan_worktree(
        &self,
        repo: &std::path::Path,
        workspace_name: &str,
        branch: &str,
    ) -> Result<crate::addwt::AddJob> {
        let cfg = &self.cfg.config.worktree;
        let root = cfg.root.clone().unwrap_or_else(|| self.cfg.paths.worktree_root());
        let path = artm_worktree::worktree::worktree_path(
            &cfg.path_template,
            &root,
            workspace_name,
            branch,
        )?;
        Ok(crate::addwt::AddJob {
            repo: repo.to_path_buf(),
            path,
            branch: branch.to_owned(),
            from: cfg.default_from.clone(),
        })
    }

    /// Record a worktree `git` has just made.
    ///
    /// Recorded, because a worktree artm made and cannot name is a worktree
    /// artm cannot remove: `artm worktree rm` takes an id, and this is where
    /// the id comes from.
    fn record_worktree(
        &mut self,
        job: &crate::addwt::AddJob,
        now_ms: u64,
    ) -> artm_core::WorktreeId {
        let id = self.worktrees.next_id();
        self.worktrees.insert(crate::worktrees::WorktreeRecord::new(
            artm_worktree::Worktree {
                id,
                workspace: WorkspaceId::from_parts(0, 1),
                path: job.path.clone(),
                branch: Some(job.branch.clone()),
                // Not asked for. The head sha would be one more `git` call at
                // the moment a user is waiting for an agent to appear, and
                // nothing in the removal rails reads it. Empty says "not
                // sampled" rather than implying a detached HEAD, which is what
                // `branch: None` would mean.
                head: String::new(),
                origin: artm_worktree::worktree::Origin::CreatedByArtm {
                    from_ref: job.from.clone(),
                },
                locked: false,
                created_ms: now_ms,
                last_seen_ms: now_ms,
                status: None,
            },
            job.repo.clone(),
        ));
        id
    }

    /// Interrupt or kill an agent that is a child in a pane.
    ///
    /// A `Kill` concludes the run here rather than waiting for the child to
    /// exit, because the pty's exit arrives as a `PaneExited` that this record
    /// is already wired to; an `Interrupt` publishes nothing, since what
    /// happens next is the agent's to say — and it will say it, through the
    /// same report channel.
    fn signal_pane(
        &mut self,
        client: ClientId,
        run: RunId,
        session: SessionId,
        pane: PaneId,
        action: &RunAction,
        now_ms: u64,
    ) -> Vec<Out> {
        let handle = self.reg.get(session).and_then(|s| s.panes.get(pane)).and_then(|p| p.pty);
        let Some(handle) = handle else {
            return self.fail(
                client,
                ErrorCode::InvalidRequest,
                format!("run {run} is in pane {pane}, which has no child to signal"),
            );
        };
        let signal = match action {
            RunAction::Kill => artm_pty::Signal::Term,
            _ => artm_pty::Signal::Int,
        };
        if let Err(e) = self.sup.signal(handle, signal) {
            return self.fail(client, ErrorCode::Internal, e.to_string());
        }
        if matches!(action, RunAction::Kill) {
            return self.conclude_run(
                run,
                TaskState::Killed,
                "the agent's process was signalled",
                None,
                OutcomeClass::UserAbort,
                now_ms,
            );
        }
        Vec::new()
    }

    /// Record what a harness says about its own agent.
    ///
    /// The one path by which a state artm did not observe becomes a state artm
    /// publishes, and every line of it is about keeping that honest. The
    /// reporter is a short-lived client inside the pane — `artm agent waiting`,
    /// or a harness that speaks the vocabulary itself — not the attached
    /// multiplexer, so it is attached to nothing and its pane cannot be
    /// resolved the way an attached client's is. That is what the token is for.
    ///
    /// A pane with no run becomes one: an agent artm did not start is adopted
    /// on its first word. The alternative was to refuse until something had
    /// registered the pane, which would mean a second message to get wrong and
    /// a harness that has to be told what it already knows.
    ///
    /// The confidence is the reporter's, not this function's. A harness told by
    /// its model sends [`Confidence::Certain`]; a shim that inferred the state
    /// sends [`Confidence::Medium`], and nothing here upgrades it. See
    /// ADR-0036.
    fn report_agent_state(
        &mut self,
        client: ClientId,
        token: &str,
        report: &artm_proto::AgentReport,
        now_ms: u64,
    ) -> Vec<Out> {
        // A report has no reply to drop, so this refusal is not about delivery:
        // it is about not acting on a message from a peer that never agreed to
        // the vocabulary it is written in.
        if !self.allows(client, artm_proto::Features::AGENT_STATE) {
            return self.fail(
                client,
                ErrorCode::FeatureNotNegotiated,
                "this connection did not negotiate AGENT_STATE, so the daemon will not record \
                 what it reports",
            );
        }
        let (session, pane, existing) = match self.resolve_agent_pane(token) {
            Ok(v) => v,
            Err((code, text)) => return self.fail(client, code, text),
        };
        let (run, mut out) = self.adopt_or_find_run(session, pane, existing, Some(report), now_ms);
        if let Some(r) = self.runs.get_mut(run) {
            if let Some(label) = &report.label {
                r.label = Some(label.clone());
            }
            r.question = report.note.clone();
        }
        out.extend(self.change_state(
            run,
            report.state,
            report.confidence,
            Reason::HarnessReported { detail: report.note.clone() },
            now_ms,
        ));
        // The agent as recorded, back to the reporter. A report that got no
        // answer would leave a harness unable to tell "heard" from "the socket
        // ate it", and it is also how a harness learns the run id artm gave it.
        out.extend(self.reply_with_agent(client, run));
        out
    }

    /// Record what an agent says it has spent, against the run already in
    /// its pane.
    ///
    /// **Never adopts.** A state report is what makes a run; a count for a
    /// pane with no run in it is refused, and the harness sends its state
    /// next on the same connection, which does make one -- so the count is
    /// late by one report, once, rather than inventing a run with no state.
    fn report_agent_tokens(
        &mut self,
        client: ClientId,
        token: &str,
        tokens: artm_proto::TokenCount,
    ) -> Vec<Out> {
        if !self.allows(client, artm_proto::Features::AGENT_TOKENS) {
            return self.fail(
                client,
                ErrorCode::FeatureNotNegotiated,
                "this connection did not negotiate AGENT_TOKENS, so the daemon will not record \
                 what it reports",
            );
        }
        let run = match self.resolve_agent_pane(token) {
            Ok((_, _, Some(run))) => run,
            Ok((_, pane, None)) => {
                return self.fail(
                    client,
                    ErrorCode::NotFound,
                    format!(
                        "no agent in pane {pane} has reported a state yet, so there is no run \
                             to count these tokens against"
                    ),
                );
            }
            Err((code, text)) => return self.fail(client, code, text),
        };
        if let Some(r) = self.runs.get_mut(run) {
            r.tokens = Some(tokens);
        }
        self.reply(client, DaemonMsg::AgentTokens(vec![artm_proto::RunTokens { run, tokens }]))
    }

    /// What every agent that has said so has spent.
    fn agent_tokens(&self) -> Vec<artm_proto::RunTokens> {
        self.runs
            .iter()
            .filter_map(|r| r.tokens.map(|tokens| artm_proto::RunTokens { run: r.id, tokens }))
            .collect()
    }

    /// Resolve `AGENT_ENV`'s value to a live pane, or say why not.
    ///
    /// **Through the named session, never by searching.** A `PaneId` comes from
    /// a per-session slot map, so the same id denotes a pane in every session
    /// and a search across sessions would find the wrong one.
    ///
    /// Shared by both report paths, because a token that does not resolve must
    /// be refused in the same words whichever message carried it: a reporter
    /// debugging "which pane am I in" should not get two different answers
    /// depending on which vocabulary it speaks.
    /// Resolve an agent token to its session, its pane and whatever run that
    /// pane already has.
    ///
    /// Through the **named session**, never by searching. A `PaneId` is unique
    /// across this daemon now, so a search would in fact find the right pane —
    /// but the token names a session as well as a pane, and checking the pane
    /// against *that* session is what makes a token minted for one pane useless
    /// against another.
    fn resolve_agent_pane(
        &self,
        token: &str,
    ) -> std::result::Result<(SessionId, PaneId, Option<RunId>), (ErrorCode, String)> {
        let Some((session, pane)) = artm_proto::parse_agent_token(token) else {
            return Err((
                ErrorCode::NotFound,
                format!(
                    "{token:?} is not an agent token this daemon minted; ${} is set in every \
                     pane it spawns",
                    artm_proto::AGENT_ENV
                ),
            ));
        };
        let known = self
            .reg
            .get(session)
            .and_then(|s| s.panes.get(pane))
            .map(|p| (p.run, p.exit.is_some()));
        let Some((existing, exited)) = known else {
            return Err((
                ErrorCode::NotFound,
                format!("no pane {pane} in session {session}; the agent's pane has gone"),
            ));
        };
        if exited {
            return Err((
                ErrorCode::InvalidRequest,
                format!("pane {pane} has exited, so nothing in it has a state to report"),
            ));
        }
        Ok((session, pane, existing))
    }

    /// The run this pane already has, or a new one adopted on this report.
    ///
    /// A pane with no run becomes one: an agent nobody asked artm to start
    /// becomes an agent artm can tell you about, on its first word. The
    /// harness is left unnamed, and that is not a gap — a pane this daemon
    /// spawned *as* a configured harness got its run record then and there, so
    /// it never reaches the adopting branch, and a pane with no run is one
    /// somebody started by hand, whose program artm does not know. Naming it
    /// from the pane's title would be a guess, and this is the one path in the
    /// daemon that exists to avoid guessing.
    fn adopt_or_find_run(
        &mut self,
        session: SessionId,
        pane: PaneId,
        existing: Option<RunId>,
        report: Option<&artm_proto::AgentReport>,
        now_ms: u64,
    ) -> (RunId, Vec<Out>) {
        if let Some(run) = existing {
            return (run, Vec::new());
        }
        // A report from a program holding a plain shell's terminal is an agent
        // started from that shell: it moves out, exactly as the foreground
        // watch would have moved it a moment later, so which of the two
        // noticed first makes no difference to what the user sees.
        if let Some((shell, fg)) = self.foreground_of(session, pane)
            && fg != shell
        {
            let names = self.cfg.config.agent_programs();
            let harness =
                self.procs.cmdline(fg).and_then(|c| crate::foreground::agent_name(&c, &names));
            let label = report.and_then(|r| r.label.clone());
            return self.take_over_shell_pane(session, pane, harness, label, shell, fg, now_ms);
        }
        let label = report.and_then(|r| r.label.clone());
        let run = self.runs.next_id();
        let worktree = self.reg.get(session).and_then(|s| s.worktree);
        self.runs.insert(RunRecord {
            id: run,
            session,
            pane,
            label: label.clone(),
            harness: None,
            options: Vec::new(),
            run_dir: None,
            worktree,
            state: TaskState::Starting,
            started_ms: now_ms,
            state_since_ms: now_ms,
            question: None,
            tokens: None,
            summary: None,
            stop_reason: None,
            exit_code: None,
            outcome: None,
            peak_memory: None,
            peak_pids: None,
            reporters: BTreeMap::new(),
            detected: None,
        });
        if let Some(s) = self.reg.get_mut(session)
            && let Some(p) = s.pane_mut(pane)
        {
            p.run = Some(run);
        }
        let mut out =
            self.publish(Payload::Run(RunEvent::Started { run, pane, label, worktree }), now_ms);
        // The pane's row changed kind, from a shell to an agent, and a client
        // that was not sent the pane set again would draw it as both.
        out.extend(self.rebuilt(session, now_ms));
        (run, out)
    }

    // ---- the foreground watch ----

    /// A live shell pane's child and its pty's foreground process group.
    fn foreground_of(&self, session: SessionId, pane: PaneId) -> Option<(i32, i32)> {
        let p = self.reg.get(session)?.pane(pane)?;
        if p.kind != PaneKind::Shell || p.exit.is_some() {
            return None;
        }
        let h = p.pty?;
        let shell = self.sup.pid(h)?;
        let fg = self.sup.foreground_pgrp(h).ok().filter(|fg| *fg > 0)?;
        Some((shell, fg))
    }

    /// Look at every shell pane's foreground: move a newly started agent out
    /// of its shell, and close the pane of a detected one that has gone.
    ///
    /// See [`crate::foreground`] for why, and [`FOREGROUND_POLL_MS`] for how
    /// often.
    fn poll_foreground(&mut self, now_ms: u64) -> Vec<Out> {
        if self.foreground_polled_ms != 0
            && now_ms.saturating_sub(self.foreground_polled_ms) < FOREGROUND_POLL_MS
        {
            return Vec::new();
        }
        self.foreground_polled_ms = now_ms.max(1);
        let names = self.cfg.config.agent_programs();
        let panes: Vec<(SessionId, PaneId, Option<RunId>)> = self
            .reg
            .iter()
            .flat_map(|(sid, s)| {
                s.panes
                    .values()
                    .filter(|p| p.pty.is_some() && p.exit.is_none() && p.kind == PaneKind::Shell)
                    .map(move |p| (sid, p.id, p.run))
            })
            .collect();
        let mut out = Vec::new();
        for (session, pane, run) in panes {
            match run {
                None => {
                    if names.is_empty() {
                        continue;
                    }
                    let Some((shell, fg)) = self.foreground_of(session, pane) else { continue };
                    if fg == shell {
                        continue;
                    }
                    let Some(name) = self
                        .procs
                        .cmdline(fg)
                        .and_then(|c| crate::foreground::agent_name(&c, &names))
                    else {
                        continue;
                    };
                    tracing::info!(%session, %pane, agent = %name, "an agent was started in a shell");
                    let (_, more) = self.take_over_shell_pane(
                        session,
                        pane,
                        Some(name),
                        None,
                        shell,
                        fg,
                        now_ms,
                    );
                    out.extend(more);
                }
                Some(run) => {
                    let Some(d) = self.runs.get(run).and_then(|r| r.detected) else { continue };
                    // The leader, not the group: a stopped agent is alive and
                    // stays, and a helper it left behind in its group is not
                    // the agent.
                    if !self.procs.alive(d.pgid) {
                        out.extend(self.end_detected(session, pane, run, now_ms));
                    }
                }
            }
        }
        out
    }

    /// Make the agent in a shell pane a run of its own, and give the shell's
    /// slot to a fresh shell.
    ///
    /// The agent cannot be moved — it is a process on this pane's pty — so the
    /// **pane** becomes the agent's and leaves the layout, the way a pane
    /// [`Self::launch_harness`] made is outside it, and a new shell is started
    /// where it was, in the directory the old shell was standing in. That is
    /// what keeps a plain shell on screen whatever you start from it.
    #[allow(clippy::too_many_arguments)]
    fn take_over_shell_pane(
        &mut self,
        session: SessionId,
        pane: PaneId,
        harness: Option<String>,
        label: Option<String>,
        shell_pid: i32,
        pgid: i32,
        now_ms: u64,
    ) -> (RunId, Vec<Out>) {
        let run = self.runs.next_id();
        let limits = self.limits();
        // A pane id for the replacement shell. Out of ids, the agent still
        // gets its run: the shell's slot is simply not refilled.
        let fresh = match self.reg.new_pane_id() {
            Ok(p) => Some(p),
            Err(e) => {
                tracing::error!(error = %e, "no pane id for the shell that replaces an agent's");
                None
            }
        };
        let standing_in = self.procs.cwd(shell_pid);
        let worktree = self.reg.get(session).and_then(|s| s.worktree);
        let mut replacement = None;
        if let Some(fresh) = fresh
            && let Some(s) = self.reg.get_mut(session)
            && let Some((window, size, cwd)) = s.pane(pane).map(|p| {
                (p.window, p.grid.size(), standing_in.clone().unwrap_or_else(|| p.cwd.clone()))
            })
        {
            s.panes.insert(Pane::new(fresh, window, PaneKind::Shell, size, cwd.clone(), limits));
            if s.find_window_mut(window).is_some_and(|w| w.replace_pane(pane, fresh)) {
                if s.zoomed == Some(pane) {
                    s.zoomed = Some(fresh);
                }
                replacement = Some((fresh, size, cwd));
            } else {
                // Not in its window's layout, which a plain shell pane always
                // is: there is no slot to fill, so there is no shell to add.
                s.panes.remove(fresh);
            }
        }
        if let Some(p) = self.reg.get_mut(session).and_then(|s| s.pane_mut(pane)) {
            p.run = Some(run);
        }
        self.runs.insert(RunRecord {
            id: run,
            session,
            pane,
            label: label.clone(),
            harness,
            options: Vec::new(),
            run_dir: None,
            worktree,
            state: TaskState::Starting,
            started_ms: now_ms,
            state_since_ms: now_ms,
            question: None,
            tokens: None,
            summary: None,
            stop_reason: None,
            exit_code: None,
            outcome: None,
            peak_memory: None,
            peak_pids: None,
            reporters: BTreeMap::new(),
            detected: Some(crate::runs::Detected { shell_pid, pgid }),
        });
        let mut out = Vec::new();
        if let Some((fresh, size, cwd)) = replacement {
            if let Err(e) = self.spawn_shell(session, fresh, size, &cwd) {
                tracing::error!(error = %e, "the shell that replaces an agent's did not start");
            }
            out.extend(self.publish(Payload::PaneCreated { pane: fresh, session }, now_ms));
        }
        out.extend(
            self.publish(Payload::Run(RunEvent::Started { run, pane, label, worktree }), now_ms),
        );
        self.epoch = self.epoch.saturating_add(1);
        if let Some(area) = self.area_of(session) {
            out.extend(self.apply_size(session, Size::new(area.w, area.h), now_ms));
        }
        out.extend(self.rebuilt(session, now_ms));
        (run, out)
    }

    /// A detected agent has exited: finish its run and close its pane.
    ///
    /// The pane goes, not just the run: its child is the shell the agent was
    /// started from, and the fresh shell [`Self::take_over_shell_pane`] made is
    /// the one the user has been using since. Leaving the old one would be a
    /// second shell nobody asked for. The record goes too, so that an
    /// inventory does not list an agent whose pane is gone.
    fn end_detected(
        &mut self,
        session: SessionId,
        pane: PaneId,
        run: RunId,
        now_ms: u64,
    ) -> Vec<Out> {
        tracing::info!(%session, %pane, %run, "a detected agent exited, so its pane closes");
        let mut out = self.conclude_run(
            run,
            TaskState::Finished,
            "the agent exited",
            None,
            OutcomeClass::Success,
            now_ms,
        );
        let handle = self.reg.get_mut(session).and_then(|s| {
            if s.zoomed == Some(pane) {
                s.zoomed = None;
            }
            s.panes.remove(pane).and_then(|p| p.pty)
        });
        if let Some(h) = handle
            && let Err(e) = self.sup.kill_tree(h, KILL_GRACE)
        {
            tracing::warn!(error = %e, "the shell an agent left behind could not be ended");
        }
        self.runs.remove(run);
        out.extend(self.publish(Payload::PaneExited { pane, code: None, signal: None }, now_ms));
        self.epoch = self.epoch.saturating_add(1);
        out.extend(self.rebuilt(session, now_ms));
        out
    }

    /// Record a report that carries the three rules, or refuse it.
    ///
    /// The checks run in this order and the order is the decision: **a refused
    /// report never advances the sequence window.** Identity and tier come
    /// first because they produce a sentence a reporter can act on, and a
    /// reporter whose stale number was accepted on the way to being refused for
    /// lying about its pid would have silenced itself for every later report.
    ///
    /// What is *not* checked here is honesty. The daemon checks `SO_PEERCRED`
    /// on every accept, so a reporter is the same user, and a same-user process
    /// determined to lie could type into the pane instead. Every rule below
    /// catches a reporter that is **wrong**: invoked twice, invoked late,
    /// pointed at the pane next door, or configured to know less than it
    /// believes. See ADR-0045.
    #[expect(clippy::too_many_arguments, reason = "the wire shape, one field per argument")]
    fn checked_agent_report(
        &mut self,
        client: ClientId,
        token: &str,
        source: &str,
        seq: u64,
        identity: &artm_proto::ClaimedIdentity,
        says: &artm_proto::AgentClaim,
        now_ms: u64,
    ) -> Vec<Out> {
        if !self.allows(client, artm_proto::Features::REPORT_RULES) {
            return self.fail(
                client,
                ErrorCode::FeatureNotNegotiated,
                "this connection did not negotiate REPORT_RULES, so the daemon will not record \
                 what it reports",
            );
        }
        // The answer is an `AgentList`, which rides `AGENT_STATE`: a reporter
        // that cannot be answered must be told so rather than left waiting on a
        // message the delivery filter dropped.
        if !self.allows(client, artm_proto::Features::AGENT_STATE) {
            return self.fail(
                client,
                ErrorCode::FeatureNotNegotiated,
                "this connection negotiated REPORT_RULES but not AGENT_STATE, so the daemon \
                 could not answer a report with the agent it recorded",
            );
        }
        let (session, pane, existing) = match self.resolve_agent_pane(token) {
            Ok(v) => v,
            Err((code, text)) => return self.fail(client, code, text),
        };
        if let Some((code, text)) = self.identity_conflict(session, pane, existing, identity) {
            return self.fail(client, code, text);
        }

        let report = match says {
            artm_proto::AgentClaim::State(report) => Some(report),
            artm_proto::AgentClaim::Release => None,
        };
        // Whether this reporter may name a state at all, which is a fact about
        // the `[[harness]]` entry artm started and never about the message.
        let refusal = report.and_then(|_| self.state_not_this_reporters_to_assert(existing));

        let (run, mut out) = self.adopt_or_find_run(session, pane, existing, report, now_ms);

        // The window, after every refusal that produces a sentence and before
        // anything is applied.
        if let Some(highest) = self.runs.get(run).and_then(|r| r.reporters.get(source).copied())
            && seq <= highest
        {
            let text = format!(
                "report {seq} from source {source:?} is not newer than {highest}, which this \
                 daemon has already applied for run {run}, so it was dropped; a reporter whose \
                 counter restarted resumes above {highest} or speaks under a source of its own"
            );
            out.extend(self.fail(client, ErrorCode::Refused, text));
            return out;
        }
        if let Some(r) = self.runs.get_mut(run) {
            r.reporters.insert(source.to_owned(), seq);
        }

        if let Some(report) = report {
            if let Some(r) = self.runs.get_mut(run) {
                if let Some(label) = &report.label {
                    r.label = Some(label.clone());
                }
                // The note is the reporter's whichever tier it is in: naming
                // the run is what the identity tier is *for*, so a refused
                // state must not take the label and the note down with it.
                r.question = report.note.clone();
            }
            if let Some((code, text)) = refusal {
                out.extend(self.fail(client, code, text));
                return out;
            }
            out.extend(self.change_state(
                run,
                report.state,
                report.confidence,
                Reason::HarnessReported { detail: report.note.clone() },
                now_ms,
            ));
        } else {
            out.extend(self.release_run(run, source, now_ms));
        }
        out.extend(self.reply_with_agent(client, run));
        out
    }

    /// Whether a claimed identity contradicts the one artm has by construction.
    ///
    /// artm **launched** the agent, so the pid it forked and the `[[harness]]`
    /// entry it started are facts and not readings — strictly better evidence
    /// than any claim a reporter can make about itself. A contradiction is
    /// therefore refused with **both** named, because the useful half of the
    /// sentence is the one the reporter did not write: a shim that believes it
    /// speaks for `claude` and is in fact in `codex`'s pane learns which pane
    /// it is in, which is the thing it got wrong.
    ///
    /// A claim artm cannot check is neither believed nor refused. A pane
    /// somebody started by hand has no harness name in this daemon, so there
    /// is nothing for a claim to contradict — and adopting the claim would make
    /// `AgentSummary::harness` mean two different things, a name artm knows and
    /// a name artm was told, in one field with no way to tell them apart.
    fn identity_conflict(
        &self,
        session: SessionId,
        pane: PaneId,
        existing: Option<RunId>,
        identity: &artm_proto::ClaimedIdentity,
    ) -> Option<(ErrorCode, String)> {
        let known_harness = existing.and_then(|r| self.runs.get(r)).and_then(|r| r.harness.clone());
        if let (Some(claimed), Some(known)) =
            (identity.harness.as_deref(), known_harness.as_deref())
            && claimed != known
        {
            return Some((
                ErrorCode::Refused,
                format!(
                    "this report says it speaks for harness {claimed:?}, and pane {pane} of \
                     session {session} is running harness {known:?}, which artm started itself; \
                     the state was not recorded"
                ),
            ));
        }
        let known_pid = self
            .reg
            .get(session)
            .and_then(|s| s.panes.get(pane))
            .and_then(|p| p.pty)
            .and_then(|h| self.sup.pid(h));
        if let (Some(claimed), Some(known)) = (identity.pid, known_pid)
            && u64::from(claimed) != u64::try_from(known).unwrap_or(u64::MAX)
        {
            return Some((
                ErrorCode::Refused,
                format!(
                    "this report says it speaks for pid {claimed}, and pane {pane} of session \
                     {session} holds pid {known}, which artm forked itself; the state was not \
                     recorded"
                ),
            ));
        }
        None
    }

    /// Why a state from this reporter is not its to assert, if it is not.
    ///
    /// The tier is declared where the harness is declared, so a reporter speaking
    /// for a harness artm did not start has none and may say anything — artm
    /// has no configuration to consult and inventing a restriction from the
    /// pane's title would be the guess ADR-0036 forbids.
    fn state_not_this_reporters_to_assert(
        &self,
        existing: Option<RunId>,
    ) -> Option<(ErrorCode, String)> {
        let harness = existing.and_then(|r| self.runs.get(r)).and_then(|r| r.harness.clone())?;
        let spec = self.cfg.config.harness.iter().find(|h| h.name == harness)?;
        if spec.may_assert_state() {
            return None;
        }
        Some((
            ErrorCode::Refused,
            format!(
                "harness {harness:?} is configured `asserts = \"identity\"`, so a reporter \
                 speaking for it may name the run and never its state; the label and the note \
                 were kept and the state was not"
            ),
        ))
    }

    /// Hand a run back to whatever this daemon itself knows.
    ///
    /// Which, while the pane's child is alive, is **nothing**: the state goes
    /// to `TaskState::Unknown` with `Reason::HarnessReported { detail: None }`
    /// — a harness said so, and what it said was nothing. No new `Reason`
    /// variant, deliberately. A `Reason` rides `RunEvent::StateChanged`, which
    /// is gated on `EVENTS` and not on `REPORT_RULES`, so a tag minted for a
    /// release would reach a client that negotiated the event stream and
    /// nothing else, and fail that one event rather than be skipped.
    ///
    /// `Confidence::Certain`, which reads oddly beside `Unknown` and is right:
    /// artm is certain it has no channel to this agent's state any more. That
    /// is the case `TaskState::Unknown`'s own documentation keeps it alive
    /// for, and `Reason::FramingLost` is its sibling.
    ///
    /// The window for this source is cleared, because the reporter that owned
    /// it has said it is gone. It is also the one way back for a reporter whose
    /// counter restarted, and the only one it can take on its own: a release
    /// that was itself stale was dropped above, so the escape cannot be
    /// replayed.
    fn release_run(&mut self, run: RunId, source: &str, now_ms: u64) -> Vec<Out> {
        if let Some(r) = self.runs.get_mut(run) {
            r.reporters.remove(source);
            r.question = None;
        }
        self.change_state(
            run,
            TaskState::Unknown,
            Confidence::Certain,
            Reason::HarnessReported { detail: None },
            now_ms,
        )
    }

    /// Answer a client with one agent, as this daemon now has it.
    fn reply_with_agent(&self, client: ClientId, run: RunId) -> Vec<Out> {
        let agents: Vec<artm_proto::AgentSummary> =
            self.agents().into_iter().filter(|a| a.run == run).collect();
        self.reply(client, DaemonMsg::AgentList(agents))
    }

    /// Whether this client negotiated a feature.
    ///
    /// For the handful of requests whose *answer* rides a bit: the delivery
    /// filter would drop that answer, which is correct and silent, so the
    /// request is refused with a sentence instead.
    fn allows(&self, client: ClientId, feature: artm_proto::Features) -> bool {
        self.clients.get(client).is_some_and(|c| c.negotiated.allows(feature))
    }

    /// What every agent last said about its state, and since when: the two
    /// facts a `StateChanged` carries that `AgentSummary` cannot, for a client
    /// that attached after the event went by.
    fn agent_notes(&self) -> Vec<artm_proto::AgentNote> {
        self.runs
            .iter()
            .map(|r| artm_proto::AgentNote {
                run: r.id,
                state_since_ms: r.state_since_ms,
                note: r.question.clone().filter(|q| !q.trim().is_empty()),
            })
            .collect()
    }

    /// Every agent this daemon knows of, in every session.
    ///
    /// Every session on purpose: a client draws a tree of projects and their
    /// agents, and a `RunEvent` names a run and a pane but never the session
    /// they are in, so this is the only way to attribute one.
    fn agents(&self) -> Vec<artm_proto::AgentSummary> {
        self.runs
            .iter()
            .map(|r| artm_proto::AgentSummary {
                session: r.session,
                pane: r.pane,
                run: r.id,
                label: r.label.clone(),
                harness: r.harness.clone(),
                state: r.state,
                confidence: Confidence::Certain,
                exit_code: r.exit_code,
                worktree: r.worktree,
            })
            .collect()
    }

    fn run_control(
        &mut self,
        client: ClientId,
        run: RunId,
        action: &RunAction,
        now_ms: u64,
    ) -> Vec<Out> {
        let Some(record) = self.runs.get_mut(run) else {
            return self.fail(client, ErrorCode::NotFound, format!("no run {run}"));
        };
        match action {
            RunAction::SetLabel { label } => {
                record.label = Some(label.clone());
                Vec::new()
            }
            // Every agent is a child process in a pane, so stopping one is
            // signalling it — the same thing typing `^C` into its view does.
            // There is no channel to a turn loop any more, because the turn
            // loop is in the agent's own process and signals are how processes
            // are told things.
            RunAction::Interrupt | RunAction::Kill => {
                let (session, pane) = (record.session, record.pane);
                self.signal_pane(client, run, session, pane, action, now_ms)
            }
            RunAction::Restart => self.restart_run(client, run, now_ms),
        }
    }

    /// End a run and start the same harness again in the same pane.
    ///
    /// Three refusals before anything is signalled, each naming the thing that
    /// is missing rather than the thing that failed:
    ///
    /// 1. **The licence.** `RUN_RESTART` is what keeps a peer that cannot
    ///    decode the tag from ever receiving one, and `HARNESS_SPAWN` is what
    ///    licenses running a command out of this daemon's own configuration. A
    ///    restart needs both, because it is both — and a deployment that
    ///    withheld `HARNESS_SPAWN` to start nothing must not be made to start
    ///    something by a different message asking.
    /// 2. **The command.** An agent artm did not start carries no `[[harness]]`
    ///    name ([`RunRecord::harness`] is `None`), so there is no argv to run
    ///    again. Inventing one — re-running the pane's shell, say — would be
    ///    the kind of guess this tree deleted a classifier to be rid of.
    /// 3. **The entry.** The named harness may have been edited out of the
    ///    configuration since the run started, and the refusal lists what is
    ///    configured now, the way [`Self::spawn_harness`]'s does.
    ///
    /// What is *not* new on the way back: the pane, the label and the worktree.
    /// What is new: the [`RunId`], because this is a second run and a run id is
    /// never reused.
    fn restart_run(&mut self, client: ClientId, run: RunId, now_ms: u64) -> Vec<Out> {
        if !self.allows(client, artm_proto::Features::RUN_RESTART) {
            return self.fail(
                client,
                ErrorCode::FeatureNotNegotiated,
                "this connection did not negotiate RUN_RESTART, so it cannot ask for one: the \
                 restart rung is newer than the RunControl message that carries it",
            );
        }
        if !self.allows(client, artm_proto::Features::HARNESS_SPAWN) {
            return self.fail(
                client,
                ErrorCode::FeatureNotNegotiated,
                "this connection did not negotiate HARNESS_SPAWN, so the daemon will not start a \
                 harness for it — and a restart starts one, out of this daemon's own \
                 `[[harness]]` configuration, exactly as a spawn does",
            );
        }
        let Some(record) = self.runs.get(run) else {
            return self.fail(client, ErrorCode::NotFound, format!("no run {run}"));
        };
        let (session, pane, label, worktree, options) = (
            record.session,
            record.pane,
            record.label.clone(),
            record.worktree,
            record.options.clone(),
        );
        let Some(harness) = record.harness.clone() else {
            return self.fail(
                client,
                ErrorCode::Refused,
                format!(
                    "run {run} cannot be restarted: artm did not start it — it reported itself \
                     into a pane somebody else filled — so there is no `[[harness]]` entry naming \
                     the command to run again. Start it with `artm agent spawn <harness>` and \
                     that run restarts."
                ),
            );
        };
        if !self.cfg.config.harness.iter().any(|h| h.name == harness) {
            let known: Vec<&str> =
                self.cfg.config.harness.iter().map(|h| h.name.as_str()).collect();
            return self.fail(
                client,
                ErrorCode::NotFound,
                if known.is_empty() {
                    format!(
                        "run {run} came from harness {harness:?}, which this daemon no longer has \
                         configured — it has none at all. See `[[harness]]` in artm-config's SPEC."
                    )
                } else {
                    format!(
                        "run {run} came from harness {harness:?}, which this daemon no longer has \
                         configured; it has {}",
                        known.join(", ")
                    )
                },
            );
        }
        if self.reg.get(session).and_then(|s| s.panes.get(pane)).is_none() {
            return self.resume_lost_run(client, run, &harness, label.as_deref(), &options, now_ms);
        }

        // One per pane: asking twice while the first kill is still in flight is
        // the same request, not two.
        self.pending_restarts.retain(|r| r.pane != pane);
        self.pending_restarts.push(PendingRestart {
            session,
            pane,
            harness,
            options,
            label,
            worktree,
            previous: run,
        });

        let alive = self.reg.get(session).and_then(|s| s.panes.get(pane)).and_then(|p| p.pty);
        let Some(handle) = alive else {
            // Nothing to wait for: the agent is already gone, so the
            // replacement starts on this message rather than on an exit that
            // has already happened. This is also the path a restart of a failed
            // run takes, which is the common one — a restart is usually what
            // you press *because* the agent died.
            let mut out = self.conclude_restarted(run, now_ms);
            out.extend(self.apply_pending_restart(pane, now_ms));
            let replacement = self.runs.by_pane(pane).map_or(run, |r| r.id);
            out.extend(self.reply_with_agent(client, replacement));
            return out;
        };
        if let Err(e) = self.sup.signal(handle, Signal::Term) {
            self.pending_restarts.retain(|r| r.pane != pane);
            return self.fail(client, ErrorCode::Internal, e.to_string());
        }
        // Concluded now rather than on the exit, for the reason `signal_pane`
        // concludes a `Kill` now: the decision was taken here, and a client
        // watching the roster should see the old run end when it was ended.
        let mut out = self.conclude_restarted(run, now_ms);
        // An answer to the asker, because `artm agent restart` waits for one:
        // the run as it now stands, ended. Its replacement starts when the old
        // child is reaped, and arrives on the event stream.
        out.extend(self.reply_with_agent(client, run));
        out
    }

    /// `R` on a run whose pane is gone: carry its conversation on in a new
    /// pane, rather than refusing for want of the old one.
    ///
    /// The case this exists for is a daemon restart. Panes do not survive the
    /// process that owned their ptys, so every run that was live comes back
    /// `Orphaned` with a pane that resolves to nothing — and its transcript is
    /// still on disk, in the directory this daemon named for it. So the same
    /// harness is started in a new pane, pointed at that directory through
    /// [`artm_proto::RUN_DIR_ENV`], and an agent that finds a transcript there
    /// resumes it (ADR-0040). It is a new run with a new id, as every restart
    /// is.
    ///
    /// **Offered, never done unasked.** A daemon that respawned every lost
    /// agent on start would spend money on a machine that has just booted; the
    /// orphan note names this key, and the person presses it.
    ///
    /// Where it comes back is the session the asking client is attached to,
    /// else the most recently active one (`artm agent restart` is attached to
    /// nothing): the run's own session did not survive either, and a pane
    /// needs one.
    fn resume_lost_run(
        &mut self,
        client: ClientId,
        run: RunId,
        harness: &str,
        label: Option<&str>,
        options: &[(String, String)],
        now_ms: u64,
    ) -> Vec<Out> {
        let dir = self.runs.get(run).and_then(|r| r.run_dir.clone());
        let Some(dir) = dir.filter(|d| artm_run::transcript_path(d).exists()) else {
            return self.fail(
                client,
                ErrorCode::NotFound,
                format!(
                    "run {run}'s pane is gone and it left no transcript this daemon can find, so \
                     there is nothing to carry on. `artm-agent --list-resumable` lists what an \
                     agent wrote on this machine."
                ),
            );
        };
        // One agent per conversation: two appending to one transcript would
        // interleave two runs into a file that then restores as neither.
        if let Some(other) =
            self.runs.iter().find(|r| !r.is_over() && r.run_dir.as_deref() == Some(dir.as_path()))
        {
            return self.fail(
                client,
                ErrorCode::Refused,
                format!("run {run} is already being carried on, as run {}", other.id),
            );
        }
        let target = self
            .clients
            .get(client)
            .and_then(|c| c.attached)
            .filter(|s| self.reg.get(*s).is_some())
            .or_else(|| self.reg.most_recent());
        let Some(target) = target else {
            return self.fail(
                client,
                ErrorCode::Refused,
                format!(
                    "run {run}'s pane is gone, so it comes back in a new one, and this daemon has \
                     no session to put it in: `artm new` makes one"
                ),
            );
        };
        let Some(spec) = self.cfg.config.harness.iter().find(|h| h.name == harness).cloned() else {
            return self.fail(client, ErrorCode::NotFound, format!("no harness named {harness:?}"));
        };
        let Some(s) = self.reg.get(target) else {
            return self.fail(client, ErrorCode::NotFound, format!("no session {target}"));
        };
        let (cwd, size) =
            (s.cwd.clone(), s.panes.values().next().map_or(Size::new(80, 24), |p| p.grid.size()));
        tracing::info!(%run, dir = %dir.display(), "a lost run is carried on in a new pane");
        self.launch_harness(Launch {
            client,
            session: target,
            spec: &spec,
            label,
            // A resumed run already has its objective in its transcript.
            task: None,
            // The same model at the same effort as the run it carries on.
            options,
            cwd: &cwd,
            size,
            worktree: None,
            run_dir: Some(dir),
            now_ms,
        })
    }

    /// End the run a restart is replacing, if it has not ended already.
    fn conclude_restarted(&mut self, run: RunId, now_ms: u64) -> Vec<Out> {
        if self.runs.get(run).is_some_and(RunRecord::is_over) {
            return Vec::new();
        }
        self.conclude_run(
            run,
            TaskState::Killed,
            "the run was restarted",
            None,
            OutcomeClass::UserAbort,
            now_ms,
        )
    }

    /// Fork the replacement into the pane the old agent has just left.
    ///
    /// Everything here is deliberately [`Self::spawn_harness`]'s tail and not
    /// its head: no worktree is made, no pane is created and the session's
    /// focus does not move. The one thing that *is* repeated is the cgroup
    /// leaf, because a leaf is named after a run and this is a new run — the
    /// old leaf was reclaimed when its process died.
    ///
    /// A failure to fork leaves the pane empty with its exit intact, which is
    /// what the user already had, and says so on the event stream rather than
    /// to the client that asked: by the time this runs, the `RunControl` has
    /// long since been answered.
    fn apply_pending_restart(&mut self, pane: PaneId, now_ms: u64) -> Vec<Out> {
        let Some(i) = self.pending_restarts.iter().position(|r| r.pane == pane) else {
            return Vec::new();
        };
        let pending = self.pending_restarts.remove(i);
        let Some(spec) =
            self.cfg.config.harness.iter().find(|h| h.name == pending.harness).cloned()
        else {
            tracing::warn!(
                harness = %pending.harness,
                previous = %pending.previous,
                "the harness was removed from the configuration before the restart could run"
            );
            return Vec::new();
        };
        let Some(s) = self.reg.get(pending.session) else { return Vec::new() };
        let Some(p) = s.panes.get(pane) else { return Vec::new() };
        let (cwd, size) = (p.cwd.clone(), p.grid.size());

        let run = match self.mint_run() {
            Ok(run) => run,
            Err(e) => {
                tracing::warn!(error = %e, "the restart was abandoned");
                return Vec::new();
            }
        };
        let bounds = crate::cgroup::Bounds::from_config(&self.cfg.config.run);
        let leaf = match self.cgroups.open(run, &bounds) {
            Ok(dir) => Some(dir),
            Err(unbounded) => {
                if self.cfg.config.run.has_explicit_bounds() {
                    tracing::warn!(
                        run = %run,
                        reason = %unbounded,
                        "the restart was abandoned: the bounds in `[run]` cannot be applied here"
                    );
                    return Vec::new();
                }
                tracing::warn!(run = %run, reason = %unbounded, "this run is not bounded by a cgroup");
                None
            }
        };

        // The options the replaced run had, checked again: a reload may have
        // taken one away, and then the restart is abandoned in the log rather
        // than run with a value the configuration no longer allows.
        let argv: Vec<std::ffi::OsString> = match spec.argv_with(None, &pending.options) {
            Ok(argv) => argv.into_iter().map(std::convert::Into::into).collect(),
            Err(e) => {
                self.cgroups.reclaim(run);
                tracing::warn!(harness = %spec.name, error = %e, "the restart was abandoned");
                return Vec::new();
            }
        };
        // A directory of its own: a restart in place is a fresh run, and the
        // conversation it replaces stays where it was written.
        let run_dir = self.run_dir_for(run);
        let mut env: Vec<(String, String)> =
            spec.env.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        env.push((artm_proto::RUN_DIR_ENV.to_owned(), run_dir.display().to_string()));
        let spawned = self.spawn_program(Spawn {
            session: pending.session,
            pane,
            size,
            cwd: &cwd,
            argv: &argv,
            env: &env,
            cgroup: leaf.as_deref(),
        });
        if let Err(e) = spawned {
            self.cgroups.reclaim(run);
            tracing::warn!(harness = %spec.name, error = %e, "the restarted harness did not start");
            return Vec::new();
        }
        // The pane is live again, so the exit that brought us here is no longer
        // the truth about it. A stale `exited` is what a client draws a dead
        // agent from.
        if let Some(s) = self.reg.get_mut(pending.session)
            && let Some(p) = s.pane_mut(pane)
        {
            p.exit = None;
            p.run = Some(run);
            p.dirty = true;
        }
        self.runs.insert(RunRecord {
            id: run,
            session: pending.session,
            pane,
            label: pending.label.clone(),
            harness: Some(spec.name.clone()),
            options: pending.options.clone(),
            run_dir: Some(run_dir),
            worktree: pending.worktree,
            state: TaskState::Starting,
            started_ms: now_ms,
            state_since_ms: now_ms,
            question: None,
            tokens: None,
            summary: None,
            stop_reason: None,
            exit_code: None,
            outcome: None,
            peak_memory: None,
            peak_pids: None,
            reporters: BTreeMap::new(),
            detected: None,
        });
        tracing::info!(%run, previous = %pending.previous, harness = %spec.name, "a run was restarted");
        let mut out = self.publish(
            Payload::Run(RunEvent::Started {
                run,
                pane,
                label: pending.label,
                worktree: pending.worktree,
            }),
            now_ms,
        );
        // The pane stopped being an exited one, which is geometry a client draws
        // differently; focus is deliberately left where it was.
        out.extend(self.rebuilt(pending.session, now_ms));
        out
    }

    /// Report what a run would use, and optionally prove it works.
    ///
    /// The daemon answers this rather than the client because every part of the
    /// answer is a fact about *this process*: the credential is resolved in the
    /// daemon's environment — one of its environment variables, a file it can
    /// read, a command it can run — and whether runs are enabled at all is the
    /// daemon's own startup flag. A client that resolved a credential locally
    /// would be answering a question nobody asked.
    ///
    /// The credential is resolved on this thread, which is the same thing
    /// `launch.rs` does before forking a run: a `command` source runs a
    /// password manager, and a daemon with one configured already pays that
    /// cost per run. It is worth knowing that a hanging credential command
    /// hangs the daemon, and it is not this function that should fix it.
    fn check_provider(&mut self, client: ClientId, probe: bool) -> Vec<Out> {
        // Said out loud rather than left to `deliver`, which would drop the
        // answer and leave the client waiting for a reply that is never
        // coming. An `Error` rides no feature bit, so this one always arrives.
        let negotiated = self
            .clients
            .get(client)
            .is_some_and(|c| c.negotiated.allows(artm_proto::Features::PROVIDER_CHECK));
        if !negotiated {
            return self.fail(
                client,
                ErrorCode::FeatureNotNegotiated,
                "this connection did not negotiate PROVIDER_CHECK, so the daemon cannot answer                  with a ProviderStatus: the client would mis-decode it rather than ignore it",
            );
        }
        let provider = &self.cfg.config.provider;
        // Through the same function `launch.rs` calls, so the endpoint and the
        // effort reported here cannot drift from the ones a turn would use. It
        // also parses the model id, and a model this build does not know is a
        // configuration error the user wants to hear from this verb above all
        // others — `artm-config` only warns about it at load.
        let anthropic = match artm_run::settings::anthropic_config(provider) {
            Ok(c) => c,
            Err(e) => return self.fail(client, ErrorCode::InvalidRequest, e.to_string()),
        };
        let mut status = artm_proto::ProviderStatus {
            kind: provider.kind.name().to_owned(),
            model: anthropic.model.id().to_owned(),
            effort: anthropic.effort().as_str().to_owned(),
            endpoint: anthropic.base_url.clone(),
            credential_source: provider.credential.describe(),
            credential: None,
            credential_error: None,
            // Starting an agent needs no provider in this process — the agent
            // brings its own. What this says is whether *this* daemon could
            // answer the probe below at all.
            provider_reachable: self.prober.reachable(),
            probe: None,
        };

        let credential = match artm_run::resolve_credential(&provider.credential) {
            Ok(c) => {
                status.credential = Some(c.describe());
                Some(c)
            }
            Err(e) => {
                status.credential_error = Some(e.to_string());
                None
            }
        };

        // A probe with no credential is not attempted. It would be one
        // guaranteed 401 whose message says nothing the line above does not
        // already say.
        if let (true, Some(credential)) = (probe, credential) {
            match self.prober.probe(client, status.clone(), credential) {
                // The answer arrives on the deferred channel, so nothing goes
                // out now: the client sees exactly one reply either way.
                Ok(()) => return Vec::new(),
                Err(e) => {
                    status.probe = Some(artm_proto::ProbeReport {
                        verdict: artm_proto::ProbeVerdict::Unreachable,
                        detail: e.to_string(),
                        latency_ms: 0,
                    });
                }
            }
        }
        self.reply(client, DaemonMsg::ProviderStatus(Box::new(status)))
    }

    fn change_state(
        &mut self,
        run: RunId,
        to: TaskState,
        confidence: Confidence,
        reason: Reason,
        now_ms: u64,
    ) -> Vec<Out> {
        let Some(ev) = self.runs.change_state(run, to, confidence, reason, now_ms) else {
            return Vec::new();
        };
        // Before the publish, because the publish moves `ev`, and queued rather
        // than run because a `notify-send` on this thread is the thirty-second
        // stall `crate::hooks` exists to avoid.
        self.queue_notification(&ev, now_ms);
        let mut out = self.publish(Payload::Run(ev), now_ms);
        out.extend(self.settle_waits(now_ms));
        out
    }

    /// End a run: its state, its record, its event, and anybody waiting on it.
    fn conclude_run(
        &mut self,
        run: RunId,
        state: TaskState,
        reason: &str,
        code: Option<i32>,
        outcome: OutcomeClass,
        now_ms: u64,
    ) -> Vec<Out> {
        let started = self.runs.get(run).map_or(now_ms, |r| r.started_ms);
        if let Some(r) = self.runs.get_mut(run) {
            r.exit_code = code;
            r.outcome = Some(outcome);
            if state != TaskState::Finished {
                r.stop_reason = Some(reason.to_owned());
            }
        }
        let mut out = Vec::new();
        if let Some(ev) = self.runs.change_state(
            run,
            state,
            Confidence::Certain,
            Reason::Exited { code, signal: None },
            now_ms,
        ) {
            out.extend(self.publish(Payload::Run(ev), now_ms));
        }
        out.extend(self.publish(
            Payload::Run(RunEvent::Finished {
                run,
                code,
                signal: None,
                outcome,
                duration_ms: now_ms.saturating_sub(started),
                // Not asked: answering it means two independent reads of git
                // state, and `artm-worktree` refuses to guess. A run whose
                // worktree the daemon did not create has none to be dirty.
                worktree_dirty: false,
            }),
            now_ms,
        ));
        out.extend(self.settle_waits(now_ms));
        out
    }

    // ---- waits ----

    fn wait(
        &mut self,
        client: ClientId,
        run: Option<RunId>,
        label: Option<&str>,
        state: Option<TaskState>,
        timeout_ms: Option<u64>,
        now_ms: u64,
    ) -> Vec<Out> {
        if run.is_none() && label.is_none() {
            return self.fail(
                client,
                ErrorCode::InvalidRequest,
                "a wait needs a run id or a label to name what it is waiting for",
            );
        }
        let waiting = Waiting {
            client,
            run,
            label: label.map(ToOwned::to_owned),
            state,
            deadline_ms: timeout_ms.map(|t| now_ms.saturating_add(t)),
        };
        // Already satisfied is the common case for a script that polls, and
        // answering it now rather than on the next tick is what makes
        // `artm wait` usable in a loop.
        if let Some(out) = self.satisfy(&waiting) {
            return vec![out];
        }
        self.waits.push(waiting);
        Vec::new()
    }

    /// The `WaitResult` a wait is owed, if it is owed one.
    fn satisfy(&self, w: &Waiting) -> Option<Out> {
        let record = match (w.run, w.label.as_deref()) {
            (Some(run), _) => self.runs.get(run)?,
            (None, Some(label)) => self.runs.by_label(label)?,
            (None, None) => return None,
        };
        let reached = match w.state {
            // No state named: any end of the run will do, which is what
            // `artm wait <run>` with no `--state` means.
            None => {
                matches!(record.state, TaskState::Finished | TaskState::Failed | TaskState::Killed)
            }
            Some(want) => record.state == want,
        };
        if !reached {
            return None;
        }
        Some(Out {
            to: w.client,
            msg: DaemonMsg::WaitResult {
                run: record.id,
                state: record.state,
                code: record.exit_code,
                timed_out: false,
            },
        })
    }

    /// Answer every wait that has been satisfied or has expired.
    fn settle_waits(&mut self, now_ms: u64) -> Vec<Out> {
        let mut out = Vec::new();
        let mut keep = Vec::new();
        for w in std::mem::take(&mut self.waits) {
            if let Some(o) = self.satisfy(&w) {
                out.push(o);
                continue;
            }
            if w.deadline_ms.is_some_and(|d| now_ms >= d) {
                // The run's current state, not a fabricated one: a timed-out
                // wait reports what the run is actually doing, and the client
                // exits 124 because of the flag rather than because of the
                // state.
                let record = match (w.run, w.label.as_deref()) {
                    (Some(run), _) => self.runs.get(run),
                    (None, Some(label)) => self.runs.by_label(label),
                    (None, None) => None,
                };
                let (id, state, code) = record.map_or_else(
                    || (w.run.unwrap_or_else(|| RunId::from_parts(0, 1)), TaskState::Unknown, None),
                    |r| (r.id, r.state, r.exit_code),
                );
                out.push(Out {
                    to: w.client,
                    msg: DaemonMsg::WaitResult { run: id, state, code, timed_out: true },
                });
                continue;
            }
            keep.push(w);
        }
        self.waits = keep;
        out
    }

    // ---- the frame tick ----

    /// One tick: drain the ptys, then send each client at most one frame.
    ///
    /// The whole reason deltas exist is that this is the only place terminal
    /// content reaches a socket. A pane producing 100 MB/s costs sixty deltas a
    /// second here, not 100 MB/s, and that property belongs to `artm-grid` —
    /// the daemon's job is not to defeat it by queueing per write.
    pub fn tick(&mut self, now_ms: u64) -> Vec<Out> {
        // Before anything reads a pane: the ladder a closing pane started is
        // only `SIGHUP` until something advances it, and this tick is the only
        // thing that does. At 60 Hz it polls finer than the ladder's graces,
        // which is what makes the grace a grace and not a deadline the daemon
        // sleeps through.
        self.sup.escalate_kills(std::time::Instant::now());
        self.reclaim_due_cgroups(now_ms);
        self.restore_nudged_winsizes(now_ms);
        self.poll_worktrees(now_ms);
        let mut out = self.poll_foreground(now_ms);
        out.extend(self.apply_pending_sizes(now_ms));
        out.extend(self.drain_ptys(now_ms));
        out.extend(self.frame(now_ms));
        out.extend(self.flush_events(now_ms));
        out.extend(self.settle_waits(now_ms));
        self.deliver(out)
    }

    /// Read what the children have written, and reap the ones that are gone.
    ///
    /// Each pane is read until its pty would block, up to
    /// [`PTY_TICK_BUDGET`] bytes. Not until the first short read: a pty master
    /// hands over about 4 KiB per read whatever the buffer, so "shorter than
    /// my buffer" never meant "nothing more is waiting" — it capped every pane
    /// at one read per tick and, worse, left a dying child's output in the pty
    /// when the reap below closed it. The budget is what keeps one pane that
    /// writes without pause from starving the others and the frame.
    ///
    /// A child that has been reaped is then drained to EOF — bounded by
    /// [`PTY_EXIT_DRAIN`] — **before** [`Self::pane_exited`] closes its pty,
    /// because what a process prints just before it exits (the compiler
    /// error, the test summary) is exactly the output somebody is waiting for.
    fn drain_ptys(&mut self, now_ms: u64) -> Vec<Out> {
        let mut buf = vec![0u8; 64 * 1024];
        let panes: Vec<(SessionId, PaneId, artm_pty::PtyHandle)> = self
            .reg
            .iter()
            .flat_map(|(sid, s)| {
                s.panes.values().filter_map(move |p| p.pty.map(|h| (sid, p.id, h)))
            })
            .collect();
        let mut out = Vec::new();
        for (session, pane, handle) in panes {
            let mut passthrough: Vec<u8> = Vec::new();
            let ended = self.read_pane(
                (session, pane, handle),
                PTY_TICK_BUDGET,
                &mut buf,
                &mut passthrough,
            );
            let exited = self.sup.reap(handle).ok().flatten();
            if exited.is_some() && !ended {
                // The child is gone; what it wrote is not. Read it before the
                // pty is closed, or it is lost with the descriptor.
                self.read_pane((session, pane, handle), PTY_EXIT_DRAIN, &mut buf, &mut passthrough);
            }
            if !passthrough.is_empty() {
                for c in self.clients.attached_to(session).collect::<Vec<_>>() {
                    if self.clients.get(c).is_some_and(|c| c.passthrough) {
                        out.push(Out {
                            to: c,
                            msg: DaemonMsg::Passthrough { pane, bytes: passthrough.clone() },
                        });
                    }
                }
            }
            if let Some(status) = exited {
                out.extend(self.pane_exited(session, pane, handle, status, now_ms));
            }
        }
        out
    }

    /// Read one pane's pty into its grid until it would block, ends, or
    /// `budget` bytes have gone by. Returns whether it ended — EOF, or the
    /// `EIO` a pty master reports once the last slave descriptor is closed.
    fn read_pane(
        &mut self,
        (session, pane, handle): (SessionId, PaneId, artm_pty::PtyHandle),
        budget: usize,
        buf: &mut [u8],
        passthrough: &mut Vec<u8>,
    ) -> bool {
        let mut read = 0usize;
        while read < budget {
            match self.sup.read(handle, buf) {
                Ok(0) => return true,
                Ok(n) => {
                    read += n;
                    if let Some(s) = self.reg.get_mut(session)
                        && let Some(p) = s.pane_mut(pane)
                    {
                        p.feed(&buf[..n]);
                        if p.passthrough {
                            passthrough.extend_from_slice(&buf[..n]);
                        }
                    }
                }
                Err(e) if e.is_would_block() => return false,
                Err(e) => {
                    tracing::debug!(%pane, error = %e, "a pty read ended");
                    return true;
                }
            }
        }
        false
    }

    fn pane_exited(
        &mut self,
        session: SessionId,
        pane: PaneId,
        handle: artm_pty::PtyHandle,
        status: artm_pty::ExitStatus,
        now_ms: u64,
    ) -> Vec<Out> {
        if let Some(s) = self.reg.get_mut(session)
            && let Some(p) = s.pane_mut(pane)
        {
            if p.exit.is_some() {
                return Vec::new();
            }
            p.exit = Some(status);
            p.pty = None;
            p.dirty = true;
        }
        if let Err(e) = self.sup.close(handle) {
            tracing::debug!(error = %e, "closing a reaped pty");
        }
        self.close_cgroup(pane);
        let mut out = Vec::new();
        for c in self.clients.attached_to(session).collect::<Vec<_>>() {
            out.push(Out {
                to: c,
                msg: DaemonMsg::PaneExit { pane, code: Some(status.shell_code()), signal: None },
            });
        }
        out.extend(self.publish(
            Payload::PaneExited { pane, code: Some(status.shell_code()), signal: None },
            now_ms,
        ));
        // Before the restart, which fills this pane with a new run: the run
        // being concluded is the one whose agent just left it.
        out.extend(self.conclude_exited_run(session, pane, status, now_ms));
        // Last, and after the exit has been told to everybody: a restart is a
        // new agent in a pane that has genuinely just lost one, and a client
        // that was not told about the death would be shown a replacement for
        // something it still thinks is alive.
        out.extend(self.apply_pending_restart(pane, now_ms));
        // After the restart, for the same reason as the session question
        // below: a pane that is about to be refilled is not one to close.
        out.extend(self.close_if_shell(session, pane, now_ms));
        // After the restart, and reading its result: a restart puts a live
        // child back into the pane that just lost one, so a session asked
        // before it would end a pane that is about to be refilled.
        out.extend(self.end_if_spent(session, pane, status, now_ms));
        out
    }

    /// The agent in a run's pane has exited by itself: end its run, and close
    /// its pane if the user is the one who ended it.
    ///
    /// Without this, an agent that quit (`/exit`, `^D ^D`, a crash) left its
    /// run in whatever state it last reported, usually `awaiting_input`, and
    /// its pane on screen with nothing in it that answered.
    ///
    /// - **Exit 0 or 130** is somebody quitting the agent, since the harnesses
    ///   artm starts are chats that do not exit on their own. Like `^D` in a
    ///   shell, that closes the pane. The run record stays, ended, so `R` can
    ///   still carry the conversation on from its run directory.
    /// - **Any other code, or a signal,** is a failure. The pane is kept, since
    ///   its last output is what says what went wrong, and the run goes to the
    ///   inbox.
    ///
    /// A run artm already ended (`Kill`, a restart) is `is_over` by now and is
    /// left alone. So is a detected agent, which [`Self::end_detected`] ends:
    /// its pane's child is the shell it was started from, not the agent.
    fn conclude_exited_run(
        &mut self,
        session: SessionId,
        pane: PaneId,
        status: artm_pty::ExitStatus,
        now_ms: u64,
    ) -> Vec<Out> {
        let Some(run) = self.reg.get(session).and_then(|s| s.pane(pane)).and_then(|p| p.run) else {
            return Vec::new();
        };
        let Some(record) = self.runs.get(run) else { return Vec::new() };
        if record.pane != pane || record.is_over() || record.detected.is_some() {
            return Vec::new();
        }
        let code = status.shell_code();
        if record.state == TaskState::Finished && code == 0 {
            // It already said it was done; the clean exit only confirms it.
            if let Some(r) = self.runs.get_mut(run) {
                r.exit_code = Some(0);
                r.outcome.get_or_insert(OutcomeClass::Success);
            }
            return self.close_quit_run_pane(session, pane, now_ms);
        }
        let (state, outcome, reason) = match (status.code, status.signal) {
            (Some(0), _) | (None, None) => {
                (TaskState::Finished, OutcomeClass::Success, "the agent exited")
            }
            (Some(130), _) => {
                (TaskState::Killed, OutcomeClass::UserAbort, "the agent was interrupted")
            }
            (Some(_), _) => {
                (TaskState::Failed, OutcomeClass::Failure, "the agent exited with an error")
            }
            (None, Some(_)) => {
                (TaskState::Failed, OutcomeClass::Crash, "the agent died on a signal")
            }
        };
        tracing::info!(%session, %pane, %run, code, "a run's agent exited, so the run ends");
        let mut out = self.conclude_run(run, state, reason, Some(code), outcome, now_ms);
        if matches!(status.code, Some(0 | 130)) {
            out.extend(self.close_quit_run_pane(session, pane, now_ms));
        }
        out
    }

    /// Take the pane of an agent somebody quit out of its session.
    ///
    /// A run's pane is in no window's layout (the client shows it by itself),
    /// so it is removed from the registry directly, as [`Self::end_detected`]
    /// does. Attached clients are sent the session without it, and drop its
    /// row when they see its pane gone.
    fn close_quit_run_pane(&mut self, session: SessionId, pane: PaneId, now_ms: u64) -> Vec<Out> {
        let Some(s) = self.reg.get_mut(session) else { return Vec::new() };
        let in_layout = s.windows.iter().any(|w| w.layout.contains(pane));
        let others = s.panes.values().any(|p| p.id != pane);
        if in_layout || !others {
            // A pane in a layout is closed by the layout's rules, and a
            // session's only pane stays for `end_if_spent` to decide on.
            return Vec::new();
        }
        if s.zoomed == Some(pane) {
            s.zoomed = None;
        }
        s.panes.remove(pane);
        tracing::info!(%session, %pane, "an agent was quit, so its pane closes");
        self.epoch = self.epoch.saturating_add(1);
        self.rebuilt(session, now_ms)
    }

    /// Close a plain shell's pane once its shell has exited.
    ///
    /// `exit` or `^D` in a shell means "I am done with this pane", the way it
    /// does in every other multiplexer: leaving the dead pane in the layout —
    /// and its tab in the tab bar, and its row in the sidebar — gave the user a
    /// corpse to close by hand with `x`. So the daemon closes it, through the
    /// same [`artm_session::Session::close_pane`] that `LayoutOp::Close` uses,
    /// and every attached client is sent the rebuilt layout.
    ///
    /// **Not a pane with a run in it.** An agent's pane exits when the agent
    /// finishes, and its scrollback is the output the user is waiting to read;
    /// see [`Self::end_if_spent`] for why that output is held.
    ///
    /// **Not the session's last pane.** `close_pane` refuses the last pane of
    /// the last window, so that pane stays, and [`Self::end_if_spent`] — asked
    /// next — ends the session instead, which is the same outcome by the
    /// session's own rule.
    fn close_if_shell(&mut self, session: SessionId, pane: PaneId, now_ms: u64) -> Vec<Out> {
        let Some(area) = self.area_of(session) else { return Vec::new() };
        let Some(s) = self.reg.get_mut(session) else { return Vec::new() };
        let closable = s.pane(pane).is_some_and(|p| {
            p.kind == PaneKind::Shell && p.run.is_none() && p.pty.is_none() && p.exit.is_some()
        });
        if !closable || !s.close_pane(pane, area) {
            return Vec::new();
        }
        tracing::info!(%session, %pane, "a shell exited, so its pane closes");
        self.epoch = self.epoch.saturating_add(1);
        let mut out = self.apply_size(session, Size::new(area.w, area.h), now_ms);
        out.extend(self.rebuilt(session, now_ms));
        out
    }

    /// End a session whose last pane has exited — unless it is holding output.
    ///
    /// ## The rule
    ///
    /// A session ends itself when **no pane in it has a child and every pane
    /// has an exit**, and it holds instead while any run in it has a finish
    /// nobody has read.
    ///
    /// "Every pane has exited" and not "no panes left": artm keeps an exited
    /// pane in the registry on purpose — that is what
    /// [`DaemonMsg::PaneExit`] names and what reading the final scrollback
    /// reads out of — so a session's panes never reach zero and a rule phrased
    /// that way would never fire at all.
    ///
    /// ## Why a session ends itself
    ///
    /// Typing `exit` in the only shell of a session used to leave a frozen
    /// terminal: the pane exits, the daemon keeps the session, a bare `artm`
    /// reattaches to it, and no key artm serves creates a pane — so the user is
    /// looking at a dead session with nothing to type into. Ending the session
    /// detaches them, and because [`Self::close_session`] sets
    /// `idle_since_ms` when the registry empties, the *daemon* then shuts down
    /// on its idle timer. `exit` in your last shell ending the whole thing is
    /// what a user typing `exit` means, and the daemon going away is part of
    /// the cure rather than a side effect of it.
    ///
    /// ## The hold, and what it costs
    ///
    /// An agent's pane exits **when the agent finishes**. Under the rule alone,
    /// a worktree session holding one finished agent would delete itself, and
    /// its scrollback, at the instant the work completed — destroying exactly
    /// the output the user was waiting for. That is a worse bug than the
    /// freeze, so a spent session is *held* while it is still holding output
    /// nobody has read.
    ///
    /// **The hold is currently coarse, and deliberately so.** The concept it
    /// wants is the client's `RowStatus::Unseen` — `Finished ∧ ¬seen`, the `◆`
    /// glyph for a finish nobody has read — but seen-ness is a fact about a
    /// person in front of a screen and *the daemon does not hold it*: there is
    /// no field for it on [`crate::runs::RunRecord`], no
    /// [`artm_proto::ClientMsg`] that carries it, and one client looking must
    /// not clear another's. So this asks the question the daemon *can* answer
    /// — has this session ever hosted a run at all — which is the same rule
    /// with seen-ness pinned to "never seen". It errs only towards holding, so
    /// it can never delete output; what it cannot yet do is *release*.
    ///
    /// The cost, stated plainly:
    ///
    /// - A session that has ever hosted a run never ends itself, even after its
    ///   output has been read. It is ended with `artm kill`, exactly as today —
    ///   so this is not a regression, it is a cure that does not reach that
    ///   case yet.
    /// - A held session **stays attachable**, which is the entire reason it is
    ///   held: reading the output is the point. It is an ordinary session with
    ///   every pane exited, and attaching to it shows the final scrollback.
    /// - `artm ls` shows a held session as an ordinary row — its panes counted
    ///   (an exited pane is still a pane), `attached` zero, and its run states
    ///   carrying the `✓` of the finish. Nothing marks it as held, because
    ///   saying so would mean a new field on
    ///   [`artm_proto::SessionSummary`], whose fields are positional on the
    ///   wire.
    ///
    /// Releasing a held session the moment its finish is read needs seen-ness
    /// to reach the daemon, which is a wire addition and is not made here.
    fn end_if_spent(
        &mut self,
        session: SessionId,
        pane: PaneId,
        status: artm_pty::ExitStatus,
        now_ms: u64,
    ) -> Vec<Out> {
        let Some(s) = self.reg.get(session) else { return Vec::new() };
        if !s.panes.values().all(|p| p.pty.is_none() && p.exit.is_some()) {
            return Vec::new();
        }
        if let Some(run) = self.unread_finish(session) {
            tracing::info!(
                %session,
                %run,
                "every pane has exited, but the session is held: it is holding a finish \
                 nobody has read"
            );
            return Vec::new();
        }
        tracing::info!(%session, %pane, "the session's last pane exited, so the session ends");
        self.close_session(
            session,
            DetachReason::LastPaneExited { pane, code: Some(status.shell_code()), signal: None },
            None,
            now_ms,
        )
    }

    /// A run in this session whose finish nobody has read, if there is one.
    ///
    /// The one place the hold in [`Self::end_if_spent`] is decided, and the one
    /// line that changes the day seen-ness reaches the daemon: today every run
    /// counts, because a daemon that holds no seen-ness cannot say any finish
    /// has been read. By the time this is asked, every pane in the session has
    /// exited, so a run here is always a run whose agent is gone.
    fn unread_finish(&self, session: SessionId) -> Option<RunId> {
        self.runs.in_session(session).map(|r| r.id).next()
    }

    /// Reclaim the leaves whose grace has run out.
    ///
    /// The one piece of I/O on the tick, and it is bounded by the number of
    /// sessions somebody killed rather than by anything that grows: a leaf is
    /// queued by `kill_session` and removed here, once. The peaks are read
    /// first for the same reason `close_cgroup` reads them first — the
    /// directory is about to stop existing.
    fn reclaim_due_cgroups(&mut self, now_ms: u64) {
        // Leaves already killed whose `rmdir` the kernel refused while it tore
        // them down. Nothing pending is one comparison.
        self.cgroups.retry_pending();
        if self.cgroup_reclaim.is_empty() {
            return;
        }
        let (due, waiting): (Vec<_>, Vec<_>) =
            std::mem::take(&mut self.cgroup_reclaim).into_iter().partition(|(_, at)| *at <= now_ms);
        self.cgroup_reclaim = waiting;
        for (run, _) in due {
            let peaks = self.cgroups.peaks(run);
            if let Some(r) = self.runs.get_mut(run) {
                r.peak_memory = peaks.memory;
                r.peak_pids = peaks.pids;
            }
            self.cgroups.reclaim(run);
        }
    }

    /// Read what a finished run's cgroup observed, then reclaim the leaf.
    ///
    /// In that order, and both at the moment the agent's **process** is gone
    /// rather than when the run reaches a terminal state: `Finished` is not
    /// terminal — answering a finished agent puts it back to work — so a run
    /// whose leaf was reclaimed on `Finished` would come back to a bound that
    /// no longer exists. A process that has exited is not coming back.
    ///
    /// `cgroup.kill` runs even for a clean exit, because what it catches is the
    /// detached job that outlived the agent's shell: `--die-with-parent` covers
    /// the parent exiting, not a child surviving, and this is the half of
    /// ADR-0016's cost that `cgroup.kill` refunds.
    fn close_cgroup(&mut self, pane: PaneId) {
        let Some(run) = self.runs.by_pane(pane).map(|r| r.id) else { return };
        let peaks = self.cgroups.peaks(run);
        if !peaks.is_empty() {
            tracing::info!(
                run = %run,
                peak_memory = ?peaks.memory,
                peak_pids = ?peaks.pids,
                "what the run's cgroup observed"
            );
            if let Some(r) = self.runs.get_mut(run) {
                r.peak_memory = peaks.memory;
                r.peak_pids = peaks.pids;
            }
        }
        self.cgroups.reclaim(run);
    }

    /// One delta batch per session, staged for each attached client, and at
    /// most one frame per client on the wire.
    ///
    /// The delta is still computed **once per pane**: `take_delta` resets the
    /// grid's damage, so computing it per client would hand the second client
    /// an empty delta and leave its screen behind forever. What is per client
    /// is what happens to it afterwards — see [`crate::frames`]. A client whose
    /// render slot is occupied is staged and not sent, which is the whole
    /// mechanism: its ops accumulate against *its* baseline and go out as one
    /// correct delta when the slot frees, rather than being thrown away in
    /// favour of a full grid for the one client that was already too slow to
    /// take a partial one.
    fn frame(&mut self, _now_ms: u64) -> Vec<Out> {
        let sessions: Vec<SessionId> = self.reg.iter().map(|(id, _)| id).collect();
        let mut out = Vec::new();
        for session in sessions {
            if self.clients.attach_count(session) == 0 {
                // Nobody is looking. The grids are still fed — a session
                // survives client exit, which is the reason the daemon exists —
                // but the damage is left to accumulate rather than being
                // diffed for nobody. The next attach sends snapshots anyway.
                continue;
            }
            // Taken once per pane, not once per client: `take_delta` resets the
            // grid's damage, so computing it per client would hand the second
            // client an empty delta and leave its screen behind forever.
            let mut deltas: Vec<(PaneId, GridDelta)> = Vec::new();
            let mut focus = None;
            if let Some(s) = self.reg.get_mut(session) {
                focus = s.focus();
                for p in s.panes.values_mut() {
                    if !p.dirty {
                        continue;
                    }
                    let delta = p.grid.take_delta();
                    p.dirty = false;
                    if !delta.is_empty() {
                        deltas.push((p.id, delta));
                    }
                }
            }
            let clients: Vec<ClientId> = self.clients.attached_to(session).collect();
            if deltas.is_empty()
                && !clients
                    .iter()
                    .any(|c| self.clients.get(*c).is_some_and(|c| c.frames.owes_frame()))
            {
                // Nothing new and nobody behind. An idle session costs a walk
                // of its panes and nothing else.
                continue;
            }
            let Some(focus) = focus else { continue };
            for client in clients {
                let Some(c) = self.clients.get_mut(client) else { continue };
                c.frames.note_focus(focus);
                for (pane, delta) in &deltas {
                    c.frames.stage(*pane, delta);
                }
                if c.render_in_flight {
                    // Coalesced, not resynced. The ops stay against this
                    // client's own baseline and the next frame it is handed is
                    // a correct delta from the last one it really got.
                    tracing::trace!(
                        ?client,
                        "a frame is still in flight; coalescing into the next"
                    );
                    continue;
                }
                let Some((panes, focus)) =
                    c.frames.frame(|pane| self.reg.find_pane(pane).map(|(_, p)| &p.grid))
                else {
                    continue;
                };
                out.push(Out {
                    to: client,
                    msg: DaemonMsg::FrameDelta { epoch: self.epoch, panes, focus },
                });
            }
            // Whatever a client was owed, it gets now that its queue has room.
            out.extend(self.pay_snapshots(session));
        }
        out
    }

    /// Send the snapshots a client is owed after a dropped delta.
    fn pay_snapshots(&mut self, session: SessionId) -> Vec<Out> {
        let mut out = Vec::new();
        for client in self.clients.attached_to(session).collect::<Vec<_>>() {
            let owed = match self.clients.get(client) {
                Some(c) if c.queued_bytes < CLIENT_QUEUE_BUDGET / 2 => c.owes_snapshot.clone(),
                _ => continue,
            };
            if owed.is_empty() {
                continue;
            }
            for pane in &owed {
                if let Some((_, p)) = self.reg.find_pane(*pane) {
                    out.push(Out {
                        to: client,
                        msg: DaemonMsg::Snapshot {
                            pane: *pane,
                            grid: Box::new(p.grid.snapshot(Region::viewport(p.grid.size()))),
                        },
                    });
                }
            }
            if let Some(c) = self.clients.get_mut(client) {
                c.owes_snapshot.clear();
            }
        }
        out
    }

    /// Send each subscriber whatever its coalesce window has collected.
    fn flush_events(&mut self, now_ms: u64) -> Vec<Out> {
        let mut out = Vec::new();
        for (id, c) in self.clients.iter_mut() {
            if c.pending_events.is_empty() || !c.coalesce_elapsed(now_ms) {
                continue;
            }
            let events = std::mem::take(&mut c.pending_events);
            if let Some(last) = events.last() {
                c.last_seq = last.seq;
            }
            c.coalesce_since_ms = now_ms;
            out.push(Out { to: id, msg: DaemonMsg::Events(events) });
        }
        out
    }

    /// The event every subscriber gets first.
    pub fn started(&mut self, now_ms: u64) -> Vec<Out> {
        self.publish(Payload::DaemonStarted { version: crate::DAEMON_VERSION.to_owned() }, now_ms)
    }

    /// Replace the configuration, atomically.
    ///
    /// Whole-value replacement is the atomicity: a reload that got half-way
    /// would be worse than a stale configuration, which is why `Loader::load`
    /// either returns a complete `Loaded` or an error and this takes the
    /// finished value.
    pub fn reload(&mut self, loaded: artm_config::Loaded, now_ms: u64) -> Vec<Out> {
        let socket_changed = loaded.config.daemon.socket != self.cfg.config.daemon.socket;
        let exit_changed = loaded.config.daemon.on_exit != self.cfg.config.daemon.on_exit;
        let mut errors = Vec::new();
        if socket_changed {
            errors.push(
                "daemon.socket changed, which this daemon cannot apply while running; restart it"
                    .to_owned(),
            );
        }
        if exit_changed {
            errors.push(
                "daemon.on_exit changed and will apply from now on, not to children already \
                 running"
                    .to_owned(),
            );
        }
        self.cfg = loaded;
        self.publish(Payload::ConfigReloaded { ok: true, errors }, now_ms)
    }

    /// Record how many bytes a client's socket still has not taken, and whether
    /// a frame of its own is still in flight.
    ///
    /// Reported by the serve loop rather than counted here, because the lanes
    /// live next to the socket. The byte count gates a *snapshot* a client is
    /// owed, so an authoritative frame does not land on top of a backlog; the
    /// flag gates a *delta*, and is the whole of the backpressure policy —
    /// there is no byte threshold above which artm stops sending a client
    /// deltas, because the answer to a slow client is a later delta and not a
    /// bigger message.
    pub fn note_outbound(&mut self, client: ClientId, bytes: usize, render_in_flight: bool) {
        if let Some(c) = self.clients.get_mut(client) {
            c.queued_bytes = bytes;
            c.render_in_flight = render_in_flight;
        }
    }

    /// Adopt a message that has been accepted for sending.
    ///
    /// This is the commit half of commit-on-send, and the reason it is driven
    /// by the transport rather than by whoever built the message: a baseline
    /// that advanced when a frame was *computed* would describe a screen the
    /// client might never be given. Called in queue order, so a snapshot that
    /// follows a delta replaces the baseline the delta advanced, which is what
    /// the client's mirror will do with them.
    pub fn committed(&mut self, client: ClientId, adopt: &Adopt) {
        let Some(c) = self.clients.get_mut(client) else { return };
        match adopt {
            Adopt::Frame(panes) => c.frames.committed(panes),
            Adopt::Snapshot { pane, seq } => c.frames.snapshotted(*pane, *seq),
            Adopt::Nothing => {}
        }
    }

    /// Record that the transport refused a frame outright.
    ///
    /// Deliberately almost nothing: the baseline and the pending ops are
    /// untouched, which *is* the behaviour — the next frame this client is
    /// handed will be a delta from the last one it really has. What is left is
    /// a snapshot owed, because the daemon asks before building a frame and a
    /// refusal therefore means the transport and the state machine disagreed
    /// about what was in flight, which is worth repairing with the truth rather
    /// than reasoning about.
    pub fn frame_refused(&mut self, client: ClientId, panes: &[PaneId]) {
        tracing::warn!(?client, "a frame was refused by a lane that said it was free");
        self.owe_snapshot(client, panes.to_vec());
    }

    /// Record that a client is owed a snapshot of these panes.
    pub fn owe_snapshot(&mut self, client: ClientId, panes: Vec<PaneId>) {
        let Some(c) = self.clients.get_mut(client) else { return };
        for pane in panes {
            if !c.owes_snapshot.contains(&pane) {
                c.owes_snapshot.push(pane);
            }
        }
    }

    /// Report a configuration reload that did not happen.
    ///
    /// A separate entry point from [`Self::reload`] because the two outcomes
    /// are genuinely different: a failed reload changes nothing at all, and the
    /// event has to say so rather than claiming a config that was not applied.
    pub fn reload_failed(&mut self, error: &str, now_ms: u64) -> Vec<Out> {
        let out = self
            .publish(Payload::ConfigReloaded { ok: false, errors: vec![error.to_owned()] }, now_ms);
        self.deliver(out)
    }

    /// What to write to `state.json`.
    #[must_use]
    pub fn state_snapshot(&self, now_ms: u64) -> crate::persist::State {
        let sessions = self
            .reg
            .iter()
            .map(|(id, s)| crate::persist::SessionState {
                id,
                name: s.name.clone(),
                cwd: s.cwd.clone(),
                size: s.panes.values().next().map_or(Size::new(80, 24), |p| p.grid.size()),
                created_ms: s.created_ms,
                last_activity_ms: s.last_activity_ms,
                panes: s
                    .panes
                    .iter()
                    .map(|(pid, p)| crate::persist::PaneState {
                        id: pid,
                        size: p.grid.size(),
                        cwd: p.cwd.clone(),
                        run: p.run,
                    })
                    .collect(),
            })
            .collect();
        let runs = self
            .runs
            .iter()
            .map(|r| crate::persist::RunState {
                id: r.id,
                session: r.session,
                pane: r.pane,
                label: r.label.clone(),
                harness: r.harness.clone(),
                run_dir: r.run_dir.clone(),
                state: r.state,
                started_ms: r.started_ms,
                summary: r.summary.clone(),
                stop_reason: r.stop_reason.clone(),
                exit_code: r.exit_code,
                outcome: r.outcome,
            })
            .collect();
        let worktrees = self
            .worktrees
            .iter()
            .map(|r| crate::persist::WorktreeState {
                id: r.worktree.id,
                path: r.worktree.path.clone(),
                repo: r.repo.clone(),
                branch: r.worktree.branch.clone(),
                from_ref: match &r.worktree.origin {
                    artm_worktree::worktree::Origin::CreatedByArtm { from_ref } => {
                        Some(from_ref.clone())
                    }
                    // Adopted, or the primary repository. `None` is what
                    // distinguishes them on the way back in, and it is why this
                    // is an `Option` rather than an empty string.
                    _ => None,
                },
                created_ms: r.worktree.created_ms,
            })
            .collect();
        crate::persist::State {
            version: crate::persist::STATE_VERSION,
            saved_ms: now_ms,
            sessions,
            runs,
            next_run_slot: self.runs.next_slot(),
            next_pane_slot: self.reg.next_pane_slot(),
            next_session_slot: self.reg.next_session_slot(),
            worktrees,
            next_worktree_slot: self.worktrees.next_slot(),
        }
    }

    /// Adopt what a previous daemon wrote down.
    ///
    /// Run *records* come back and sessions do not, and the asymmetry is not an
    /// omission. A pty is a file descriptor and a child is a process; neither
    /// survives the process that owned them, so a session read back from disk
    /// would have panes with no children. Presenting one as attachable would be
    /// presenting something that cannot work, so the sessions that were lost
    /// are reported as warnings and the runs that were live come back
    /// `Orphaned` — which is the event that exists for exactly this.
    ///
    /// The run id counter is restored too, because a `RunId` in a journal must
    /// never come to mean a different run.
    pub fn restore(
        &mut self,
        state: &crate::persist::State,
        now_ms: u64,
    ) -> (Vec<Out>, Vec<String>) {
        let mut warnings = Vec::new();
        if !state.sessions.is_empty() {
            warnings.push(format!(
                "{} session(s) from the previous daemon did not survive its exit; their panes'                  children were reparented and cannot be re-attached",
                state.sessions.len()
            ));
        }
        self.runs.restore_slot(state.next_run_slot);
        // And the pane counter, for a sharper version of the same reason: a
        // restored run record names the pane it ran in, and a daemon that
        // restarted its pane numbering would have that id denote a pane this
        // daemon creates later. The panes themselves are gone — a pty does not
        // outlive its process — so the id must resolve to nothing, forever.
        if let Err(e) = self.reg.restore_pane_slot(state.next_pane_slot) {
            warnings.push(e.to_string());
        }
        // And the session counter, for the same reason: a restored run names
        // the session it ran in, and a session this daemon creates must never
        // be the one that name resolves to.
        if let Err(e) = self.reg.restore_session_slot(state.next_session_slot) {
            warnings.push(e.to_string());
        }
        // Worktrees come back where sessions do not, and the asymmetry is the
        // same one: a worktree is a directory, and a directory survives the
        // process that made it. A restart that forgot them would leave
        // worktrees artm created and can no longer remove.
        self.worktrees.restore_slot(state.next_worktree_slot);
        for w in &state.worktrees {
            self.worktrees.insert(crate::worktrees::WorktreeRecord::new(
                artm_worktree::Worktree {
                    id: w.id,
                    workspace: WorkspaceId::from_parts(0, 1),
                    path: w.path.clone(),
                    branch: w.branch.clone(),
                    head: String::new(),
                    origin: match &w.from_ref {
                        Some(from_ref) => artm_worktree::worktree::Origin::CreatedByArtm {
                            from_ref: from_ref.clone(),
                        },
                        None => artm_worktree::worktree::Origin::Adopted,
                    },
                    locked: false,
                    created_ms: w.created_ms,
                    // Seen now: this daemon has just read it. The field feeds
                    // the age rail, which applies to automatic pruning only,
                    // and `artm worktree rm` is explicit.
                    last_seen_ms: now_ms,
                    status: None,
                },
                w.repo.clone(),
            ));
        }
        let mut out = Vec::new();
        for r in &state.runs {
            let was_live = r.was_live();
            self.runs.insert(RunRecord {
                id: r.id,
                session: r.session,
                pane: r.pane,
                label: r.label.clone(),
                harness: r.harness.clone(),
                options: Vec::new(),
                run_dir: r.run_dir.clone(),
                worktree: None,
                state: if was_live { TaskState::Killed } else { r.state },
                started_ms: r.started_ms,
                state_since_ms: now_ms,
                question: None,
                tokens: None,
                summary: r.summary.clone(),
                stop_reason: if was_live {
                    Some("the daemon restarted and this run's process is gone".to_owned())
                } else {
                    r.stop_reason.clone()
                },
                exit_code: r.exit_code,
                outcome: r.outcome,
                // A restored run's process is gone, and the leaf it was
                // bounded by belonged to the daemon that died: there is no
                // counter left to read, and reporting the last daemon's number
                // would be an assertion about a process this one never saw.
                peak_memory: None,
                peak_pids: None,
                reporters: BTreeMap::new(),
                detected: None,
            });
            if was_live {
                out.extend(self.publish(Payload::Run(RunEvent::Orphaned { run: r.id }), now_ms));
            }
        }
        (out, warnings)
    }

    /// Whether anything needs the tick to keep running at frame rate.
    ///
    /// A daemon with no live pane and no attached client has nothing to drain
    /// and nothing to draw, so it can sleep much longer than a frame. This is
    /// the mitigation for draining ptys on the tick rather than on an `epoll`
    /// wake: the cost is paid only while there is something to read.
    #[must_use]
    pub fn wants_frames(&self) -> bool {
        self.reg.iter().any(|(_, s)| s.panes.values().any(|p| p.pty.is_some()))
            || self.clients.iter().any(|(_, c)| c.attached.is_some())
    }

    /// Forget all but the most recent `keep` concluded runs.
    ///
    /// Without this the run table — and `state.json`, which is rewritten from
    /// it — grows by one record per agent ever started, forever.
    ///
    /// **What is never pruned.** A run that is live (anything but `Finished`,
    /// `Failed` or `Killed`); a run whose pane still exists, because the pane's
    /// scrollback is what the user is reading and the roster row is how they
    /// reach it; and a run something is still waiting on — a pending restart,
    /// a cgroup leaf not yet reclaimed, or an `artm wait` naming it.
    ///
    /// **What pruning costs, and how it is recovered.** The run directory is
    /// left on disk; only the daemon's record goes. A pruned run can no longer
    /// be carried on with `R` from the roster, because that resolves the
    /// directory through the record, but its transcript is still listed by
    /// `artm-agent --list-resumable` — which is what the refusal for a run with
    /// no record already points at. And because `mint_run` skips any id
    /// whose directory exists, forgetting a record can never let its id, or its
    /// directory, be handed to a new run.
    ///
    /// Returns how many were forgotten.
    pub fn prune_concluded_runs(&mut self, keep: usize) -> usize {
        let mut prunable: Vec<RunId> = self
            .runs
            .iter()
            .filter(|r| {
                matches!(r.state, TaskState::Finished | TaskState::Failed | TaskState::Killed)
            })
            .filter(|r| self.reg.find_pane(r.pane).is_none())
            .filter(|r| !self.pending_restarts.iter().any(|p| p.previous == r.id))
            .filter(|r| !self.cgroup_reclaim.iter().any(|(run, _)| *run == r.id))
            .filter(|r| !self.waits.iter().any(|w| w.run == Some(r.id)))
            .map(|r| r.id)
            .collect();
        if prunable.len() <= keep {
            return 0;
        }
        // Ids are minted in increasing order, so the oldest are first.
        prunable.sort_unstable();
        let excess = prunable.len() - keep;
        for run in prunable.into_iter().take(excess) {
            self.runs.remove(run);
        }
        excess
    }
}

/// The middle of an agent's branch name, `artm/<stem>-<n>`: its label, or the
/// harness's name when it has none.
///
/// A label is free text, so it is reduced to lowercase ASCII letters and
/// digits, with every other run of characters becoming one `-`. That leaves
/// nothing `git check-ref-format` objects to (no `.`, `/`, space, `~`, `^`,
/// `:`, `..` or `.lock`), so a label can never be the reason a spawn fails.
/// Capped at 40 bytes, so a sentence-long label still gives a branch you can
/// type.
fn branch_stem(label: Option<&str>, harness: &str) -> String {
    const MAX: usize = 40;
    fn slug(s: &str) -> String {
        let mut out = String::new();
        for c in s.chars() {
            if c.is_ascii_alphanumeric() {
                out.push(c.to_ascii_lowercase());
            } else if !out.is_empty() && !out.ends_with('-') {
                out.push('-');
            }
        }
        out.truncate(MAX);
        out.trim_end_matches('-').to_owned()
    }
    [label.unwrap_or_default(), harness]
        .into_iter()
        .map(slug)
        .find(|s| !s.is_empty())
        .unwrap_or_else(|| "agent".to_owned())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::provider::RefusingProber;
    use artm_proto::{ClientCaps, Codec, Features, Subscription, TopicSet};
    use artm_pty::{MockSupervisor, Script};

    const SIZE: Size = Size::new(80, 24);

    /// A prober that takes the request and answers later, like the real one.
    ///
    /// It exists to assert the *silence*: a probe that was handed off produces
    /// no synchronous reply, because the answer is owed exactly once and the
    /// deferred channel owes it.
    #[derive(Debug, Default)]
    struct DeferringProber {
        asked: std::rc::Rc<std::cell::RefCell<u32>>,
    }

    impl crate::provider::Prober for DeferringProber {
        fn probe(
            &mut self,
            _to: ClientId,
            _status: artm_proto::ProviderStatus,
            _credential: artm_provider::Credential,
        ) -> Result<()> {
            *self.asked.borrow_mut() += 1;
            Ok(())
        }
    }

    /// A daemon whose provider credential is a file that does not exist.
    ///
    /// The default credential source is `$ANTHROPIC_API_KEY`, and whether that
    /// is set is a property of whoever is running the suite. A path under the
    /// temp directory that nothing created resolves the same way on every
    /// machine, which is the only way these assertions mean anything.
    fn daemon_with_credential(source: artm_config::CredentialSource) -> Daemon {
        let mut cfg = config();
        cfg.config.provider.credential = source;
        Daemon::new(cfg, Box::new(MockSupervisor::new()), Box::new(DeferringProber::default()), 0)
    }

    fn missing_credential() -> artm_config::CredentialSource {
        artm_config::CredentialSource::File {
            path: std::env::temp_dir().join("artm-no-such-credential-file"),
        }
    }

    fn status_of(out: &[Out]) -> artm_proto::ProviderStatus {
        match out {
            [one] => match &one.msg {
                DaemonMsg::ProviderStatus(s) => (**s).clone(),
                other => panic!("expected a ProviderStatus, got {other:?}"),
            },
            other => panic!("expected exactly one reply, got {} of them: {other:?}", other.len()),
        }
    }

    /// A supervisor that records the winsizes it is handed.
    ///
    /// `MockSupervisor` already remembers each pty's size, but a `Daemon` owns
    /// its supervisor as a `Box<dyn PtySupervisor>` and the trait has no way to
    /// ask. The alternative was to assert only on the grids, which are the
    /// daemon's own bookkeeping — and a test that checks the daemon agrees with
    /// itself would pass with the `sup.resize` call deleted, which is exactly
    /// the bug worth catching.
    #[derive(Debug)]
    struct ResizeSpy {
        inner: MockSupervisor,
        seen: std::rc::Rc<std::cell::RefCell<Vec<Size>>>,
    }

    impl PtySupervisor for ResizeSpy {
        fn spawn(&mut self, cfg: &PtyConfig) -> Result<artm_pty::PtyHandle> {
            self.inner.spawn(cfg)
        }
        fn read(&mut self, h: artm_pty::PtyHandle, buf: &mut [u8]) -> Result<usize> {
            self.inner.read(h, buf)
        }
        fn write(&mut self, h: artm_pty::PtyHandle, buf: &[u8]) -> Result<usize> {
            self.inner.write(h, buf)
        }
        fn resize(&mut self, h: artm_pty::PtyHandle, size: Size) -> Result<()> {
            self.seen.borrow_mut().push(size);
            self.inner.resize(h, size)
        }
        fn master_fd(&self, h: artm_pty::PtyHandle) -> Option<std::os::fd::BorrowedFd<'_>> {
            self.inner.master_fd(h)
        }
        fn exit_fd(&self, h: artm_pty::PtyHandle) -> Option<std::os::fd::BorrowedFd<'_>> {
            self.inner.exit_fd(h)
        }
        fn reap(&mut self, h: artm_pty::PtyHandle) -> Result<Option<artm_pty::ExitStatus>> {
            self.inner.reap(h)
        }
        fn signal(&mut self, h: artm_pty::PtyHandle, sig: Signal) -> Result<()> {
            self.inner.signal(h, sig)
        }
        fn kill_tree(&mut self, h: artm_pty::PtyHandle, grace: std::time::Duration) -> Result<()> {
            self.inner.kill_tree(h, grace)
        }
        fn pid(&self, h: artm_pty::PtyHandle) -> Option<i32> {
            self.inner.pid(h)
        }
        fn close(&mut self, h: artm_pty::PtyHandle) -> Result<()> {
            self.inner.close(h)
        }
        fn foreground_pgrp(&self, h: artm_pty::PtyHandle) -> Result<i32> {
            self.inner.foreground_pgrp(h)
        }
        fn signal_pgrp(&mut self, h: artm_pty::PtyHandle, pgid: i32, sig: Signal) -> Result<()> {
            self.inner.signal_pgrp(h, pgid, sig)
        }
        fn watch_pid(&self, pid: i32) -> Result<std::os::fd::OwnedFd> {
            self.inner.watch_pid(pid)
        }
        fn len(&self) -> usize {
            self.inner.len()
        }
    }

    fn config() -> artm_config::Loaded {
        artm_config::Loader::new(artm_config::Paths::rooted(std::path::Path::new(
            "/nonexistent-artmd-config-root",
        )))
        .load()
        .expect("the defaults must load")
    }

    fn daemon_with(sup: MockSupervisor, prober: Box<dyn crate::provider::Prober>) -> Daemon {
        Daemon::new(config(), Box::new(sup), prober, 0)
    }

    fn daemon() -> Daemon {
        let mut sup = MockSupervisor::new();
        // Every pane this daemon spawns gets a shell that says something and
        // then **stays alive**, so a frame has content to carry and the session
        // is still there on the next tick.
        //
        // `Script::stream` and not `Script::say`: a `say` exits as soon as its
        // output has been drained, so every pane of every session this helper
        // made used to die on the first tick. That was invisible until a
        // session began ending itself when its last pane exits — at which point
        // a dozen tests about frames were really tests about a session that had
        // already gone. A shell at a prompt is what these tests mean.
        for _ in 0..8 {
            sup.push_script(Script::stream([b"$ ".to_vec()]));
        }
        daemon_with(sup, Box::new(RefusingProber))
    }

    /// A daemon with nothing in it, for `crate::serve`'s interval test.
    pub(crate) fn idle_daemon() -> Daemon {
        Daemon::new(config(), Box::new(MockSupervisor::new()), Box::new(RefusingProber), 0)
    }

    fn negotiated(features: Features) -> Negotiated {
        Negotiated { features, codec: Codec::Postcard, proto_minor: artm_proto::PROTO_MINOR }
    }

    /// A client with everything negotiated, which is what the real client
    /// offers.
    fn join(d: &mut Daemon) -> ClientId {
        d.admit(negotiated(Features::daemon_default()), "test".into(), 0)
    }

    fn caps() -> ClientCaps {
        ClientCaps { size: SIZE, truecolor: true, sync_output: true, kitty_kbd: false, mouse: true }
    }

    fn create(d: &mut Daemon, client: ClientId, name: &str) -> SessionId {
        let out = d.handle(
            client,
            &ClientMsg::CreateSession {
                name: Some(name.to_owned()),
                cwd: Some("/tmp".to_owned()),
                size: SIZE,
                branch: None,
                from_ref: None,
            },
            10,
        );
        out.iter()
            .find_map(|o| match &o.msg {
                DaemonMsg::Attached { session, .. } => Some(session.summary.id),
                DaemonMsg::Error { text, .. } => panic!("create failed: {text}"),
                _ => None,
            })
            .expect("a create answers with the session it made")
    }

    fn only(out: &[Out], to: ClientId) -> Vec<&DaemonMsg> {
        out.iter().filter(|o| o.to == to).map(|o| &o.msg).collect()
    }

    // ---- starting a harness ----

    /// A `git` that answers however a test needs it to, so both the spawn and
    /// the refusal are reachable without a repository anywhere near them.
    #[derive(Debug, Default)]
    struct ScriptedGit {
        /// What every call answers with when it is not `Ok`.
        refusal: Option<String>,
        added: std::cell::RefCell<Vec<(std::path::PathBuf, String)>>,
    }

    impl ScriptedGit {
        fn refusing(why: &str) -> Self {
            Self { refusal: Some(why.to_owned()), added: std::cell::RefCell::default() }
        }

        fn check(&self) -> Result<()> {
            match &self.refusal {
                Some(why) => Err(artm_core::Error::Unsupported(why.clone())),
                None => Ok(()),
            }
        }
    }

    impl artm_worktree::GitBackend for ScriptedGit {
        fn version(&self) -> Result<String> {
            self.check().map(|()| "git version 2.44.0".to_owned())
        }

        fn list_worktrees(
            &self,
            _repo: &std::path::Path,
        ) -> Result<Vec<(std::path::PathBuf, Option<String>, String)>> {
            self.check().map(|()| Vec::new())
        }

        fn status(&self, _worktree: &std::path::Path) -> Result<artm_worktree::worktree::Status> {
            self.check().map(|()| artm_worktree::worktree::Status::default())
        }

        fn changes(
            &self,
            _worktree: &std::path::Path,
            _base: Option<&str>,
        ) -> Result<artm_worktree::Changes> {
            self.check().map(|()| artm_worktree::Changes::default())
        }

        fn add_worktree(
            &self,
            _repo: &std::path::Path,
            path: &std::path::Path,
            branch: &str,
            _from: Option<&str>,
        ) -> Result<()> {
            self.check()?;
            self.added.borrow_mut().push((path.to_owned(), branch.to_owned()));
            Ok(())
        }

        fn remove_worktree(&self, _repo: &std::path::Path, _path: &std::path::Path) -> Result<()> {
            self.check()
        }

        fn prune(&self, _repo: &std::path::Path) -> Result<()> {
            self.check()
        }
    }

    fn harness_spec(name: &str, worktree: bool) -> artm_config::HarnessSpec {
        artm_config::HarnessSpec {
            name: name.to_owned(),
            command: vec!["claude".to_owned(), "--resume".to_owned()],
            worktree,
            report: artm_config::HarnessReport::Shim,
            ..artm_config::HarnessSpec::default()
        }
    }

    /// A daemon with one configured harness and a `git` that says yes.
    fn daemon_with_harness(spec: artm_config::HarnessSpec, git: ScriptedGit) -> Daemon {
        let mut cfg = config();
        cfg.config.harness = vec![spec];
        let mut sup = MockSupervisor::new();
        // Children that fail, because the tests using this mean "the agent
        // died": exit 0 is someone quitting it, and that closes its pane.
        for _ in 0..8 {
            sup.push_script(Script::say("$ ").exiting(1));
        }
        Daemon::with_git(cfg, Box::new(sup), Box::new(RefusingProber), Box::new(git), 0)
    }

    // ---- the run's cgroup leaf ----

    /// A `RunCgroups` that writes down what it was asked, so a test can assert
    /// the ordering the kernel cannot report: the leaf before the child.
    #[derive(Debug, Default)]
    struct ScriptedCgroups {
        /// What `open` answers with when it refuses.
        refusal: Option<String>,
        /// What a leaf reports when it is read.
        peaks: crate::cgroup::Peaks,
        calls: std::rc::Rc<std::cell::RefCell<Vec<String>>>,
    }

    impl ScriptedCgroups {
        fn refusing(why: &str) -> Self {
            Self { refusal: Some(why.to_owned()), ..Self::default() }
        }

        fn reporting(memory: u64, pids: u64) -> Self {
            Self {
                peaks: crate::cgroup::Peaks { memory: Some(memory), pids: Some(pids) },
                ..Self::default()
            }
        }

        fn log(&self) -> std::rc::Rc<std::cell::RefCell<Vec<String>>> {
            std::rc::Rc::clone(&self.calls)
        }
    }

    impl crate::cgroup::RunCgroups for ScriptedCgroups {
        fn open(
            &mut self,
            run: RunId,
            bounds: &crate::cgroup::Bounds,
        ) -> std::result::Result<std::path::PathBuf, crate::cgroup::Unbounded> {
            if let Some(why) = &self.refusal {
                self.calls.borrow_mut().push(format!("refused {run}"));
                return Err(crate::cgroup::Unbounded { reason: why.clone() });
            }
            self.calls
                .borrow_mut()
                .push(format!("open {run} with {} file(s)", bounds.writes().len()));
            Ok(std::path::PathBuf::from(format!(
                "/sys/fs/cgroup/test/{}",
                crate::cgroup::leaf_name(run)
            )))
        }

        fn peaks(&mut self, run: RunId) -> crate::cgroup::Peaks {
            self.calls.borrow_mut().push(format!("peaks {run}"));
            self.peaks
        }

        fn reclaim(&mut self, run: RunId) {
            self.calls.borrow_mut().push(format!("reclaim {run}"));
        }

        fn sweep(&mut self, live: &[RunId]) -> usize {
            self.calls.borrow_mut().push(format!("sweep keeping {}", live.len()));
            0
        }

        fn describe(&self) -> String {
            "a scripted subtree".to_owned()
        }
    }

    fn daemon_with_cgroups(cgroups: ScriptedCgroups, run_cfg: artm_config::RunConfig) -> Daemon {
        daemon_with_cgroups_running(cgroups, run_cfg, harness_spec("claude", false))
    }

    fn daemon_with_cgroups_running(
        cgroups: ScriptedCgroups,
        run_cfg: artm_config::RunConfig,
        spec: artm_config::HarnessSpec,
    ) -> Daemon {
        let mut cfg = config();
        cfg.config.harness = vec![spec];
        cfg.config.run = run_cfg;
        let mut sup = MockSupervisor::new();
        for _ in 0..8 {
            sup.push_script(Script::say("$ "));
        }
        Daemon::with_git(
            cfg,
            Box::new(sup),
            Box::new(RefusingProber),
            Box::new(ScriptedGit::default()),
            0,
        )
        .with_cgroups(Box::new(cgroups))
    }

    fn spawn_claude(d: &mut Daemon, c: ClientId, session: SessionId) -> Vec<Out> {
        d.handle(
            c,
            &ClientMsg::SpawnHarness {
                session,
                harness: "claude".to_owned(),
                label: None,
                branch: None,
            },
            20,
        )
    }

    /// One leaf per run, opened with the bounds written into it, and opened
    /// before the run exists for anything else to use. That the child then
    /// *joins* it before `exec` is `artm-pty`'s half — see
    /// `a_child_joins_the_cgroup_it_was_given_before_it_execs` there, which is
    /// the only test that can prove it, because only a real fork can.
    #[test]
    fn a_harness_gets_one_cgroup_leaf_with_its_bounds_written() {
        let cgroups = ScriptedCgroups::default();
        let log = cgroups.log();
        let mut d = daemon_with_cgroups(cgroups, artm_config::RunConfig::default());
        let c = join(&mut d);
        let session = create(&mut d, c, "work");
        let out = spawn_claude(&mut d, c, session);
        assert!(!only(&out, c).iter().any(|m| matches!(m, DaemonMsg::Error { .. })));

        let opened = log.borrow().clone();
        assert_eq!(opened.len(), 1, "one leaf for one run: {opened:?}");
        let run = d.runs.iter().next().expect("a run");
        assert_eq!(
            opened[0],
            format!("open {} with 2 file(s)", run.id),
            "the leaf is this run's, and it was given artm's floor to write"
        );
    }

    /// artm's own floor is artm's opinion, so a host that cannot apply it is a
    /// warning and an unbounded agent — refusing to start agents on a host with
    /// no delegated controller would make artm useless there rather than safe.
    #[test]
    fn a_host_that_cannot_bound_a_run_still_starts_the_agent() {
        let mut d = daemon_with_cgroups(
            ScriptedCgroups::refusing("nothing here delegates a controller"),
            artm_config::RunConfig::default(),
        );
        let c = join(&mut d);
        let session = create(&mut d, c, "work");
        let out = spawn_claude(&mut d, c, session);

        assert!(
            !only(&out, c).iter().any(|m| matches!(m, DaemonMsg::Error { .. })),
            "{:?}",
            only(&out, c)
        );
        assert_eq!(d.runs.len(), 1, "the agent runs, unbounded");
        let run = d.runs.iter().next().expect("a run");
        assert!(
            d.reg.get(session).and_then(|s| s.pane(run.pane)).and_then(|p| p.pty).is_some(),
            "a child on a pty, like any other pane's"
        );
    }

    /// A bound somebody wrote down is a different thing from artm's floor:
    /// applying it silently not-at-all is the failure that looks like it
    /// worked, so the spawn is refused and the sentence names the keys.
    #[test]
    fn a_configured_bound_that_cannot_be_applied_refuses_the_spawn() {
        let run_cfg = artm_config::RunConfig {
            memory_max: Some(artm_config::schema::Bytes(2 * 1024 * 1024 * 1024)),
            ..artm_config::RunConfig::default()
        };
        let mut d = daemon_with_cgroups(
            ScriptedCgroups::refusing("this host delegates no memory controller"),
            run_cfg,
        );
        let c = join(&mut d);
        let session = create(&mut d, c, "work");
        let out = spawn_claude(&mut d, c, session);

        let text = only(&out, c)
            .iter()
            .find_map(|m| match m {
                DaemonMsg::Error { text, code } => {
                    assert_eq!(*code, ErrorCode::Refused);
                    Some(text.clone())
                }
                _ => None,
            })
            .expect("a bound that cannot be applied is a refusal");
        assert!(text.contains("run.memory_max"), "the sentence names the key: {text}");
        assert!(text.contains("delegates no memory controller"), "and what the host said: {text}");
        assert_eq!(d.runs.len(), 0, "and nothing was started");
        assert_eq!(
            d.reg.get(session).map(|s| s.panes.len()),
            Some(1),
            "the refusal came before the pane, so there is nothing to unwind"
        );
    }

    /// Two kernel counters in the `Certain` class, read at the moment the
    /// process is gone and the leaf still exists.
    #[test]
    fn what_the_cgroup_observed_lands_on_the_run_record_and_the_leaf_goes() {
        let cgroups = ScriptedCgroups::reporting(512 * 1024 * 1024, 37);
        let log = cgroups.log();
        let mut d = daemon_with_cgroups(cgroups, artm_config::RunConfig::default());
        let c = join(&mut d);
        let session = create(&mut d, c, "work");
        spawn_claude(&mut d, c, session);
        let run = d.runs.iter().next().expect("a run").id;
        let pane = d.runs.get(run).expect("a run").pane;
        let pty =
            d.reg.get(session).and_then(|s| s.pane(pane)).and_then(|p| p.pty).expect("a child");

        // The agent's process ends. The mock script exits after its output is
        // drained, which is what a tick does.
        d.tick(30);
        d.tick(40);

        let record = d.runs.get(run).expect("the record survives its process");
        assert_eq!(record.peak_memory, Some(512 * 1024 * 1024));
        assert_eq!(record.peak_pids, Some(37));
        let calls = log.borrow().clone();
        let peaks_at = calls.iter().position(|c| c.starts_with("peaks")).expect("peaks were read");
        let reclaim_at =
            calls.iter().position(|c| c.starts_with("reclaim")).expect("the leaf was reclaimed");
        assert!(peaks_at < reclaim_at, "read before the directory stops existing: {calls:?}");
        let _ = pty;
    }

    /// Killing a session removes it, so its panes are never drained again and
    /// the exit path never fires. The leaf is reclaimed on a later tick instead
    /// — after the kill ladder's grace, so the agent gets its `SIGHUP` before
    /// it is killed by membership.
    #[test]
    fn killing_a_session_reclaims_its_leaves_after_the_kill_ladder_has_had_its_grace() {
        let cgroups = ScriptedCgroups::default();
        let log = cgroups.log();
        let mut d = daemon_with_cgroups(cgroups, artm_config::RunConfig::default());
        let c = join(&mut d);
        let session = create(&mut d, c, "work");
        spawn_claude(&mut d, c, session);
        let run = d.runs.iter().next().expect("a run").id;

        d.handle(c, &ClientMsg::KillSession { session }, 100);
        assert!(
            !log.borrow().iter().any(|c| c.starts_with("reclaim")),
            "not at once: the ladder has not had its grace yet"
        );

        d.tick(101);
        assert!(!log.borrow().iter().any(|c| c.starts_with("reclaim")), "still inside the grace");

        let after = 100 + u64::try_from(KILL_GRACE.as_millis()).expect("a small number");
        d.tick(after);
        assert!(
            log.borrow().contains(&format!("reclaim {run}")),
            "and then it goes: {:?}",
            log.borrow()
        );
    }

    /// Killing a session concludes the runs still going in it, and leaves the
    /// ones that had already ended as they ended. A `Success` used to become a
    /// `UserAbort` here.
    #[test]
    fn closing_a_session_does_not_rewrite_a_run_that_had_already_ended() {
        let mut d =
            daemon_with_cgroups(ScriptedCgroups::default(), artm_config::RunConfig::default());
        let c = join(&mut d);
        let session = create(&mut d, c, "work");
        spawn_claude(&mut d, c, session);
        spawn_claude(&mut d, c, session);
        let ids: Vec<RunId> = d.runs.iter().map(|r| r.id).collect();
        assert_eq!(ids.len(), 2);
        {
            let done = d.runs.get_mut(ids[0]).unwrap();
            done.state = TaskState::Finished;
            done.outcome = Some(OutcomeClass::Success);
            done.exit_code = Some(0);
            done.stop_reason = None;
        }

        d.handle(c, &ClientMsg::KillSession { session }, 100);
        let done = d.runs.get(ids[0]).unwrap();
        assert_eq!(done.state, TaskState::Finished, "an ended run keeps its state");
        assert_eq!(done.outcome, Some(OutcomeClass::Success), "and its outcome");
        assert_eq!(done.exit_code, Some(0));
        assert_eq!(done.stop_reason, None);
        let live = d.runs.get(ids[1]).unwrap();
        assert_eq!(live.state, TaskState::Killed, "a run still going is concluded");
        assert_eq!(live.outcome, Some(OutcomeClass::UserAbort));
    }

    /// A spawn that fails leaves no leaf behind: one per failed spawn is how a
    /// reclamation mechanism becomes a leak.
    #[test]
    fn a_harness_that_does_not_start_takes_its_leaf_with_it() {
        let cgroups = ScriptedCgroups::default();
        let log = cgroups.log();
        // A harness with no program at all: `spawn_program` refuses before it
        // reaches the supervisor, which is a spawn failure a test can cause
        // without reaching into a boxed mock.
        let mut spec = harness_spec("claude", false);
        spec.command = Vec::new();
        let mut d = daemon_with_cgroups_running(cgroups, artm_config::RunConfig::default(), spec);
        let c = join(&mut d);
        let session = create(&mut d, c, "work");
        let out = spawn_claude(&mut d, c, session);

        assert!(only(&out, c).iter().any(|m| matches!(m, DaemonMsg::Error { .. })));
        let calls = log.borrow().clone();
        assert!(calls.iter().any(|c| c.starts_with("open")), "{calls:?}");
        assert!(calls.iter().any(|c| c.starts_with("reclaim")), "{calls:?}");
        assert_eq!(d.runs.len(), 0);
    }

    /// The sweep is handed the runs that might still be working, and never the
    /// ones this daemon has concluded.
    #[test]
    fn the_startup_sweep_keeps_the_leaves_of_runs_that_are_not_over() {
        let cgroups = ScriptedCgroups::default();
        let log = cgroups.log();
        let mut d = daemon_with_cgroups(cgroups, artm_config::RunConfig::default());
        let c = join(&mut d);
        let session = create(&mut d, c, "work");
        spawn_claude(&mut d, c, session);
        d.sweep_cgroups();
        assert!(log.borrow().contains(&"sweep keeping 1".to_owned()), "{:?}", log.borrow());

        let run = d.runs.iter().next().expect("a run").id;
        d.conclude_run(run, TaskState::Failed, "it failed", Some(1), OutcomeClass::Failure, 50);
        d.sweep_cgroups();
        assert!(
            log.borrow().contains(&"sweep keeping 0".to_owned()),
            "a concluded run has no claim on a leaf: {:?}",
            log.borrow()
        );
    }

    /// What "spawns them into the background" means, stated as four facts.
    #[test]
    fn spawning_a_harness_makes_a_pane_a_run_and_a_worktree_without_moving_focus() {
        let mut d = daemon_with_harness(harness_spec("claude", true), ScriptedGit::default());
        let c = join(&mut d);
        let session = create(&mut d, c, "work");
        let before = first_pane(&d, session);
        watch_runs(&mut d, c);

        let out = d.handle(
            c,
            &ClientMsg::SpawnHarness {
                session,
                harness: "claude".to_owned(),
                label: Some("review".to_owned()),
                branch: None,
            },
            20,
        );
        assert!(
            !only(&out, c).iter().any(|m| matches!(m, DaemonMsg::Error { .. })),
            "{:?}",
            only(&out, c)
        );

        let agents: Vec<&RunRecord> = d.runs.iter().collect();
        assert_eq!(agents.len(), 1, "{agents:?}");
        let agent = agents[0];
        assert_eq!(agent.label.as_deref(), Some("review"));
        assert_eq!(
            agent.harness.as_deref(),
            Some("claude"),
            "a spawned harness names itself, which an adopted pane cannot"
        );
        assert_ne!(agent.pane, before, "it got a pane of its own");

        let s = d.reg.get(session).expect("the session");
        assert_eq!(
            s.focus(),
            Some(before),
            "and focus did not move: that is what background means"
        );
        assert!(
            s.pane(agent.pane).and_then(|p| p.pty).is_some(),
            "a harness is a child in a pty, not a rendering"
        );

        let evs = run_events(&out);
        assert!(
            matches!(evs.first(), Some(RunEvent::Started { .. })),
            "the agent is announced the moment it exists: {evs:?}"
        );
    }

    /// Spawning a harness records the worktree, which is what makes it
    /// nameable — and `WorktreeId` on the wire carried `None` for every session
    /// and every agent until it did.
    #[test]
    fn a_worktree_a_harness_got_is_listed_with_the_session_working_in_it() {
        let mut d = daemon_with_harness(harness_spec("claude", true), ScriptedGit::default());
        let c = join(&mut d);
        let session = create(&mut d, c, "work");
        d.handle(
            c,
            &ClientMsg::SpawnHarness {
                session,
                harness: "claude".to_owned(),
                label: None,
                branch: Some("fix-the-build".to_owned()),
            },
            20,
        );

        let listed = match only(&d.handle(c, &ClientMsg::ListWorktrees, 21), c).as_slice() {
            [DaemonMsg::WorktreeList { worktrees, removal }] => {
                assert!(removal.is_none(), "a listing is not a removal");
                worktrees.clone()
            }
            other => panic!("{other:?}"),
        };
        assert_eq!(listed.len(), 1, "{listed:?}");
        assert!(listed[0].created_by_artm, "artm made it, so artm may remove it");
        assert!(listed[0].path.contains("fix-the-build"), "{}", listed[0].path);
        assert_eq!(
            listed[0].in_use_by, 1,
            "the agent's pane is working in it, which is what refuses a removal"
        );
    }

    /// Unknown is absent. A worktree the daemon has never sampled must not
    /// appear in the answer at all -- a client told "0 and 0" would draw a
    /// repository as examined and clean when nobody has examined it.
    #[test]
    fn an_unsampled_worktree_is_absent_from_the_changes_answer_rather_than_zero() {
        let mut d = daemon_with_harness(harness_spec("claude", true), ScriptedGit::default());
        let c = join(&mut d);
        let session = create(&mut d, c, "work");
        d.handle(
            c,
            &ClientMsg::SpawnHarness {
                session,
                harness: "claude".to_owned(),
                label: None,
                branch: Some("fix-the-build".to_owned()),
            },
            20,
        );
        assert_eq!(d.worktrees.len(), 1, "there is a worktree to ask about");

        match only(&d.handle(c, &ClientMsg::ListWorktreeChanges, 21), c).as_slice() {
            [DaemonMsg::WorktreeChanges(changes)] => assert!(
                changes.is_empty(),
                "nothing has been sampled, so nothing may be reported: {changes:?}"
            ),
            other => panic!("{other:?}"),
        }
    }

    /// And once a sample has landed, the numbers are what git said -- including
    /// a sampled zero, which is an answer and must be sent.
    #[test]
    fn a_sampled_worktree_reports_its_counts_and_a_sampled_zero_is_still_reported() {
        let mut d = daemon_with_harness(harness_spec("claude", true), ScriptedGit::default());
        let c = join(&mut d);
        let session = create(&mut d, c, "work");
        d.handle(
            c,
            &ClientMsg::SpawnHarness {
                session,
                harness: "claude".to_owned(),
                label: None,
                branch: None,
            },
            20,
        );
        let id = d.worktrees.iter().next().expect("recorded").worktree.id;

        d.worktree_sampled(
            crate::changes::Sample {
                worktree: id,
                changes: Some(artm_worktree::Changes { uncommitted: 3, commits: 2 }),
            },
            30,
        );
        match only(&d.handle(c, &ClientMsg::ListWorktreeChanges, 31), c).as_slice() {
            [DaemonMsg::WorktreeChanges(changes)] => {
                assert_eq!(changes.len(), 1, "{changes:?}");
                assert_eq!(changes[0].worktree, id);
                assert_eq!(changes[0].uncommitted, 3);
                assert_eq!(changes[0].commits, 2);
            }
            other => panic!("{other:?}"),
        }

        d.worktree_sampled(
            crate::changes::Sample {
                worktree: id,
                changes: Some(artm_worktree::Changes::default()),
            },
            60_000,
        );
        match only(&d.handle(c, &ClientMsg::ListWorktreeChanges, 60_001), c).as_slice() {
            [DaemonMsg::WorktreeChanges(changes)] => {
                assert_eq!(changes.len(), 1, "a clean sample is an answer: {changes:?}");
                assert_eq!(changes[0].uncommitted, 0);
                assert_eq!(changes[0].commits, 0);
            }
            other => panic!("{other:?}"),
        }
    }

    /// The first bound: nobody watching, nothing sampled. A daemon left running
    /// overnight with no client attached must fork no git at all.
    #[test]
    fn nothing_is_sampled_while_no_client_could_be_shown_the_answer() {
        #[derive(Debug, Default, Clone)]
        struct Recording(std::rc::Rc<std::cell::RefCell<Vec<crate::changes::Job>>>);
        impl crate::changes::Sampler for Recording {
            fn sample(&mut self, jobs: Vec<crate::changes::Job>) -> Result<()> {
                self.0.borrow_mut().extend(jobs);
                Ok(())
            }
        }

        let taken = Recording::default();
        let mut d = daemon_with_harness(harness_spec("claude", true), ScriptedGit::default())
            .with_sampler(Box::new(taken.clone()));
        let c = join(&mut d);
        let session = create(&mut d, c, "work");
        d.handle(
            c,
            &ClientMsg::SpawnHarness {
                session,
                harness: "claude".to_owned(),
                label: None,
                branch: None,
            },
            20,
        );
        d.tick(30);
        assert_eq!(taken.0.borrow().len(), 1, "a client that negotiated the bit is watching");

        // Answer the sample, so the worktree is askable again and the next
        // assertion is about the client rather than about the in-flight flag.
        let id = d.worktrees.iter().next().expect("recorded").worktree.id;
        d.worktree_sampled(crate::changes::Sample { worktree: id, changes: None }, 40);
        taken.0.borrow_mut().clear();

        // The same daemon once nobody is left who could read the answer.
        d.forget(c, 50);
        d.tick(50 + crate::changes::POLL_INTERVAL_MS * 4);
        assert!(taken.0.borrow().is_empty(), "no client, no fork");

        // And a client that withheld the bit is not somebody who could be shown
        // it either.
        let _old = d.admit(
            negotiated(Features::daemon_default() & !Features::WORKTREE_CHANGES),
            "old".into(),
            60,
        );
        d.tick(60 + crate::changes::POLL_INTERVAL_MS * 8);
        assert!(
            taken.0.borrow().is_empty(),
            "a peer that cannot decode the answer is not watching"
        );

        // A client that did negotiate it starts the sweeps again, which is what
        // makes the bound a bound rather than a one-way switch.
        let fresh = join(&mut d);
        let _ = fresh;
        d.tick(70 + crate::changes::POLL_INTERVAL_MS * 9);
        assert_eq!(taken.0.borrow().len(), 1, "somebody is watching again");
    }

    /// A sampler that refuses must not leave every worktree marked as having a
    /// sample out, or none of them is ever sampled again.
    #[test]
    fn a_refused_sweep_leaves_the_worktrees_askable_again() {
        #[derive(Debug)]
        struct Refusing;
        impl crate::changes::Sampler for Refusing {
            fn sample(&mut self, _jobs: Vec<crate::changes::Job>) -> Result<()> {
                Err(artm_core::Error::Unsupported("no git here".into()))
            }
        }

        let mut d = daemon_with_harness(harness_spec("claude", true), ScriptedGit::default())
            .with_sampler(Box::new(Refusing));
        let c = join(&mut d);
        let session = create(&mut d, c, "work");
        d.handle(
            c,
            &ClientMsg::SpawnHarness {
                session,
                harness: "claude".to_owned(),
                label: None,
                branch: None,
            },
            20,
        );
        d.tick(30);
        let id = d.worktrees.iter().next().expect("recorded").worktree.id;
        assert!(
            !d.worktrees.get(id).expect("recorded").sampling,
            "a refused sweep is not a sample in flight"
        );
    }

    /// A client that did not negotiate the bit is refused out loud, like every
    /// other gated answer.
    #[test]
    fn asking_for_worktree_changes_without_the_bit_is_refused_rather_than_dropped() {
        let mut d = daemon();
        let c = d.admit(
            negotiated(Features::daemon_default() & !Features::WORKTREE_CHANGES),
            "old".into(),
            0,
        );
        match only(&d.handle(c, &ClientMsg::ListWorktreeChanges, 0), c).as_slice() {
            [DaemonMsg::Error { code, text }] => {
                assert_eq!(*code, ErrorCode::FeatureNotNegotiated);
                assert!(text.contains("WORKTREE_CHANGES"), "{text}");
            }
            other => panic!("expected a refusal, got {other:?}"),
        }
    }

    /// A client that did not negotiate the bit is refused out loud, like every
    /// other gated answer.
    #[test]
    fn listing_worktrees_without_the_bit_is_refused_rather_than_dropped() {
        let mut d = daemon();
        let c = d.admit(
            negotiated(Features::daemon_default() & !Features::WORKTREE_ADMIN),
            "old".into(),
            0,
        );
        match only(&d.handle(c, &ClientMsg::ListWorktrees, 0), c).as_slice() {
            [DaemonMsg::Error { code, text }] => {
                assert_eq!(*code, ErrorCode::FeatureNotNegotiated);
                assert!(text.contains("WORKTREE_ADMIN"), "{text}");
            }
            other => panic!("expected a refusal, got {other:?}"),
        }
    }

    /// A removal is handed off, and a daemon with no remover says so rather
    /// than pretending.
    #[test]
    fn removing_a_worktree_is_handed_off_and_a_daemon_with_no_remover_refuses() {
        let mut d = daemon_with_harness(harness_spec("claude", true), ScriptedGit::default());
        let c = join(&mut d);
        let session = create(&mut d, c, "work");
        d.handle(
            c,
            &ClientMsg::SpawnHarness {
                session,
                harness: "claude".to_owned(),
                label: None,
                branch: None,
            },
            20,
        );
        let id = d.worktrees.iter().next().expect("the worktree was recorded").worktree.id;

        // The default remover refuses, which is the right default for the one
        // operation that deletes something.
        match only(
            &d.handle(c, &ClientMsg::RemoveWorktree { worktree: id, include_adopted: false }, 21),
            c,
        )
        .as_slice()
        {
            [DaemonMsg::Error { code, text }] => {
                assert_eq!(*code, ErrorCode::Refused);
                assert!(text.contains("cannot remove"), "{text}");
            }
            other => panic!("{other:?}"),
        }
        assert!(d.worktrees.get(id).is_some(), "a refusal removes nothing, including the record");

        // And an id this daemon never handed out is a `NotFound` that says
        // where to look.
        let bogus = <artm_core::WorktreeId as artm_core::Key>::from_parts(99, 1);
        match only(
            &d.handle(
                c,
                &ClientMsg::RemoveWorktree { worktree: bogus, include_adopted: false },
                22,
            ),
            c,
        )
        .as_slice()
        {
            [DaemonMsg::Error { code, text }] => {
                assert_eq!(*code, ErrorCode::NotFound);
                assert!(text.contains("worktree ls"), "{text}");
            }
            other => panic!("{other:?}"),
        }
    }

    /// The record is dropped when the removal says it happened, and kept when
    /// it says it did not.
    #[test]
    fn a_record_outlives_a_refused_removal_and_not_a_successful_one() {
        let mut d = daemon_with_harness(harness_spec("claude", true), ScriptedGit::default());
        let c = join(&mut d);
        let session = create(&mut d, c, "work");
        d.handle(
            c,
            &ClientMsg::SpawnHarness {
                session,
                harness: "claude".to_owned(),
                label: None,
                branch: None,
            },
            20,
        );
        let id = d.worktrees.iter().next().expect("recorded").worktree.id;

        d.worktree_removed(crate::remove::Outcome { worktree: id, removed: false });
        assert!(d.worktrees.get(id).is_some(), "a refused removal changes nothing here");
        d.worktree_removed(crate::remove::Outcome { worktree: id, removed: true });
        assert!(d.worktrees.get(id).is_none(), "and a successful one is the end of the record");
    }

    /// The isolation is the reason an agent can be left alone, so a harness
    /// that asked for a worktree and cannot have one is refused rather than
    /// quietly started in the directory you are working in.
    #[test]
    fn a_harness_that_cannot_have_its_worktree_is_refused_rather_than_started_anyway() {
        let mut d = daemon_with_harness(
            harness_spec("claude", true),
            ScriptedGit::refusing("not a git repository"),
        );
        let c = join(&mut d);
        let session = create(&mut d, c, "work");
        let panes_before = d.reg.get(session).map_or(0, |s| s.panes.len());

        let out = d.handle(
            c,
            &ClientMsg::SpawnHarness {
                session,
                harness: "claude".to_owned(),
                label: None,
                branch: None,
            },
            20,
        );
        let msgs = only(&out, c);
        assert!(
            matches!(
                msgs.first(),
                Some(DaemonMsg::Error { code: ErrorCode::Refused, text })
                    if text.contains("not a git repository") && text.contains("worktree = false")
            ),
            "the refusal must name the cause and the way out: {msgs:?}"
        );
        assert!(d.runs.is_empty(), "and nothing was started");
        assert_eq!(
            d.reg.get(session).map_or(0, |s| s.panes.len()),
            panes_before,
            "and no pane was left behind"
        );
    }

    /// The same harness without the worktree works where the session works.
    #[test]
    fn a_harness_that_wants_no_worktree_runs_in_the_sessions_own_directory() {
        let mut d = daemon_with_harness(
            harness_spec("here", false),
            ScriptedGit::refusing("git must not even be asked"),
        );
        let c = join(&mut d);
        let session = create(&mut d, c, "work");
        let out = d.handle(
            c,
            &ClientMsg::SpawnHarness {
                session,
                harness: "here".to_owned(),
                label: None,
                branch: None,
            },
            20,
        );
        assert!(
            !only(&out, c).iter().any(|m| matches!(m, DaemonMsg::Error { .. })),
            "{:?}",
            only(&out, c)
        );
        let agent = d.runs.iter().next().expect("one agent");
        let cwd = d.reg.get(session).and_then(|s| s.pane(agent.pane)).map(|p| p.cwd.clone());
        assert_eq!(cwd.as_deref(), Some(std::path::Path::new("/tmp")));
    }

    /// A branch asked for by name means a worktree even when the harness would
    /// not have made one.
    #[test]
    fn naming_a_branch_asks_for_a_worktree_on_it() {
        let git = ScriptedGit::default();
        let mut d = daemon_with_harness(harness_spec("here", false), git);
        let c = join(&mut d);
        let session = create(&mut d, c, "work");
        d.handle(
            c,
            &ClientMsg::SpawnHarness {
                session,
                harness: "here".to_owned(),
                label: None,
                branch: Some("fix/the-build".to_owned()),
            },
            20,
        );
        assert_eq!(d.runs.len(), 1, "it started");
        let agent = d.runs.iter().next().expect("one agent");
        let cwd = d
            .reg
            .get(session)
            .and_then(|s| s.pane(agent.pane))
            .map(|p| p.cwd.display().to_string())
            .unwrap_or_default();
        assert!(cwd.contains("fix-the-build"), "the worktree path carries the branch: {cwd}");
    }

    #[test]
    fn an_unknown_harness_is_refused_with_the_names_this_daemon_knows() {
        let mut d = daemon_with_harness(harness_spec("claude", false), ScriptedGit::default());
        let c = join(&mut d);
        let session = create(&mut d, c, "work");
        let out = d.handle(
            c,
            &ClientMsg::SpawnHarness {
                session,
                harness: "codex".to_owned(),
                label: None,
                branch: None,
            },
            20,
        );
        let msgs = only(&out, c);
        assert!(
            matches!(
                msgs.first(),
                Some(DaemonMsg::Error { code: ErrorCode::NotFound, text })
                    if text.contains("codex") && text.contains("claude")
            ),
            "{msgs:?}"
        );
    }

    // ---- a spawn with a task ----

    /// A `MockSupervisor` that writes down every argv it was asked to start,
    /// which the mock keeps per handle behind a concrete type the daemon's
    /// `Box<dyn PtySupervisor>` hides.
    #[derive(Debug)]
    struct ArgvLog {
        inner: MockSupervisor,
        argvs: std::rc::Rc<std::cell::RefCell<Vec<Vec<String>>>>,
    }

    impl artm_pty::PtySupervisor for ArgvLog {
        fn spawn(&mut self, cfg: &artm_pty::PtyConfig) -> Result<artm_pty::PtyHandle> {
            self.argvs
                .borrow_mut()
                .push(cfg.argv.iter().map(|a| a.to_string_lossy().into_owned()).collect());
            self.inner.spawn(cfg)
        }
        fn read(&mut self, h: artm_pty::PtyHandle, buf: &mut [u8]) -> Result<usize> {
            self.inner.read(h, buf)
        }
        fn write(&mut self, h: artm_pty::PtyHandle, buf: &[u8]) -> Result<usize> {
            self.inner.write(h, buf)
        }
        fn resize(&mut self, h: artm_pty::PtyHandle, size: Size) -> Result<()> {
            self.inner.resize(h, size)
        }
        fn master_fd(&self, h: artm_pty::PtyHandle) -> Option<std::os::fd::BorrowedFd<'_>> {
            self.inner.master_fd(h)
        }
        fn exit_fd(&self, h: artm_pty::PtyHandle) -> Option<std::os::fd::BorrowedFd<'_>> {
            self.inner.exit_fd(h)
        }
        fn reap(&mut self, h: artm_pty::PtyHandle) -> Result<Option<artm_pty::ExitStatus>> {
            self.inner.reap(h)
        }
        fn signal(&mut self, h: artm_pty::PtyHandle, sig: Signal) -> Result<()> {
            self.inner.signal(h, sig)
        }
        fn kill_tree(&mut self, h: artm_pty::PtyHandle, grace: std::time::Duration) -> Result<()> {
            self.inner.kill_tree(h, grace)
        }
        fn pid(&self, h: artm_pty::PtyHandle) -> Option<i32> {
            self.inner.pid(h)
        }
        fn close(&mut self, h: artm_pty::PtyHandle) -> Result<()> {
            self.inner.close(h)
        }
        fn len(&self) -> usize {
            self.inner.len()
        }
    }

    type Argvs = std::rc::Rc<std::cell::RefCell<Vec<Vec<String>>>>;

    /// A daemon whose harnesses are `specs`, and the argvs it starts.
    fn daemon_logging_argv(specs: Vec<artm_config::HarnessSpec>) -> (Daemon, Argvs) {
        let mut cfg = config();
        cfg.config.harness = specs;
        let mut inner = MockSupervisor::new();
        // Failing children, for the reason `daemon_with_harness` gives.
        for _ in 0..8 {
            inner.push_script(Script::say("$ ").exiting(1));
        }
        let argvs: Argvs = std::rc::Rc::default();
        let sup = ArgvLog { inner, argvs: std::rc::Rc::clone(&argvs) };
        let d = Daemon::with_git(
            cfg,
            Box::new(sup),
            Box::new(RefusingProber),
            Box::new(ScriptedGit::default()),
            0,
        );
        (d, argvs)
    }

    fn with_task(session: SessionId, harness: &str, task: &str) -> ClientMsg {
        ClientMsg::SpawnHarnessTask {
            session,
            harness: harness.to_owned(),
            label: None,
            branch: None,
            task: task.to_owned(),
        }
    }

    /// The task is one argument at the end of the harness's own argv, the run
    /// is labelled from its first words, and focus stays where it was.
    #[test]
    fn a_task_is_one_argument_and_names_the_run() {
        let mut claude = harness_spec("claude", false);
        claude.task_args = Some(vec!["{task}".to_owned()]);
        let (mut d, argvs) = daemon_logging_argv(vec![claude]);
        let c = join(&mut d);
        let session = create(&mut d, c, "work");
        let before = first_pane(&d, session);
        let task = "make the parser accept trailing commas; then --run the tests";
        let out = d.handle(c, &with_task(session, "claude", task), 20);
        assert!(!only(&out, c).iter().any(|m| matches!(m, DaemonMsg::Error { .. })), "{out:?}");

        let started = argvs.borrow().last().cloned().expect("a harness was started");
        assert_eq!(started, ["claude", "--resume", task].map(ToOwned::to_owned).to_vec());
        let run = d.runs.iter().next().expect("a run");
        assert_eq!(run.label.as_deref(), Some("make the parser accept trailing"));
        assert_eq!(
            d.reg.get(session).and_then(artm_session::Session::focus),
            Some(before),
            "into the background: focus did not move"
        );
    }

    /// A label the asker chose beats one made from the task, and the branch a
    /// worktree is made on is named after whichever label won.
    #[test]
    fn a_chosen_label_beats_the_tasks_and_the_branch_follows_the_label() {
        let mut claude = harness_spec("claude", true);
        claude.task_args = Some(vec!["{task}".to_owned()]);
        let (mut d, _argvs) = daemon_logging_argv(vec![claude.clone()]);
        let c = join(&mut d);
        let session = create(&mut d, c, "work");
        d.handle(c, &with_task(session, "claude", "Fix the cart total"), 20);
        let run = d.runs.iter().next().expect("a run");
        assert_eq!(run.label.as_deref(), Some("Fix the cart total"));
        let cwd = d
            .reg
            .get(session)
            .and_then(|s| s.pane(run.pane))
            .map(|p| p.cwd.display().to_string())
            .unwrap_or_default();
        assert!(cwd.contains("fix-the-cart-total"), "the branch carries the task's words: {cwd}");

        let (mut d, _argvs) = daemon_logging_argv(vec![claude]);
        let c = join(&mut d);
        let session = create(&mut d, c, "work");
        d.handle(
            c,
            &ClientMsg::SpawnHarnessTask {
                session,
                harness: "claude".to_owned(),
                label: Some("cart".to_owned()),
                branch: None,
                task: "Fix the cart total".to_owned(),
            },
            20,
        );
        assert_eq!(d.runs.iter().next().and_then(|r| r.label.clone()).as_deref(), Some("cart"));
    }

    /// A harness with no `task_args` is refused a task, before a pane, a run
    /// or a worktree exists for it -- and still starts with none.
    #[test]
    fn a_harness_that_cannot_take_a_task_is_refused_one_and_nothing_starts() {
        let (mut d, argvs) = daemon_logging_argv(vec![harness_spec("claude", true)]);
        let c = join(&mut d);
        let session = create(&mut d, c, "work");
        let panes = d.reg.get(session).map(|s| s.panes.len());
        let out = d.handle(c, &with_task(session, "claude", "fix it"), 20);
        assert!(
            only(&out, c).iter().any(|m| matches!(
                m,
                DaemonMsg::Error { code: ErrorCode::Refused, text }
                    if text.contains("task_args") && text.contains("claude")
            )),
            "{out:?}"
        );
        assert_eq!(d.runs.len(), 0, "no run");
        assert_eq!(d.reg.get(session).map(|s| s.panes.len()), panes, "no pane");
        let before = argvs.borrow().len();

        let out = spawn_claude(&mut d, c, session);
        assert!(!only(&out, c).iter().any(|m| matches!(m, DaemonMsg::Error { .. })), "{out:?}");
        assert_eq!(argvs.borrow().len(), before + 1, "with no task it starts");
    }

    /// A task of nothing but whitespace is no task: every harness can serve
    /// that, so it is not refused for want of `task_args`.
    #[test]
    fn a_blank_task_is_a_spawn_with_no_task() {
        let (mut d, argvs) = daemon_logging_argv(vec![harness_spec("claude", false)]);
        let c = join(&mut d);
        let session = create(&mut d, c, "work");
        let out = d.handle(c, &with_task(session, "claude", "  \n "), 20);
        assert!(!only(&out, c).iter().any(|m| matches!(m, DaemonMsg::Error { .. })), "{out:?}");
        let started = argvs.borrow().last().cloned().expect("started");
        assert_eq!(started, ["claude", "--resume"].map(ToOwned::to_owned).to_vec());
        assert_eq!(d.runs.iter().next().and_then(|r| r.label.clone()), None);
    }

    /// The task rides its own bit: a connection that did not negotiate it is
    /// refused out loud rather than started without the task.
    #[test]
    fn a_task_without_its_feature_bit_is_refused() {
        let mut claude = harness_spec("claude", false);
        claude.task_args = Some(vec!["{task}".to_owned()]);
        let (mut d, _argvs) = daemon_logging_argv(vec![claude]);
        let c =
            d.admit(negotiated(Features::daemon_default() - Features::SPAWN_TASK), "old".into(), 0);
        let session = create(&mut d, c, "work");
        let out = d.handle(c, &with_task(session, "claude", "fix it"), 20);
        assert!(
            only(&out, c).iter().any(|m| matches!(
                m,
                DaemonMsg::Error { code: ErrorCode::FeatureNotNegotiated, text }
                    if text.contains("SPAWN_TASK")
            )),
            "{out:?}"
        );
        assert_eq!(d.runs.len(), 0);
    }

    /// `claude` with a `model` that has choices and a default, and an
    /// `effort` that takes any value and has none.
    fn claude_with_options(worktree: bool) -> artm_config::HarnessSpec {
        let mut claude = harness_spec("claude", worktree);
        claude.task_args = Some(vec!["{task}".to_owned()]);
        claude.options.insert(
            "model".to_owned(),
            artm_config::HarnessOption {
                args: vec!["--model".to_owned(), "{value}".to_owned()],
                choices: vec!["opus".to_owned(), "haiku".to_owned()],
                default: Some("opus".to_owned()),
            },
        );
        claude.options.insert(
            "effort".to_owned(),
            artm_config::HarnessOption {
                args: vec!["--effort={value}".to_owned()],
                ..artm_config::HarnessOption::default()
            },
        );
        claude
    }

    fn spawn_with(session: SessionId, task: Option<&str>, options: &[(&str, &str)]) -> ClientMsg {
        ClientMsg::SpawnWith {
            session,
            harness: "claude".to_owned(),
            label: None,
            branch: None,
            task: task.map(ToOwned::to_owned),
            options: options.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect(),
        }
    }

    /// Defaults first, the asked-for values over them, every option in the
    /// order of its name between the command and the task -- and the run
    /// records what it was started with.
    #[test]
    fn options_reach_the_argv_by_name_and_are_recorded_on_the_run() {
        let (mut d, argvs) = daemon_logging_argv(vec![claude_with_options(false)]);
        let c = join(&mut d);
        let session = create(&mut d, c, "work");
        let out = d.handle(c, &spawn_with(session, Some("fix it"), &[("effort", "high max")]), 20);
        assert!(!only(&out, c).iter().any(|m| matches!(m, DaemonMsg::Error { .. })), "{out:?}");
        let started = argvs.borrow().last().cloned().expect("a harness was started");
        assert_eq!(
            started,
            ["claude", "--resume", "--effort=high max", "--model", "opus", "fix it"]
                .map(ToOwned::to_owned)
                .to_vec()
        );
        let run = d.runs.iter().next().expect("a run");
        assert_eq!(
            run.options,
            vec![
                ("effort".to_owned(), "high max".to_owned()),
                ("model".to_owned(), "opus".to_owned())
            ]
        );
    }

    /// An option the harness does not declare, or a value outside its
    /// choices, is refused with a sentence before a worktree, a pane or a run
    /// exists.
    #[test]
    fn a_bad_option_is_refused_before_anything_is_made() {
        let (mut d, argvs) = daemon_logging_argv(vec![claude_with_options(true)]);
        let c = join(&mut d);
        let session = create(&mut d, c, "work");
        let panes = d.reg.get(session).map(|s| s.panes.len());
        let started = argvs.borrow().len();
        for (option, value, needle) in
            [("colour", "red", "no option \"colour\""), ("model", "gpt", "opus, haiku")]
        {
            let out = d.handle(c, &spawn_with(session, None, &[(option, value)]), 20);
            assert!(
                only(&out, c).iter().any(|m| matches!(
                    m,
                    DaemonMsg::Error { code: ErrorCode::Refused, text }
                        if text.contains(needle) && text.contains("claude")
                )),
                "{option}={value}: {out:?}"
            );
        }
        assert_eq!(d.runs.len(), 0, "no run");
        assert_eq!(d.reg.get(session).map(|s| s.panes.len()), panes, "no pane");
        assert!(d.pending_adds.is_empty(), "no worktree was asked for");
        assert_eq!(argvs.borrow().len(), started, "nothing was forked");
    }

    /// A spawn that names no options -- `artm agent spawn`, an older client
    /// -- still gets the harness's defaults, because the daemon applies them.
    #[test]
    fn an_old_style_spawn_gets_the_defaults() {
        let (mut d, argvs) = daemon_logging_argv(vec![claude_with_options(false)]);
        let c = join(&mut d);
        let session = create(&mut d, c, "work");
        let out = spawn_claude(&mut d, c, session);
        assert!(!only(&out, c).iter().any(|m| matches!(m, DaemonMsg::Error { .. })), "{out:?}");
        let started = argvs.borrow().last().cloned().expect("started");
        assert_eq!(
            started,
            ["claude", "--resume", "--model", "opus"].map(ToOwned::to_owned).to_vec()
        );
        let out = d.handle(c, &with_task(session, "claude", "fix it"), 30);
        assert!(!only(&out, c).iter().any(|m| matches!(m, DaemonMsg::Error { .. })), "{out:?}");
        let started = argvs.borrow().last().cloned().expect("started");
        assert_eq!(
            started,
            ["claude", "--resume", "--model", "opus", "fix it"].map(ToOwned::to_owned).to_vec()
        );
    }

    /// A restart runs the same model at the same effort: the options are the
    /// run's, not the defaults again.
    #[test]
    fn a_restart_keeps_the_options_the_run_was_started_with() {
        let (mut d, argvs) = daemon_logging_argv(vec![claude_with_options(false)]);
        let c = join(&mut d);
        let session = create(&mut d, c, "work");
        d.handle(c, &spawn_with(session, Some("fix it"), &[("model", "haiku")]), 20);
        let first = d.runs.iter().next().expect("a run").id;
        d.tick(30);
        d.handle(c, &ClientMsg::RunControl { run: first, action: RunAction::Restart }, 40);
        assert_eq!(d.runs.len(), 2, "{:?}", argvs.borrow());
        let again = argvs.borrow().last().cloned().expect("restarted");
        assert_eq!(
            again,
            ["claude", "--resume", "--model", "haiku"].map(ToOwned::to_owned).to_vec(),
            "the same options, and no task: the run already has its objective"
        );
    }

    /// Options ride their own bit, refused out loud without it.
    #[test]
    fn options_without_their_feature_bit_are_refused() {
        let (mut d, _argvs) = daemon_logging_argv(vec![claude_with_options(false)]);
        let c = d.admit(
            negotiated(Features::daemon_default() - Features::SPAWN_OPTIONS),
            "old".into(),
            0,
        );
        let session = create(&mut d, c, "work");
        let out = d.handle(c, &spawn_with(session, None, &[("model", "haiku")]), 20);
        assert!(
            only(&out, c).iter().any(|m| matches!(
                m,
                DaemonMsg::Error { code: ErrorCode::FeatureNotNegotiated, text }
                    if text.contains("SPAWN_OPTIONS")
            )),
            "{out:?}"
        );
        assert_eq!(d.runs.len(), 0);
    }

    /// With no harness at all, the refusal is the fix: the entry for artm's
    /// own agent, ready to paste, rather than a pointer to a SPEC.
    #[test]
    fn a_daemon_with_no_harness_prints_the_entry_that_adds_one() {
        let mut d = daemon_scripted(vec![alive()]);
        let c = join(&mut d);
        let session = create(&mut d, c, "work");
        let out = d.handle(
            c,
            &ClientMsg::SpawnHarness {
                session,
                harness: "artm-agent".to_owned(),
                label: None,
                branch: None,
            },
            20,
        );
        let msgs = only(&out, c);
        let Some(DaemonMsg::Error { code: ErrorCode::NotFound, text }) = msgs.first() else {
            panic!("refused: {msgs:?}");
        };
        assert!(text.contains("[[harness]]"), "{text}");
        assert!(text.contains(r#"command = ["artm-agent", "--no-worktree"]"#), "{text}");
        // And it is an entry artm reads as one, not prose that looks like one.
        let doc =
            artm_config::Document::parse(FIRST_HARNESS, "harness.toml", artm_config::Layer::User)
                .expect("the block parses as a configuration layer");
        assert!(doc.value.get("harness").is_some(), "{:?}", doc.value);
    }

    // ---- what a harness reports ----

    /// The pane a session's first pane is, and the token a process in it would
    /// find in its environment.
    fn first_pane(d: &Daemon, session: SessionId) -> PaneId {
        d.reg.get(session).and_then(artm_session::Session::focus).expect("a session has a pane")
    }

    fn token_for(d: &Daemon, session: SessionId) -> String {
        artm_proto::agent_token(session, first_pane(d, session))
    }

    fn report(state: TaskState, confidence: Confidence) -> artm_proto::AgentReport {
        artm_proto::AgentReport { state, confidence, note: None, label: None }
    }

    fn run_events(out: &[Out]) -> Vec<RunEvent> {
        out.iter()
            .filter_map(|o| match &o.msg {
                DaemonMsg::Events(evs) => Some(evs.clone()),
                _ => None,
            })
            .flatten()
            .filter_map(|e| match e.payload {
                Payload::Run(r) => Some(r),
                _ => None,
            })
            .collect()
    }

    fn watch_runs(d: &mut Daemon, client: ClientId) {
        d.handle(
            client,
            &ClientMsg::Subscribe(Subscription {
                topics: TopicSet::all(),
                since_seq: None,
                filter: artm_proto::EventFilter::default(),
                coalesce_ms: 0,
            }),
            0,
        );
    }

    // ---- the foreground watch ----

    /// A supervisor whose foreground groups a test can set, by shell pid.
    #[derive(Debug)]
    struct ForegroundSpy {
        inner: MockSupervisor,
        fg: std::rc::Rc<std::cell::RefCell<BTreeMap<i32, i32>>>,
    }

    impl PtySupervisor for ForegroundSpy {
        fn spawn(&mut self, cfg: &PtyConfig) -> Result<artm_pty::PtyHandle> {
            self.inner.spawn(cfg)
        }
        fn read(&mut self, h: artm_pty::PtyHandle, buf: &mut [u8]) -> Result<usize> {
            self.inner.read(h, buf)
        }
        fn write(&mut self, h: artm_pty::PtyHandle, buf: &[u8]) -> Result<usize> {
            self.inner.write(h, buf)
        }
        fn resize(&mut self, h: artm_pty::PtyHandle, size: Size) -> Result<()> {
            self.inner.resize(h, size)
        }
        fn master_fd(&self, h: artm_pty::PtyHandle) -> Option<std::os::fd::BorrowedFd<'_>> {
            self.inner.master_fd(h)
        }
        fn exit_fd(&self, h: artm_pty::PtyHandle) -> Option<std::os::fd::BorrowedFd<'_>> {
            self.inner.exit_fd(h)
        }
        fn reap(&mut self, h: artm_pty::PtyHandle) -> Result<Option<artm_pty::ExitStatus>> {
            self.inner.reap(h)
        }
        fn signal(&mut self, h: artm_pty::PtyHandle, sig: Signal) -> Result<()> {
            self.inner.signal(h, sig)
        }
        fn kill_tree(&mut self, h: artm_pty::PtyHandle, grace: std::time::Duration) -> Result<()> {
            self.inner.kill_tree(h, grace)
        }
        fn pid(&self, h: artm_pty::PtyHandle) -> Option<i32> {
            self.inner.pid(h)
        }
        fn close(&mut self, h: artm_pty::PtyHandle) -> Result<()> {
            self.inner.close(h)
        }
        fn foreground_pgrp(&self, h: artm_pty::PtyHandle) -> Result<i32> {
            let set = self.inner.pid(h).and_then(|pid| self.fg.borrow().get(&pid).copied());
            set.map_or_else(|| self.inner.foreground_pgrp(h), Ok)
        }
        fn len(&self) -> usize {
            self.inner.len()
        }
    }

    #[derive(Debug, Default)]
    struct ProcsState {
        cmdlines: BTreeMap<i32, Vec<u8>>,
        dead: std::collections::BTreeSet<i32>,
        cwd: Option<std::path::PathBuf>,
    }

    #[derive(Debug, Clone, Default)]
    struct FakeProcs(std::sync::Arc<std::sync::Mutex<ProcsState>>);

    impl FakeProcs {
        fn run(&self, pid: i32, argv: &[&str]) {
            let line = argv.iter().flat_map(|w| w.bytes().chain([0])).collect();
            self.0.lock().unwrap().cmdlines.insert(pid, line);
        }
        fn exit(&self, pid: i32) {
            self.0.lock().unwrap().dead.insert(pid);
        }
    }

    impl crate::foreground::Procs for FakeProcs {
        fn cmdline(&self, pid: i32) -> Option<Vec<u8>> {
            self.0.lock().unwrap().cmdlines.get(&pid).cloned()
        }
        fn cwd(&self, _pid: i32) -> Option<std::path::PathBuf> {
            self.0.lock().unwrap().cwd.clone()
        }
        fn alive(&self, pid: i32) -> bool {
            !self.0.lock().unwrap().dead.contains(&pid)
        }
    }

    struct Watched {
        d: Daemon,
        fg: std::rc::Rc<std::cell::RefCell<BTreeMap<i32, i32>>>,
        procs: FakeProcs,
        c: ClientId,
        session: SessionId,
        pane: PaneId,
        shell: i32,
    }

    impl Watched {
        fn new() -> Self {
            let mut inner = MockSupervisor::new();
            for _ in 0..8 {
                inner.push_script(Script::stream([b"$ ".to_vec()]));
            }
            let fg = std::rc::Rc::new(std::cell::RefCell::new(BTreeMap::new()));
            let procs = FakeProcs::default();
            let mut d = Daemon::new(
                config(),
                Box::new(ForegroundSpy { inner, fg: fg.clone() }),
                Box::new(RefusingProber),
                0,
            )
            .with_procs(Box::new(procs.clone()));
            let c = join(&mut d);
            let session = create(&mut d, c, "work");
            d.handle(
                c,
                &ClientMsg::Attach { session: Some(session), caps: caps(), passthrough: false },
                0,
            );
            let pane = first_pane(&d, session);
            let handle = d.reg.get(session).and_then(|s| s.pane(pane)).and_then(|p| p.pty);
            let shell = handle.and_then(|h| d.sup.pid(h)).expect("a shell pane has a pid");
            Self { d, fg, procs, c, session, pane, shell }
        }

        /// The shell starts `argv` in the foreground, as process group `pgid`.
        fn start(&self, pgid: i32, argv: &[&str]) {
            self.procs.run(pgid, argv);
            self.fg.borrow_mut().insert(self.shell, pgid);
        }

        /// The foreground's process exits and the shell has the terminal back.
        fn stop(&self, pgid: i32) {
            self.procs.exit(pgid);
            self.fg.borrow_mut().remove(&self.shell);
        }

        fn layout(&self) -> Vec<PaneId> {
            self.d.reg.get(self.session).and_then(|s| s.window()).map(|w| w.layout.panes()).unwrap()
        }
    }

    /// `claude` typed at a shell prompt: the agent gets a row of its own and
    /// a fresh shell takes its place, so a plain shell is still on screen.
    #[test]
    fn an_agent_started_in_a_shell_moves_out_and_a_fresh_shell_takes_its_slot() {
        let mut w = Watched::new();
        w.procs.0.lock().unwrap().cwd = Some("/tmp/deeper".into());
        watch_runs(&mut w.d, w.c);
        // What `claude` installed by npm looks like: a `#!/usr/bin/env node`
        // script, so the interpreter is argv[0] and the name is argv[1].
        w.start(4242, &["node", "/usr/local/bin/claude"]);
        let out = w.d.tick(1_000);

        let run = w.d.runs.by_pane(w.pane).expect("the shell's pane is the agent's now");
        assert_eq!(run.harness.as_deref(), Some("claude"));
        assert_eq!(run.detected, Some(crate::runs::Detected { shell_pid: w.shell, pgid: 4242 }));
        assert!(
            matches!(run_events(&out).first(), Some(RunEvent::Started { pane, .. }) if *pane == w.pane)
        );

        let layout = w.layout();
        assert!(!layout.contains(&w.pane), "the agent's pane left the layout: {layout:?}");
        assert_eq!(layout.len(), 1, "and exactly one pane took its slot: {layout:?}");
        let s = w.d.reg.get(w.session).unwrap();
        let fresh = s.pane(layout[0]).expect("the new shell is a pane of the session");
        assert!(fresh.run.is_none() && fresh.pty.is_some(), "a plain, live shell");
        assert_eq!(fresh.cwd, std::path::Path::new("/tmp/deeper"), "where the old shell stood");
        assert_eq!(s.focus(), Some(layout[0]), "the window's focus is on a pane it holds");
        assert!(
            out.iter().any(|o| o.to == w.c && matches!(o.msg, DaemonMsg::Attached { .. })),
            "the attached client is sent the pane set again, or it would draw the pane twice"
        );

        // Watching again changes nothing: the agent's pane is a run now.
        w.d.tick(2_000);
        assert_eq!(w.d.runs.len(), 1);
        assert_eq!(w.layout(), layout);
    }

    #[test]
    fn a_program_that_is_not_an_agent_is_left_in_its_shell() {
        let mut w = Watched::new();
        w.start(4242, &["vim", "claude.md"]);
        w.d.tick(1_000);
        assert!(w.d.runs.is_empty());
        assert_eq!(w.layout(), vec![w.pane]);
    }

    /// Quitting the agent closes its row; the shell that replaced it stays.
    #[test]
    fn a_detected_agent_that_exits_takes_its_pane_and_its_record_with_it() {
        let mut w = Watched::new();
        watch_runs(&mut w.d, w.c);
        w.start(4242, &["codex"]);
        w.d.tick(1_000);
        let run = w.d.runs.by_pane(w.pane).map(|r| r.id).expect("detected");
        let shell_now = w.layout();

        w.stop(4242);
        let out = w.d.tick(2_000);
        assert!(
            run_events(&out)
                .iter()
                .any(|e| matches!(e, RunEvent::Finished { run: r, .. } if *r == run)),
            "the run finishes, so anybody waiting on it is told"
        );
        assert!(w.d.runs.get(run).is_none(), "an agent whose pane is gone is not listed");
        let s = w.d.reg.get(w.session).unwrap();
        assert!(s.pane(w.pane).is_none(), "the pane the agent ran in is closed");
        assert_eq!(w.layout(), shell_now, "and the replacement shell is untouched");
    }

    /// `^Z` gives the shell the terminal back with the agent still alive.
    #[test]
    fn a_suspended_agent_keeps_its_pane() {
        let mut w = Watched::new();
        w.start(4242, &["claude"]);
        w.d.tick(1_000);
        w.fg.borrow_mut().remove(&w.shell);
        w.d.tick(2_000);
        assert!(w.d.runs.by_pane(w.pane).is_some(), "a stopped agent is not an exited one");
        assert!(w.d.reg.get(w.session).unwrap().pane(w.pane).is_some());
    }

    /// `artm-agent` reporting before the watch has looked lands in the same
    /// place the watch would have put it.
    #[test]
    fn a_report_from_the_foreground_takes_the_same_path_as_the_watch() {
        let mut w = Watched::new();
        w.start(4242, &["artm-agent"]);
        let token = artm_proto::agent_token(w.session, w.pane);
        w.d.handle(
            w.c,
            &ClientMsg::ReportAgentState {
                token,
                report: report(TaskState::Working, Confidence::Certain),
            },
            5,
        );
        let run = w.d.runs.by_pane(w.pane).expect("adopted");
        assert_eq!(run.harness.as_deref(), Some("artm-agent"));
        assert!(run.detected.is_some(), "so its exit closes its pane");
        assert!(!w.layout().contains(&w.pane), "and a fresh shell has its slot");
        w.stop(4242);
        w.d.tick(1_000);
        assert!(w.d.runs.is_empty());
    }

    /// What an agent asked, and since when, survives for a client that was
    /// not attached when it asked — and lasts exactly as long as the state it
    /// came with.
    #[test]
    fn a_client_that_attaches_late_can_still_read_the_question() {
        let mut w = Watched::new();
        let token = artm_proto::agent_token(w.session, w.pane);
        let say = |state, note: Option<&str>| ClientMsg::ReportAgentState {
            token: token.clone(),
            report: artm_proto::AgentReport {
                note: note.map(ToOwned::to_owned),
                ..report(state, Confidence::Certain)
            },
        };
        let notes = |w: &mut Watched, now| {
            let out = w.d.handle(w.c, &ClientMsg::ListAgentNotes, now);
            out.into_iter()
                .find_map(|o| match o.msg {
                    DaemonMsg::AgentNotes(n) if o.to == w.c => Some(n),
                    _ => None,
                })
                .expect("an AgentNotes reply")
        };
        w.d.handle(w.c, &say(TaskState::Working, None), 5);
        w.d.handle(w.c, &say(TaskState::AwaitingInput, Some("approve: rm -rf build/?")), 7);
        let n = notes(&mut w, 8);
        assert_eq!(n.len(), 1, "{n:?}");
        assert_eq!(n[0].note.as_deref(), Some("approve: rm -rf build/?"));
        assert_eq!(n[0].state_since_ms, 7, "since the state began, not since it was asked for");

        w.d.handle(w.c, &say(TaskState::Working, None), 9);
        let n = notes(&mut w, 10);
        assert_eq!((n[0].note.as_deref(), n[0].state_since_ms), (None, 9), "answered");
    }

    /// What an agent says it has spent is kept against its run and listed
    /// for any client; a count from a pane with no run yet is refused rather
    /// than inventing one, and a later count replaces the earlier.
    #[test]
    fn an_agents_token_count_is_kept_for_its_run_and_listed() {
        let mut w = Watched::new();
        let token = artm_proto::agent_token(w.session, w.pane);
        let count = |input| ClientMsg::ReportAgentTokens {
            token: token.clone(),
            tokens: artm_proto::TokenCount { input, cached: 0, output: 7 },
        };
        let listed = |w: &mut Watched| {
            w.d.handle(w.c, &ClientMsg::ListAgentTokens, 20)
                .into_iter()
                .find_map(|o| match o.msg {
                    DaemonMsg::AgentTokens(t) if o.to == w.c => Some(t),
                    _ => None,
                })
                .expect("an AgentTokens reply")
        };

        let early = w.d.handle(w.c, &count(100), 4);
        assert!(
            early.iter().any(|o| matches!(o.msg, DaemonMsg::Error { .. })),
            "no run in the pane yet, so nothing to count against: {early:?}"
        );
        assert!(w.d.runs.is_empty(), "and no run was made up for it");

        w.d.handle(
            w.c,
            &ClientMsg::ReportAgentState {
                token: token.clone(),
                report: report(TaskState::Working, Confidence::Certain),
            },
            5,
        );
        let run = w.d.runs.by_pane(w.pane).expect("adopted").id;
        assert!(listed(&mut w).is_empty(), "nothing said, so nothing listed");

        let out = w.d.handle(w.c, &count(100), 6);
        assert!(
            out.iter().any(|o| matches!(&o.msg, DaemonMsg::AgentTokens(t) if t.len() == 1)),
            "the reporter is told what was recorded: {out:?}"
        );
        w.d.handle(w.c, &count(250), 7);
        let t = listed(&mut w);
        assert_eq!(t.len(), 1);
        assert_eq!(t[0].run, run);
        assert_eq!(t[0].tokens.input, 250, "a total, so the later one stands");
    }

    /// A report from the shell prompt itself, a shim run by hand, is not an
    /// agent holding the terminal: the pane is adopted where it is, and the
    /// client is told so its row is drawn once.
    #[test]
    fn a_report_from_the_prompt_adopts_the_pane_in_place_and_says_so() {
        let mut w = Watched::new();
        let token = artm_proto::agent_token(w.session, w.pane);
        let out = w.d.handle(
            w.c,
            &ClientMsg::ReportAgentState {
                token,
                report: report(TaskState::Working, Confidence::Certain),
            },
            5,
        );
        assert!(w.d.runs.by_pane(w.pane).is_some_and(|r| r.detected.is_none()));
        assert_eq!(w.layout(), vec![w.pane]);
        assert!(out.iter().any(|o| o.to == w.c && matches!(o.msg, DaemonMsg::Attached { .. })));
    }

    /// The whole of what this daemon gains: an agent it never launched becomes
    /// an agent it can tell you about, because the agent said so.
    #[test]
    fn a_harness_report_adopts_the_pane_as_an_agent_and_publishes_it() {
        let mut d = daemon();
        let c = join(&mut d);
        let session = create(&mut d, c, "work");
        let pane = first_pane(&d, session);
        watch_runs(&mut d, c);

        let out = d.handle(
            c,
            &ClientMsg::ReportAgentState {
                token: token_for(&d, session),
                report: artm_proto::AgentReport {
                    note: Some("may I apply the patch?".to_owned()),
                    label: Some("review".to_owned()),
                    ..report(TaskState::AwaitingInput, Confidence::Certain)
                },
            },
            20,
        );
        let evs = run_events(&out);
        assert!(
            matches!(evs.first(), Some(RunEvent::Started { pane: p, .. }) if *p == pane),
            "the pane must be adopted first: {evs:?}"
        );
        assert!(
            matches!(
                evs.get(1),
                Some(RunEvent::StateChanged {
                    to: TaskState::AwaitingInput,
                    confidence: Confidence::Certain,
                    reason: Reason::HarnessReported { .. },
                    urgency: artm_core::Urgency::High,
                    ..
                })
            ),
            "and the state must arrive as reported, with the reason that says so: {evs:?}"
        );

        let agent = d.runs.by_pane(pane).expect("the pane now has a run");
        assert_eq!(agent.label.as_deref(), Some("review"), "the harness may name itself");
        assert_eq!(agent.harness, None, "an agent artm did not start has no name artm could print");
    }

    /// A second report is a transition, not a second agent.
    #[test]
    fn a_later_report_changes_the_state_and_adopts_nothing() {
        let mut d = daemon();
        let c = join(&mut d);
        let session = create(&mut d, c, "work");
        let token = token_for(&d, session);
        d.handle(
            c,
            &ClientMsg::ReportAgentState {
                token: token.clone(),
                report: report(TaskState::Working, Confidence::Certain),
            },
            10,
        );
        watch_runs(&mut d, c);
        let out = d.handle(
            c,
            &ClientMsg::ReportAgentState {
                token,
                report: report(TaskState::AwaitingInput, Confidence::Certain),
            },
            30,
        );
        assert_eq!(d.runs.len(), 1, "one agent, not two");
        let evs = run_events(&out);
        assert_eq!(evs.len(), 1, "{evs:?}");
        assert!(
            matches!(
                evs.first(),
                Some(RunEvent::StateChanged {
                    from: TaskState::Working,
                    to: TaskState::AwaitingInput,
                    duration_in_prev_ms: 20,
                    ..
                })
            ),
            "and the time in the previous state is the daemon's arithmetic: {evs:?}"
        );
    }

    /// A shim that inferred a state says so, and the daemon does not upgrade
    /// it: an uncertain state must stay uncertain all the way to the screen.
    #[test]
    fn a_reported_confidence_is_the_harnesss_and_is_not_improved_on() {
        let mut d = daemon();
        let c = join(&mut d);
        let session = create(&mut d, c, "work");
        watch_runs(&mut d, c);
        let out = d.handle(
            c,
            &ClientMsg::ReportAgentState {
                token: token_for(&d, session),
                report: report(TaskState::AwaitingInput, Confidence::Medium),
            },
            10,
        );
        let evs = run_events(&out);
        assert!(
            evs.iter().any(|e| matches!(
                e,
                RunEvent::StateChanged { confidence: Confidence::Medium, .. }
            )),
            "{evs:?}"
        );
    }

    #[test]
    fn a_report_whose_token_names_nothing_is_refused_by_name() {
        let mut d = daemon();
        let c = join(&mut d);
        create(&mut d, c, "work");
        // Not a token at all: the daemon hands it back, because the sender's
        // environment is the only place to look for the mistake.
        let out = d.handle(
            c,
            &ClientMsg::ReportAgentState {
                token: "not-a-token".to_owned(),
                report: report(TaskState::Working, Confidence::Certain),
            },
            10,
        );
        let msgs = only(&out, c);
        assert!(
            matches!(
                msgs.first(),
                Some(DaemonMsg::Error { code: ErrorCode::NotFound, text })
                    if text.contains("not-a-token") && text.contains(artm_proto::AGENT_ENV)
            ),
            "the token and the variable it comes from must both be named: {msgs:?}"
        );

        // A well-formed token for a pane that is not there: the ids are the
        // useful thing to say, because the token parsed.
        let out = d.handle(
            c,
            &ClientMsg::ReportAgentState {
                token: "ff.ff".to_owned(),
                report: report(TaskState::Working, Confidence::Certain),
            },
            10,
        );
        let msgs = only(&out, c);
        assert!(
            matches!(
                msgs.first(),
                Some(DaemonMsg::Error { code: ErrorCode::NotFound, text }) if text.contains("pane")
            ),
            "{msgs:?}"
        );
        assert!(d.runs.is_empty(), "and nothing was adopted");
    }

    /// `artm wait` is how a script learns an agent wants it, and it must not
    /// matter whose harness the agent belongs to.
    #[test]
    fn a_wait_for_awaiting_input_is_released_by_a_foreign_harnesss_report() {
        let mut d = daemon();
        let c = join(&mut d);
        let session = create(&mut d, c, "work");
        let token = token_for(&d, session);
        d.handle(
            c,
            &ClientMsg::ReportAgentState {
                token: token.clone(),
                report: report(TaskState::Working, Confidence::Certain),
            },
            10,
        );
        let run = d.runs.by_pane(first_pane(&d, session)).expect("adopted").id;

        let waiter = join(&mut d);
        let out = d.handle(
            waiter,
            &ClientMsg::Wait {
                run: Some(run),
                label: None,
                state: Some(TaskState::AwaitingInput),
                timeout_ms: None,
            },
            20,
        );
        assert!(only(&out, waiter).is_empty(), "the wait must block, not answer");

        let out = d.handle(
            c,
            &ClientMsg::ReportAgentState {
                token,
                report: report(TaskState::AwaitingInput, Confidence::Certain),
            },
            30,
        );
        assert!(
            only(&out, waiter)
                .iter()
                .any(|m| matches!(m, DaemonMsg::WaitResult { timed_out: false, .. })),
            "the report must release the waiter: {:?}",
            only(&out, waiter)
        );
    }

    // ---- the three rules a report must obey ----

    /// A `CheckedAgentReport` carrying a state, for a test that cares about one
    /// field of it.
    fn checked(token: &str, source: &str, seq: u64, state: TaskState) -> artm_proto::ClientMsg {
        ClientMsg::CheckedAgentReport {
            token: token.to_owned(),
            source: source.to_owned(),
            seq,
            identity: artm_proto::ClaimedIdentity::default(),
            says: artm_proto::AgentClaim::State(report(state, Confidence::Certain)),
        }
    }

    /// A shim invoked twice sends the same report twice, and the second one is
    /// not news.
    ///
    /// If this regresses, a replayed `awaiting_input` moves an agent that is
    /// working back to waiting, and the sidebar asks for a person who is not
    /// needed — the exact failure the sequence number exists to stop.
    #[test]
    fn a_replayed_report_is_dropped_and_a_newer_one_is_not() {
        let mut d = daemon();
        let c = join(&mut d);
        let session = create(&mut d, c, "work");
        let token = token_for(&d, session);
        d.handle(c, &checked(&token, "shim", 5, TaskState::Working), 10);
        d.handle(c, &checked(&token, "shim", 9, TaskState::AwaitingInput), 20);
        watch_runs(&mut d, c);

        let out = d.handle(c, &checked(&token, "shim", 5, TaskState::Working), 30);
        let msgs = only(&out, c);
        assert!(
            matches!(
                msgs.first(),
                Some(DaemonMsg::Error { code: ErrorCode::Refused, text })
                    if text.contains('5') && text.contains('9')
            ),
            "the refusal must name the replay and the high-water mark: {msgs:?}"
        );
        assert!(run_events(&out).is_empty(), "and it must publish nothing");
        let run = d.runs.by_pane(first_pane(&d, session)).expect("a run");
        assert_eq!(run.state, TaskState::AwaitingInput, "the newer report still stands");

        let out = d.handle(c, &checked(&token, "shim", 10, TaskState::Working), 40);
        assert!(
            run_events(&out)
                .iter()
                .any(|e| matches!(e, RunEvent::StateChanged { to: TaskState::Working, .. })),
            "and a number above the mark is applied: {:?}",
            run_events(&out)
        );
    }

    /// Two shims on one agent each keep their own order.
    ///
    /// If this regresses the window is global again, and the second reporter to
    /// speak is dropped as a replay of the first — whichever shim lost one race
    /// is silenced for the life of the run.
    #[test]
    fn two_sources_cannot_silence_each_other() {
        let mut d = daemon();
        let c = join(&mut d);
        let session = create(&mut d, c, "work");
        let token = token_for(&d, session);
        d.handle(c, &checked(&token, "loud", 500, TaskState::Working), 10);

        let out = d.handle(c, &checked(&token, "quiet", 1, TaskState::AwaitingInput), 20);
        assert!(
            !only(&out, c).iter().any(|m| matches!(m, DaemonMsg::Error { .. })),
            "a low number from an unheard source is its first word, not a replay: {:?}",
            only(&out, c)
        );
        let run = d.runs.by_pane(first_pane(&d, session)).expect("a run");
        assert_eq!(run.state, TaskState::AwaitingInput);
        assert_eq!(
            run.reporters.get("loud").copied(),
            Some(500),
            "and neither window moved the other: {:?}",
            run.reporters
        );
        assert_eq!(run.reporters.get("quiet").copied(), Some(1));
    }

    /// A reporter that restarted and reset its counter is dropped and **told
    /// what to do about it**, which is the SPEC's answer: resume above the
    /// mark, or speak under a source of its own.
    ///
    /// If this regresses the refusal becomes a shrug, and a restarted shim has
    /// no way to learn why its reports stopped landing.
    #[test]
    fn a_reporter_whose_counter_restarted_is_told_the_mark_and_the_way_out() {
        let mut d = daemon();
        let c = join(&mut d);
        let session = create(&mut d, c, "work");
        let token = token_for(&d, session);
        d.handle(c, &checked(&token, "shim", 42, TaskState::Working), 10);

        let out = d.handle(c, &checked(&token, "shim", 1, TaskState::AwaitingInput), 20);
        let msgs = only(&out, c);
        let Some(DaemonMsg::Error { code: ErrorCode::Refused, text }) = msgs.first() else {
            panic!("{msgs:?}");
        };
        assert!(text.contains("42"), "the mark is what a reporter must resume above: {text}");
        assert!(text.contains("source of its own"), "{text}");

        // And the way out is a release, which clears this source's window.
        let out = d.handle(
            c,
            &ClientMsg::CheckedAgentReport {
                token: token.clone(),
                source: "shim".to_owned(),
                seq: 43,
                identity: artm_proto::ClaimedIdentity::default(),
                says: artm_proto::AgentClaim::Release,
            },
            30,
        );
        assert!(!only(&out, c).iter().any(|m| matches!(m, DaemonMsg::Error { .. })));
        let out = d.handle(c, &checked(&token, "shim", 1, TaskState::Working), 40);
        assert!(
            !only(&out, c).iter().any(|m| matches!(m, DaemonMsg::Error { .. })),
            "a released source starts again from nothing: {:?}",
            only(&out, c)
        );
    }

    /// artm launched the agent, so it knows which harness is in the pane. A
    /// report that says otherwise is wrong about the pane, and is told so.
    ///
    /// If this regresses, a shim pointed at the wrong pane overwrites another
    /// agent's state and neither agent's screen says anything is amiss.
    #[test]
    fn a_report_contradicting_the_process_table_is_refused_naming_both() {
        let mut d = daemon_with_harness(harness_spec("claude", false), ScriptedGit::default());
        let c = join(&mut d);
        let session = create(&mut d, c, "work");
        d.handle(
            c,
            &ClientMsg::SpawnHarness {
                session,
                harness: "claude".to_owned(),
                label: None,
                branch: None,
            },
            10,
        );
        let agent = d.runs.iter().next().expect("the spawn made a run");
        let (pane, run) = (agent.pane, agent.id);
        let token = artm_proto::agent_token(session, pane);

        let out = d.handle(
            c,
            &ClientMsg::CheckedAgentReport {
                token: token.clone(),
                source: "shim".to_owned(),
                seq: 1,
                identity: artm_proto::ClaimedIdentity {
                    harness: Some("codex".to_owned()),
                    pid: None,
                },
                says: artm_proto::AgentClaim::State(report(
                    TaskState::Finished,
                    Confidence::Certain,
                )),
            },
            20,
        );
        let msgs = only(&out, c);
        assert!(
            matches!(
                msgs.first(),
                Some(DaemonMsg::Error { code: ErrorCode::Refused, text })
                    if text.contains("codex") && text.contains("claude")
            ),
            "both the claim and the fact must be named: {msgs:?}"
        );
        assert_ne!(
            d.runs.get(run).expect("the run").state,
            TaskState::Finished,
            "and the state must not have been merged"
        );

        // The pid artm forked is the other half of the same fact.
        let out = d.handle(
            c,
            &ClientMsg::CheckedAgentReport {
                token,
                source: "shim".to_owned(),
                seq: 2,
                identity: artm_proto::ClaimedIdentity { harness: None, pid: Some(7) },
                says: artm_proto::AgentClaim::State(report(
                    TaskState::Finished,
                    Confidence::Certain,
                )),
            },
            30,
        );
        let msgs = only(&out, c);
        assert!(
            matches!(
                msgs.first(),
                Some(DaemonMsg::Error { code: ErrorCode::Refused, text })
                    if text.contains(" 7,") && text.contains("1001")
            ),
            "the claimed pid and the forked pid must both be named: {msgs:?}"
        );
    }

    /// The tier `--derived` cannot express: a reporter that may name the run
    /// and never its state.
    ///
    /// If this regresses, a wrapper that knows only which pane it is in can
    /// publish `finished` — and artm's whole claim is that a state it shows was
    /// asserted by something that knew.
    #[test]
    fn an_identity_only_reporter_may_name_the_run_and_never_the_state() {
        let mut spec = harness_spec("claude", false);
        spec.asserts = artm_config::HarnessAsserts::Identity;
        let mut d = daemon_with_harness(spec, ScriptedGit::default());
        let c = join(&mut d);
        let session = create(&mut d, c, "work");
        d.handle(
            c,
            &ClientMsg::SpawnHarness {
                session,
                harness: "claude".to_owned(),
                label: None,
                branch: None,
            },
            10,
        );
        let agent = d.runs.iter().next().expect("the spawn made a run");
        let (pane, run) = (agent.pane, agent.id);
        let was = d.runs.get(run).expect("the run").state;

        let out = d.handle(
            c,
            &ClientMsg::CheckedAgentReport {
                token: artm_proto::agent_token(session, pane),
                source: "wrapper".to_owned(),
                seq: 1,
                identity: artm_proto::ClaimedIdentity::default(),
                says: artm_proto::AgentClaim::State(artm_proto::AgentReport {
                    label: Some("review".to_owned()),
                    note: Some("on branch fix/build".to_owned()),
                    ..report(TaskState::Finished, Confidence::Certain)
                }),
            },
            20,
        );
        let msgs = only(&out, c);
        assert!(
            matches!(
                msgs.first(),
                Some(DaemonMsg::Error { code: ErrorCode::Refused, text })
                    if text.contains("identity") && text.contains("claude")
            ),
            "the refusal must name the tier and the harness it was declared on: {msgs:?}"
        );
        let after = d.runs.get(run).expect("the run");
        assert_eq!(after.state, was, "the state is not this reporter's to assert");
        assert_eq!(
            after.label.as_deref(),
            Some("review"),
            "and naming the run is exactly what it may do"
        );
        assert_eq!(after.question.as_deref(), Some("on branch fix/build"));
    }

    /// A release is not a state: it hands the run back to whatever this daemon
    /// itself knows, which while the pane's child is alive is nothing.
    ///
    /// If this regresses, a reporter that stopped speaking leaves its last word
    /// standing as the current truth — and a shim that exited after saying
    /// `working` keeps an agent spinning on the sidebar for ever.
    #[test]
    fn a_release_returns_the_run_to_what_the_daemon_itself_knows() {
        let mut d = daemon();
        let c = join(&mut d);
        let session = create(&mut d, c, "work");
        let token = token_for(&d, session);
        d.handle(
            c,
            &ClientMsg::CheckedAgentReport {
                token: token.clone(),
                source: "shim".to_owned(),
                seq: 1,
                identity: artm_proto::ClaimedIdentity::default(),
                says: artm_proto::AgentClaim::State(artm_proto::AgentReport {
                    note: Some("may I apply the patch?".to_owned()),
                    ..report(TaskState::AwaitingInput, Confidence::Certain)
                }),
            },
            10,
        );
        watch_runs(&mut d, c);

        let out = d.handle(
            c,
            &ClientMsg::CheckedAgentReport {
                token,
                source: "shim".to_owned(),
                seq: 2,
                identity: artm_proto::ClaimedIdentity::default(),
                says: artm_proto::AgentClaim::Release,
            },
            20,
        );
        let evs = run_events(&out);
        assert!(
            evs.iter().any(|e| matches!(
                e,
                RunEvent::StateChanged {
                    to: TaskState::Unknown,
                    confidence: Confidence::Certain,
                    reason: Reason::HarnessReported { detail: None },
                    ..
                }
            )),
            "a harness said so, and what it said was nothing: {evs:?}"
        );
        let run = d.runs.by_pane(first_pane(&d, session)).expect("a run");
        assert_eq!(run.state, TaskState::Unknown);
        assert_eq!(run.question, None, "the note went with the reporter that wrote it");
    }

    /// A connection that did not negotiate the bit is refused out loud, like
    /// every other request whose answer rides one.
    ///
    /// If this regresses, the delivery filter drops the `AgentList` and a
    /// reporter cannot tell "heard" from "the socket ate it" — which is the
    /// one thing a report that got no answer must never be ambiguous about.
    #[test]
    fn a_checked_report_without_the_bit_is_refused_by_name() {
        let mut d = daemon();
        let c = d.admit(
            negotiated(Features::daemon_default() & !Features::REPORT_RULES),
            "old".into(),
            0,
        );
        let session = create(&mut d, c, "work");
        let out = d.handle(c, &checked(&token_for(&d, session), "shim", 1, TaskState::Working), 10);
        let msgs = only(&out, c);
        assert!(
            matches!(
                msgs.first(),
                Some(DaemonMsg::Error { code: ErrorCode::FeatureNotNegotiated, text })
                    if text.contains("REPORT_RULES")
            ),
            "{msgs:?}"
        );
        assert!(d.runs.is_empty(), "and nothing was adopted");
    }

    /// The inventory exists because a `RunEvent` names a run and a pane but
    /// never the session they are in.
    #[test]
    fn the_inventory_names_every_agents_session_across_every_session() {
        let mut d = daemon();
        let c = join(&mut d);
        let one = create(&mut d, c, "one");
        let two = create(&mut d, c, "two");
        for session in [one, two] {
            d.handle(
                c,
                &ClientMsg::ReportAgentState {
                    token: token_for(&d, session),
                    report: report(TaskState::Working, Confidence::Certain),
                },
                10,
            );
        }
        let out = d.handle(c, &ClientMsg::ListAgents, 20);
        let agents = only(&out, c)
            .iter()
            .find_map(|m| match m {
                DaemonMsg::AgentList(a) => Some(a.clone()),
                _ => None,
            })
            .expect("an inventory must come back");
        assert_eq!(agents.len(), 2, "{agents:?}");
        let mut sessions: Vec<SessionId> = agents.iter().map(|a| a.session).collect();
        sessions.sort_by_key(|s| s.raw());
        assert_eq!(sessions, vec![one, two], "both sessions, not just the asker's");
    }

    /// A client that never negotiated the bit is told so rather than left
    /// waiting for an answer the delivery filter would have dropped.
    #[test]
    fn an_ungated_agent_message_is_refused_out_loud() {
        let mut d = daemon();
        let c = d.admit(negotiated(Features::EVENTS), "old".into(), 0);
        create(&mut d, c, "work");
        let out = d.handle(c, &ClientMsg::ListAgents, 10);
        let msgs = only(&out, c);
        assert!(
            matches!(
                msgs.first(),
                Some(DaemonMsg::Error { code: ErrorCode::FeatureNotNegotiated, .. })
            ),
            "{msgs:?}"
        );
    }

    /// An agent in a pane is a child process, so interrupting it is signalling
    /// it — the same thing typing `^C` into its view does.
    #[test]
    fn interrupting_an_agent_in_a_pane_signals_its_child() {
        let mut d = daemon();
        let c = join(&mut d);
        let session = create(&mut d, c, "work");
        d.handle(
            c,
            &ClientMsg::ReportAgentState {
                token: token_for(&d, session),
                report: report(TaskState::Working, Confidence::Certain),
            },
            10,
        );
        let run = d.runs.by_pane(first_pane(&d, session)).expect("adopted").id;
        let out = d.handle(c, &ClientMsg::RunControl { run, action: RunAction::Interrupt }, 20);
        assert!(
            !only(&out, c).iter().any(|m| matches!(m, DaemonMsg::Error { .. })),
            "a hosted agent has something to interrupt: {:?}",
            only(&out, c)
        );
    }

    // ---- restarting ----

    /// The whole of what a restart promises: the same window comes back with a
    /// fresh agent in it. If this regresses the likely shape is a replacement
    /// spawned into a *new* pane, which looks fine in a roster and leaves the
    /// user staring at the dead one.
    #[test]
    fn a_restart_puts_a_new_agent_in_the_pane_the_old_one_died_in() {
        let mut d = daemon_with_harness(harness_spec("claude", false), ScriptedGit::default());
        let c = join(&mut d);
        let session = create(&mut d, c, "work");
        d.handle(
            c,
            &ClientMsg::SpawnHarness {
                session,
                harness: "claude".to_owned(),
                label: Some("review".to_owned()),
                branch: None,
            },
            20,
        );
        let first = d.runs.iter().next().expect("a run").id;
        let pane = d.runs.get(first).expect("a run").pane;
        let before = d.reg.get(session).and_then(|s| s.pane(pane)).and_then(|p| p.pty);
        assert!(before.is_some(), "the fixture must start a child to replace");
        watch_runs(&mut d, c);

        let out =
            d.handle(c, &ClientMsg::RunControl { run: first, action: RunAction::Restart }, 30);
        assert!(!only(&out, c).iter().any(|m| matches!(m, DaemonMsg::Error { .. })), "{out:?}");
        assert_eq!(
            d.runs.get(first).expect("the record outlives the run").state,
            TaskState::Killed,
            "the old run ends when the restart is asked for, not when the child is reaped"
        );
        assert_eq!(d.runs.len(), 1, "and the replacement waits for the old child to die");

        // The child exits and is reaped, which is what a tick does.
        d.tick(40);

        let runs: Vec<RunId> = d.runs.iter().map(|r| r.id).collect();
        assert_eq!(runs.len(), 2, "a restart is a second run: {runs:?}");
        let second = *runs.last().expect("two runs");
        assert_ne!(second, first, "a run id is never reused");
        let new = d.runs.get(second).expect("the replacement");
        assert_eq!(new.pane, pane, "the same pane");
        assert_eq!(new.label.as_deref(), Some("review"), "the same label");
        assert_eq!(new.harness.as_deref(), Some("claude"), "the same harness");
        assert_eq!(new.state, TaskState::Starting);

        let p = d.reg.get(session).and_then(|s| s.pane(pane)).expect("the pane is still there");
        assert!(p.pty.is_some(), "with a child in it again");
        assert_ne!(p.pty, before, "a new one");
        assert!(p.exit.is_none(), "and nothing that still says the pane is dead");
        assert_eq!(p.run, Some(second), "the pane points at the run that is in it");
        assert_eq!(
            d.runs.by_pane(pane).map(|r| r.id),
            Some(second),
            "and so does the lookup, which must prefer the live run over the one it replaced"
        );
    }

    // ---- carrying on a run the daemon lost ----

    /// A daemon that has just restarted with one lost `claude` run whose
    /// transcript is in `dir`, and a client attached to a fresh session.
    fn lost_run_in(dir: Option<&std::path::Path>) -> (Daemon, ClientId, SessionId, RunId) {
        let mut first = daemon_with_harness(harness_spec("claude", false), ScriptedGit::default());
        let c = join(&mut first);
        let session = create(&mut first, c, "work");
        spawn_claude(&mut first, c, session);
        let run = first.runs.iter().next().expect("a run").id;
        let mut saved = first.state_snapshot(2);
        saved.runs[0].run_dir = dir.map(std::path::Path::to_path_buf);

        let mut second = daemon_with_harness(harness_spec("claude", false), ScriptedGit::default());
        second.restore(&saved, 100);
        let c = join(&mut second);
        let session = create(&mut second, c, "again");
        attach_to(&mut second, c, session);
        (second, c, session, run)
    }

    fn transcript_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("artmd-lost-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("a scratch dir");
        std::fs::write(artm_run::transcript_path(&dir), b"").expect("a transcript");
        dir
    }

    /// The directory is the daemon's to name, and the record keeps it: that is
    /// the whole of what lets a later `R` find the conversation.
    #[test]
    fn a_spawned_harness_writes_in_a_directory_the_daemon_named_and_kept() {
        let mut d = daemon_with_harness(harness_spec("claude", false), ScriptedGit::default());
        let c = join(&mut d);
        let session = create(&mut d, c, "work");
        spawn_claude(&mut d, c, session);
        let r = d.runs.iter().next().expect("a run");
        assert_eq!(r.run_dir, Some(d.cfg.paths.run_dir(&format!("artmd-{}", r.id.raw()))));
        let saved = d.state_snapshot(5);
        assert_eq!(saved.runs[0].run_dir, r.run_dir, "and it is written down with the run");
    }

    #[test]
    fn r_on_a_lost_run_carries_its_transcript_on_in_a_new_pane_once() {
        let dir = transcript_dir("resume");
        let (mut d, c, session, lost) = lost_run_in(Some(&dir));
        let out =
            d.handle(c, &ClientMsg::RunControl { run: lost, action: RunAction::Restart }, 110);
        assert!(!only(&out, c).iter().any(|m| matches!(m, DaemonMsg::Error { .. })), "{out:?}");

        let new = d.runs.iter().find(|r| r.id != lost).expect("a second run");
        assert_eq!(new.session, session, "in the session the asker is attached to");
        assert_eq!(new.run_dir.as_deref(), Some(dir.as_path()), "writing where the transcript is");
        assert_eq!(new.harness.as_deref(), Some("claude"));
        assert!(d.reg.get(session).and_then(|s| s.pane(new.pane)).and_then(|p| p.pty).is_some());

        let again =
            d.handle(c, &ClientMsg::RunControl { run: lost, action: RunAction::Restart }, 120);
        let refused = only(&again, c).iter().any(
            |m| matches!(m, DaemonMsg::Error { text, .. } if text.contains("already being carried on")),
        );
        assert!(refused, "two agents appending to one transcript is neither: {again:?}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn r_on_a_lost_run_with_no_transcript_says_where_to_look() {
        let (mut d, c, _, lost) = lost_run_in(None);
        let out =
            d.handle(c, &ClientMsg::RunControl { run: lost, action: RunAction::Restart }, 110);
        let said = only(&out, c).iter().any(
            |m| matches!(m, DaemonMsg::Error { text, .. } if text.contains("--list-resumable")),
        );
        assert!(said, "{out:?}");
        assert_eq!(d.runs.len(), 1, "and nothing was started");
    }

    /// `artm agent restart` is attached to nothing, so the run comes back in
    /// the session most recently used — and the command gets its answer.
    #[test]
    fn a_lost_run_restarted_from_the_command_line_comes_back_in_the_latest_session() {
        let dir = transcript_dir("detached");
        let (mut d, _, session, lost) = lost_run_in(Some(&dir));
        let loose = join(&mut d);
        let out =
            d.handle(loose, &ClientMsg::RunControl { run: lost, action: RunAction::Restart }, 110);
        let answered = only(&out, loose)
            .iter()
            .any(|m| matches!(m, DaemonMsg::AgentList(a) if a.len() == 1 && a[0].run != lost));
        assert!(answered, "the command is told what it started: {out:?}");
        assert!(d.runs.iter().any(|r| r.id != lost && r.session == session));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Restarting an agent that is already gone is the common case — it is
    /// usually what you press *because* it died — so it must not wait for an
    /// exit that has already happened.
    #[test]
    fn a_restart_of_an_agent_whose_child_is_already_gone_starts_at_once() {
        let mut d = daemon_with_harness(harness_spec("claude", false), ScriptedGit::default());
        let c = join(&mut d);
        let session = create(&mut d, c, "work");
        spawn_claude(&mut d, c, session);
        let first = d.runs.iter().next().expect("a run").id;
        let pane = d.runs.get(first).expect("a run").pane;
        d.tick(30);
        assert!(
            d.reg.get(session).and_then(|s| s.pane(pane)).and_then(|p| p.pty).is_none(),
            "the fixture's child must be gone before the restart is asked for"
        );

        d.handle(c, &ClientMsg::RunControl { run: first, action: RunAction::Restart }, 40);
        assert_eq!(d.runs.len(), 2, "no tick needed: there was nothing left to wait for");
        assert!(d.reg.get(session).and_then(|s| s.pane(pane)).and_then(|p| p.pty).is_some());
    }

    /// An agent artm did not start carries no `[[harness]]` name, so there is
    /// no command to run again. Guessing one — the pane's shell, say — is the
    /// class of inference this tree deleted a classifier to be rid of.
    #[test]
    fn a_restart_of_an_adopted_agent_is_refused_with_what_is_missing() {
        let mut d = daemon();
        let c = join(&mut d);
        let session = create(&mut d, c, "work");
        d.handle(
            c,
            &ClientMsg::ReportAgentState {
                token: token_for(&d, session),
                report: report(TaskState::Working, Confidence::Certain),
            },
            10,
        );
        let run = d.runs.by_pane(first_pane(&d, session)).expect("adopted").id;
        let out = d.handle(c, &ClientMsg::RunControl { run, action: RunAction::Restart }, 20);
        match only(&out, c).as_slice() {
            [DaemonMsg::Error { code, text }] => {
                assert_eq!(*code, ErrorCode::Refused);
                assert!(text.contains("[[harness]]"), "name the thing that is missing: {text}");
                assert!(text.contains("artm agent spawn"), "and what to do instead: {text}");
            }
            other => panic!("expected a refusal naming what is missing, got {other:?}"),
        }
        assert_eq!(d.runs.len(), 1, "and nothing was started");
    }

    /// A harness edited out of the configuration since the run started. The
    /// refusal lists what there is now, the way a spawn's does, because the
    /// user's next move is to pick one of them.
    #[test]
    fn a_restart_of_a_harness_the_configuration_no_longer_has_lists_what_it_does() {
        let mut d = daemon_with_harness(harness_spec("claude", false), ScriptedGit::default());
        let c = join(&mut d);
        let session = create(&mut d, c, "work");
        spawn_claude(&mut d, c, session);
        let run = d.runs.iter().next().expect("a run").id;
        d.cfg.config.harness = vec![harness_spec("codex", false)];

        let out = d.handle(c, &ClientMsg::RunControl { run, action: RunAction::Restart }, 30);
        match only(&out, c).as_slice() {
            [DaemonMsg::Error { code, text }] => {
                assert_eq!(*code, ErrorCode::NotFound);
                assert!(text.contains("claude"), "{text}");
                assert!(text.contains("codex"), "what there is instead: {text}");
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(d.runs.len(), 1, "a refusal starts nothing");
    }

    /// Two bits, two sentences, and neither is the other's. `RUN_RESTART` says
    /// the peer can decode the tag; `HARNESS_SPAWN` says this daemon starts
    /// configured commands at all, and a deployment that withheld it to start
    /// nothing must not be talked into starting something by a different
    /// message asking.
    #[test]
    fn a_restart_names_whichever_bit_the_connection_is_missing() {
        let mut d = daemon_with_harness(harness_spec("claude", false), ScriptedGit::default());
        let full = join(&mut d);
        let session = create(&mut d, full, "work");
        spawn_claude(&mut d, full, session);
        let run = d.runs.iter().next().expect("a run").id;

        let old = d.admit(
            negotiated(Features::daemon_default() & !Features::RUN_RESTART),
            "old".into(),
            0,
        );
        match only(
            &d.handle(old, &ClientMsg::RunControl { run, action: RunAction::Restart }, 30),
            old,
        )
        .as_slice()
        {
            [DaemonMsg::Error { code, text }] => {
                assert_eq!(*code, ErrorCode::FeatureNotNegotiated);
                assert!(text.contains("RUN_RESTART"), "{text}");
            }
            other => panic!("{other:?}"),
        }

        let watcher = d.admit(
            negotiated(Features::daemon_default() & !Features::HARNESS_SPAWN),
            "watcher".into(),
            0,
        );
        match only(
            &d.handle(watcher, &ClientMsg::RunControl { run, action: RunAction::Restart }, 31),
            watcher,
        )
        .as_slice()
        {
            [DaemonMsg::Error { code, text }] => {
                assert_eq!(*code, ErrorCode::FeatureNotNegotiated);
                assert!(text.contains("HARNESS_SPAWN"), "{text}");
            }
            other => panic!("{other:?}"),
        }

        // Interrupting is ungated and stays that way whichever bit is missing.
        assert!(
            !only(
                &d.handle(old, &ClientMsg::RunControl { run, action: RunAction::Interrupt }, 32),
                old
            )
            .iter()
            .any(|m| matches!(m, DaemonMsg::Error { .. })),
            "the other rungs are as old as the message that carries them"
        );
        assert_eq!(d.runs.len(), 1, "nothing was restarted by any of that");
    }

    // ---- the basics ----

    #[test]
    fn a_ping_is_answered_to_the_client_that_sent_it_and_to_nobody_else() {
        let mut d = daemon();
        let a = join(&mut d);
        let b = join(&mut d);
        let out = d.handle(a, &ClientMsg::Ping { token: 7 }, 0);
        assert_eq!(out, vec![Out { to: a, msg: DaemonMsg::Pong { token: 7 } }]);
        assert!(only(&out, b).is_empty());
    }

    #[test]
    fn a_message_from_a_client_that_hung_up_is_dropped_rather_than_answered() {
        let mut d = daemon();
        let gone = join(&mut d);
        d.forget(gone, 0);
        assert!(d.handle(gone, &ClientMsg::Ping { token: 1 }, 0).is_empty());
    }

    #[test]
    fn a_second_hello_is_a_protocol_error_rather_than_a_second_handshake() {
        let mut d = daemon();
        let c = join(&mut d);
        let out = d.handle(
            c,
            &artm_proto::handshake::hello(Codec::Postcard, Features::empty(), "again"),
            0,
        );
        match &out[0].msg {
            DaemonMsg::Error { code, text } => {
                assert_eq!(*code, ErrorCode::InvalidRequest);
                assert!(text.contains("handshake is over"), "{text}");
            }
            other => panic!("expected an error, got {other:?}"),
        }
    }

    #[test]
    fn listing_sessions_reports_what_was_created() {
        let mut d = daemon();
        let c = join(&mut d);
        let out = d.handle(c, &ClientMsg::ListSessions, 0);
        match &out[0].msg {
            DaemonMsg::SessionList(list) => assert!(list.is_empty()),
            other => panic!("{other:?}"),
        }
        create(&mut d, c, "work");
        let out = d.handle(c, &ClientMsg::ListSessions, 0);
        match &out[0].msg {
            DaemonMsg::SessionList(list) => {
                assert_eq!(list.len(), 1);
                assert_eq!(list[0].name, "work");
                assert_eq!(list[0].panes, 1);
                assert_eq!(list[0].attached, 0, "creating a session does not attach to it");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_session_name_that_is_taken_is_refused_by_name() {
        let mut d = daemon();
        let c = join(&mut d);
        create(&mut d, c, "work");
        let out = d.handle(
            c,
            &ClientMsg::CreateSession {
                name: Some("work".into()),
                cwd: None,
                size: SIZE,
                branch: None,
                from_ref: None,
            },
            0,
        );
        match &out[0].msg {
            DaemonMsg::Error { code, text } => {
                assert_eq!(*code, ErrorCode::AlreadyExists);
                assert!(text.contains("work"), "{text}");
            }
            other => panic!("{other:?}"),
        }
    }

    /// Not a refusal of a feature artm will not have: a worktree per session is
    /// specified. Refusing it by name is the alternative to accepting the
    /// request and silently running somewhere else.
    #[test]
    fn asking_for_a_worktree_is_refused_with_what_to_do_instead() {
        let mut d = daemon();
        let c = join(&mut d);
        let out = d.handle(
            c,
            &ClientMsg::CreateSession {
                name: None,
                cwd: None,
                size: SIZE,
                branch: Some("feature".into()),
                from_ref: None,
            },
            0,
        );
        match &out[0].msg {
            DaemonMsg::Error { code, text } => {
                assert_eq!(*code, ErrorCode::InvalidRequest);
                assert!(text.contains("worktree"), "{text}");
                assert!(text.contains("cwd"), "the refusal must say what to do instead: {text}");
            }
            other => panic!("{other:?}"),
        }
    }

    // ---- attaching, and the fan-out ----

    #[test]
    fn attaching_sends_the_layout_and_then_authoritative_state() {
        let mut d = daemon();
        let c = join(&mut d);
        let session = create(&mut d, c, "work");
        let out = d.handle(
            c,
            &ClientMsg::Attach { session: Some(session), caps: caps(), passthrough: false },
            20,
        );
        let msgs = only(&out, c);
        let attached = msgs.iter().position(|m| matches!(m, DaemonMsg::Attached { .. }));
        let snapshot = msgs.iter().position(|m| matches!(m, DaemonMsg::Snapshot { .. }));
        assert!(attached.is_some(), "{msgs:?}");
        assert!(
            snapshot > attached,
            "a snapshot before the layout would arrive for a pane the client has not heard of"
        );
    }

    #[test]
    fn attaching_with_no_session_named_takes_the_most_recent() {
        let mut d = daemon();
        let c = join(&mut d);
        create(&mut d, c, "first");
        let second = create(&mut d, c, "second");
        let out =
            d.handle(c, &ClientMsg::Attach { session: None, caps: caps(), passthrough: false }, 0);
        let got = out.iter().find_map(|o| match &o.msg {
            DaemonMsg::Attached { session, .. } => Some(session.summary.id),
            _ => None,
        });
        assert_eq!(got, Some(second));
    }

    #[test]
    fn attaching_when_there_is_nothing_to_attach_to_says_how_to_make_one() {
        let mut d = daemon();
        let c = join(&mut d);
        let out =
            d.handle(c, &ClientMsg::Attach { session: None, caps: caps(), passthrough: false }, 0);
        match &out[0].msg {
            DaemonMsg::Error { code, text } => {
                assert_eq!(*code, ErrorCode::NotFound);
                assert!(text.contains("artm new"), "{text}");
            }
            other => panic!("{other:?}"),
        }
    }

    /// The fan-out property a single-connection test cannot see: two clients on
    /// one session both get the frame, and the delta is computed once.
    #[test]
    fn both_clients_attached_to_one_session_get_the_same_frame() {
        let mut d = daemon();
        let a = join(&mut d);
        let b = join(&mut d);
        let session = create(&mut d, a, "work");
        d.handle(
            a,
            &ClientMsg::Attach { session: Some(session), caps: caps(), passthrough: false },
            0,
        );
        d.handle(
            b,
            &ClientMsg::Attach { session: Some(session), caps: caps(), passthrough: false },
            0,
        );
        // Drain the attach-time frame so the next tick is about new output.
        d.tick(1);

        let pane = d.reg.get(session).and_then(artm_session::Session::focus).unwrap();
        d.reg.get_mut(session).unwrap().pane_mut(pane).unwrap().feed(b"hello");

        let out = d.tick(2);
        let deltas: Vec<&DaemonMsg> = out
            .iter()
            .filter(|o| matches!(o.msg, DaemonMsg::FrameDelta { .. }))
            .map(|o| &o.msg)
            .collect();
        assert_eq!(deltas.len(), 2, "one delta per attached client: {out:?}");
        assert_eq!(deltas[0], deltas[1], "and the same delta, computed once");
    }

    /// `take_delta` resets the grid's damage, so a daemon that computed one per
    /// client would hand the second an empty delta and leave its screen behind
    /// forever. This is that bug, pinned.
    #[test]
    fn the_second_client_is_not_left_with_an_empty_delta() {
        let mut d = daemon();
        let a = join(&mut d);
        let b = join(&mut d);
        let session = create(&mut d, a, "work");
        for c in [a, b] {
            d.handle(
                c,
                &ClientMsg::Attach { session: Some(session), caps: caps(), passthrough: false },
                0,
            );
        }
        d.tick(1);
        let pane = d.reg.get(session).and_then(artm_session::Session::focus).unwrap();
        d.reg.get_mut(session).unwrap().pane_mut(pane).unwrap().feed(b"x");
        let out = d.tick(2);
        for client in [a, b] {
            let got = only(&out, client);
            let delta = got.iter().find_map(|m| match m {
                DaemonMsg::FrameDelta { panes, .. } => Some(panes),
                _ => None,
            });
            let panes = delta.unwrap_or_else(|| panic!("{client:?} got no frame: {got:?}"));
            assert!(!panes[0].1.is_empty(), "{client:?} got an empty delta");
        }
    }

    #[test]
    fn a_tick_with_nothing_new_sends_nothing() {
        let mut d = daemon();
        let c = join(&mut d);
        let session = create(&mut d, c, "work");
        d.handle(
            c,
            &ClientMsg::Attach { session: Some(session), caps: caps(), passthrough: false },
            0,
        );
        // Committed, because that is what the transport does with a frame it
        // accepts, and an uncommitted frame is one the client is still owed.
        let first = d.tick(1);
        commit_all(&mut d, &first);
        assert!(
            d.tick(2).iter().all(|o| !matches!(o.msg, DaemonMsg::FrameDelta { .. })),
            "an idle session must not cost a frame"
        );
    }

    #[test]
    fn a_session_nobody_is_watching_is_still_fed_but_not_diffed() {
        let mut d = daemon();
        let c = join(&mut d);
        let session = create(&mut d, c, "work");
        let pane = d.reg.get(session).and_then(artm_session::Session::focus).unwrap();
        d.reg.get_mut(session).unwrap().pane_mut(pane).unwrap().feed(b"work carries on");
        let out = d.tick(1);
        assert!(out.iter().all(|o| !matches!(o.msg, DaemonMsg::FrameDelta { .. })));
        let drawn =
            d.reg.get(session).unwrap().pane(pane).unwrap().grid.line_text(0).unwrap_or_default();
        assert!(
            drawn.contains("work carries on"),
            "the session survives client exit, which is the reason the daemon exists: {drawn:?}"
        );
    }

    // ---- what a client is allowed to be told ----

    #[test]
    fn a_client_without_the_scrollback_bit_is_never_sent_a_snapshot() {
        let mut d = daemon();
        let full = join(&mut d);
        let narrow = d.admit(negotiated(Features::TRUECOLOR), "narrow".into(), 0);
        let session = create(&mut d, full, "work");
        let out = d.handle(
            narrow,
            &ClientMsg::Attach { session: Some(session), caps: caps(), passthrough: false },
            0,
        );
        assert!(
            out.iter().all(|o| !matches!(o.msg, DaemonMsg::Snapshot { .. })),
            "postcard cannot skip an unnegotiated message, so sending one is a mis-decode: {out:?}"
        );
        assert!(out.iter().any(|o| matches!(o.msg, DaemonMsg::Attached { .. })), "{out:?}");
    }

    #[test]
    fn passthrough_is_refused_to_a_client_that_did_not_negotiate_the_bit() {
        let mut d = daemon();
        let narrow = d.admit(
            negotiated(Features::daemon_default() & !Features::PASSTHROUGH),
            "narrow".into(),
            0,
        );
        let session = create(&mut d, narrow, "work");
        d.handle(
            narrow,
            &ClientMsg::Attach { session: Some(session), caps: caps(), passthrough: true },
            0,
        );
        assert!(
            !d.clients.get(narrow).unwrap().passthrough,
            "the bit is the licence and the field is the request"
        );
    }

    // ---- input ----

    #[test]
    fn input_reaches_the_pane_it_names() {
        let mut sup = MockSupervisor::new();
        sup.push_script(Script::say(""));
        let mut d = daemon_with(sup, Box::new(RefusingProber));
        let c = join(&mut d);
        let session = create(&mut d, c, "work");
        d.handle(
            c,
            &ClientMsg::Attach { session: Some(session), caps: caps(), passthrough: false },
            0,
        );
        let pane = d.reg.get(session).and_then(artm_session::Session::focus).unwrap();
        let out = d.handle(c, &ClientMsg::Input { pane, bytes: b"ls\r".to_vec() }, 0);
        assert!(out.is_empty(), "input is not answered: {out:?}");
    }

    #[test]
    fn input_from_a_client_that_is_not_attached_is_refused() {
        let mut d = daemon();
        let a = join(&mut d);
        let session = create(&mut d, a, "work");
        let pane = d.reg.get(session).and_then(artm_session::Session::focus).unwrap();
        let b = join(&mut d);
        let out = d.handle(b, &ClientMsg::Input { pane, bytes: b"rm -rf /".to_vec() }, 0);
        match &out[0].msg {
            DaemonMsg::Error { code, text } => {
                assert_eq!(*code, ErrorCode::InvalidRequest);
                assert!(text.contains("attachment"), "{text}");
            }
            other => panic!("{other:?}"),
        }
    }

    /// Pane ids are unique across this daemon — the first pane of two sessions
    /// used to be `pane:0@1` twice — and that is **not** permission to name
    /// one. Both halves are asserted here because the second is the one a
    /// global allocator could quietly have taken away: every pane lookup still
    /// goes through `pane_of`, which resolves through the attachment, so a
    /// client holding a correct id for a session it is not in is refused.
    #[test]
    fn a_pane_id_is_unique_across_sessions_and_still_needs_the_attachment() {
        let mut d = daemon();
        let a = join(&mut d);
        let b = join(&mut d);
        let mine = create(&mut d, a, "mine");
        let yours = create(&mut d, b, "yours");
        let first = d.reg.get(mine).and_then(artm_session::Session::focus).unwrap();
        let second = d.reg.get(yours).and_then(artm_session::Session::focus).unwrap();
        assert_ne!(first, second, "two sessions, two pane ids");
        assert_eq!(d.reg.find_pane(first).map(|(s, _)| s), Some(mine), "and each resolves once");
        assert_eq!(d.reg.find_pane(second).map(|(s, _)| s), Some(yours));

        // A client attached to one session, naming the other's pane by its
        // real, unambiguous id. This is the access check.
        attach_to(&mut d, a, mine);
        let out = d.handle(a, &ClientMsg::Input { pane: second, bytes: b"rm -rf /".to_vec() }, 0);
        match &out[0].msg {
            DaemonMsg::Error { code, text } => {
                assert_eq!(*code, ErrorCode::NotFound);
                assert!(text.contains("not in the session this client is attached to"), "{text}");
            }
            other => panic!("{other:?}"),
        }

        // And a client attached to neither has no pane at all, which is the
        // check before that one.
        let c = join(&mut d);
        let out = d.handle(c, &ClientMsg::Input { pane: first, bytes: b"x".to_vec() }, 0);
        match &out[0].msg {
            DaemonMsg::Error { code, text } => {
                assert_eq!(*code, ErrorCode::InvalidRequest);
                assert!(text.contains("attachment"), "{text}");
            }
            other => panic!("{other:?}"),
        }
    }

    /// The pane counter survives a restart, which is artm's equivalent of
    /// herdr's restore: sessions do not come back, but a run record does and it
    /// names the pane it ran in.
    #[test]
    fn a_restored_daemon_does_not_reissue_a_pane_id_a_state_file_names() {
        let mut d = daemon();
        let c = join(&mut d);
        let session = create(&mut d, c, "work");
        let pane = d.reg.get(session).and_then(artm_session::Session::focus).unwrap();
        let state = d.state_snapshot(100);
        assert!(state.next_pane_slot > 0, "the counter is written down");

        // A fresh daemon, as a restart is: it has handed out nothing.
        let mut next = daemon();
        next.restore(&state, 200);
        let c2 = join(&mut next);
        let fresh = create(&mut next, c2, "work");
        let after = next.reg.get(fresh).and_then(artm_session::Session::focus).unwrap();
        assert_ne!(after, pane, "a pane id in a state file must not be minted again");
        assert!(next.reg.find_pane(pane).is_none(), "the pane it named is gone, and stays gone");
    }

    /// The session counter, for the pane counter's reason. Session ids came
    /// from a slot map that started at 0 on every start, so a restored run's
    /// `session` named the first session the new daemon made.
    #[test]
    fn a_restored_daemon_does_not_reissue_a_session_id_a_state_file_names() {
        let mut d = daemon();
        let c = join(&mut d);
        let old = create(&mut d, c, "work");
        let state = d.state_snapshot(100);
        assert!(state.next_session_slot > 0, "the counter is written down");

        let mut next = daemon();
        let (_, warnings) = next.restore(&state, 200);
        assert!(!warnings.iter().any(|w| w.contains("cannot be honoured")), "{warnings:?}");
        let c2 = join(&mut next);
        let fresh = create(&mut next, c2, "work");
        assert_ne!(fresh, old, "a session id in a state file must not be minted again");
    }

    /// A state file whose counters no id can be packed from is reported, not
    /// adopted — adopting it used to make the next split panic.
    #[test]
    fn a_state_file_with_an_unpackable_counter_warns_and_the_daemon_still_works() {
        let state = crate::persist::State {
            next_pane_slot: u32::MAX,
            next_session_slot: u32::MAX,
            next_run_slot: u32::MAX,
            ..crate::persist::State::default()
        };
        let mut d = daemon();
        let (_, warnings) = d.restore(&state, 0);
        assert_eq!(
            warnings.iter().filter(|w| w.contains("cannot be honoured")).count(),
            2,
            "{warnings:?}"
        );
        let c = join(&mut d);
        create(&mut d, c, "still-works");
        assert!(d.runs.next_slot() < u32::MAX);
    }

    /// A daemon whose state directory is a fresh temporary one, so run
    /// directories can be made where it will look for them.
    fn daemon_in(root: &std::path::Path, spec: artm_config::HarnessSpec) -> Daemon {
        let mut cfg = artm_config::Loader::new(artm_config::Paths::rooted(root))
            .load()
            .expect("the defaults must load");
        cfg.config.harness = vec![spec];
        let mut sup = MockSupervisor::new();
        for _ in 0..8 {
            sup.push_script(alive());
        }
        Daemon::new(cfg, Box::new(sup), Box::new(RefusingProber), 0)
    }

    fn scratch_root(tag: &str) -> std::path::PathBuf {
        let n = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let p = std::env::temp_dir().join(format!("artmd-{tag}-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&p).expect("scratch");
        p
    }

    /// The whole of H5 in one scenario: the state file is gone, the counter
    /// starts at 0, and old run directories are on disk. The new run must not
    /// land in one of them — that is an agent resuming somebody else's
    /// conversation.
    #[test]
    fn a_new_run_never_lands_in_an_existing_run_directory() {
        let root = scratch_root("rundir-reuse");
        let mut d = daemon_in(&root, harness_spec("claude", false));
        // Two directories the counter does not know about.
        for slot in [0u32, 1] {
            let dir = d.run_dir_for(<RunId as artm_core::Key>::from_parts(slot, 1));
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(artm_run::transcript_path(&dir), b"someone else's\n").unwrap();
        }
        let c = join(&mut d);
        let session = create(&mut d, c, "work");
        let out = d.handle(
            c,
            &ClientMsg::SpawnHarness {
                session,
                harness: "claude".to_owned(),
                label: None,
                branch: None,
            },
            20,
        );
        assert!(!only(&out, c).iter().any(|m| matches!(m, DaemonMsg::Error { .. })), "{out:?}");
        let run = d.runs.iter().next().expect("a run");
        assert_eq!(artm_core::Key::slot(run.id), 2, "ids with a directory are skipped");
        assert!(!run.run_dir.as_ref().unwrap().exists(), "and the directory is a fresh one");

        // And the floor a restart computes from disk is past all of them.
        let mut again = daemon_in(&root, harness_spec("claude", false));
        std::fs::create_dir_all(again.run_dir_for(<RunId as artm_core::Key>::from_parts(9, 1)))
            .unwrap();
        assert_eq!(again.floor_run_counter_from_disk(), 10);
        assert_eq!(again.runs.next_slot(), 10);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Concluded runs are forgotten past a bound, oldest first, and never a
    /// live one or one whose pane is still on screen.
    #[test]
    fn only_the_oldest_concluded_runs_with_no_pane_are_pruned() {
        let mut d = daemon();
        let c = join(&mut d);
        let session = create(&mut d, c, "work");
        let visible = first_pane(&d, session);
        let gone = PaneId::from_parts(9_999, 1);
        let mut ids = Vec::new();
        for (i, (state, pane)) in [
            (TaskState::Killed, gone),
            (TaskState::Failed, gone),
            (TaskState::Working, gone),
            (TaskState::Finished, visible),
            (TaskState::Finished, gone),
            (TaskState::Killed, gone),
        ]
        .into_iter()
        .enumerate()
        {
            let id = d.runs.next_id();
            ids.push(id);
            d.runs.insert(RunRecord {
                id,
                session,
                pane,
                label: Some(format!("r{i}")),
                harness: None,
                options: Vec::new(),
                run_dir: None,
                worktree: None,
                state,
                started_ms: 0,
                state_since_ms: 0,
                question: None,
                tokens: None,
                summary: None,
                stop_reason: None,
                exit_code: None,
                outcome: None,
                peak_memory: None,
                peak_pids: None,
                reporters: BTreeMap::new(),
                detected: None,
            });
        }
        // Prunable: 0, 1, 4, 5. Keep two of them: the two newest.
        assert_eq!(d.prune_concluded_runs(2), 2);
        let left: Vec<RunId> = d.runs.iter().map(|r| r.id).collect();
        assert_eq!(left, vec![ids[2], ids[3], ids[4], ids[5]], "the oldest concluded went");
        assert_eq!(d.prune_concluded_runs(2), 0, "and the bound is now met");
    }

    // ---- geometry ----

    #[test]
    fn a_resize_rebuilds_the_view_and_bumps_the_epoch() {
        let mut d = daemon();
        let c = join(&mut d);
        let session = create(&mut d, c, "work");
        d.handle(
            c,
            &ClientMsg::Attach { session: Some(session), caps: caps(), passthrough: false },
            0,
        );
        let before = d.epoch();
        // The resize lands in the slot; the frame tick applies it. See
        // `a_storm_of_resizes_collapses_to_the_one_size_that_was_last_asked_for`.
        assert!(d.handle(c, &ClientMsg::Resize { size: Size::new(100, 30) }, 0).is_empty());
        let out = d.tick(0);
        assert!(d.epoch() > before, "a delta against the old geometry must be discarded");
        let msgs = only(&out, c);
        assert!(msgs.iter().any(|m| matches!(m, DaemonMsg::Attached { .. })), "{msgs:?}");
        assert!(msgs.iter().any(|m| matches!(m, DaemonMsg::Snapshot { .. })), "{msgs:?}");
        let pane = d.reg.get(session).and_then(artm_session::Session::focus).unwrap();
        assert_eq!(
            d.reg.get(session).unwrap().pane(pane).unwrap().grid.size(),
            Size::new(100, 30),
            "the daemon owns the geometry and applies it"
        );
    }

    #[test]
    fn a_resize_to_the_size_it_already_is_changes_nothing() {
        let mut d = daemon();
        let c = join(&mut d);
        let session = create(&mut d, c, "work");
        d.handle(
            c,
            &ClientMsg::Attach { session: Some(session), caps: caps(), passthrough: false },
            0,
        );
        let before = d.epoch();
        assert!(d.handle(c, &ClientMsg::Resize { size: SIZE }, 0).is_empty());
        d.tick(0);
        assert_eq!(d.epoch(), before, "a resize to the size it already is rebuilds nothing");
    }

    /// Latest wins. A client dragging a window edge sends a resize per mouse
    /// event, and each one applied on arrival costs every pane a grid
    /// reallocation, an epoch bump and a snapshot to every attached client. If
    /// this regresses, a one-second drag costs the daemon sixty rebuilds of a
    /// screen nobody was ever shown, and every intermediate size is pushed down
    /// the pty as a `SIGWINCH` a full-screen child will redraw for.
    #[test]
    fn a_storm_of_resizes_collapses_to_the_one_size_that_was_last_asked_for() {
        let mut sup = MockSupervisor::new();
        for _ in 0..8 {
            // `stream`, not `say`: a `say` child exits the moment the first
            // tick drains it, and this test needs a pane that is still there
            // on the tick after.
            sup.push_script(Script::stream([b"$ ".to_vec()]));
        }
        let seen = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let spy = ResizeSpy { inner: sup, seen: std::rc::Rc::clone(&seen) };
        let mut d = Daemon::new(config(), Box::new(spy), Box::new(RefusingProber), 0);
        let c = join(&mut d);
        let session = create(&mut d, c, "work");
        d.handle(
            c,
            &ClientMsg::Attach { session: Some(session), caps: caps(), passthrough: false },
            0,
        );
        seen.borrow_mut().clear();
        let before = d.epoch();

        // A drag: twenty sizes between one frame and the next.
        for cols in 80..100 {
            assert!(
                d.handle(c, &ClientMsg::Resize { size: Size::new(cols, 30) }, 0).is_empty(),
                "a resize is answered by the tick, not by the handler"
            );
        }
        assert_eq!(d.epoch(), before, "and nothing was rebuilt while the drag was happening");
        assert!(seen.borrow().is_empty(), "nor did any of it reach a child");

        let out = d.tick(1);
        assert_eq!(
            *seen.borrow(),
            vec![Size::new(99, 30)],
            "one winsize, the last one asked for, and no queue of the nineteen before it"
        );
        let pane = d.reg.get(session).and_then(artm_session::Session::focus).unwrap();
        assert_eq!(pane_size(&d, session, pane), Size::new(99, 30));
        assert_eq!(d.epoch(), before + 1, "one rebuild, not twenty");
        assert!(only(&out, c).iter().any(|m| matches!(m, DaemonMsg::Snapshot { .. })));

        // A tick with an empty slot touches no winsize. (It still drains the
        // panes and frames them, which is every tick's other job.)
        seen.borrow_mut().clear();
        let epoch = d.epoch();
        d.tick(2);
        assert!(seen.borrow().is_empty(), "an empty slot costs no resize");
        assert_eq!(d.epoch(), epoch, "and no rebuild");
    }

    /// A reattach at the same size changes no geometry, so nothing sends a
    /// `SIGWINCH`, so a full-screen child never repaints — it is still holding
    /// the screen it drew for the client that went away. The nudge forces one
    /// by taking a row and giving it back. If this regresses, reattaching to a
    /// pane running an editor shows the editor's old frame until the user
    /// resizes the window by hand.
    #[test]
    fn a_reattach_at_the_same_size_still_nudges_the_children_into_repainting() {
        let mut sup = MockSupervisor::new();
        for _ in 0..8 {
            // `stream`, not `say`: a `say` child exits the moment the first
            // tick drains it, and this test needs a pane that is still there
            // on the tick after.
            sup.push_script(Script::stream([b"$ ".to_vec()]));
        }
        let seen = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let spy = ResizeSpy { inner: sup, seen: std::rc::Rc::clone(&seen) };
        let mut d = Daemon::new(config(), Box::new(spy), Box::new(RefusingProber), 0);
        let c = join(&mut d);
        let session = create(&mut d, c, "work");
        let attach = |d: &mut Daemon, at| {
            d.handle(
                c,
                &ClientMsg::Attach { session: Some(session), caps: caps(), passthrough: false },
                at,
            )
        };
        attach(&mut d, 0);
        let pane = d.reg.get(session).and_then(artm_session::Session::focus).unwrap();
        let full = pane_size(&d, session, pane);
        d.handle(c, &ClientMsg::Detach, 1);
        seen.borrow_mut().clear();

        attach(&mut d, 2);
        assert_eq!(
            *seen.borrow(),
            vec![Size::new(full.cols, full.rows - 1)],
            "one row short, which is a SIGWINCH the child cannot ignore"
        );
        assert_eq!(
            pane_size(&d, session, pane),
            full,
            "the daemon's own grid is untouched: this is a signal, not a geometry change"
        );

        // The restoring half is the frame tick's, never a sleep on the path
        // that drains panes.
        seen.borrow_mut().clear();
        d.tick(2);
        assert!(seen.borrow().is_empty(), "too early: the nudge has not had its pause");
        d.tick(2 + NUDGE_MS);
        assert_eq!(*seen.borrow(), vec![full], "and the row comes back");

        seen.borrow_mut().clear();
        d.tick(1000);
        assert!(seen.borrow().is_empty(), "a nudge fires once, not on every tick after it");
    }

    #[test]
    fn splitting_a_pane_spawns_a_shell_in_it_and_tells_every_attached_client() {
        let mut d = daemon();
        let a = join(&mut d);
        let b = join(&mut d);
        let session = create(&mut d, a, "work");
        for c in [a, b] {
            d.handle(
                c,
                &ClientMsg::Attach { session: Some(session), caps: caps(), passthrough: false },
                0,
            );
        }
        let pane = d.reg.get(session).and_then(artm_session::Session::focus).unwrap();
        let window = d.reg.get(session).unwrap().window().unwrap().id;
        let out = d.handle(
            a,
            &ClientMsg::SetLayout {
                window,
                op: LayoutOp::Split { pane, dir: artm_core::Dir::Right },
            },
            0,
        );
        assert_eq!(d.reg.get(session).unwrap().panes.len(), 2);
        assert!(
            d.reg.get(session).unwrap().panes.values().all(|p| p.pty.is_some()),
            "a split pane with no child is a pane that can never show anything"
        );
        for c in [a, b] {
            assert!(
                only(&out, c).iter().any(|m| matches!(m, DaemonMsg::Attached { .. })),
                "{c:?} was not told the layout changed"
            );
        }
    }

    /// A session with two panes side by side, attached, plus both pane ids in
    /// layout order and the window they are in.
    fn two_panes(d: &mut Daemon, c: ClientId, name: &str) -> (SessionId, WindowId, PaneId, PaneId) {
        let session = create(d, c, name);
        d.handle(
            c,
            &ClientMsg::Attach { session: Some(session), caps: caps(), passthrough: false },
            0,
        );
        let pane = d.reg.get(session).and_then(artm_session::Session::focus).unwrap();
        let window = d.reg.get(session).unwrap().window().unwrap().id;
        d.handle(
            c,
            &ClientMsg::SetLayout {
                window,
                op: LayoutOp::Split { pane, dir: artm_core::Dir::Right },
            },
            0,
        );
        let order = d.reg.get(session).unwrap().window().unwrap().layout.panes();
        (session, window, order[0], order[1])
    }

    fn pane_size(d: &Daemon, session: SessionId, pane: PaneId) -> Size {
        d.reg.get(session).unwrap().pane(pane).unwrap().grid.size()
    }

    fn layout_error(out: &[Out], to: ClientId) -> &str {
        match only(out, to).first() {
            Some(DaemonMsg::Error { code, text }) => {
                assert_eq!(*code, ErrorCode::InvalidRequest, "{text}");
                text
            }
            other => panic!("expected a refusal, got {other:?}"),
        }
    }

    // ---- windows ----

    /// Attach a client and hand back the window its session is showing.
    fn attach_to(d: &mut Daemon, c: ClientId, session: SessionId) -> WindowId {
        d.handle(
            c,
            &ClientMsg::Attach { session: Some(session), caps: caps(), passthrough: false },
            0,
        );
        d.reg.get(session).unwrap().window().unwrap().id
    }

    fn active_window(d: &Daemon, session: SessionId) -> WindowId {
        d.reg.get(session).unwrap().window().unwrap().id
    }

    /// A tab with no shell in it is a blank screen the user cannot type into,
    /// and a tab nobody is told about is one the other client draws as missing.
    #[test]
    fn a_new_window_arrives_active_with_a_shell_in_it_and_every_client_is_told() {
        let mut d = daemon();
        let a = join(&mut d);
        let b = join(&mut d);
        let session = create(&mut d, a, "work");
        let window = attach_to(&mut d, a, session);
        attach_to(&mut d, b, session);
        let out = d.handle(a, &ClientMsg::SetLayout { window, op: LayoutOp::NewWindow }, 10);

        let s = d.reg.get(session).unwrap();
        assert_eq!(s.windows.len(), 2);
        assert_eq!(s.panes.len(), 2, "a window of its own, with a pane of its own");
        assert_ne!(active_window(&d, session), window, "the new tab is the active one");
        assert!(
            s.panes.values().all(|p| p.pty.is_some()),
            "a tab with no child is a tab that can never show anything"
        );
        for c in [a, b] {
            let snaps: Vec<&DaemonMsg> = only(&out, c);
            let shown = snaps.iter().find_map(|m| match m {
                DaemonMsg::Attached { session, .. } => Some(session.active_window),
                _ => None,
            });
            assert_eq!(
                shown,
                Some(active_window(&d, session)),
                "{c:?} was not told which window is active now: {snaps:?}"
            );
        }
    }

    /// `<Tab>` on the last tab must land on the first. A daemon that clamped
    /// would make the key do nothing exactly where a user expects it to wrap.
    #[test]
    fn cycling_past_the_last_window_wraps_to_the_first() {
        let mut d = daemon();
        let c = join(&mut d);
        let session = create(&mut d, c, "work");
        let first = attach_to(&mut d, c, session);
        d.handle(c, &ClientMsg::SetLayout { window: first, op: LayoutOp::NewWindow }, 10);
        let second = active_window(&d, session);
        assert_ne!(first, second);

        let op = LayoutOp::CycleWindow { delta: 1 };
        d.handle(c, &ClientMsg::SetLayout { window: second, op }, 20);
        assert_eq!(active_window(&d, session), first, "the last tab wraps round to the first");
        d.handle(
            c,
            &ClientMsg::SetLayout { window: first, op: LayoutOp::CycleWindow { delta: -1 } },
            30,
        );
        assert_eq!(active_window(&d, session), second, "and backwards from the first");

        // The op the client sends for `<S-Tab>`, and the one that proves the
        // daemon does the arithmetic: the client never names the target.
        d.handle(
            c,
            &ClientMsg::SetLayout { window: second, op: LayoutOp::CycleWindow { delta: 3 } },
            40,
        );
        assert_eq!(active_window(&d, session), first, "three tabs round a ring of two is one");
    }

    /// The last window is the session, and a layout op never ends a session.
    /// This has to agree with `close_pane`'s refusal of the last pane of the
    /// last window — one rule, stated once.
    #[test]
    fn closing_the_last_window_is_refused_rather_than_ending_the_session() {
        let mut d = daemon();
        let c = join(&mut d);
        let session = create(&mut d, c, "work");
        let only_window = attach_to(&mut d, c, session);
        let out = d.handle(
            c,
            &ClientMsg::SetLayout { window: only_window, op: LayoutOp::CloseWindow },
            10,
        );
        match only(&out, c).first() {
            Some(DaemonMsg::Error { code, text }) => {
                assert_eq!(*code, ErrorCode::Refused);
                assert!(text.contains("last window"), "{text}");
            }
            other => panic!("{other:?}"),
        }
        assert!(d.reg.get(session).is_some(), "the session must survive a refused close");
        assert_eq!(d.reg.get(session).unwrap().windows.len(), 1);
    }

    /// Closing a tab takes its panes and ends their children: the pane records
    /// are gone from the registry, so nothing after this knows the handles
    /// existed.
    #[test]
    fn closing_a_window_takes_its_panes_and_kills_their_children() {
        let mut d = daemon();
        let c = join(&mut d);
        let session = create(&mut d, c, "work");
        let first = attach_to(&mut d, c, session);
        d.handle(c, &ClientMsg::SetLayout { window: first, op: LayoutOp::NewWindow }, 10);
        let second = active_window(&d, session);
        d.handle(c, &ClientMsg::SetLayout { window: second, op: LayoutOp::CloseWindow }, 20);
        let s = d.reg.get(session).unwrap();
        assert_eq!(s.windows.len(), 1);
        assert_eq!(s.panes.len(), 1, "the closed window's pane is gone with it");
        assert_eq!(active_window(&d, session), first, "and the surviving tab is active");
    }

    /// The access check. A `WindowId` is unique across this daemon, so naming
    /// another session's window is not ambiguous — it is a client asking for a
    /// session it is not attached to, and the answer is the same `NotFound`
    /// every other cross-session lookup gets.
    #[test]
    fn a_window_from_another_session_is_refused_rather_than_resolved() {
        let mut d = daemon();
        let c = join(&mut d);
        let mine = create(&mut d, c, "mine");
        let theirs = create(&mut d, c, "theirs");
        let elsewhere = active_window(&d, theirs);
        attach_to(&mut d, c, mine);
        let out = d.handle(
            c,
            &ClientMsg::SetLayout { window: elsewhere, op: LayoutOp::SelectWindow },
            10,
        );
        match only(&out, c).first() {
            Some(DaemonMsg::Error { code, text }) => {
                assert_eq!(*code, ErrorCode::NotFound);
                assert!(text.contains("no window"), "{text}");
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(d.reg.get(theirs).unwrap().active_window, 0, "and nothing moved over there");
    }

    /// A client that did not negotiate `TABS` is told so, rather than having a
    /// window op applied and being answered with an `active_window` it has no
    /// vocabulary for.
    #[test]
    fn a_window_op_without_the_tabs_bit_is_refused_out_loud() {
        let mut d = daemon();
        let c = d.admit(negotiated(Features::daemon_default() - Features::TABS), "old".into(), 0);
        let session = create(&mut d, c, "work");
        let window = attach_to(&mut d, c, session);
        let out = d.handle(c, &ClientMsg::SetLayout { window, op: LayoutOp::NewWindow }, 10);
        match only(&out, c).first() {
            Some(DaemonMsg::Error { code, text }) => {
                assert_eq!(*code, ErrorCode::FeatureNotNegotiated);
                assert!(text.contains("TABS"), "{text}");
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(d.reg.get(session).unwrap().windows.len(), 1);
        // And the ops that predate the bit still work for it.
        let pane = d.reg.get(session).and_then(artm_session::Session::focus).unwrap();
        let out = d.handle(
            c,
            &ClientMsg::SetLayout {
                window,
                op: LayoutOp::Split { pane, dir: artm_core::Dir::Right },
            },
            20,
        );
        assert!(
            only(&out, c).iter().any(|m| matches!(m, DaemonMsg::Attached { .. })),
            "a split must not start needing a bit nobody advertises"
        );
    }

    /// Every op the wire can carry is served now, so the refusal that named
    /// three of them is gone. The exhaustive match is the point: a variant
    /// added to `LayoutOp` fails this test to compile rather than quietly
    /// becoming an op nothing here ever sends.
    #[test]
    fn every_layout_operation_the_wire_can_carry_is_served() {
        let mut d = daemon();
        let c = join(&mut d);
        let (_session, _window, a, b) = two_panes(&mut d, c, "work");
        let ops = [
            LayoutOp::Split { pane: a, dir: artm_core::Dir::Down },
            LayoutOp::Close { pane: b },
            LayoutOp::Focus { pane: a },
            LayoutOp::FocusDir { dir: artm_core::Dir::Right },
            LayoutOp::Resize { pane: a, dir: artm_core::Dir::Right, delta: 2 },
            LayoutOp::Swap { a, b },
            LayoutOp::Zoom { pane: a, on: true },
            LayoutOp::Equalize,
            // The window half. `NewWindow` comes before `CloseWindow` on
            // purpose: the last window is not closable, so a `CloseWindow`
            // first would be refused for the rule rather than served, and this
            // test is about what is served.
            LayoutOp::NewWindow,
            LayoutOp::SelectWindow,
            LayoutOp::CycleWindow { delta: 1 },
            LayoutOp::CloseWindow,
        ];
        for op in &ops {
            match op {
                LayoutOp::Split { .. }
                | LayoutOp::Close { .. }
                | LayoutOp::Focus { .. }
                | LayoutOp::FocusDir { .. }
                | LayoutOp::Resize { .. }
                | LayoutOp::Swap { .. }
                | LayoutOp::Zoom { .. }
                | LayoutOp::Equalize
                | LayoutOp::NewWindow
                | LayoutOp::SelectWindow
                | LayoutOp::CycleWindow { .. }
                | LayoutOp::CloseWindow => {}
            }
            // The window the op is addressed to is the active one, which
            // `NewWindow` changes: a `SetLayout` naming the window that was
            // active two ops ago is a `NotFound` about addressing rather than
            // anything about what is served.
            let window = active_window(&d, _session);
            let out = d.handle(c, &ClientMsg::SetLayout { window, op: *op }, 0);
            for m in only(&out, c) {
                if let DaemonMsg::Error { text, .. } = m {
                    assert!(
                        !text.contains("artm-session does not expose"),
                        "{op:?} is still refused for not existing: {text}"
                    );
                }
            }
        }
    }

    /// A swap exchanges which pane is where and nothing else: the rects stay
    /// put, both panes survive, and every attached client is told.
    #[test]
    fn swapping_two_panes_exchanges_them_and_tells_every_attached_client() {
        let mut d = daemon();
        let first = join(&mut d);
        let second = join(&mut d);
        let (session, window, a, b) = two_panes(&mut d, first, "work");
        d.handle(
            second,
            &ClientMsg::Attach { session: Some(session), caps: caps(), passthrough: false },
            0,
        );
        // Sorted, because a snapshot lists panes in slot order and the whole
        // point of a swap is that a pane's own rect changes: it is the set of
        // rects that must not.
        let rects = |d: &Daemon| -> Vec<artm_core::Rect> {
            let mut v: Vec<artm_core::Rect> =
                d.snapshot_of(session).unwrap().panes.iter().map(|p| p.rect).collect();
            v.sort_unstable_by_key(|r| (r.x, r.y));
            v
        };
        let before = rects(&d);
        let out = d.handle(first, &ClientMsg::SetLayout { window, op: LayoutOp::Swap { a, b } }, 0);
        assert_eq!(
            d.reg.get(session).unwrap().window().unwrap().layout.panes(),
            vec![b, a],
            "the two panes exchanged places"
        );
        assert_eq!(rects(&d), before, "a swap must not move a rect");
        for client in [first, second] {
            assert!(
                only(&out, client).iter().any(|m| matches!(m, DaemonMsg::Attached { .. })),
                "{client:?} was not told the layout changed"
            );
        }
    }

    #[test]
    fn swapping_a_pane_with_itself_is_refused() {
        let mut d = daemon();
        let c = join(&mut d);
        let (_session, window, a, _b) = two_panes(&mut d, c, "work");
        let out = d.handle(c, &ClientMsg::SetLayout { window, op: LayoutOp::Swap { a, b: a } }, 0);
        assert!(layout_error(&out, c).contains("Swap"), "the refusal names the op");
    }

    /// The access check, which is structural: a layout op is resolved against
    /// the layout of the session the client is attached to and against nothing
    /// else, so a pane it does not hold cannot be reached however it is named.
    ///
    /// Pane ids are allocated per session, so the *same* id names a pane in
    /// every session that has one — which is the reason this is checked by
    /// giving the other session a pane id this one has not got, rather than by
    /// borrowing its first pane's id and proving nothing.
    #[test]
    fn a_layout_op_naming_a_pane_this_session_does_not_hold_is_refused() {
        let mut d = daemon();
        let mine = join(&mut d);
        let theirs = join(&mut d);
        let session = create(&mut d, mine, "work");
        d.handle(
            mine,
            &ClientMsg::Attach { session: Some(session), caps: caps(), passthrough: false },
            0,
        );
        let a = d.reg.get(session).and_then(artm_session::Session::focus).unwrap();
        let window = d.reg.get(session).unwrap().window().unwrap().id;
        let (other, _, _, stranger) = two_panes(&mut d, theirs, "other");
        assert!(
            !d.reg.get(session).unwrap().window().unwrap().layout.contains(stranger),
            "the id must be one this session has not got"
        );
        let before = d.reg.get(other).unwrap().window().unwrap().layout.panes();
        for op in [
            LayoutOp::Swap { a, b: stranger },
            LayoutOp::Resize { pane: stranger, dir: artm_core::Dir::Right, delta: 4 },
        ] {
            let out = d.handle(mine, &ClientMsg::SetLayout { window, op }, 0);
            layout_error(&out, mine);
            assert_eq!(
                d.reg.get(other).unwrap().window().unwrap().layout.panes(),
                before,
                "the other session's layout must not have been touched"
            );
            assert_eq!(pane_size(&d, session, a), SIZE, "nor this one's geometry");
        }
    }

    /// The pty half, which is the half that corrupts a screen when it is wrong:
    /// a pane whose rect grew must have its child told, or the shell wraps at a
    /// column the user cannot see.
    #[test]
    fn resizing_a_pane_moves_the_divider_and_tells_both_ptys_their_new_size() {
        let mut sup = MockSupervisor::new();
        for _ in 0..8 {
            sup.push_script(Script::say("$ "));
        }
        let seen = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let spy = ResizeSpy { inner: sup, seen: std::rc::Rc::clone(&seen) };
        let mut d = Daemon::new(config(), Box::new(spy), Box::new(RefusingProber), 0);
        let c = join(&mut d);
        let (session, window, a, b) = two_panes(&mut d, c, "work");
        assert_eq!(pane_size(&d, session, a), Size::new(40, 24));
        assert_eq!(pane_size(&d, session, b), Size::new(40, 24));
        seen.borrow_mut().clear();
        let out = d.handle(
            c,
            &ClientMsg::SetLayout {
                window,
                op: LayoutOp::Resize { pane: a, dir: artm_core::Dir::Right, delta: 5 },
            },
            0,
        );
        assert_eq!(pane_size(&d, session, a), Size::new(45, 24), "the delta is in columns");
        assert_eq!(pane_size(&d, session, b), Size::new(35, 24), "and the neighbour gave them up");
        let told = seen.borrow().clone();
        assert_eq!(
            told.len(),
            2,
            "both children must be told their new winsize, not only the grids: {told:?}"
        );
        assert!(told.contains(&Size::new(45, 24)) && told.contains(&Size::new(35, 24)), "{told:?}");
        assert!(only(&out, c).iter().any(|m| matches!(m, DaemonMsg::Attached { .. })));
    }

    #[test]
    fn resizing_the_only_pane_in_a_window_is_refused() {
        let mut d = daemon();
        let c = join(&mut d);
        let session = create(&mut d, c, "work");
        d.handle(
            c,
            &ClientMsg::Attach { session: Some(session), caps: caps(), passthrough: false },
            0,
        );
        let pane = d.reg.get(session).and_then(artm_session::Session::focus).unwrap();
        let window = d.reg.get(session).unwrap().window().unwrap().id;
        let out = d.handle(
            c,
            &ClientMsg::SetLayout {
                window,
                op: LayoutOp::Resize { pane, dir: artm_core::Dir::Right, delta: 3 },
            },
            0,
        );
        assert!(layout_error(&out, c).contains("Resize"));
        assert_eq!(pane_size(&d, session, pane), SIZE, "a refused resize changes no geometry");
    }

    /// Held against the floor, the op stops applying rather than looking
    /// applied: the user gets one refusal instead of a key that silently does
    /// nothing forever.
    #[test]
    fn resizing_past_the_floor_stops_at_one_column_and_then_refuses() {
        let mut d = daemon();
        let c = join(&mut d);
        let (session, window, a, b) = two_panes(&mut d, c, "work");
        let op = |delta| LayoutOp::Resize { pane: a, dir: artm_core::Dir::Right, delta };
        let mut last = Vec::new();
        for _ in 0..10 {
            last = d.handle(c, &ClientMsg::SetLayout { window, op: op(i16::MAX) }, 0);
        }
        assert_eq!(pane_size(&d, session, b), Size::new(1, 24), "the neighbour keeps one column");
        assert_eq!(pane_size(&d, session, a), Size::new(79, 24), "and the width still tiles");
        assert!(layout_error(&last, c).contains("Resize"), "the last one had nowhere to go");
    }

    #[test]
    fn equalizing_puts_the_shares_back_and_is_applied_to_a_window_already_even() {
        let mut d = daemon();
        let c = join(&mut d);
        let (session, window, a, b) = two_panes(&mut d, c, "work");
        d.handle(
            c,
            &ClientMsg::SetLayout {
                window,
                op: LayoutOp::Resize { pane: a, dir: artm_core::Dir::Right, delta: 12 },
            },
            0,
        );
        assert_eq!(pane_size(&d, session, a), Size::new(52, 24));
        for round in 0..2 {
            let out = d.handle(c, &ClientMsg::SetLayout { window, op: LayoutOp::Equalize }, 0);
            assert!(
                only(&out, c).iter().all(|m| !matches!(m, DaemonMsg::Error { .. })),
                "round {round}: equalizing an even window is still applied: {out:?}"
            );
            assert_eq!(pane_size(&d, session, a), Size::new(40, 24));
            assert_eq!(pane_size(&d, session, b), Size::new(40, 24));
        }
    }

    /// The geometry the layout is computed in used to be read back out of the
    /// first pane's grid, which is the whole terminal only until something
    /// splits. Two splits in a row is where that showed: the session was laid
    /// out in half a terminal and then in a quarter of one.
    #[test]
    fn splitting_twice_still_lays_the_session_out_in_the_whole_terminal() {
        let mut d = daemon();
        let c = join(&mut d);
        let (session, window, a, _b) = two_panes(&mut d, c, "work");
        d.handle(
            c,
            &ClientMsg::SetLayout {
                window,
                op: LayoutOp::Split { pane: a, dir: artm_core::Dir::Down },
            },
            0,
        );
        let panes = d.reg.get(session).unwrap().window().unwrap().layout.panes();
        assert_eq!(panes.len(), 3);
        let widths: Vec<Size> = panes.iter().map(|p| pane_size(&d, session, *p)).collect();
        assert!(
            widths.iter().all(|s| s.cols == 40 || s.cols == 80),
            "the columns must still add up to the terminal's 80: {widths:?}"
        );
        assert_eq!(
            d.snapshot_of(session)
                .unwrap()
                .panes
                .iter()
                .map(|p| u32::from(p.rect.w) * u32::from(p.rect.h))
                .sum::<u32>(),
            80 * 24,
            "the rects must tile the terminal the client actually has"
        );
    }

    // ---- scrollback ----

    /// Attach `c` and print `lines` numbered lines into the session's focused
    /// pane, so some of them are in scrollback and the rest are on screen.
    fn with_history(d: &mut Daemon, c: ClientId, lines: usize) -> (SessionId, PaneId) {
        let session = create(d, c, "work");
        d.handle(
            c,
            &ClientMsg::Attach { session: Some(session), caps: caps(), passthrough: false },
            0,
        );
        let pane = d.reg.get(session).and_then(artm_session::Session::focus).unwrap();
        feed(d, session, pane, lines, 0);
        (session, pane)
    }

    /// Print `lines` numbered lines starting at `from` into one pane.
    fn feed(d: &mut Daemon, session: SessionId, pane: PaneId, lines: usize, from: usize) {
        for i in from..from + lines {
            d.reg
                .get_mut(session)
                .unwrap()
                .pane_mut(pane)
                .unwrap()
                .feed(format!("line {i}\r\n").as_bytes());
        }
    }

    /// How many rows this pane retains above its viewport.
    fn retained(d: &Daemon, session: SessionId, pane: PaneId) -> usize {
        d.reg.get(session).unwrap().pane(pane).unwrap().grid.scrollback().len()
    }

    /// The one snapshot a reply carries, or a panic naming what came instead.
    fn snapshot_of(out: &[Out]) -> &artm_grid::Snapshot {
        out.iter()
            .find_map(|o| match &o.msg {
                DaemonMsg::Snapshot { grid, .. } => Some(&**grid),
                _ => None,
            })
            .unwrap_or_else(|| panic!("expected a snapshot, got {out:?}"))
    }

    /// The text of every row a snapshot carries, in order.
    fn snapshot_text(snap: &artm_grid::Snapshot) -> Vec<String> {
        snap.rows
            .iter()
            .map(|sr| {
                let mut row = artm_grid::Row::new(snap.size.cols);
                row.apply_runs(0, &sr.runs);
                row.text(|_| None)
            })
            .collect()
    }

    /// The path gap 3 was about: a page-up is answered with the rows above the
    /// viewport, and each of them is the line its index names in the daemon's
    /// own grid. If this regresses, a client draws the present as the past.
    #[test]
    fn a_page_up_is_served_with_the_rows_above_the_viewport() {
        let mut d = daemon();
        let c = join(&mut d);
        let (session, pane) = with_history(&mut d, c, 60);
        assert!(retained(&d, session, pane) > 24, "there is history to ask for");

        let out = d.handle(c, &ClientMsg::Scroll { pane, to: ScrollTarget::Pages(-1) }, 0);
        let snap = snapshot_of(&out);
        assert_eq!(snap.region.top, -24, "one page of a 24-row pane");
        assert_eq!(snap.region.bot, 0);
        assert_eq!(snap.rows.len(), 24, "the window is the pane's own height");

        let grid = &d.reg.get(session).unwrap().pane(pane).unwrap().grid;
        let text = snapshot_text(snap);
        for (n, idx) in (snap.region.top..snap.region.bot).enumerate() {
            assert_eq!(text[n], grid.line_text(idx).unwrap_or_default(), "row {n} is line {idx}");
        }
    }

    /// Every target, not just `Bottom`. Each one lands inside the history and
    /// the reply says where, which is the contract a client draws from.
    #[test]
    fn every_scroll_target_is_served_and_the_reply_says_where_it_landed() {
        let mut d = daemon();
        let c = join(&mut d);
        let (session, pane) = with_history(&mut d, c, 60);
        let held = i64::try_from(retained(&d, session, pane)).unwrap();

        let cases: &[(ScrollTarget, i64)] = &[
            (ScrollTarget::Lines(-5), -5),
            (ScrollTarget::Lines(2), -3),
            (ScrollTarget::Pages(-1), -27),
            (ScrollTarget::Top, -held),
            (ScrollTarget::Row(-9), -9),
            (ScrollTarget::Bottom, 0),
        ];
        for (to, expect) in cases {
            let out = d.handle(c, &ClientMsg::Scroll { pane, to: *to }, 0);
            let snap = snapshot_of(&out);
            assert_eq!(snap.region.top, *expect, "{to:?} landed at {:?}", snap.region);
            assert_eq!(
                snap.region.bot,
                24 + expect,
                "both ends of the window move together: {to:?}"
            );
        }
    }

    /// A scroll past the oldest retained line is clamped, not refused: a
    /// page-up at the top of the history does nothing in every terminal, and
    /// an error there would be a client telling the user artm is broken.
    #[test]
    fn a_scroll_past_the_oldest_retained_line_stops_at_it() {
        let mut d = daemon();
        let c = join(&mut d);
        let (session, pane) = with_history(&mut d, c, 60);
        let held = i64::try_from(retained(&d, session, pane)).unwrap();

        for _ in 0..4 {
            let out = d.handle(c, &ClientMsg::Scroll { pane, to: ScrollTarget::Pages(-10) }, 0);
            assert_eq!(snapshot_of(&out).region.top, -held, "clamped to the oldest line retained");
        }
        // And `Row` naming a line that was never printed is the same answer.
        let out = d.handle(c, &ClientMsg::Scroll { pane, to: ScrollTarget::Row(-999_999) }, 0);
        assert_eq!(snapshot_of(&out).region.top, -held);
    }

    /// A pane with no history at all answers a page-up with the live viewport,
    /// because that is where the view is and the region says so. An empty
    /// window would be a blank screen; a refusal would be a key reporting a
    /// fault for doing the only thing it could.
    #[test]
    fn a_page_up_in_a_pane_with_no_scrollback_answers_with_the_live_viewport() {
        let mut d = daemon();
        let c = join(&mut d);
        let (session, pane) = with_history(&mut d, c, 0);
        assert_eq!(retained(&d, session, pane), 0);

        let out = d.handle(c, &ClientMsg::Scroll { pane, to: ScrollTarget::Pages(-3) }, 0);
        let snap = snapshot_of(&out);
        assert_eq!(snap.region, Region { top: 0, bot: 24, left: 0, right: 80 });
        assert!(
            d.clients.get(c).unwrap().scroll.is_empty(),
            "a view that never moved is not a view the daemon must remember"
        );
    }

    /// The cap is artm-grid's and a client cannot raise it. If this regresses,
    /// one `RequestSnapshot` costs the whole retained history on the socket —
    /// the cost the viewport clamp exists to bound.
    #[test]
    fn a_request_for_more_rows_than_the_cap_is_cut_back_to_it() {
        let mut d = daemon();
        let c = join(&mut d);
        let (_, pane) = with_history(&mut d, c, 3_000);
        let out = d.handle(
            c,
            &ClientMsg::RequestSnapshot {
                pane,
                region: Region { top: -50_000, bot: 0, left: 0, right: 80 },
            },
            0,
        );
        let snap = snapshot_of(&out);
        assert_eq!(snap.rows.len(), usize::from(artm_grid::MAX_WINDOW_ROWS));
        assert_eq!(snap.region.top, -i64::from(artm_grid::MAX_WINDOW_ROWS));
        assert_eq!(snap.region.bot, 0, "the anchor is kept; the top is raised");
    }

    /// The lie this change could most easily have shipped. A client scrolled
    /// back is reading something; the pane printing underneath it must not
    /// slide that something off the top of the screen while artm goes on
    /// calling it the same position.
    #[test]
    fn a_pane_printing_under_a_scrolled_client_does_not_move_what_that_client_sees() {
        let mut d = daemon();
        let c = join(&mut d);
        let (session, pane) = with_history(&mut d, c, 60);

        let out = d.handle(c, &ClientMsg::Scroll { pane, to: ScrollTarget::Pages(-1) }, 0);
        let before = snapshot_text(snapshot_of(&out));
        assert_eq!(snapshot_of(&out).region.top, -24);

        feed(&mut d, session, pane, 10, 60);

        // `Lines(0)` is "re-read where I am", which is what a client sends when
        // a delta told it the pane moved.
        let out = d.handle(c, &ClientMsg::Scroll { pane, to: ScrollTarget::Lines(0) }, 0);
        let snap = snapshot_of(&out);
        assert_eq!(snapshot_text(snap), before, "the same lines, still");
        assert_eq!(snap.region.top, -34, "ten lines further back, because ten lines arrived");
    }

    /// Two clients, one session, one grid. A scroll is the scroller's: the
    /// other client's view stays live and the pane itself never moves, which
    /// is the whole reason the position is the client's state.
    #[test]
    fn two_clients_attached_to_one_session_scroll_independently() {
        let mut d = daemon();
        let a = join(&mut d);
        let (session, pane) = with_history(&mut d, a, 60);
        let b = join(&mut d);
        d.handle(
            b,
            &ClientMsg::Attach { session: Some(session), caps: caps(), passthrough: false },
            0,
        );

        let out = d.handle(a, &ClientMsg::Scroll { pane, to: ScrollTarget::Pages(-1) }, 0);
        assert_eq!(snapshot_of(&out).region.top, -24);
        assert!(out.iter().all(|o| o.to == a), "nobody else is told where a client is looking");

        let out = d.handle(b, &ClientMsg::Scroll { pane, to: ScrollTarget::Lines(0) }, 0);
        assert_eq!(snapshot_of(&out).region.top, 0, "b never scrolled, so b is at the bottom");

        let out = d.handle(a, &ClientMsg::Scroll { pane, to: ScrollTarget::Lines(0) }, 0);
        assert_eq!(snapshot_of(&out).region.top, -24, "and a is where a left itself");
        assert!(d.clients.get(b).unwrap().scroll.is_empty());
    }

    /// The one refusal left, and it is not about plumbing: while a full-screen
    /// program is drawing, nothing is archived, so the rows "above" the pane
    /// are the shell's from before the program started. Serving them would
    /// hand the user another program's screen and call it this one's history.
    #[test]
    fn a_scroll_while_the_alternate_screen_is_up_is_refused_and_says_whose_history_it_would_be() {
        let mut d = daemon();
        let c = join(&mut d);
        let (session, pane) = with_history(&mut d, c, 60);
        d.reg.get_mut(session).unwrap().pane_mut(pane).unwrap().feed(b"\x1b[?1049h");

        let out = d.handle(c, &ClientMsg::Scroll { pane, to: ScrollTarget::Pages(-1) }, 0);
        match &out[0].msg {
            DaemonMsg::Error { code, text } => {
                assert_eq!(*code, ErrorCode::InvalidRequest);
                assert!(text.contains("alternate screen"), "{text}");
                assert!(text.contains("before this program"), "{text}");
            }
            other => panic!("expected the alternate screen to be named, got {other:?}"),
        }
        // Returning to the bottom is never refused: it is where the view is.
        let out = d.handle(c, &ClientMsg::Scroll { pane, to: ScrollTarget::Bottom }, 0);
        assert_eq!(snapshot_of(&out).region.top, 0);
    }

    #[test]
    fn returning_to_the_bottom_forgets_where_the_client_was_looking() {
        let mut d = daemon();
        let c = join(&mut d);
        let (_, pane) = with_history(&mut d, c, 60);
        d.handle(c, &ClientMsg::Scroll { pane, to: ScrollTarget::Top }, 0);
        assert_eq!(d.clients.get(c).unwrap().scroll.len(), 1);
        let out = d.handle(c, &ClientMsg::Scroll { pane, to: ScrollTarget::Bottom }, 0);
        assert_eq!(snapshot_of(&out).region.top, 0);
        assert!(d.clients.get(c).unwrap().scroll.is_empty());
    }

    /// A view belongs to an attachment. Reattaching paints the live viewport,
    /// so a remembered position would have the daemon serving the past to a
    /// client drawing the present.
    #[test]
    fn detaching_forgets_where_a_client_was_looking() {
        let mut d = daemon();
        let c = join(&mut d);
        let (_, pane) = with_history(&mut d, c, 60);
        d.handle(c, &ClientMsg::Scroll { pane, to: ScrollTarget::Pages(-1) }, 0);
        d.handle(c, &ClientMsg::Detach, 0);
        assert!(d.clients.get(c).unwrap().scroll.is_empty());
    }

    /// `RequestSnapshot` reaching above the viewport used to be refused
    /// because nothing could carry the answer. It is a bounded window now, and
    /// it does *not* move the client's own view: the two requests are
    /// different questions.
    #[test]
    fn a_snapshot_of_a_negative_region_is_served_as_a_bounded_window() {
        let mut d = daemon();
        let c = join(&mut d);
        let (_, pane) = with_history(&mut d, c, 60);
        let out = d.handle(
            c,
            &ClientMsg::RequestSnapshot {
                pane,
                region: Region { top: -10, bot: -2, left: 0, right: 80 },
            },
            0,
        );
        let snap = snapshot_of(&out);
        assert_eq!(snap.region, Region { top: -10, bot: -2, left: 0, right: 80 });
        assert_eq!(snap.rows.len(), 8);
        assert!(
            d.clients.get(c).unwrap().scroll.is_empty(),
            "asking for a region is not scrolling to it"
        );
    }

    /// The window a clamp emptied is refused rather than answered with no
    /// rows: a snapshot of nothing is indistinguishable from a pane that went
    /// blank, and the client would draw the blank.
    #[test]
    fn a_snapshot_of_history_a_pane_does_not_have_is_refused_with_what_it_does_have() {
        let mut d = daemon();
        let c = join(&mut d);
        let (_, pane) = with_history(&mut d, c, 0);
        let out = d.handle(
            c,
            &ClientMsg::RequestSnapshot {
                pane,
                region: Region { top: -10, bot: -2, left: 0, right: 80 },
            },
            0,
        );
        match &out[0].msg {
            DaemonMsg::Error { code, text } => {
                assert_eq!(*code, ErrorCode::InvalidRequest);
                assert!(text.contains("retains 0 rows"), "{text}");
            }
            other => panic!("{other:?}"),
        }
    }

    /// The arithmetic on its own, over every target and every starting point:
    /// whatever is asked for, the answer is a row this pane still holds.
    #[test]
    fn every_scroll_target_lands_inside_the_history_the_pane_retains() {
        for retained in [0u64, 1, 24, 1_000] {
            for current in [0u64, 1, retained / 2, retained] {
                for to in [
                    ScrollTarget::Bottom,
                    ScrollTarget::Top,
                    ScrollTarget::Lines(i32::MIN),
                    ScrollTarget::Lines(-7),
                    ScrollTarget::Lines(0),
                    ScrollTarget::Lines(i32::MAX),
                    ScrollTarget::Pages(i32::MIN),
                    ScrollTarget::Pages(-1),
                    ScrollTarget::Pages(1),
                    ScrollTarget::Row(i64::MIN),
                    ScrollTarget::Row(-3),
                    ScrollTarget::Row(i64::MAX),
                ] {
                    let got = scroll_offset(to, current, 24, retained);
                    assert!(got <= retained, "{to:?} from {current} of {retained} gave {got}");
                }
            }
        }
        // And the directions are the ones `ScrollTarget` documents.
        assert_eq!(scroll_offset(ScrollTarget::Lines(-3), 0, 24, 100), 3, "negative goes back");
        assert_eq!(scroll_offset(ScrollTarget::Lines(3), 10, 24, 100), 7, "positive comes forward");
        assert_eq!(scroll_offset(ScrollTarget::Pages(-2), 0, 24, 100), 48);
        assert_eq!(scroll_offset(ScrollTarget::Lines(0), 17, 24, 100), 17, "zero is a re-read");
        assert_eq!(scroll_offset(ScrollTarget::Row(-5), 99, 24, 100), 5, "a row is absolute");
    }

    #[test]
    fn an_empty_snapshot_region_is_refused_rather_than_answered_with_nothing() {
        let mut d = daemon();
        let c = join(&mut d);
        let session = create(&mut d, c, "work");
        d.handle(
            c,
            &ClientMsg::Attach { session: Some(session), caps: caps(), passthrough: false },
            0,
        );
        let pane = d.reg.get(session).and_then(artm_session::Session::focus).unwrap();
        let out = d.handle(
            c,
            &ClientMsg::RequestSnapshot {
                pane,
                region: Region { top: 5, bot: 5, left: 0, right: 0 },
            },
            0,
        );
        match &out[0].msg {
            DaemonMsg::Error { code, .. } => assert_eq!(*code, ErrorCode::InvalidRequest),
            other => panic!("{other:?}"),
        }
    }

    // ---- events ----

    #[test]
    fn a_subscriber_gets_the_events_its_topics_ask_for_and_not_the_others() {
        let mut d = daemon();
        let c = join(&mut d);
        d.handle(
            c,
            &ClientMsg::Subscribe(Subscription {
                topics: TopicSet::SESSION,
                since_seq: None,
                filter: artm_proto::EventFilter::default(),
                coalesce_ms: 0,
            }),
            0,
        );
        let out = d.handle(
            c,
            &ClientMsg::CreateSession {
                name: Some("work".into()),
                cwd: Some("/tmp".into()),
                size: SIZE,
                branch: None,
                from_ref: None,
            },
            5,
        );
        let events: Vec<&Event> = out
            .iter()
            .filter_map(|o| match &o.msg {
                DaemonMsg::Events(e) => Some(e),
                _ => None,
            })
            .flatten()
            .collect();
        assert!(
            events.iter().any(|e| matches!(e.payload, Payload::SessionCreated { .. })),
            "{events:?}"
        );
        assert!(
            events.iter().all(|e| !matches!(e.payload, Payload::PaneCreated { .. })),
            "PANE was not subscribed to: {events:?}"
        );
    }

    #[test]
    fn a_coalescing_subscriber_waits_for_its_window_and_then_gets_the_batch() {
        let mut d = daemon();
        let c = join(&mut d);
        d.handle(
            c,
            &ClientMsg::Subscribe(Subscription {
                topics: TopicSet::all(),
                since_seq: None,
                filter: artm_proto::EventFilter::default(),
                coalesce_ms: 100,
            }),
            0,
        );
        let out = d.handle(
            c,
            &ClientMsg::CreateSession {
                name: None,
                cwd: Some("/tmp".into()),
                size: SIZE,
                branch: None,
                from_ref: None,
            },
            10,
        );
        assert!(
            out.iter().all(|o| !matches!(o.msg, DaemonMsg::Events(_))),
            "the window has not elapsed: {out:?}"
        );
        assert!(
            d.tick(50).iter().all(|o| !matches!(o.msg, DaemonMsg::Events(_))),
            "and still has not"
        );
        let out = d.tick(200);
        let batch = out
            .iter()
            .find_map(|o| match &o.msg {
                DaemonMsg::Events(e) => Some(e),
                _ => None,
            })
            .expect("the batch arrives once the window closes");
        assert!(batch.len() >= 2, "a window's worth of events arrives as one message: {batch:?}");
    }

    // --------------------------------------------- the notification command

    /// Spawn one harness and hand back its run id.
    fn spawn_run(d: &mut Daemon, c: ClientId, session: SessionId) -> artm_core::RunId {
        let out = d.handle(
            c,
            &ClientMsg::SpawnHarness {
                session,
                harness: "claude".to_owned(),
                label: Some("fix-parser".to_owned()),
                branch: None,
            },
            20,
        );
        assert!(
            !only(&out, c).iter().any(|m| matches!(m, DaemonMsg::Error { .. })),
            "the fixture must spawn: {:?}",
            only(&out, c)
        );
        d.runs.iter().map(|r| r.id).last().expect("a run was made")
    }

    /// **The half of the product's promise that survives detachment.**
    /// `notify.command` was fully specified in the schema, with a considered
    /// default argv, and had no consumer anywhere in the workspace.
    #[test]
    fn a_run_that_starts_waiting_queues_the_notification_command() {
        let mut d = daemon_with_harness(harness_spec("claude", false), ScriptedGit::default());
        let c = join(&mut d);
        let session = create(&mut d, c, "work");
        let run = spawn_run(&mut d, c, session);
        let _ = d.take_notifications();

        let _ = d.change_state(
            run,
            TaskState::AwaitingInput,
            Confidence::Certain,
            Reason::ModelAsked,
            1_000,
        );

        let jobs = d.take_notifications();
        assert_eq!(jobs.len(), 1, "one transition, one notification: {jobs:?}");
        let argv = jobs[0].argv();
        assert_eq!(argv.first().map(String::as_str), Some("notify-send"));
        assert!(
            argv.iter().any(|a| a.contains("awaiting_input")),
            "and it says what happened: {argv:?}"
        );
        assert!(argv.iter().any(|a| a.contains("work")), "and where: {argv:?}");
    }

    /// A state nobody asked about queues nothing. The default `on` list is
    /// three states and a daemon that ran the command on every transition would
    /// be a desktop notification per keystroke of agent output.
    #[test]
    fn an_uninteresting_transition_queues_no_command() {
        let mut d = daemon_with_harness(harness_spec("claude", false), ScriptedGit::default());
        let c = join(&mut d);
        let session = create(&mut d, c, "work");
        let run = spawn_run(&mut d, c, session);
        let _ = d.take_notifications();

        let _ =
            d.change_state(run, TaskState::Working, Confidence::Certain, Reason::Starting, 1_000);
        assert!(d.take_notifications().is_empty());
    }

    /// `min_interval` holds the second one, and `coalesce` makes the holding
    /// honest: the count rides the next notification that *is* sent, so a user
    /// who stepped away does not hear about the first agent and none of the
    /// others.
    #[test]
    fn a_burst_is_one_notification_that_counts_the_rest() {
        let mut d = daemon_with_harness(harness_spec("claude", false), ScriptedGit::default());
        let c = join(&mut d);
        let session = create(&mut d, c, "work");
        let first = spawn_run(&mut d, c, session);
        let second = spawn_run(&mut d, c, session);
        let _ = d.take_notifications();

        let _ = d.change_state(
            first,
            TaskState::AwaitingInput,
            Confidence::Certain,
            Reason::ModelAsked,
            1_000,
        );
        assert_eq!(d.take_notifications().len(), 1, "the first goes out at once");

        // Inside the default ten-second interval.
        let _ = d.change_state(
            second,
            TaskState::AwaitingInput,
            Confidence::Certain,
            Reason::ModelAsked,
            2_000,
        );
        assert!(d.take_notifications().is_empty(), "the second is held");

        // Past it: the held one is counted onto this.
        let _ = d.change_state(
            first,
            TaskState::Failed,
            Confidence::Certain,
            Reason::ModelAsked,
            20_000,
        );
        let jobs = d.take_notifications();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].vars.coalesced, 1, "and says there was another: {:?}", jobs[0].vars);
    }

    #[test]
    fn a_resuming_subscriber_is_caught_up_from_the_sequence_it_names() {
        let mut d = daemon();
        let c = join(&mut d);
        create(&mut d, c, "one");
        let after_first = d.seq();
        create(&mut d, c, "two");
        let out = d.handle(
            c,
            &ClientMsg::Subscribe(Subscription {
                topics: TopicSet::all(),
                since_seq: Some(after_first),
                filter: artm_proto::EventFilter::default(),
                coalesce_ms: 100,
            }),
            0,
        );
        let backlog = out
            .iter()
            .find_map(|o| match &o.msg {
                DaemonMsg::Events(e) => Some(e),
                _ => None,
            })
            .expect("a resuming subscriber is caught up at once, not on the next tick");
        assert!(backlog.iter().all(|e| e.seq > after_first), "{backlog:?}");
        assert!(
            backlog.iter().any(
                |e| matches!(&e.payload, Payload::SessionCreated { name, .. } if name == "two")
            ),
            "{backlog:?}"
        );
    }

    #[test]
    fn unsubscribing_stops_the_stream() {
        let mut d = daemon();
        let c = join(&mut d);
        d.handle(
            c,
            &ClientMsg::Subscribe(Subscription {
                coalesce_ms: 0,
                topics: TopicSet::all(),
                ..Subscription::default()
            }),
            0,
        );
        d.handle(c, &ClientMsg::Unsubscribe, 0);
        let out = create_out(&mut d, c);
        assert!(out.iter().all(|o| !matches!(o.msg, DaemonMsg::Events(_))), "{out:?}");
    }

    fn create_out(d: &mut Daemon, client: ClientId) -> Vec<Out> {
        d.handle(
            client,
            &ClientMsg::CreateSession {
                name: None,
                cwd: Some("/tmp".into()),
                size: SIZE,
                branch: None,
                from_ref: None,
            },
            1,
        )
    }

    // ---- hooks ----

    /// A configured point queues exactly one dispatch, with the facts the
    /// thread that runs it cannot ask for.
    #[test]
    fn creating_a_session_queues_the_hook_point_it_reached() {
        let mut cfg = config();
        cfg.config.hook.push(artm_config::schema::HookSpec {
            on: "session.post_create".to_owned(),
            run: vec!["/bin/true".to_owned()],
            ..artm_config::schema::HookSpec::default()
        });
        let mut sup = MockSupervisor::new();
        sup.push_script(Script::say("$ "));
        let mut d = Daemon::new(cfg, Box::new(sup), Box::new(RefusingProber), 0);
        let c = join(&mut d);
        let _ = create(&mut d, c, "work");

        let queued = d.take_hooks();
        assert_eq!(queued.len(), 1, "{queued:?}");
        assert_eq!(queued[0].point, "session.post_create");
        let vars = queued[0].vars.to_vars();
        assert_eq!(vars.get("session"), Some("work"), "the hook can name the session");
        assert!(
            d.take_hooks().is_empty(),
            "taking is taking: a hook queued once must not run twice"
        );
    }

    /// And a daemon nobody configured hooks for queues nothing at all, which is
    /// what keeps this free for everyone who does not use hooks.
    #[test]
    fn a_point_with_no_hooks_configured_queues_nothing() {
        let mut d = daemon();
        let c = join(&mut d);
        let _ = create(&mut d, c, "work");
        assert!(d.take_hooks().is_empty());
    }

    /// The verb that used to start a run here, and what it says now.
    #[test]
    fn spawning_a_run_is_refused_and_names_the_way_in() {
        let mut d = daemon();
        let c = join(&mut d);
        let session = create(&mut d, c, "work");
        let out = d.handle(
            c,
            &ClientMsg::SpawnRun { session, pane: None, prompt: "fix it".into(), label: None },
            0,
        );
        match &out[0].msg {
            DaemonMsg::Error { code, text } => {
                assert_eq!(*code, ErrorCode::InvalidRequest);
                assert!(text.contains("artm agent spawn"), "the way in must be named: {text}");
                assert!(text.contains("[[harness]]"), "and where it comes from: {text}");
            }
            other => panic!("{other:?}"),
        }
        assert!(d.runs.is_empty(), "and nothing was recorded");
    }

    // ---- runs ----

    #[test]
    fn a_wait_on_a_run_that_has_already_finished_is_answered_at_once() {
        let mut d = daemon();
        let c = join(&mut d);
        let session = create(&mut d, c, "work");
        let token = token_for(&d, session);
        d.handle(
            c,
            &ClientMsg::ReportAgentState {
                token: token.clone(),
                report: artm_proto::AgentReport {
                    label: Some("job".to_owned()),
                    ..report(TaskState::Working, Confidence::Certain)
                },
            },
            0,
        );
        let run = d.runs.iter().next().unwrap().id;
        d.handle(
            c,
            &ClientMsg::ReportAgentState {
                token,
                report: report(TaskState::Finished, Confidence::Certain),
            },
            10,
        );
        let out = d.handle(
            c,
            &ClientMsg::Wait { run: Some(run), label: None, state: None, timeout_ms: None },
            20,
        );
        match &out[0].msg {
            DaemonMsg::WaitResult { state, timed_out, code, .. } => {
                assert_eq!(*state, TaskState::Finished);
                assert!(!*timed_out);
                // A harness reported that it is done; it reported no exit code,
                // and the daemon invents none. The code arrives when the pane's
                // child exits, which is a different fact about a different
                // thing.
                assert_eq!(*code, None);
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_wait_is_released_by_the_transition_it_was_waiting_for() {
        let mut d = daemon();
        let c = join(&mut d);
        let session = create(&mut d, c, "work");
        // An agent exists because something in its pane said so, which is the
        // only way one exists now.
        d.handle(
            c,
            &ClientMsg::ReportAgentState {
                token: token_for(&d, session),
                report: artm_proto::AgentReport {
                    label: Some("job".to_owned()),
                    ..report(TaskState::Working, Confidence::Certain)
                },
            },
            5,
        );
        let out = d.handle(
            c,
            &ClientMsg::Wait {
                run: None,
                label: Some("job".to_owned()),
                state: Some(TaskState::AwaitingInput),
                timeout_ms: None,
            },
            10,
        );
        assert!(out.is_empty(), "nothing to say yet: {out:?}");

        let out = d.handle(
            c,
            &ClientMsg::ReportAgentState {
                token: token_for(&d, session),
                report: report(TaskState::AwaitingInput, Confidence::Certain),
            },
            20,
        );
        let answered = out.iter().any(|o| {
            o.to == c && matches!(&o.msg, DaemonMsg::WaitResult { state, .. } if *state == TaskState::AwaitingInput)
        });
        assert!(answered, "{out:?}");
    }

    #[test]
    fn a_wait_that_times_out_reports_the_state_the_run_is_actually_in() {
        let mut d = daemon();
        let c = join(&mut d);
        let session = create(&mut d, c, "work");
        d.handle(
            c,
            &ClientMsg::ReportAgentState {
                token: token_for(&d, session),
                report: report(TaskState::Starting, Confidence::Certain),
            },
            0,
        );
        let run = d.runs.iter().next().unwrap().id;
        d.handle(
            c,
            &ClientMsg::Wait {
                run: Some(run),
                label: None,
                state: Some(TaskState::Finished),
                timeout_ms: Some(1_000),
            },
            0,
        );
        assert!(d.tick(500).iter().all(|o| !matches!(o.msg, DaemonMsg::WaitResult { .. })));
        let out = d.tick(1_001);
        match out.iter().find_map(|o| match &o.msg {
            DaemonMsg::WaitResult { state, timed_out, .. } => Some((*state, *timed_out)),
            _ => None,
        }) {
            Some((state, timed_out)) => {
                assert!(timed_out);
                assert_eq!(state, TaskState::Starting, "not a fabricated state");
            }
            None => panic!("the wait was never answered: {out:?}"),
        }
    }

    #[test]
    fn a_wait_naming_nothing_is_refused() {
        let mut d = daemon();
        let c = join(&mut d);
        let out = d.handle(
            c,
            &ClientMsg::Wait { run: None, label: None, state: None, timeout_ms: None },
            0,
        );
        match &out[0].msg {
            DaemonMsg::Error { code, .. } => assert_eq!(*code, ErrorCode::InvalidRequest),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_client_that_hangs_up_takes_its_waits_with_it() {
        let mut d = daemon();
        let c = join(&mut d);
        let session = create(&mut d, c, "work");
        d.handle(
            c,
            &ClientMsg::ReportAgentState {
                token: token_for(&d, session),
                report: report(TaskState::Working, Confidence::Certain),
            },
            0,
        );
        let run = d.runs.iter().next().unwrap().id;
        d.handle(
            c,
            &ClientMsg::Wait { run: Some(run), label: None, state: None, timeout_ms: Some(10) },
            0,
        );
        d.forget(c, 1);
        assert!(d.tick(100).is_empty(), "a reply for a client that is gone is not computed");
    }

    // ---- backpressure ----

    /// What the transport does when it accepts everything, which is the
    /// ordinary case and the one the per-client baselines are measured
    /// against.
    fn commit_all(d: &mut Daemon, out: &[Out]) {
        for o in out {
            d.committed(o.to, &Adopt::of(&o.msg));
        }
    }

    /// A client's mirror of one pane, primed from the snapshot the daemon sent
    /// it, so a test can assert that a delta *applies* rather than that it
    /// exists.
    fn mirror_of(out: &[Out], client: ClientId, pane: PaneId) -> artm_grid::Grid {
        let snap = out
            .iter()
            .find_map(|o| match &o.msg {
                DaemonMsg::Snapshot { pane: p, grid } if o.to == client && *p == pane => Some(grid),
                _ => None,
            })
            .expect("the daemon snapshots every pane on attach");
        let mut g = artm_grid::Grid::with_size(snap.size);
        g.restore(snap).expect("a snapshot restores");
        g
    }

    fn frame_for(out: &[Out], client: ClientId) -> Option<Vec<(PaneId, GridDelta)>> {
        out.iter().find_map(|o| match &o.msg {
            DaemonMsg::FrameDelta { panes, .. } if o.to == client => Some(panes.clone()),
            _ => None,
        })
    }

    /// Attach one client and return the session, its focused pane and the
    /// client's own mirror of it.
    fn attached(d: &mut Daemon, c: ClientId) -> (SessionId, PaneId, artm_grid::Grid) {
        let session = create(d, c, "work");
        let out = d.handle(
            c,
            &ClientMsg::Attach { session: Some(session), caps: caps(), passthrough: false },
            0,
        );
        commit_all(d, &out);
        let pane = d.reg.get(session).and_then(artm_session::Session::focus).unwrap();
        let mut mirror = mirror_of(&out, c, pane);
        // The shell's first output, applied to the mirror as a real client
        // would, so the mirror and the pane start out agreeing.
        let first = d.tick(1);
        commit_all(d, &first);
        if let Some(panes) = frame_for(&first, c) {
            for (_, delta) in &panes {
                mirror.apply(delta).expect("the first frame applies");
            }
        }
        (session, pane, mirror)
    }

    fn write_to(d: &mut Daemon, session: SessionId, pane: PaneId, bytes: &[u8]) {
        d.reg.get_mut(session).unwrap().pane_mut(pane).unwrap().feed(bytes);
    }

    /// **The point of the whole design.** A client that could not be handed a
    /// frame is not resynced — it is coalesced. It misses the intermediate
    /// frame, and the next delta it receives still applies to the screen it
    /// actually has, because its baseline never moved past what it was given.
    ///
    /// If this regresses, a slow client is sent a full grid for being slow, or
    /// worse, a delta against a screen it never saw — which its mirror refuses,
    /// so the symptom is a client that freezes and then resyncs forever.
    #[test]
    fn a_client_whose_lane_was_full_applies_the_next_delta_to_the_screen_it_really_has() {
        let mut d = daemon();
        let c = join(&mut d);
        let (session, pane, mut mirror) = attached(&mut d, c);

        // A frame this client cannot be handed: the transport says one is
        // already in flight.
        d.note_outbound(c, 0, true);
        write_to(&mut d, session, pane, b"the frame that was missed\r\n");
        let missed = d.tick(2);
        commit_all(&mut d, &missed);
        assert!(
            frame_for(&missed, c).is_none(),
            "a client with a frame in flight is not sent another: {missed:?}"
        );
        assert!(
            missed.iter().all(|o| !matches!(o.msg, DaemonMsg::Snapshot { .. })),
            "and it is certainly not sent a full grid for being slow: {missed:?}"
        );

        // The lane drains, and more output arrives in the meantime.
        write_to(&mut d, session, pane, b"and the frame after it\r\n");
        d.note_outbound(c, 0, false);
        let out = d.tick(3);
        commit_all(&mut d, &out);
        let panes = frame_for(&out, c).expect("the coalesced frame");
        for (p, delta) in &panes {
            assert_eq!(*p, pane);
            mirror.apply(delta).expect("the delta applies to the mirror as it stands");
        }
        let live = d.reg.get(session).unwrap().pane(pane).unwrap().grid.snapshot(Region::viewport(
            d.reg.get(session).unwrap().pane(pane).unwrap().grid.size(),
        ));
        assert_eq!(
            mirror.snapshot(Region::viewport(mirror.size())).rows,
            live.rows,
            "and it leaves the client looking at both lines, not just the second"
        );
    }

    /// Commit-on-send, stated as the thing that is *not* done: a frame the
    /// transport did not take leaves the baseline where it was, so the next
    /// frame carries the missed ops as well as the new ones.
    #[test]
    fn the_baseline_does_not_advance_when_a_frame_is_not_committed() {
        let mut d = daemon();
        let c = join(&mut d);
        let (session, pane, _) = attached(&mut d, c);
        let before = d.clients.get(c).unwrap().frames.baseline(pane).expect("primed by the attach");

        write_to(&mut d, session, pane, b"one\r\n");
        let first = frame_for(&d.tick(2), c).expect("a frame");
        assert_eq!(first[0].1.base_seq, before);
        assert_eq!(
            d.clients.get(c).unwrap().frames.baseline(pane),
            Some(before),
            "computing a frame is not adopting it"
        );

        write_to(&mut d, session, pane, b"two\r\n");
        let second = frame_for(&d.tick(3), c).expect("a frame");
        assert_eq!(second[0].1.base_seq, before, "still the baseline the client is really at");
        assert!(
            second[0].1.ops.len() > first[0].1.ops.len(),
            "and it carries what the uncommitted frame carried as well"
        );
    }

    /// A client that missed a frame must get the next one when its lane
    /// drains, not whenever the pane next happens to change — a shell that
    /// printed its last line and went quiet would otherwise leave that client
    /// a frame behind indefinitely.
    #[test]
    fn a_drained_lane_re_renders_for_that_client_and_for_nobody_else() {
        let mut d = daemon();
        let slow = join(&mut d);
        let fast = join(&mut d);
        let (session, pane, _) = attached(&mut d, slow);
        let out = d.handle(
            fast,
            &ClientMsg::Attach { session: Some(session), caps: caps(), passthrough: false },
            0,
        );
        commit_all(&mut d, &out);

        d.note_outbound(slow, 0, true);
        write_to(&mut d, session, pane, b"output\r\n");
        let out = d.tick(2);
        commit_all(&mut d, &out);
        assert!(frame_for(&out, slow).is_none(), "the slow client is coalesced");
        assert!(frame_for(&out, fast).is_some(), "the fast one is not");

        // Nothing changes in the session; only the lane drains.
        d.note_outbound(slow, 0, false);
        let out = d.tick(3);
        commit_all(&mut d, &out);
        assert!(frame_for(&out, slow).is_some(), "the drain is what re-renders: {out:?}");
        assert!(
            frame_for(&out, fast).is_none(),
            "and a re-render is for the client that needed it, not a broadcast: {out:?}"
        );
    }

    /// The cost of the whole mechanism to everybody else, which must be none.
    /// A client sharing a session with one that cannot keep up receives
    /// exactly the frames it would have received alone, with the sequence
    /// numbers it would have had.
    #[test]
    fn a_slow_client_changes_nothing_about_what_the_fast_one_receives() {
        let alone = {
            let mut d = daemon();
            let c = join(&mut d);
            let (session, pane, _) = attached(&mut d, c);
            let mut seen = Vec::new();
            for tick in 2..6 {
                write_to(&mut d, session, pane, format!("line {tick}\r\n").as_bytes());
                let out = d.tick(tick);
                commit_all(&mut d, &out);
                seen.push(frame_for(&out, c));
            }
            seen
        };

        let mut d = daemon();
        let fast = join(&mut d);
        let slow = join(&mut d);
        let (session, pane, _) = attached(&mut d, fast);
        let out = d.handle(
            slow,
            &ClientMsg::Attach { session: Some(session), caps: caps(), passthrough: false },
            0,
        );
        commit_all(&mut d, &out);
        let mut seen = Vec::new();
        for tick in 2..6 {
            // The slow client never takes anything, for every tick.
            d.note_outbound(slow, CLIENT_QUEUE_BUDGET, true);
            write_to(&mut d, session, pane, format!("line {tick}\r\n").as_bytes());
            let out = d.tick(tick);
            commit_all(&mut d, &out);
            assert!(frame_for(&out, slow).is_none());
            seen.push(frame_for(&out, fast));
        }
        assert_eq!(seen, alone, "the fast client's frames are byte-for-byte what they would be");
    }

    /// The resync path that remains, and the one the review did not delete:
    /// a frame the transport refused although it said it was free means the
    /// two disagreed about what is in flight, and the honest repair is the
    /// authoritative screen rather than a cleverer delta.
    #[test]
    fn a_frame_refused_by_a_lane_that_said_it_was_free_is_repaired_with_a_snapshot() {
        let mut d = daemon();
        let c = join(&mut d);
        let (session, pane, _) = attached(&mut d, c);
        write_to(&mut d, session, pane, b"output\r\n");
        let out = d.tick(2);
        let panes = frame_for(&out, c).expect("a frame");
        let ids: Vec<PaneId> = panes.iter().map(|(p, _)| *p).collect();

        d.frame_refused(c, &ids);
        assert_eq!(d.clients.get(c).unwrap().owes_snapshot, vec![pane]);
        d.note_outbound(c, 0, false);
        let out = d.tick(3);
        assert!(
            out.iter().any(|o| o.to == c && matches!(o.msg, DaemonMsg::Snapshot { .. })),
            "the snapshot that was owed: {out:?}"
        );
        assert!(d.clients.get(c).unwrap().owes_snapshot.is_empty());
    }

    // ---- shutdown and idleness ----

    #[test]
    fn killing_the_server_answers_the_client_and_then_stops_accepting() {
        let mut d = daemon();
        let c = join(&mut d);
        assert!(!d.is_shutting_down());
        let out = d.handle(c, &ClientMsg::KillServer, 0);
        assert!(out.iter().any(|o| o.to == c && o.msg == DaemonMsg::Detached), "{out:?}");
        assert!(d.is_shutting_down());
    }

    #[test]
    fn killing_a_session_detaches_everybody_and_ends_its_runs() {
        let mut d = daemon();
        let a = join(&mut d);
        let b = join(&mut d);
        let session = create(&mut d, a, "work");
        for c in [a, b] {
            d.handle(
                c,
                &ClientMsg::Attach { session: Some(session), caps: caps(), passthrough: false },
                0,
            );
        }
        d.handle(
            a,
            &ClientMsg::ReportAgentState {
                token: token_for(&d, session),
                report: report(TaskState::Working, Confidence::Certain),
            },
            0,
        );
        let run = d.runs.iter().next().unwrap().id;

        let out = d.handle(a, &ClientMsg::KillSession { session }, 100);
        assert!(d.reg.get(session).is_none());
        assert_eq!(d.runs.get(run).unwrap().state, TaskState::Killed);
        assert!(d.runs.get(run).unwrap().is_over());
        for c in [a, b] {
            // Either shape ends the attachment; which one a client gets depends
            // only on `Features::DETACH_REASON`, and the asker gets the plain
            // one because its `Detached` is the acknowledgement `artm kill`
            // prints off. See `close_session`.
            assert!(
                only(&out, c)
                    .iter()
                    .any(|m| matches!(m, DaemonMsg::Detached | DaemonMsg::DetachedBecause { .. })),
                "{c:?} was not detached: {out:?}"
            );
            assert!(d.clients.get(c).unwrap().attached.is_none());
        }
    }

    #[test]
    fn a_daemon_with_no_sessions_expires_when_idle_shutdown_says_so() {
        let mut d = daemon();
        d.cfg.config.daemon.idle_shutdown = artm_config::schema::Millis(1_000);
        assert!(!d.idle_expired(500));
        assert!(d.idle_expired(1_500));

        let c = join(&mut d);
        create(&mut d, c, "work");
        assert!(!d.idle_expired(100_000), "a daemon with a session is not idle");
    }

    #[test]
    fn idle_shutdown_defaults_to_never_because_runs_outlive_clients() {
        let d = daemon();
        assert!(d.cfg.config.daemon.idle_shutdown.is_never());
        assert!(!d.idle_expired(u64::MAX));
    }

    #[test]
    fn a_daemon_with_nothing_running_does_not_ask_for_frames() {
        let mut d = daemon();
        assert!(!d.wants_frames());
        let c = join(&mut d);
        create(&mut d, c, "work");
        assert!(
            d.wants_frames(),
            "a live pane has to be drained whether or not anybody is looking"
        );
    }

    // ---- configuration ----

    #[test]
    fn a_reload_that_changes_the_socket_reports_that_it_needs_a_restart() {
        let mut d = daemon();
        let c = join(&mut d);
        d.handle(
            c,
            &ClientMsg::Subscribe(Subscription {
                coalesce_ms: 0,
                topics: TopicSet::all(),
                ..Subscription::default()
            }),
            0,
        );
        let mut next = config();
        next.config.daemon.socket = Some(std::path::PathBuf::from("/tmp/elsewhere.sock"));
        let out = d.reload(next, 10);
        let errors = out.iter().find_map(|o| match &o.msg {
            DaemonMsg::Events(e) => e.iter().find_map(|e| match &e.payload {
                Payload::ConfigReloaded { errors, .. } => Some(errors.clone()),
                _ => None,
            }),
            _ => None,
        });
        let errors = errors.expect("a reload is published");
        assert!(errors.iter().any(|e| e.contains("restart")), "{errors:?}");
    }

    #[test]
    fn a_reload_that_failed_says_so_rather_than_claiming_a_config_it_did_not_apply() {
        let mut d = daemon();
        let c = join(&mut d);
        d.handle(
            c,
            &ClientMsg::Subscribe(Subscription {
                coalesce_ms: 0,
                topics: TopicSet::all(),
                ..Subscription::default()
            }),
            0,
        );
        let out = d.reload_failed("line 4: unknown key `harness`", 10);
        let ok = out.iter().find_map(|o| match &o.msg {
            DaemonMsg::Events(e) => e.iter().find_map(|e| match &e.payload {
                Payload::ConfigReloaded { ok, .. } => Some(*ok),
                _ => None,
            }),
            _ => None,
        });
        assert_eq!(ok, Some(false));
    }

    // ---- persistence ----

    #[test]
    fn a_restart_brings_back_the_run_record_and_not_the_session() {
        let mut first = daemon();
        let c = join(&mut first);
        let session = create(&mut first, c, "work");
        first.handle(
            c,
            &ClientMsg::ReportAgentState {
                token: token_for(&first, session),
                report: artm_proto::AgentReport {
                    label: Some("job".to_owned()),
                    ..report(TaskState::Working, Confidence::Certain)
                },
            },
            1,
        );
        let run = first.runs.iter().next().unwrap().id;
        let saved = first.state_snapshot(2);

        let mut second = daemon();
        let (_, warnings) = second.restore(&saved, 100);
        assert_eq!(second.reg.len(), 0, "a pane with no child is not a session to attach to");
        assert!(warnings.iter().any(|w| w.contains("did not survive")), "{warnings:?}");
        let record = second.runs.get(run).expect("the run record survived");
        assert_eq!(record.state, TaskState::Killed);
        assert!(record.stop_reason.as_deref().unwrap_or_default().contains("daemon restarted"));
        assert_eq!(record.label.as_deref(), Some("job"));
    }

    #[test]
    fn a_restart_never_mints_a_run_id_the_previous_daemon_handed_out() {
        let mut first = daemon();
        let c = join(&mut first);
        // Three sessions, so three agents: one pane holds one agent, and a
        // second report about the same pane is the same agent.
        let sessions = [
            create(&mut first, c, "one"),
            create(&mut first, c, "two"),
            create(&mut first, c, "three"),
        ];
        for session in sessions {
            first.handle(
                c,
                &ClientMsg::ReportAgentState {
                    token: token_for(&first, session),
                    report: report(TaskState::Working, Confidence::Certain),
                },
                0,
            );
        }
        let saved = first.state_snapshot(1);
        let ids: Vec<RunId> = first.runs.iter().map(|r| r.id).collect();

        let mut second = daemon();
        second.restore(&saved, 10);
        let next = second.runs.next_id();
        assert!(!ids.contains(&next), "a RunId in a journal must not come to mean another run");
    }

    #[test]
    fn an_orphaned_run_is_published_so_a_dashboard_stops_showing_it_as_working() {
        let mut first = daemon();
        let c = join(&mut first);
        let session = create(&mut first, c, "work");
        first.handle(
            c,
            &ClientMsg::ReportAgentState {
                token: token_for(&first, session),
                report: report(TaskState::Working, Confidence::Certain),
            },
            0,
        );
        let saved = first.state_snapshot(1);

        let mut second = daemon();
        let watcher = join(&mut second);
        second.handle(
            watcher,
            &ClientMsg::Subscribe(Subscription {
                coalesce_ms: 0,
                topics: TopicSet::all(),
                ..Subscription::default()
            }),
            0,
        );
        let (out, _) = second.restore(&saved, 10);
        let orphaned = out.iter().any(|o| match &o.msg {
            DaemonMsg::Events(e) => {
                e.iter().any(|e| matches!(&e.payload, Payload::Run(RunEvent::Orphaned { .. })))
            }
            _ => false,
        });
        assert!(orphaned, "{out:?}");
    }

    // ------------------------------------------------------- provider check

    /// `artm provider check` reports what a run would use, and the daemon is
    /// the one that answers because the credential is resolved in *its*
    /// environment.
    #[test]
    fn checking_the_provider_reports_what_a_run_would_use() {
        let mut d = daemon_with_credential(missing_credential());
        let c = join(&mut d);
        let status = status_of(&d.handle(c, &ClientMsg::CheckProvider { probe: false }, 0));
        assert_eq!(status.kind, "anthropic");
        assert_eq!(status.model, "claude-opus-5-5", "the configured model, resolved to its id");
        assert_eq!(status.effort, "high");
        assert!(status.endpoint.starts_with("http"), "{}", status.endpoint);
        assert!(status.provider_reachable, "this daemon can reach a provider");
        assert!(
            status.credential_source.contains("artm-no-such-credential-file"),
            "the source must be named without being read: {}",
            status.credential_source
        );
    }

    /// The failure this verb exists to make visible.
    #[test]
    fn a_credential_that_does_not_resolve_is_reported_as_such_and_never_guessed_at() {
        let mut d = daemon_with_credential(missing_credential());
        let c = join(&mut d);
        let status = status_of(&d.handle(c, &ClientMsg::CheckProvider { probe: false }, 0));
        assert_eq!(status.credential, None);
        let why = status.credential_error.expect("a failure must say why");
        assert!(
            why.contains("artm-no-such-credential-file"),
            "the message must name the path it could not read: {why}"
        );
    }

    /// A probe with nothing to authenticate with is not attempted: it would be
    /// one guaranteed 401 whose message says less than the line above it.
    #[test]
    fn a_probe_is_not_attempted_when_the_credential_did_not_resolve() {
        let mut d = daemon_with_credential(missing_credential());
        let c = join(&mut d);
        let status = status_of(&d.handle(c, &ClientMsg::CheckProvider { probe: true }, 0));
        assert!(status.probe.is_none(), "{:?}", status.probe);
        assert!(status.credential_error.is_some());
    }

    /// A launcher with no provider behind it is reported as a probe that proved
    /// nothing, rather than as a silence or an error on the whole request.
    #[test]
    fn a_probe_a_launcher_cannot_make_is_reported_in_the_status_it_belongs_to() {
        let dir = std::env::temp_dir().join(format!("artm-cred-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("key");
        std::fs::write(&path, "sk-ant-not-a-real-key\n").expect("write");

        let mut cfg = config();
        cfg.config.provider.credential = artm_config::CredentialSource::File { path: path.clone() };
        let mut d = Daemon::new(cfg, Box::new(MockSupervisor::new()), Box::new(RefusingProber), 0);
        let c = join(&mut d);
        let status = status_of(&d.handle(c, &ClientMsg::CheckProvider { probe: true }, 0));
        let _ = std::fs::remove_dir_all(&dir);

        assert!(status.credential.is_some(), "the file resolves");
        let probe = status.probe.expect("a probe that could not be made is still a report");
        assert_eq!(probe.verdict, artm_proto::ProbeVerdict::Unreachable);
        assert!(!probe.verdict.is_proven());
        assert!(probe.detail.contains("cannot reach a provider"), "{}", probe.detail);
    }

    /// A daemon that can reach no provider says so without being probed, so
    /// `artm provider check` is one answer rather than a timeout.
    #[test]
    fn a_daemon_that_can_reach_no_provider_says_so_without_probing() {
        let mut cfg = config();
        cfg.config.provider.credential = missing_credential();
        let mut d = Daemon::new(cfg, Box::new(MockSupervisor::new()), Box::new(RefusingProber), 0);
        let c = join(&mut d);
        let status = status_of(&d.handle(c, &ClientMsg::CheckProvider { probe: false }, 0));
        assert!(!status.provider_reachable, "a refusing prober reaches no provider");
    }

    /// And one that can is handed off rather than answered twice.
    #[test]
    fn a_probe_that_was_handed_off_produces_no_synchronous_reply() {
        let dir = std::env::temp_dir().join(format!("artm-handoff-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("key");
        std::fs::write(&path, "sk-ant-not-a-real-key\n").expect("write");

        let prober = DeferringProber::default();
        let asked = std::rc::Rc::clone(&prober.asked);
        let mut cfg = config();
        cfg.config.provider.credential = artm_config::CredentialSource::File { path: path.clone() };
        let mut d = Daemon::new(cfg, Box::new(MockSupervisor::new()), Box::new(prober), 0);
        let c = join(&mut d);
        let out = d.handle(c, &ClientMsg::CheckProvider { probe: true }, 0);
        let _ = std::fs::remove_dir_all(&dir);

        assert_eq!(*asked.borrow(), 1, "the prober was asked once");
        assert!(out.is_empty(), "the answer is owed once, by the deferred channel: {out:?}");
    }

    /// The reply rides a feature bit, so a client that did not negotiate it
    /// must be told rather than left waiting for a message `deliver` dropped.
    #[test]
    fn a_client_without_the_provider_check_bit_is_refused_rather_than_ignored() {
        let mut d = daemon_with_credential(missing_credential());
        let c = d.admit(
            negotiated(Features::daemon_default() & !Features::PROVIDER_CHECK),
            "old".into(),
            0,
        );
        let out = d.handle(c, &ClientMsg::CheckProvider { probe: false }, 0);
        match only(&out, c).as_slice() {
            [DaemonMsg::Error { code, text }] => {
                assert_eq!(*code, ErrorCode::FeatureNotNegotiated);
                assert!(text.contains("PROVIDER_CHECK"), "{text}");
            }
            other => panic!("expected a refusal, got {other:?}"),
        }
    }

    /// A model id this build cannot parse is a configuration error, and this
    /// verb is where a user should hear about it: `artm-config` only warns.
    #[test]
    fn a_model_this_build_does_not_know_is_refused_by_the_check_with_the_alternatives() {
        let mut cfg = config();
        cfg.config.provider.model = "claude-opus-5.5".into();
        let mut d = Daemon::new(cfg, Box::new(MockSupervisor::new()), Box::new(RefusingProber), 0);
        let c = join(&mut d);
        let out = d.handle(c, &ClientMsg::CheckProvider { probe: false }, 0);
        match only(&out, c).as_slice() {
            [DaemonMsg::Error { code, text }] => {
                assert_eq!(*code, ErrorCode::InvalidRequest);
                assert!(text.contains("claude-opus-5-5"), "name the alternatives: {text}");
            }
            other => panic!("expected a refusal, got {other:?}"),
        }
    }

    // ---- a session ending when its last pane exits ----

    /// A daemon whose shells do exactly what each script says.
    ///
    /// `daemon()` cannot serve these tests: every script it queues is a
    /// `Script::say`, and a `say` **exits once its output is drained**, so
    /// every pane of every session it makes dies on the first tick. A test
    /// about which panes are still alive has to say so pane by pane.
    fn daemon_scripted(scripts: Vec<Script>) -> Daemon {
        let mut sup = MockSupervisor::new();
        for s in scripts {
            sup.push_script(s);
        }
        daemon_with(sup, Box::new(RefusingProber))
    }

    /// A shell that prints a prompt and stays alive, like a real one.
    fn alive() -> Script {
        Script::stream([b"$ ".to_vec()])
    }

    /// Create a session **and attach to it**, which `create` does not do.
    ///
    /// `CreateSession` answers with an `Attached` message carrying the session
    /// it made, but it does not put the asking client into it; every test about
    /// what an attached client is told has to say so. Getting this wrong is
    /// silent — the session exists, the session ends, and nobody was listening.
    fn create_attached(d: &mut Daemon, c: ClientId, name: &str) -> SessionId {
        let session = create(d, c, name);
        d.handle(
            c,
            &ClientMsg::Attach { session: Some(session), caps: caps(), passthrough: false },
            12,
        );
        session
    }

    fn reason_sent_to(out: &[Out], to: ClientId) -> Option<DetachReason> {
        only(out, to).iter().find_map(|m| match m {
            DaemonMsg::DetachedBecause { reason } => Some(*reason),
            _ => None,
        })
    }

    fn closed_sessions(out: &[Out]) -> Vec<SessionId> {
        out.iter()
            .filter_map(|o| match &o.msg {
                DaemonMsg::Events(events) => Some(events),
                _ => None,
            })
            .flatten()
            .filter_map(|e| match e.payload {
                Payload::SessionClosed { session } => Some(session),
                _ => None,
            })
            .collect()
    }

    /// The trap the user hit, cured: `exit` in the only shell ends the session.
    ///
    /// If this regresses, the pane dies, the daemon keeps the session, a bare
    /// `artm` reattaches to it and **no key artm serves can make a pane** — so
    /// the user is left looking at a dead session with nothing to type into.
    /// That is the freeze this whole rule exists to prevent, and nothing else
    /// in the suite would notice it coming back.
    #[test]
    fn the_last_pane_exiting_ends_the_session_and_tells_the_client_why() {
        let mut d = daemon_scripted(vec![Script::say("$ ").exiting(0)]);
        let c = join(&mut d);
        watch_runs(&mut d, c);
        let session = create_attached(&mut d, c, "only");
        let pane = first_pane(&d, session);

        let out = d.tick(20);

        assert!(d.reg.get(session).is_none(), "the session must not outlive its last pane");
        assert_eq!(
            reason_sent_to(&out, c),
            Some(DetachReason::LastPaneExited { pane, code: Some(0), signal: None }),
            "the client must be told what ended its attachment, not just that it ended"
        );
        assert_eq!(closed_sessions(&out), vec![session], "the end is published as well as replied");
        assert!(
            d.clients.get(c).is_some_and(|s| s.attached.is_none()),
            "a client attached to a session that no longer exists is the freeze itself"
        );
    }

    /// The user's own symptom, asserted as they would check it: there is
    /// nothing left to reattach to and be frozen in.
    #[test]
    fn after_the_last_pane_exits_there_is_no_attachable_session_left() {
        let mut d = daemon_scripted(vec![Script::say("$ ").exiting(0)]);
        let c = join(&mut d);
        create_attached(&mut d, c, "only");
        d.tick(20);

        let out = d.handle(c, &ClientMsg::ListSessions, 30);
        match only(&out, c).as_slice() {
            [DaemonMsg::SessionList(list)] => {
                assert!(list.is_empty(), "a bare `artm` would reattach to {list:?} and freeze");
            }
            other => panic!("expected a session list, got {other:?}"),
        }
    }

    /// The last session ending is what makes the *daemon* go away, which is the
    /// other half of what a user typing `exit` means.
    #[test]
    fn the_registry_emptying_marks_the_daemon_idle() {
        let mut d = daemon_scripted(vec![Script::say("$ ").exiting(0)]);
        let c = join(&mut d);
        create(&mut d, c, "only");
        assert_eq!(d.idle_since_ms, None, "a daemon with a session in it is not idle");

        d.tick(777);

        assert_eq!(
            d.idle_since_ms,
            Some(777),
            "an idle daemon shuts down on its timer; without this the daemon outlives \
             the last thing it was holding"
        );
    }

    /// One pane of several exiting is an ordinary pane exit and nothing more.
    ///
    /// The rule is *every* pane, not *a* pane. If this regresses, closing one
    /// split takes the other splits and whatever is running in them with it.
    #[test]
    fn a_session_with_another_live_pane_does_not_end() {
        let mut d = daemon_scripted(vec![alive(), Script::say("bye").exiting(0)]);
        let c = join(&mut d);
        let session = create_attached(&mut d, c, "two");
        let first = first_pane(&d, session);
        let window = d.reg.get(session).unwrap().window().unwrap().id;
        d.handle(
            c,
            &ClientMsg::SetLayout {
                window,
                op: LayoutOp::Split { pane: first, dir: artm_core::Dir::Right },
            },
            15,
        );
        assert_eq!(d.reg.get(session).unwrap().panes.len(), 2);

        let out = d.tick(20);

        assert!(d.reg.get(session).is_some(), "one pane of two exiting must not end the session");
        assert_eq!(reason_sent_to(&out, c), None);
        assert!(
            only(&out, c).iter().any(|m| matches!(m, DaemonMsg::PaneExit { .. })),
            "the exit itself is still reported"
        );
    }

    /// An exited pane stays in the registry, so the rule cannot be "no panes".
    ///
    /// The last pane is never closed by [`Daemon::close_if_shell`] —
    /// `close_pane` refuses it — so a condition rewritten as `panes.is_empty()`
    /// would never be true, and
    /// `the_last_pane_exiting_ends_the_session_and_tells_the_client_why` is the
    /// test that would fail.
    ///
    /// What this one pins is the other half: a shell exiting beside a live
    /// pane closes its own pane, and the attached client is sent the layout
    /// without it, so `^D` does not leave a dead split behind.
    #[test]
    fn an_exited_shell_beside_a_live_pane_closes_its_pane() {
        let mut d = daemon_scripted(vec![alive(), Script::say("bye").exiting(0)]);
        let c = join(&mut d);
        let session = create_attached(&mut d, c, "two");
        let first = first_pane(&d, session);
        let window = d.reg.get(session).unwrap().window().unwrap().id;
        d.handle(
            c,
            &ClientMsg::SetLayout {
                window,
                op: LayoutOp::Split { pane: first, dir: artm_core::Dir::Right },
            },
            15,
        );
        let out = d.tick(20);

        let s = d.reg.get(session).expect("the session is still here");
        assert_eq!(s.panes.len(), 1, "the exited shell's pane must be gone");
        assert!(s.pane(first).is_some_and(|p| p.exit.is_none()), "the live pane is the one left");
        assert!(
            only(&out, c).iter().any(|m| matches!(m, DaemonMsg::Attached { .. })),
            "the client must be sent the layout without the closed pane"
        );
    }

    /// A shell exiting alone in its tab closes the tab, not the session.
    #[test]
    fn an_exited_shell_alone_in_a_tab_closes_the_tab() {
        let mut d = daemon_scripted(vec![alive(), Script::say("bye").exiting(0)]);
        let c = join(&mut d);
        let session = create_attached(&mut d, c, "tabs");
        let window = d.reg.get(session).unwrap().window().unwrap().id;
        d.handle(c, &ClientMsg::SetLayout { window, op: LayoutOp::NewWindow }, 15);
        assert_eq!(d.reg.get(session).unwrap().windows.len(), 2);

        d.tick(20);

        let s = d.reg.get(session).expect("the session is still here");
        assert_eq!(s.windows.len(), 1, "the dead shell's tab must be gone");
        assert_eq!(s.panes.len(), 1);
    }

    /// A peer that never negotiated bit 25 is told it is detached, not nothing.
    ///
    /// `deliver` *drops* a message whose feature bit was not negotiated, so
    /// sending the reasoned variant to everybody and letting the filter sort it
    /// out would leave such a peer attached to a session that has gone — which
    /// is a worse freeze than the one this cures. The fallback must be the
    /// plain message.
    #[test]
    fn a_peer_without_the_detach_reason_bit_gets_a_plain_detached() {
        let mut d = daemon_scripted(vec![Script::say("$ ").exiting(0)]);
        let old = d.admit(
            negotiated(Features::daemon_default() & !Features::DETACH_REASON),
            "old".into(),
            0,
        );
        let session = create_attached(&mut d, old, "only");

        let out = d.tick(20);

        let sent = only(&out, old);
        assert!(
            sent.iter().any(|m| matches!(m, DaemonMsg::Detached)),
            "an old peer must still learn its attachment ended: {sent:?}"
        );
        assert!(
            !sent.iter().any(|m| matches!(m, DaemonMsg::DetachedBecause { .. })),
            "a message whose bit was not negotiated must never be sent: {sent:?}"
        );
        assert!(d.reg.get(session).is_none());
    }

    /// A pane that is about to be refilled is not a pane that ended a session.
    ///
    /// The ordering this guards is in [`Daemon::pane_exited`]: the question is
    /// asked **after** `apply_pending_restart` and reads its result, because a
    /// restart puts a live child back into the pane that just lost one.
    /// Asserted through the pane rather than through the session, since a
    /// session holding a run is held anyway — what would regress visibly is the
    /// restarted agent being torn down with a session that should never have
    /// ended.
    #[test]
    fn a_pane_exiting_with_a_restart_pending_does_not_end_the_session() {
        let mut d = daemon_with_harness(harness_spec("claude", false), ScriptedGit::default());
        let c = join(&mut d);
        let session = create(&mut d, c, "work");
        spawn_claude(&mut d, c, session);
        let run = d.runs.iter().next().expect("the harness made a run").id;
        let pane = d.runs.get(run).expect("the run is there").pane;
        d.handle(c, &ClientMsg::RunControl { run, action: RunAction::Restart }, 30);

        d.tick(40);

        let s = d.reg.get(session).expect("a session whose pane was refilled must still exist");
        assert!(
            s.pane(pane).is_some_and(|p| p.pty.is_some() && p.exit.is_none()),
            "the restart must have put a live child back in the pane"
        );
    }

    /// A finished agent nobody has read holds its session rather than deleting
    /// the output the user was waiting for.
    ///
    /// This is the hard case and the reason the rule is not simply "last pane
    /// out, lights off": an agent's pane exits **when the agent finishes**, so
    /// a worktree session holding one finished agent would delete itself and
    /// its scrollback at the instant the work completed. If this regresses,
    /// every agent run destroys its own transcript on success.
    #[test]
    fn a_session_still_holding_an_unread_finish_is_held_and_stays_attachable() {
        let mut d = daemon_with_harness(harness_spec("claude", false), ScriptedGit::default());
        let c = join(&mut d);
        let session = create_attached(&mut d, c, "work");
        spawn_claude(&mut d, c, session);

        let out = d.tick(20);

        let s = d.reg.get(session).expect("a session holding unread output must be held");
        assert!(
            s.panes.values().all(|p| p.exit.is_some()),
            "the premise: every pane of this session has exited"
        );
        assert_eq!(reason_sent_to(&out, c), None, "a held session detaches nobody");
        assert!(
            d.clients.get(c).is_some_and(|state| state.attached == Some(session)),
            "a held session stays attached and attachable: reading it is why it is held"
        );
        // And `artm ls` still lists it, as an ordinary row.
        let listed = d.handle(c, &ClientMsg::ListSessions, 30);
        match only(&listed, c).as_slice() {
            [DaemonMsg::SessionList(list)] => {
                assert_eq!(list.len(), 1, "a held session is listed like any other");
                assert!(list[0].panes >= 1, "its exited panes are still counted");
            }
            other => panic!("expected a session list, got {other:?}"),
        }
    }

    /// The hold asks about runs, not about panes: the same session with no run
    /// in it ends on the same tick.
    ///
    /// The pair is the point. Both sessions reach "every pane exited"; the one
    /// with an agent in it is held and the one with only a shell is not, and
    /// nothing else differs.
    #[test]
    fn the_same_session_without_a_run_in_it_ends_instead_of_being_held() {
        let mut d = daemon_with_harness(harness_spec("claude", false), ScriptedGit::default());
        let c = join(&mut d);
        let session = create(&mut d, c, "work");

        d.tick(20);

        assert!(d.reg.get(session).is_none(), "a session of plain shells ends with its last shell");
    }

    /// Whatever ends a session, the runs in it are concluded with an outcome.
    ///
    /// The one teardown is what makes this true of both ways a session can end.
    /// A run left dangling is an `artm wait` that never returns and a roster
    /// row that says an agent is working inside a session that no longer
    /// exists.
    #[test]
    fn ending_a_session_concludes_the_runs_in_it_with_an_outcome() {
        let mut d = daemon_with_harness(harness_spec("claude", false), ScriptedGit::default());
        let c = join(&mut d);
        let session = create(&mut d, c, "work");
        spawn_claude(&mut d, c, session);
        let run = d.runs.iter().next().expect("the harness made a run").id;

        d.handle(c, &ClientMsg::KillSession { session }, 40);

        let r = d.runs.get(run).expect("the record outlives the session");
        assert_eq!(r.state, TaskState::Killed);
        assert_eq!(r.outcome, Some(OutcomeClass::UserAbort));
        assert_eq!(r.stop_reason.as_deref(), Some("the session was killed"));
    }

    /// The reason reaches the *other* clients, and the asker still gets its own
    /// plain acknowledgement.
    ///
    /// `artm kill` prints `killed <target>` off that bare `Detached`, so the
    /// asker's answer must not change shape; everybody else was not expecting
    /// anything and needs to be told why their screen is going away.
    #[test]
    fn killing_a_session_tells_the_other_clients_why_and_the_asker_plainly() {
        let mut d = daemon_scripted(vec![alive()]);
        let asker = join(&mut d);
        let watcher = join(&mut d);
        let session = create(&mut d, asker, "work");
        d.handle(
            watcher,
            &ClientMsg::Attach { session: Some(session), caps: caps(), passthrough: false },
            15,
        );

        let out = d.handle(asker, &ClientMsg::KillSession { session }, 20);

        assert_eq!(reason_sent_to(&out, watcher), Some(DetachReason::SessionKilled));
        assert!(
            only(&out, asker).iter().any(|m| matches!(m, DaemonMsg::Detached)),
            "the asker's acknowledgement is the plain message `artm kill` prints off"
        );
        assert_eq!(reason_sent_to(&out, asker), None, "the asker is not told news it sent");
    }

    // ---- draining ptys ----

    /// `n` numbered lines and then a marker, as one chunk of pty output.
    fn many_lines(n: usize, marker: &str) -> Vec<u8> {
        let mut bytes = Vec::new();
        for i in 0..n {
            bytes.extend_from_slice(format!("line {i:06} of some output\r\n").as_bytes());
        }
        bytes.extend_from_slice(marker.as_bytes());
        bytes
    }

    fn shows(d: &Daemon, pane: PaneId, marker: &str) -> bool {
        d.reg
            .find_pane(pane)
            .is_some_and(|(_, p)| p.grid.tail_lines(24).iter().any(|l| l.contains(marker)))
    }

    /// A pty hands over about 4 KiB per read whatever the buffer. The drain
    /// used to stop at the first read shorter than its buffer, which on a real
    /// pty is every read: one read per pane per tick.
    #[test]
    fn one_tick_reads_past_a_short_read_until_the_pty_would_block() {
        let mut sup = MockSupervisor::new();
        sup.read_cap = Some(4096);
        sup.push_script(Script::stream([many_lines(2000, "THE-END")]));
        let mut d = daemon_with(sup, Box::new(RefusingProber));
        let c = join(&mut d);
        let session = create(&mut d, c, "work");
        let pane = first_pane(&d, session);
        d.tick(1);
        assert!(shows(&d, pane, "THE-END"), "the whole burst is read in one tick");
    }

    /// One pane writing without pause gets its budget and no more, so the
    /// others — and the frame — are not starved behind it.
    #[test]
    fn a_pane_is_read_for_at_most_its_budget_per_tick() {
        let big = many_lines(PTY_TICK_BUDGET / 30 + 20_000, "THE-END");
        assert!(big.len() > PTY_TICK_BUDGET);
        let mut sup = MockSupervisor::new();
        sup.read_cap = Some(4096);
        sup.push_script(Script::stream([big]));
        let mut d = daemon_with(sup, Box::new(RefusingProber));
        let c = join(&mut d);
        let session = create(&mut d, c, "work");
        let pane = first_pane(&d, session);
        d.tick(1);
        assert!(!shows(&d, pane, "THE-END"), "a tick stops at the budget");
        d.tick(2);
        assert!(shows(&d, pane, "THE-END"), "and the next tick carries on");
    }

    /// A child that exits with output still in its pty — reaped before
    /// anybody read it, which is the kernel's order — has all of it read
    /// before the pty is closed. The compiler error printed on the way out is
    /// the output somebody is waiting for.
    #[test]
    fn a_dying_childs_last_output_is_read_before_its_pty_is_closed() {
        // More than a tick's budget, so the exit drain is what reads the tail.
        let last = many_lines(PTY_TICK_BUDGET / 30 + 20_000, "error: THE-END");
        let mut sup = MockSupervisor::new();
        sup.read_cap = Some(4096);
        sup.reap_before_drain = true;
        sup.push_script(alive());
        sup.push_script(Script::stream([last]).exiting(1));
        let mut cfg = config();
        cfg.config.harness = vec![harness_spec("claude", false)];
        let mut d = Daemon::new(cfg, Box::new(sup), Box::new(RefusingProber), 0);
        let c = join(&mut d);
        let session = create(&mut d, c, "work");
        spawn_claude(&mut d, c, session);
        let pane = d.runs.iter().next().expect("a run").pane;

        d.tick(1);
        let p = d.reg.find_pane(pane).map(|(_, p)| p).expect("a run's pane is kept");
        assert!(p.exit.is_some(), "the child was reaped");
        assert!(p.pty.is_none(), "and its pty closed");
        assert!(shows(&d, pane, "error: THE-END"), "with its last output read first");
    }

    fn daemon_with_exiting_claude(code: i32) -> Daemon {
        let mut sup = MockSupervisor::new();
        sup.push_script(alive());
        sup.push_script(Script::say("bye").exiting(code));
        let mut cfg = config();
        cfg.config.harness = vec![harness_spec("claude", false)];
        Daemon::new(cfg, Box::new(sup), Box::new(RefusingProber), 0)
    }

    /// Quitting an agent ends its run and closes its pane.
    ///
    /// The bug this pins: `^D ^D` in a spawned claude left the run
    /// `awaiting_input` for ever and its pane on screen, frozen.
    #[test]
    fn quitting_an_agent_finishes_its_run_and_closes_its_pane() {
        let mut d = daemon_with_exiting_claude(0);
        let c = join(&mut d);
        let session = create_attached(&mut d, c, "work");
        spawn_claude(&mut d, c, session);
        let run = d.runs.iter().next().expect("a run").id;
        let pane = d.runs.get(run).unwrap().pane;
        d.runs.get_mut(run).unwrap().state = TaskState::AwaitingInput;

        let out = d.tick(30);

        let r = d.runs.get(run).expect("the record is kept, so `R` can resume it");
        assert_eq!(r.state, TaskState::Finished, "the run must end when its agent does");
        assert_eq!(r.exit_code, Some(0));
        assert_eq!(r.outcome, Some(OutcomeClass::Success));
        assert!(d.reg.find_pane(pane).is_none(), "the pane closes, as `^D` closes a shell's");
        assert!(d.reg.get(session).is_some(), "the session's shell is untouched");
        assert!(
            only(&out, c).iter().any(|m| matches!(m, DaemonMsg::Attached { .. })),
            "the client is sent the session without the pane"
        );
    }

    #[test]
    fn interrupting_an_agent_out_closes_its_pane_too() {
        let mut d = daemon_with_exiting_claude(130);
        let c = join(&mut d);
        let session = create(&mut d, c, "work");
        spawn_claude(&mut d, c, session);
        let run = d.runs.iter().next().expect("a run").id;
        let pane = d.runs.get(run).unwrap().pane;

        d.tick(30);

        assert_eq!(d.runs.get(run).unwrap().state, TaskState::Killed);
        assert!(d.reg.find_pane(pane).is_none());
    }

    #[test]
    fn an_agent_that_exits_with_an_error_fails_its_run() {
        let mut d = daemon_with_exiting_claude(2);
        let c = join(&mut d);
        let session = create(&mut d, c, "work");
        spawn_claude(&mut d, c, session);
        let run = d.runs.iter().next().expect("a run").id;

        d.tick(30);

        let r = d.runs.get(run).unwrap();
        assert_eq!(r.state, TaskState::Failed);
        assert_eq!(r.exit_code, Some(2));
        assert_eq!(r.outcome, Some(OutcomeClass::Failure));
        assert!(d.reg.find_pane(r.pane).is_some(), "the pane stays, holding what went wrong");
    }

    // ---- client sizes ----

    /// A client's size becomes an allocation in every pane of the session,
    /// so it is clamped where it arrives. A resize to 65535x65535 used to ask
    /// for tens of gigabytes.
    #[test]
    fn a_client_size_past_the_bounds_is_clamped_at_create_attach_and_resize() {
        let huge = Size::new(u16::MAX, u16::MAX);
        let bound = Size::new(MAX_COLS, MAX_ROWS);
        let mut d = daemon();
        let c = join(&mut d);
        let out = d.handle(
            c,
            &ClientMsg::CreateSession {
                name: Some("big".to_owned()),
                cwd: Some("/tmp".to_owned()),
                size: huge,
                branch: None,
                from_ref: None,
            },
            10,
        );
        assert!(!only(&out, c).iter().any(|m| matches!(m, DaemonMsg::Error { .. })), "{out:?}");
        let session = d.reg.find_by_name("big").expect("created");
        let pane = first_pane(&d, session);
        let size = |d: &Daemon| d.reg.find_pane(pane).unwrap().1.grid.size();
        assert!(size(&d).cols <= MAX_COLS && size(&d).rows <= MAX_ROWS, "{:?}", size(&d));

        let caps = ClientCaps { size: huge, ..caps() };
        d.handle(c, &ClientMsg::Attach { session: Some(session), caps, passthrough: false }, 11);
        assert_eq!(d.areas.get(&session), Some(&bound), "an attach is clamped");
        assert!(size(&d).cols <= MAX_COLS && size(&d).rows <= MAX_ROWS, "{:?}", size(&d));

        d.handle(c, &ClientMsg::Resize { size: Size::new(80, 24) }, 12);
        d.tick(13);
        d.handle(c, &ClientMsg::Resize { size: huge }, 14);
        d.tick(15);
        assert_eq!(d.areas.get(&session), Some(&bound), "a resize is clamped");
        assert!(size(&d).cols <= MAX_COLS && size(&d).rows <= MAX_ROWS, "{:?}", size(&d));
        assert_eq!(clamp_client_size(Size::new(200, 50)), Size::new(200, 50), "a real one is not");
    }

    // ---- worktree adds off the loop ----

    /// An adder that takes the job and answers later, like the real one.
    #[derive(Debug, Default)]
    struct DeferringAdder {
        jobs: std::rc::Rc<std::cell::RefCell<Vec<(u64, crate::addwt::AddJob)>>>,
    }

    impl crate::addwt::Adder for DeferringAdder {
        fn add(
            &mut self,
            ticket: u64,
            job: crate::addwt::AddJob,
            _git: &dyn artm_worktree::GitBackend,
        ) -> Option<crate::addwt::Added> {
            self.jobs.borrow_mut().push((ticket, job));
            None
        }
    }

    /// An agent's branch is named for what it is doing, because the label is
    /// the one thing a person recognises in `git branch` or a pull request.
    /// It used to be the harness's name, so every agent's branch read
    /// `artm/artm-agent-N`.
    #[test]
    fn a_branch_is_named_for_the_label_and_is_always_a_valid_ref() {
        assert_eq!(branch_stem(Some("review-docs"), "artm-agent"), "review-docs");
        assert_eq!(branch_stem(Some("Fix the cart total!"), "artm-agent"), "fix-the-cart-total");
        assert_eq!(branch_stem(Some("  a..b/c.lock  "), "x"), "a-b-c-lock", "no ref-special text");
        assert_eq!(branch_stem(Some("prüfe café"), "x"), "pr-fe-caf", "ASCII only, never empty");
        assert_eq!(
            branch_stem(Some("!!!"), "artm-agent"),
            "artm-agent",
            "nothing left: the harness"
        );
        assert_eq!(branch_stem(None, "artm-agent"), "artm-agent", "no label: the harness");
        assert_eq!(branch_stem(None, "???"), "agent", "even a harness name can be unusable");
        let long = branch_stem(Some(&"word ".repeat(40)), "x");
        assert!(long.len() <= 40 && !long.ends_with('-'), "{long}");
    }

    /// `git worktree add` used to run inside `handle`, so starting an agent
    /// froze every session until the checkout finished. Now the request
    /// returns at once with nothing started, and the spawn completes when the
    /// add does.
    #[test]
    fn a_harness_worktree_is_made_off_the_loop_and_the_spawn_finishes_when_it_lands() {
        let adder = DeferringAdder::default();
        let jobs = std::rc::Rc::clone(&adder.jobs);
        let mut d = daemon_with_harness(harness_spec("claude", true), ScriptedGit::default())
            .with_adder(Box::new(adder));
        let c = join(&mut d);
        let session = create(&mut d, c, "work");
        let msg = |label: &str| ClientMsg::SpawnHarness {
            session,
            harness: "claude".to_owned(),
            label: Some(label.to_owned()),
            branch: None,
        };

        let out = d.handle(c, &msg("first"), 20);
        assert!(out.is_empty(), "nothing is owed until git answers: {out:?}");
        assert_eq!(d.runs.len(), 0, "and nothing was started");
        let (ticket, job) = jobs.borrow()[0].clone();
        assert!(job.branch.starts_with("artm/first-"), "named for the label: {job:?}");

        let out =
            d.worktree_added(crate::addwt::Added { ticket, job: job.clone(), result: Ok(()) }, 30);
        assert!(!only(&out, c).iter().any(|m| matches!(m, DaemonMsg::Error { .. })), "{out:?}");
        let run = d.runs.iter().next().expect("the spawn finished");
        assert_eq!(run.label.as_deref(), Some("first"));
        let listing = d.worktree_listing();
        assert_eq!(listing.len(), 1, "and the worktree is recorded");
        assert_eq!(
            run.worktree,
            Some(listing[0].id),
            "and the run is in it, which is how a client names its branch"
        );

        // A failed add is a refusal, with git's sentence in it.
        d.handle(c, &msg("second"), 40);
        let (ticket, job) = jobs.borrow()[1].clone();
        let out = d.worktree_added(
            crate::addwt::Added { ticket, job, result: Err("not a git repository".to_owned()) },
            50,
        );
        assert!(
            only(&out, c).iter().any(|m| matches!(
                m,
                DaemonMsg::Error { code: ErrorCode::Refused, text } if text.contains("not a git repository")
            )),
            "{out:?}"
        );
        assert_eq!(d.runs.len(), 1, "and nothing more was started");
    }
}
