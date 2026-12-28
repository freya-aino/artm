//! Runs: what the daemon records about the agents in its panes.
//!
//! A run here is **bookkeeping**, and that is all it is now. Which pane an
//! agent is in, which session owns it, who is waiting on it, what to answer
//! `artm ls` and `artm agent ls` about it, and the one place a state
//! transition is computed so that `duration_in_prev_ms` comes from the
//! daemon's clock rather than a reporter's.
//!
//! ## What used to be here
//!
//! The seam the turn loop lived behind: a `Launcher` the daemon asked to start
//! a run, `Control` and `Update` channels to talk to it, and a `RefusingLauncher`
//! for `--no-runs` and for tests. All of it is gone, because the turn loop is
//! [`artm-agent`](../../artm-agent/README.md)'s now — a process per agent, with
//! its own worktree, its own sandbox and its own chat
//! ([ADR-0038](../../artm-agent/SPEC.md#adr-0038--the-harness-is-a-process-and-its-interface-is-a-chat)).
//! What a run's state *is* did not change: it was always a fact somebody
//! observed and reported, and the only difference is that the somebody is now
//! a process rather than a task.
//!
//! The daemon therefore owns no model call, no credential and no sandbox, and
//! an agent outliving the thing that started it is no longer a special case:
//! every agent is a child in a pane, and a pane is what this daemon has always
//! been for.

use std::collections::BTreeMap;

use artm_core::{Confidence, OutcomeClass, PaneId, RunId, SessionId, TaskState, Urgency};
use artm_proto::Reason;

/// A reply a background task produces after the request that asked for it has
/// already returned.
///
/// The daemon is synchronous by design: [`Daemon::handle`](crate::Daemon::handle)
/// takes one message and returns the messages it produced. Anything that has to
/// wait on a socket therefore cannot answer from inside it, and this is the way
/// back. There is exactly one user left: the provider probe, which is one
/// answer to one request from one client — see [`crate::provider`].
#[derive(Debug)]
pub struct Deferred {
    pub to: artm_core::ClientId,
    pub msg: artm_proto::DaemonMsg,
}

/// One run, as the daemon records it.
#[derive(Debug)]
pub struct RunRecord {
    pub id: RunId,
    pub session: SessionId,
    pub pane: PaneId,
    pub label: Option<String>,
    /// The `[[harness]]` entry this agent was started from, and `None` for an
    /// agent artm did not start.
    ///
    /// It tells an adopted agent from a spawned one, and gives a client a name
    /// to show. It is never a permission: every agent is a child in a pane.
    pub harness: Option<String>,
    /// The option values it was started with, resolved -- defaults and all,
    /// by name -- so a restart runs the same model at the same effort. Empty
    /// for an agent artm did not start, and for a harness with no options.
    pub options: Vec<(String, String)>,
    /// The run directory this daemon named for it, and `None` for an agent it
    /// did not start. Where `R` looks for a transcript to carry on when the
    /// run's process and pane are gone. See [`artm_proto::RUN_DIR_ENV`].
    pub run_dir: Option<std::path::PathBuf>,
    pub worktree: Option<artm_core::WorktreeId>,
    pub state: TaskState,
    pub started_ms: u64,
    /// When the run last changed state, for `duration_in_prev_ms`.
    pub state_since_ms: u64,
    pub question: Option<String>,
    /// What the harness last said it has spent, in total. `None` for one
    /// that has never said, which is every harness but artm's own today.
    pub tokens: Option<artm_proto::TokenCount>,
    pub summary: Option<String>,
    /// Why artm stopped it, when it did.
    pub stop_reason: Option<String>,
    pub exit_code: Option<i32>,
    pub outcome: Option<OutcomeClass>,
    /// `memory.peak` from the run's cgroup leaf, read after its process is
    /// gone, and `pids.peak` beside it.
    ///
    /// Out-of-band kernel counters, which puts them in the same evidence class
    /// as an exit status rather than in the class of things a command said
    /// about itself — so they are `Certain` when present and absent when the
    /// run had no leaf, never zero. `memory.current` is deliberately not read:
    /// it counts reclaimable page cache and is a poor measure of pressure.
    pub peak_memory: Option<u64>,
    pub peak_pids: Option<u64>,
    /// The highest sequence number accepted from each reporter that has spoken
    /// for this run, keyed by the reporter's own name for itself.
    ///
    /// **Per source and never global.** One number for the run would let two
    /// shims silence each other: whichever lost a race would be behind the
    /// other's count for ever, and the second one to speak would be dropped as
    /// a replay. A reporter that has never spoken has no entry, which is why
    /// its first report cannot be stale.
    ///
    /// Not persisted, and that is a real hole rather than an oversight: a
    /// daemon restart forgets every window, so a replay held across one is
    /// applied. The daemon's whole run table is in memory for the same reason,
    /// and a sequence window written to disk would outlive the run it belongs
    /// to. See `SPEC.md`.
    pub reporters: BTreeMap<String, u64>,
    /// Set for an agent the daemon noticed in a plain shell's foreground,
    /// rather than started. See [`crate::foreground`].
    pub detected: Option<Detected>,
}

