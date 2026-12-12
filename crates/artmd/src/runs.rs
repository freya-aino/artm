//! Runs: what the daemon records about them, and the seam the turn loop is
//! behind.
//!
//! `artm-run` owns the turn loop; this module owns the bookkeeping around it.
//! The division is the one the pivot left: a run's *state* is a fact the loop
//! reports, so nothing here computes one. What is here is the part the loop has
//! no business knowing — which pane the run is drawn in, which session owns it,
//! who is waiting on it, and what to answer `artm ls` about it.
//!
//! ## Why there is a seam at all
//!
//! A real run forks a sandboxed bash onto a pty inside a git worktree and makes
//! an HTTPS call to Anthropic. Every one of those is right for production and
//! impossible in a test: the test machine has no API key, and a crate that can
//! only be driven that way is a crate with no tests. So the daemon talks to a
//! [`Launcher`], and [`crate::serve`] installs the real one.
//!
//! This is the same seam `artm-pty` draws at `MockSupervisor` and `artm-run`
//! draws at `ShellSide`, one level up, and for the same reason: what is
//! substituted is the fork and the network, never the logic.

use std::collections::BTreeMap;

use artm_core::{Confidence, OutcomeClass, PaneId, Result, RunId, SessionId, TaskState, Urgency};
use artm_proto::Reason;

/// What the daemon asks a [`Launcher`] for.
#[derive(Debug, Clone)]
pub struct LaunchRequest {
    pub run: RunId,
    pub session: SessionId,
    pub pane: PaneId,
    /// What the run is for. Required by the protocol: a run with no objective
    /// is not a run.
    pub prompt: String,
    pub label: Option<String>,
    /// Where the run works. The session's cwd, or its worktree if it has one.
    pub cwd: std::path::PathBuf,
    /// The pane's size, so the shell's `COLUMNS` matches what the user sees.
    pub size: artm_core::Size,
}

/// A message to a running turn loop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Control {
    /// The user answered an `ask_user`. A `Finished` run accepts one too, which
    /// puts it back to work — `Finished` is not terminal.
    Answer(String),
    /// `^C` to whatever the run's shell is running. The shell survives.
    Interrupt,
    /// The end of the ladder. Nothing survives.
    Kill,
}

/// What a running turn loop tells the daemon.
///
/// Every variant is something the loop *observed*. There is no variant for "the
/// run looks stuck", because nothing here guesses — see
/// [ADR-0030](../../SPEC.md#adr-0030--artm-is-the-harness-not-a-driver-of-harnesses).
#[derive(Debug, Clone, PartialEq)]
pub enum Update {
    /// The loop moved the run to a new state.
    State { run: RunId, to: TaskState, confidence: Confidence, reason: Reason },
    /// The model called `ask_user`. The run is `AwaitingInput`.
    Asked { run: RunId, question: String },
    /// The model called `finish`. Not terminal: an answer puts the run back to
    /// work.
    Finished { run: RunId, summary: String, outcome: OutcomeClass, code: Option<i32> },
    /// artm could not run this at all: no credential, no sandbox, a shell that
    /// would not start. The text is for the human reading the roster.
    Failed { run: RunId, reason: String },
    /// Output the run produced, for the pane's grid. The turn loop's shell is
    /// on its own pty inside a sandbox, so this is how what it printed reaches
    /// the screen the user is attached to.
    Output { run: RunId, bytes: Vec<u8> },
}

impl Update {
    #[must_use]
    pub const fn run(&self) -> RunId {
        match self {
            Self::State { run, .. }
            | Self::Asked { run, .. }
            | Self::Finished { run, .. }
            | Self::Failed { run, .. }
            | Self::Output { run, .. } => *run,
        }
    }
}

/// A reply a background task produces after the request that asked for it has
/// already returned.
///
/// The daemon is synchronous by design: [`Daemon::handle`](crate::Daemon::handle)
/// takes one message and returns the messages it produced. Anything that has to
/// wait on a socket therefore cannot answer from inside it, and this is the way
/// back. [`Update`] is the same idea for runs and stays separate on purpose: an
/// update is a *fact about a run* that several subscribed clients may each need
/// a different message about, while this is one answer to one request from one
/// client.
#[derive(Debug)]
pub struct Deferred {
    pub to: artm_core::ClientId,
    pub msg: artm_proto::DaemonMsg,
}

/// A launched run's handles.
#[derive(Debug)]
pub struct Spawned {
    /// Where to send [`Control`] messages. `None` for a launcher that cannot be
    /// controlled, which is only ever a test's.
    pub control: Option<tokio::sync::mpsc::UnboundedSender<Control>>,
}

/// Whatever starts a run's turn loop.
pub trait Launcher: std::fmt::Debug {
    /// Start the loop for this run.
    ///
    /// Returning `Err` means the run never started, and the daemon reports that
    /// as a `Failed` run rather than as an error on the client's `SpawnRun` —
    /// the run exists and its failure is part of its record.
    fn launch(&mut self, req: &LaunchRequest) -> Result<Spawned>;

    /// Whether this launcher would actually start a run.
    ///
    /// Reported by `artm provider check`, because a perfectly configured
    /// provider on a daemon started with `--no-runs` is a thing a user should
    /// be told once rather than discover at `artm run`.
    fn runs_enabled(&self) -> bool {
        true
    }

    /// Reach the provider, fill in `status.probe`, and answer `to`.
    ///
    /// It does not return the answer because it cannot: one HTTPS round trip
    /// has to happen somewhere other than the daemon's only thread. The
    /// implementation spawns the request and sends the finished status down the
    /// [`Deferred`] channel; the daemon sends nothing in the meantime, so the
    /// client still sees exactly one reply to its request.
    ///
    /// The default refuses, which is the honest answer for a launcher with no
    /// provider behind it — a test's, or `--no-runs`'.
    fn probe(
        &mut self,
        to: artm_core::ClientId,
        status: artm_proto::ProviderStatus,
        credential: artm_provider::Credential,
    ) -> Result<()> {
        let _ = (to, status, credential);
        Err(artm_core::Error::Unsupported(
            "this daemon cannot reach a provider, so there is nothing to probe".into(),
        ))
    }
}

/// A launcher that starts nothing and says so.
///
/// Used by `artmd --no-runs` and by tests that care about everything except the
/// turn loop. It is not a stub standing in for unfinished work: refusing to
/// start a run is a real mode, and the message names why.
#[derive(Debug, Default)]
pub struct RefusingLauncher;

impl Launcher for RefusingLauncher {
    fn runs_enabled(&self) -> bool {
        false
    }

    fn launch(&mut self, _req: &LaunchRequest) -> Result<Spawned> {
        Err(artm_core::Error::Unsupported(
            "this daemon was started with runs disabled, so there is no turn loop to start".into(),
        ))
    }
}

/// One run, as the daemon records it.
#[derive(Debug)]
pub struct RunRecord {
    pub id: RunId,
    pub session: SessionId,
    pub pane: PaneId,
    pub label: Option<String>,
    /// What is running this agent: this daemon's turn loop, or a child in the
    /// pane's pty.
    ///
    /// The client's one use for it is whether its keystrokes can reach the
    /// agent, and the daemon's is telling an adopted agent from a launched one.
    pub host: artm_proto::AgentHost,
    pub worktree: Option<artm_core::WorktreeId>,
    pub state: TaskState,
    pub started_ms: u64,
    /// When the run last changed state, for `duration_in_prev_ms`.
    pub state_since_ms: u64,
    pub question: Option<String>,
    pub summary: Option<String>,
    /// Why artm stopped it, when it did.
    pub stop_reason: Option<String>,
    pub exit_code: Option<i32>,
    pub outcome: Option<OutcomeClass>,
    /// Where to send control messages, while the loop is alive.
    pub control: Option<tokio::sync::mpsc::UnboundedSender<Control>>,
}

impl RunRecord {
    /// Whether this run will never change state again.
    ///
    /// `Finished` is deliberately not terminal: answering a finished run puts
    /// it back to work, which is why `artm wait --state finished` can be
    /// followed by `artm run --answer`.
    #[must_use]
    pub const fn is_over(&self) -> bool {
        matches!(self.state, TaskState::Failed | TaskState::Killed)
    }
}

/// Every run this daemon knows about.
///
/// A `BTreeMap` rather than a `SlotMap`: a `RunId` is minted by the registry
/// that owns run numbering and the table is keyed by what the wire carries, so
/// there is no slot to recycle here. Ordering is by id, which is also the
/// order a roster wants — oldest first.
#[derive(Debug, Default)]
pub struct RunTable {
    runs: BTreeMap<RunId, RunRecord>,
    next_slot: u32,
}

impl RunTable {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Mint the next run id.
    ///
    /// Generation 1 and an ever-increasing slot: run ids are persisted in
    /// `state.json`, and [a run id is never
    /// reused](../artm-core/SPEC.md#typed-ids), so the slot is never handed
    /// back even when the run is forgotten.
    pub fn next_id(&mut self) -> RunId {
        let slot = self.next_slot;
        self.next_slot = self.next_slot.saturating_add(1);
        <RunId as artm_core::Key>::from_parts(slot, 1)
    }