/// An agent that was found running in a shell, and the two processes that say
/// whether it still is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Detected {
    /// The shell the agent was started from, which is the pane's own child.
    pub shell_pid: i32,
    /// The agent's process group, as the pty's foreground was when it was
    /// noticed. Its leader is what is watched.
    pub pgid: i32,
}

impl RunRecord {
    /// Whether this run will never change state again.
    ///
    /// `Finished` is deliberately not terminal: answering a finished agent puts
    /// it back to work, and the answer goes to the agent's own pane — which is
    /// where its chat is reading.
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
    ///
    /// A slot of `u32::MAX` is ignored: no id can be packed from it, and
    /// adopting it would make the next mint the one `Key::from_parts` asserts
    /// against. Only a damaged state file says it.
    pub fn restore_slot(&mut self, slot: u32) {
        if slot == u32::MAX {
            tracing::warn!(slot, "a persisted run counter no id can be packed from was ignored");
            return;
        }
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
    ///
    /// A pane can hold more than one run over its life, because
    /// `RunAction::Restart` replaces the agent in the pane rather than opening
    /// a new one. So "the run in this pane" means the newest one that is still
    /// going, and only when none is does it mean the newest one there was —
    /// which is what the one caller wants, since it reads a dead run's cgroup
    /// peaks. Scanning in reverse makes both answers the most recent by id.
    #[must_use]
    pub fn by_pane(&self, pane: PaneId) -> Option<&RunRecord> {
        self.runs
            .values()
            .rev()
            .find(|r| r.pane == pane && !r.is_over())
            .or_else(|| self.runs.values().rev().find(|r| r.pane == pane))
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
        // A note is about the state it came with. A transition the daemon
        // observed itself — an exit, a kill — carries none, and a question left
        // standing past it would be one a client shows as still being asked.
        // The same rule `artm`'s roster applies to the event this returns.
        record.question = match &reason {
            Reason::HarnessReported { detail } => detail.clone().filter(|d| !d.trim().is_empty()),
            _ => None,
        };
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
            harness: None,
            options: Vec::new(),
            run_dir: None,
            worktree: None,
            state: TaskState::Starting,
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

    /// A restart leaves two runs pointing at one pane, and the one that is
    /// still going is the one anything asking "what is in this pane?" means. If
    /// this regresses, a restarted agent's cgroup leaf is read and reclaimed
    /// under the *dead* run's id, and the live agent loses its bound.
    #[test]
    fn a_pane_that_was_restarted_resolves_to_the_run_that_is_still_going() {
        let mut t = RunTable::new();
        let first = record(&mut t, session(0), None);
        t.change_state(first, TaskState::Killed, Confidence::Certain, Reason::Starting, 1);
        let second = record(&mut t, session(0), None);
        assert_eq!(t.get(second).unwrap().pane, t.get(first).unwrap().pane, "the same pane");
        let pane = t.get(second).unwrap().pane;
        assert_eq!(t.by_pane(pane).map(|r| r.id), Some(second));

        // And when none is going, the most recent one there was — which is
        // what the caller reading a finished run's peaks wants.
        t.change_state(second, TaskState::Killed, Confidence::Certain, Reason::Starting, 2);
        assert_eq!(t.by_pane(pane).map(|r| r.id), Some(second));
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
}