    /// The next slot this table would hand out, for persistence.
    #[must_use]
    pub const fn next_slot(&self) -> u32 {
        self.next_slot
    }

    /// Resume numbering where a previous daemon left off.
    ///
    /// Never backwards: a state file that says less than this table has
    /// already handed out is a state file from a stale write, and honouring it
    /// would mint a `RunId` that already denotes something.
    pub fn restore_slot(&mut self, slot: u32) {
        self.next_slot = self.next_slot.max(slot);
    }

    pub fn insert(&mut self, record: RunRecord) {
        self.runs.insert(record.id, record);
    }

    #[must_use]
    pub fn get(&self, run: RunId) -> Option<&RunRecord> {
        self.runs.get(&run)
    }

    pub fn get_mut(&mut self, run: RunId) -> Option<&mut RunRecord> {
        self.runs.get_mut(&run)
    }

    pub fn remove(&mut self, run: RunId) -> Option<RunRecord> {
        self.runs.remove(&run)
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.runs.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.runs.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = &RunRecord> + '_ {
        self.runs.values()
    }

    pub fn iter_mut(&mut self) -> impl Iterator<Item = &mut RunRecord> + '_ {
        self.runs.values_mut()
    }

    /// The runs in one session.
    pub fn in_session(&self, session: SessionId) -> impl Iterator<Item = &RunRecord> + '_ {
        self.runs.values().filter(move |r| r.session == session)
    }

    /// The run drawn in one pane.
    #[must_use]
    pub fn by_pane(&self, pane: PaneId) -> Option<&RunRecord> {
        self.runs.values().find(|r| r.pane == pane)
    }

    /// The most recent run carrying this label.
    ///
    /// Most recent rather than first, because a label is a name a user reuses
    /// across runs — `artm wait --label review` means the review that is
    /// running now.
    #[must_use]
    pub fn by_label(&self, label: &str) -> Option<&RunRecord> {
        self.runs.values().rev().find(|r| r.label.as_deref() == Some(label))
    }

    /// Per-state counts for one session, for `artm ls`.
    ///
    /// Keyed by `TaskState::as_str` rather than by the state, because
    /// `TaskState` is deliberately not `Ord` — there is no meaningful order
    /// between `Failed` and `Idle` — and this is the same key
    /// `Registry::run_state_counts` uses for the same reason.
    #[must_use]
    pub fn state_counts(&self, session: SessionId) -> Vec<(TaskState, u32)> {
        let mut counts: BTreeMap<&'static str, (TaskState, u32)> = BTreeMap::new();
        for r in self.in_session(session) {
            counts.entry(r.state.as_str()).or_insert((r.state, 0)).1 += 1;
        }
        counts.into_values().collect()
    }

    /// Apply a state change, returning what to publish.
    ///
    /// The `from` state and the time spent in it come from the record rather
    /// than from the caller, which is the point of routing every change through
    /// here: a `StateChanged` event whose `duration_in_prev_ms` was computed by
    /// the reporter would be computed from a clock the reporter owns.
    pub fn change_state(
        &mut self,
        run: RunId,
        to: TaskState,
        confidence: Confidence,
        reason: Reason,
        now_ms: u64,
    ) -> Option<artm_proto::RunEvent> {
        let record = self.runs.get_mut(&run)?;
        let from = record.state;
        if from == to {
            return None;
        }
        let spent = now_ms.saturating_sub(record.state_since_ms);
        record.state = to;
        record.state_since_ms = now_ms;
        Some(artm_proto::RunEvent::StateChanged {
            run,
            from,
            to,
            confidence,
            reason,
            duration_in_prev_ms: spent,
            urgency: urgency_of(to),
        })
    }
}

/// How loudly a state change should be announced.
///
/// `AwaitingInput` is the one that must reach a subscriber promptly, because a
/// user waiting on an agent is the case the product exists for. The rest are
/// news rather than interruptions.
#[must_use]
pub const fn urgency_of(state: TaskState) -> Urgency {
    match state {
        TaskState::AwaitingInput => Urgency::High,
        TaskState::Failed | TaskState::Killed => Urgency::Normal,
        _ => Urgency::Low,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use artm_core::Key;

    fn record(table: &mut RunTable, session: SessionId, label: Option<&str>) -> RunId {
        let id = table.next_id();
        table.insert(RunRecord {
            id,
            session,
            pane: PaneId::from_parts(0, 1),
            label: label.map(ToOwned::to_owned),
            host: artm_proto::AgentHost::Daemon,
            worktree: None,
            state: TaskState::Starting,
            started_ms: 0,
            state_since_ms: 0,
            question: None,
            summary: None,
            stop_reason: None,
            exit_code: None,
            outcome: None,
            control: None,
        });
        id
    }

    fn session(n: u32) -> SessionId {
        SessionId::from_parts(n, 1)
    }

    #[test]
    fn a_run_id_is_never_handed_out_twice_even_after_the_run_is_forgotten() {
        let mut t = RunTable::new();
        let first = record(&mut t, session(0), None);
        t.remove(first);
        let second = record(&mut t, session(0), None);
        assert_ne!(first, second);
        assert_ne!(first.slot(), second.slot(), "a persisted run id must stay unambiguous");
    }

    #[test]
    fn a_state_change_reports_how_long_the_previous_state_lasted() {
        let mut t = RunTable::new();
        let run = record(&mut t, session(0), None);
        let ev = t
            .change_state(run, TaskState::Working, Confidence::Certain, Reason::Starting, 1_500)
            .expect("the state changed");
        match ev {
            artm_proto::RunEvent::StateChanged {
                from, to, duration_in_prev_ms, urgency, ..
            } => {
                assert_eq!(from, TaskState::Starting);
                assert_eq!(to, TaskState::Working);
                assert_eq!(duration_in_prev_ms, 1_500);
                assert_eq!(urgency, Urgency::Low);
            }
            other => panic!("expected a transition, got {other:?}"),
        }
    }

    /// Not a cosmetic guard: a client that redraws on every `StateChanged`
    /// would redraw sixty times a second for a run that is not changing.
    #[test]
    fn a_state_change_to_the_state_it_is_already_in_publishes_nothing() {
        let mut t = RunTable::new();
        let run = record(&mut t, session(0), None);
        assert!(
            t.change_state(run, TaskState::Starting, Confidence::Certain, Reason::Starting, 9)
                .is_none()
        );
        assert_eq!(t.get(run).unwrap().state_since_ms, 0, "and the clock does not restart");
    }

    #[test]
    fn awaiting_input_is_the_one_transition_that_is_urgent() {
        assert_eq!(urgency_of(TaskState::AwaitingInput), Urgency::High);
        assert_eq!(urgency_of(TaskState::Working), Urgency::Low);
        assert_eq!(urgency_of(TaskState::Failed), Urgency::Normal);
    }

    #[test]
    fn a_label_resolves_to_the_most_recent_run_that_carries_it() {
        let mut t = RunTable::new();
        let first = record(&mut t, session(0), Some("review"));
        let second = record(&mut t, session(0), Some("review"));
        assert_eq!(t.by_label("review").map(|r| r.id), Some(second));
        assert_ne!(t.by_label("review").map(|r| r.id), Some(first));
        assert!(t.by_label("nothing").is_none());
    }

    #[test]
    fn state_counts_are_per_session() {
        let mut t = RunTable::new();
        let a = record(&mut t, session(0), None);
        let _ = record(&mut t, session(0), None);
        let _ = record(&mut t, session(1), None);
        t.change_state(a, TaskState::AwaitingInput, Confidence::Certain, Reason::Starting, 1);
        let mut counts = t.state_counts(session(0));
        counts.sort_by_key(|(state, _)| state.as_str());
        assert_eq!(counts, vec![(TaskState::AwaitingInput, 1), (TaskState::Starting, 1)]);
        assert_eq!(t.state_counts(session(1)), vec![(TaskState::Starting, 1)]);
    }

    #[test]
    fn a_finished_run_is_not_over_because_answering_one_puts_it_back_to_work() {
        let mut t = RunTable::new();
        let run = record(&mut t, session(0), None);
        t.change_state(run, TaskState::Finished, Confidence::Certain, Reason::Starting, 1);
        assert!(!t.get(run).unwrap().is_over(), "Finished is not terminal");
        t.change_state(run, TaskState::Killed, Confidence::Certain, Reason::Starting, 2);
        assert!(t.get(run).unwrap().is_over());
    }

    #[test]
    fn the_refusing_launcher_says_why_rather_than_pretending_to_start() {
        let err = RefusingLauncher.launch(&LaunchRequest {
            run: <RunId as Key>::from_parts(0, 1),
            session: session(0),
            pane: PaneId::from_parts(0, 1),
            prompt: "do the thing".into(),
            label: None,
            cwd: std::path::PathBuf::from("/tmp"),
            size: artm_core::Size::new(80, 24),
        });
        let err = err.expect_err("it refuses");
        assert!(err.to_string().contains("runs disabled"), "{err}");
    }
}
